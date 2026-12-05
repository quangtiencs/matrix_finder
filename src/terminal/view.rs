//! Built-in terminal: a shell running in a PTY, emulated by `alacritty_terminal`
//! (VT parser, grid, scrollback, selection) and drawn directly with egui.
//!
//! Rendering copies the visible cells out of the grid while holding the lock
//! briefly and paints them afterwards, so the PTY reader thread is never blocked
//! by drawing. Text is painted in runs of same-styled ASCII cells; other glyphs
//! are placed cell by cell so wide and fallback characters stay on the grid.
use crate::style::theme::Theme;
use alacritty_terminal::event::{Event as TEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color as AColor, CursorShape, NamedColor, Rgb};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, FontId, Key, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const PAD: f32 = 6.0;

/// Grid size handed to `Term::new` / `Term::resize`.
struct Size {
    cols: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Forwards terminal events to the UI thread and wakes egui up.
#[derive(Clone)]
struct Listener {
    tx: Sender<TEvent>,
    ctx: egui::Context,
    dirty: Arc<AtomicBool>,
    /// The program wrote something (unlike `dirty`, not set for the first frame).
    output: Arc<AtomicBool>,
}

impl EventListener for Listener {
    fn send_event(&self, e: TEvent) {
        match e {
            TEvent::Wakeup => {
                self.dirty.store(true, Ordering::Relaxed);
                self.output.store(true, Ordering::Relaxed);
                self.ctx.request_repaint();
            }
            TEvent::MouseCursorDirty | TEvent::CursorBlinkingChange => {}
            e => {
                let _ = self.tx.send(e);
                self.ctx.request_repaint();
            }
        }
    }
}

/// Per-frame options from the app settings.
pub struct TermOpts<'a> {
    pub theme: &'a Theme,
    pub font_size: f32,
    pub copy_on_select: bool,
    /// Lines scrolled per row of trackpad travel, per mouse wheel notch.
    pub scroll: [f32; 2],
    /// The pane holding this terminal is the active one.
    pub active: bool,
    /// Allowed splits of its window: right, left, down, up.
    pub can_split: [bool; 4],
    /// The window shares its tab with other windows.
    pub in_split: bool,
    /// Radius of the window's bottom corners (the background follows them).
    pub radius: f32,
}

/// Background colour of a terminal drawn with theme `th`.
pub fn background(th: &Theme) -> Color32 {
    Palette::new(th).bg
}

/// Requests from the terminal widget to the app.
#[derive(Default)]
pub struct TermResponse {
    /// The user clicked into the terminal (focus its pane).
    pub focus: bool,
    pub close: bool,
    pub restart: bool,
    /// Open this folder in a file tab.
    pub open_dir: Option<PathBuf>,
    /// Open this web or mail link (the app asks first, then opens it in the browser).
    pub open_url: Option<String>,
    pub font_delta: f32,
    /// Split the window: direction, and `true` for a terminal (`false`: files).
    pub split: Option<(crate::ui::layout::SplitDir, bool)>,
}

/// One visible cell copied out of the grid.
#[derive(Clone)]
struct VCell {
    c: char,
    zw: Option<Vec<char>>,
    fg: Color32,
    bg: Color32,
    flags: Flags,
    link: Option<Arc<str>>,
}

/// A link on screen: viewport row, column range (inclusive) and target.
#[derive(Clone, Debug, PartialEq)]
struct LinkSpan {
    row: usize,
    c0: usize,
    c1: usize,
    url: Arc<str>,
}

pub struct TermSession {
    term: Arc<FairMutex<Term<Listener>>>,
    sender: EventLoopSender,
    rx: Receiver<TEvent>,
    dirty: Arc<AtomicBool>,
    pub id: egui::Id,
    /// Title set by the program (OSC 0/2).
    pub title: String,
    /// Current directory of the shell (read from the system on Linux and macOS, else the
    /// start folder and the folders the app has `cd`-ed it to).
    pub cwd: PathBuf,
    cwd_at: Instant,
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: Option<u32>,
    /// A second handle on the pty, to ask which process group is in the foreground.
    #[cfg(unix)]
    pty: Option<std::fs::File>,
    /// argv the session was started with (for restart).
    pub argv: Option<Vec<String>>,
    /// The profile's startup script, typed at the prompt line by line (kept for restart).
    pub startup: Vec<String>,
    /// Lines of `startup` not typed yet.
    pending: std::collections::VecDeque<String>,
    output: Arc<AtomicBool>,
    /// When the program last wrote something, and whether it has since the last
    /// startup line was typed (the shell answers each one with a new prompt).
    last_output: Instant,
    output_since_line: bool,
    line_at: Instant,
    pub exited: Option<i32>,
    /// New output while the tab was not visible.
    pub activity: bool,
    pub bell: Option<Instant>,
    cols: usize,
    lines: usize,
    cell: egui::Vec2,
    last_drawn: u64,
    scroll_acc: f32,
    /// Pinch zoom not yet turned into a text size step.
    pinch: f32,
    /// Selection drag in progress.
    selecting: bool,
    /// Mouse button held while reporting to the program.
    report_button: Option<u8>,
    /// Where that button went down (pointer and cell), and whether the pointer has
    /// since moved far enough to be a drag.
    report_press: Option<(Pos2, (usize, usize))>,
    report_dragging: bool,
    last_report_cell: Option<(usize, usize)>,
    skip_text: bool,
    /// Ctrl+Shift+V asked eframe for the clipboard: the paste that comes is the terminal's,
    /// in a full-screen program too.
    paste_asked: bool,
    /// Text an input method is composing (Telex, pinyin, kana…): drawn at the cursor,
    /// sent only once it is committed.
    preedit: String,
    /// Whether the program was last told the terminal has focus (focus reports, mode 1004).
    reported_focus: Option<bool>,
    /// Link under the right-click menu.
    menu_link: Option<Arc<str>>,
    /// Link a Cmd/Ctrl+click went down on while the program takes the mouse: the click
    /// is the terminal's, not the program's, and opens the link when it is let go there.
    link_press: Option<Arc<str>>,
    /// Ask before opening a link clicked in this terminal (turned off from that question,
    /// for this session only).
    pub ask_links: bool,
    pub want_focus: bool,
    /// Colour theme from the terminal profile (`None` = the app theme).
    pub theme: Option<&'static Theme>,
    /// Name of the profile it was started from: changes to that profile reach it.
    pub profile: Option<String>,
    /// The ANSI colours it was last drawn with (terminal programs can ask for them).
    ansi: &'static [u32; 16],
    /// Its text, background and cursor colours as last drawn (asked for too: OSC 10, 11
    /// and 12, how Neovim, bat or delta tell a light terminal from a dark one).
    named: [Color32; 3],
    url_re: regex::Regex,
    cells: Vec<VCell>,
    links: Vec<LinkSpan>,
    bold_font: FontId,
}

impl Drop for TermSession {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Clip {
    Copy,
    Paste,
}

/// Ctrl+Shift+C and Ctrl+Shift+V, the terminal's copy and paste on Linux and Windows
/// (egui only turns plain Ctrl+C / Ctrl+V into Copy and Paste).
fn shift_clipboard(key: Key, m: egui::Modifiers, mac: bool) -> Option<Clip> {
    if mac || !(m.ctrl && m.shift) || m.alt {
        return None;
    }
    match key {
        Key::C => Some(Clip::Copy),
        Key::V => Some(Clip::Paste),
        _ => None,
    }
}

impl TermSession {
    /// Start `argv` (or the default shell) in `dir`.
    pub fn spawn(ctx: &egui::Context, dir: &Path, argv: Option<Vec<String>>, scrollback: usize) -> Result<Self, String> {
        let mut env = HashMap::new();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        env.insert("TERM_PROGRAM".to_string(), "MatrixFinder".to_string());
        env.insert("TERM_PROGRAM_VERSION".to_string(), env!("CARGO_PKG_VERSION").to_string());
        // Apps started from Finder / the Dock (or a bare session) often have no locale,
        // and zsh themes then fail on their UTF-8 symbols ("character not in range").
        // Like Terminal.app and iTerm2, give the shell a UTF-8 locale when none is set.
        let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
        if !has_locale {
            let lang = if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" };
            env.insert("LANG".to_string(), lang.to_string());
        }
        let shell = argv.as_ref().filter(|v| !v.is_empty()).map(|v| tty::Shell::new(v[0].clone(), v[1..].to_vec()));
        let shell = shell.or_else(|| {
            // Unix: start the user's shell as a login shell, like most terminals do.
            (!cfg!(windows)).then(|| tty::Shell::new(crate::terminal::default_shell(), vec!["-l".into()]))
        });
        let opts = tty::Options {
            shell,
            working_directory: Some(dir.to_path_buf()),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        let ws = WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 16 };
        let pty = tty::new(&opts, ws, 0).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        let pid = Some(pty.child().id());
        #[cfg(not(unix))]
        let pid = None;
        #[cfg(unix)]
        let pty_file = pty.file().try_clone().ok();
        let (tx, rx) = channel();
        let dirty = Arc::new(AtomicBool::new(true));
        let output = Arc::new(AtomicBool::new(false));
        let listener = Listener { tx, ctx: ctx.clone(), dirty: dirty.clone(), output: output.clone() };
        let config = Config { scrolling_history: scrollback.clamp(100, 200_000), kitty_keyboard: true, ..Default::default() };
        let term = Arc::new(FairMutex::new(Term::new(config, &Size { cols: 80, lines: 24 }, listener.clone())));
        let ev = EventLoop::new(term.clone(), listener, pty, true, false).map_err(|e| e.to_string())?;
        let sender = ev.channel();
        ev.spawn();
        Ok(Self {
            term,
            sender,
            rx,
            dirty,
            id: egui::Id::unique(("terminal", next_id())),
            title: String::new(),
            cwd: dir.to_path_buf(),
            cwd_at: Instant::now(),
            pid,
            #[cfg(unix)]
            pty: pty_file,
            argv,
            startup: Vec::new(),
            pending: Default::default(),
            output,
            last_output: Instant::now(),
            output_since_line: false,
            line_at: Instant::now(),
            exited: None,
            activity: false,
            bell: None,
            cols: 80,
            lines: 24,
            cell: vec2(8.0, 16.0),
            last_drawn: 0,
            scroll_acc: 0.0,
            pinch: 1.0,
            preedit: String::new(),
            selecting: false,
            report_button: None,
            report_press: None,
            report_dragging: false,
            last_report_cell: None,
            skip_text: false,
            paste_asked: false,
            reported_focus: None,
            menu_link: None,
            link_press: None,
            ask_links: true,
            want_focus: true,
            theme: None,
            profile: None,
            ansi: &DARK_ANSI,
            named: [Color32::from_rgb(0xcd, 0xd6, 0xf4), Color32::from_rgb(0x1e, 0x1e, 0x2e), Color32::from_rgb(0x89, 0xb4, 0xfa)],
            url_re: regex::Regex::new(r#"(?:https?|ftp|file)://[^\s<>"'`\x00-\x1f]+|www\.[A-Za-z0-9-]+\.[^\s<>"'`\x00-\x1f]+"#).unwrap(),
            cells: Vec::new(),
            links: Vec::new(),
            bold_font: FontId::monospace(14.0),
        })
    }

    /// Type `lines` (a profile's startup script) at the prompt once the shell has
    /// started: after its startup files ran, so what they set up is there to use.
    pub fn run_at_start(&mut self, lines: Vec<String>) {
        self.pending = lines.iter().cloned().collect();
        self.startup = lines;
        self.line_at = Instant::now();
    }

    /// Type the next startup line when the shell waits at its prompt: it has written
    /// something (the prompt) since the last line, has been quiet for a moment, and
    /// no program has the terminal. Lines typed a little early are not lost: the
    /// terminal keeps them until the shell reads its input.
    fn type_startup(&mut self, ctx: &egui::Context) {
        if self.pending.is_empty() || self.exited.is_some() {
            return;
        }
        const QUIET: Duration = Duration::from_millis(250);
        // A shell that never prints a prompt still gets its script.
        const NO_PROMPT: Duration = Duration::from_secs(5);
        let prompt = self.output_since_line || self.line_at.elapsed() > NO_PROMPT;
        if prompt && self.last_output.elapsed() >= QUIET && self.is_idle() {
            let line = self.pending.pop_front().unwrap_or_default();
            if self.run_line(&line) {
                self.output_since_line = false;
                self.line_at = Instant::now();
            } else {
                self.pending.push_front(line);
            }
        }
        if !self.pending.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.sender.send(Msg::Input(bytes.into()));
    }

    /// Type text into the terminal as if pasted (bracketed when the program asks).
    pub fn paste(&self, text: &str) {
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        let s = if bracketed { format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")) } else { text.replace("\r\n", "\r").replace('\n', "\r") };
        self.write(s.into_bytes());
        self.scroll_to_bottom();
    }

    fn scroll_to_bottom(&self) {
        let mut t = self.term.lock();
        if t.grid().display_offset() != 0 {
            t.scroll_display(Scroll::Bottom);
        }
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.lock().selection_to_string().filter(|s| !s.is_empty())
    }

    pub fn select_all(&self) {
        let mut t = self.term.lock();
        let mut sel = Selection::new(SelectionType::Lines, Point::new(t.topmost_line(), Column(0)), Side::Left);
        sel.update(Point::new(t.bottommost_line(), t.last_column()), Side::Right);
        t.selection = Some(sel);
    }

    /// Clear the scrollback and the screen (like Ctrl+L plus history).
    pub fn clear(&self) {
        {
            let mut t = self.term.lock();
            t.grid_mut().clear_history();
            t.selection = None;
        }
        self.write(&b"\x0c"[..]);
    }

    /// Make the shell change to `dir`: clear what is typed on the prompt line, then
    /// run the shell's own `cd`. False (nothing sent) when the shell has exited or
    /// another program (ssh, python, vim, …) has the terminal.
    pub fn cd(&mut self, dir: &Path) -> bool {
        let d = dir.to_string_lossy();
        let shell = self.shell_name();
        let quoted = crate::terminal::quote_for(&shell, &d);
        let line = match shell.to_lowercase().as_str() {
            "cmd" => format!("cd /d {quoted}"),
            "pwsh" | "powershell" => format!("Set-Location -LiteralPath {quoted}"),
            _ => format!("cd {quoted}"),
        };
        if !self.run_line(&line) {
            return false;
        }
        self.cwd = dir.to_path_buf();
        true
    }

    /// Start `program` (a command the shell finds, or a full path) at the shell's
    /// prompt. False (nothing sent) while another program runs in the foreground,
    /// or when the shell has exited.
    pub fn run_program(&mut self, program: &str) -> bool {
        if !self.is_idle() {
            return false;
        }
        let plain = !program.is_empty() && program.chars().all(|c| c.is_ascii_alphanumeric() || "/\\._-+:".contains(c));
        let shell = self.shell_name();
        let quoted = crate::terminal::quote_for(&shell, program);
        let line = match shell.to_lowercase().as_str() {
            _ if plain => program.to_string(),
            "pwsh" | "powershell" => format!("& {quoted}"),
            "nu" | "nushell" => format!("^{quoted}"),
            _ => quoted,
        };
        self.run_line(&line)
    }

    /// The shell waits at its prompt: it runs, and no other program has the terminal
    /// (none in the foreground, which only Unix can tell, and no full-screen one).
    /// The modes the program has set (for tests).
    #[cfg(test)]
    pub fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// How many lines the view is scrolled back into the history (for tests).
    #[cfg(test)]
    pub fn display_offset(&self) -> usize {
        self.term.lock().grid().display_offset()
    }

    pub fn is_idle(&self) -> bool {
        self.exited.is_none() && self.foreground_pid().is_none() && !self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    /// Clear what is typed on the prompt line, type `line` and press Enter. False
    /// (nothing sent) unless the shell waits at its prompt: the keys would go to
    /// whatever program runs in front of it (ssh, python, vim, …).
    fn run_line(&mut self, line: &str) -> bool {
        if !self.is_idle() {
            return false;
        }
        // Typed into the shell, a control character in a path (a folder can be named
        // `x<Ctrl+C>rm …`) is a key press, not text: it could end the quoting and run
        // the rest. Such a line is not typed at all.
        if !is_typeable(line) {
            return false;
        }
        // Esc clears the prompt line in cmd and PowerShell (PSReadLine); Ctrl+E
        // Ctrl+U in POSIX shells, fish and nu.
        let clear = match self.shell_name().to_lowercase().as_str() {
            "cmd" | "pwsh" | "powershell" => "\x1b",
            _ => "\x05\x15",
        };
        self.write(format!("{clear}{line}\r").into_bytes());
        self.scroll_to_bottom();
        true
    }

    /// Name of the shell (or program) the session runs, e.g. "zsh".
    pub fn shell_name(&self) -> String {
        let shell = self.argv.as_ref().and_then(|v| v.first().cloned()).unwrap_or_else(crate::terminal::default_shell);
        shell.rsplit(['/', '\\']).next().unwrap_or("").trim_end_matches(".exe").to_string()
    }

    /// What runs right now: the program's own title (e.g. "vim main.rs") when it
    /// set one that is more than the usual "user@host: folder", else the shell.
    pub fn activity_label(&self) -> String {
        let title = self.title.trim();
        let pathish = title.starts_with('~') || title.starts_with('/') || title.contains('@') || title.contains(":\\");
        if title.is_empty() || pathish {
            self.shell_name()
        } else {
            title.to_string()
        }
    }

    /// The program running in the foreground in place of the shell (e.g. "vim"),
    /// or `None` at the shell's prompt. Unix only: elsewhere always `None`.
    pub fn running_program(&self) -> Option<String> {
        let pid = self.foreground_pid()?;
        Some(process_name(pid).unwrap_or_else(|| self.activity_label()))
    }

    /// The foreground process group of the terminal when it is not the shell's.
    /// The shell leads its own session, so at its prompt the two are the same.
    pub fn foreground_pid(&self) -> Option<u32> {
        if self.exited.is_some() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.pty.as_ref()?.as_raw_fd();
            // SAFETY: `fd` is a pty descriptor this session owns and keeps open.
            let pgrp = unsafe { libc::tcgetpgrp(fd) };
            if pgrp > 0 && Some(pgrp as u32) != self.pid {
                return Some(pgrp as u32);
            }
        }
        None
    }

    /// The shell's working folder read now, as a destination for Copy / Move. None
    /// where it cannot be read (Windows), when the shell is gone or its folder was
    /// deleted, and while a program runs in front of the shell (tmux, ssh, a nested
    /// shell): the folder shown there is not the shell's. `cwd` may be behind a `cd`.
    pub fn live_cwd(&self) -> Option<PathBuf> {
        if self.foreground_pid().is_some() {
            return None;
        }
        let p = self.pid.filter(|_| self.exited.is_none()).and_then(process_cwd)?;
        Some(self.as_known(p)).filter(|p| p.is_dir())
    }

    /// `p` as the user knows it: the folder the terminal was given (`/tmp`) when the
    /// system reports the same folder by its real path (`/private/tmp` on macOS).
    fn as_known(&self, p: PathBuf) -> PathBuf {
        if p != self.cwd && std::fs::canonicalize(&self.cwd).ok().as_ref() == Some(&p) {
            return self.cwd.clone();
        }
        p
    }

    /// A short label for the tab.
    pub fn label(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.trim().to_string();
        }
        let dir = self.cwd.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| self.cwd.to_string_lossy().to_string());
        let shell = self.argv.as_ref().and_then(|v| v.first().cloned()).unwrap_or_else(crate::terminal::default_shell);
        let shell = shell.rsplit(['/', '\\']).next().unwrap_or("").trim_end_matches(".exe").to_string();
        format!("{shell}: {dir}")
    }

    /// Handle terminal events (call every frame, also for hidden tabs).
    pub fn poll(&mut self, ctx: &egui::Context) {
        let frame = ctx.cumulative_pass_nr();
        let woke = self.dirty.swap(false, Ordering::Relaxed);
        if woke && self.last_drawn + 1 < frame {
            self.activity = true;
        }
        while let Ok(e) = self.rx.try_recv() {
            match e {
                TEvent::Title(t) => self.title = t,
                TEvent::ResetTitle => self.title.clear(),
                TEvent::ClipboardStore(_, s) => ctx.copy_text(s),
                // A program asking for the clipboard (OSC 52) gets no answer: any output,
                // a file shown with `cat` or a server over ssh, could ask, and the
                // clipboard often holds a password. Copying to it is fine.
                TEvent::ClipboardLoad(..) => {}
                TEvent::ColorRequest(i, f) => {
                    // 256, 257, 258: alacritty's foreground, background and cursor.
                    let c = match i {
                        256..=258 => self.named[i - 256],
                        _ => palette_color(i, self.ansi),
                    };
                    self.write(f(Rgb { r: c.r(), g: c.g(), b: c.b() }).into_bytes());
                }
                TEvent::PtyWrite(s) => self.write(s.into_bytes()),
                TEvent::TextAreaSizeRequest(f) => {
                    let ws = self.window_size();
                    self.write(f(ws).into_bytes());
                }
                TEvent::Bell => self.bell = Some(Instant::now()),
                TEvent::ChildExit(status) => self.exited = Some(status.code().unwrap_or(-1)),
                TEvent::Exit if self.exited.is_none() => self.exited = Some(0),
                _ => {}
            }
        }
        if self.output.swap(false, Ordering::Relaxed) {
            self.last_output = Instant::now();
            self.output_since_line = true;
        }
        self.type_startup(ctx);
        // The shell prints a prompt after `cd`, so new output is the moment to look.
        if woke || self.cwd_at.elapsed() > Duration::from_secs(3) {
            self.cwd_at = Instant::now();
            if let Some(p) = self.pid.and_then(process_cwd) {
                self.cwd = self.as_known(p);
            }
        }
    }

    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.cols as u16,
            cell_width: self.cell.x.round().max(1.0) as u16,
            cell_height: self.cell.y.round().max(1.0) as u16,
        }
    }

    fn resize(&mut self, cols: usize, lines: usize) {
        if cols == self.cols && lines == self.lines {
            return;
        }
        self.cols = cols;
        self.lines = lines;
        self.term.lock().resize(Size { cols, lines });
        let _ = self.sender.send(Msg::Resize(self.window_size()));
    }

    // ------------------------------------------------------------ widget

    pub fn ui(&mut self, ui: &mut egui::Ui, o: &TermOpts) -> TermResponse {
        let mut out = TermResponse::default();
        let th = o.theme;
        self.poll(ui.ctx());
        self.last_drawn = ui.ctx().cumulative_pass_nr();
        self.activity = false;

        let rect = ui.available_rect_before_wrap();
        let resp = ui.interact(rect, self.id, Sense::click_and_drag());
        let pal = Palette::new(th);
        self.ansi = pal.ansi;
        self.named = [pal.fg, pal.bg, pal.cursor];
        // Square at the top (the info bar is above), rounded like the window below.
        let r = o.radius.clamp(0.0, 255.0) as u8;
        let corners = egui::CornerRadius { nw: 0, ne: 0, sw: r, se: r };
        ui.painter().rect_filled(rect, corners, pal.bg);

        // Focus: the terminal takes the keyboard while its pane is active.
        if !o.active {
            if resp.has_focus() {
                ui.memory_mut(|m| m.surrender_focus(self.id));
            }
        } else if self.want_focus || ui.memory(|m| m.focused().is_none()) {
            resp.request_focus();
            self.want_focus = false;
        }
        if resp.clicked() || resp.drag_started() || resp.secondary_clicked() {
            resp.request_focus();
            out.focus = true;
        }
        let focused = resp.has_focus() || ui.memory(|m| m.has_focus(self.id));
        if focused {
            ui.memory_mut(|m| m.set_focus_lock_filter(self.id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        }
        self.report_focus(focused && ui.input(|i| i.focused));
        if !focused {
            self.preedit.clear();
        }

        // Cell metrics and grid size.
        let size = o.font_size.clamp(6.0, 48.0);
        let font = FontId::new(size, egui::FontFamily::Name("term".into()));
        self.bold_font = FontId::new(size, egui::FontFamily::Name("term-bold".into()));
        // Measure the advance the way runs are laid out (glyph positions are
        // pixel-rounded), so long runs stay aligned with the cell grid.
        let (cw, ch) = ui.fonts_mut(|f| (f.layout_no_wrap("M".repeat(100), font.clone(), Color32::WHITE).size().x / 100.0, f.row_height(&font)));
        self.cell = vec2(cw.max(1.0), ch.ceil().max(1.0));
        let origin = rect.min + vec2(PAD, PAD / 2.0);
        let cols = (((rect.width() - 2.0 * PAD) / self.cell.x).floor() as usize).max(2);
        let lines = (((rect.height() - PAD) / self.cell.y).floor() as usize).max(1);
        self.resize(cols, lines);

        if focused && self.exited.is_none() {
            self.keyboard(ui);
        } else if focused {
            // After the process exited: Enter restarts, Esc closes.
            ui.input(|i| {
                if i.key_pressed(Key::Enter) {
                    out.restart = true;
                }
                if i.key_pressed(Key::Escape) {
                    out.close = true;
                }
            });
        }
        let hover = resp.hover_pos().filter(|p| rect.contains(*p));
        self.mouse(ui, &resp, rect, origin, o, &mut out);

        // ---- copy the visible cells out of the grid (short lock)
        let (cursor, offset, history) = {
            let t = self.term.lock();
            let content = t.renderable_content();
            let offset = content.display_offset;
            let colors = content.colors;
            let sel = content.selection;
            let n = self.cols * self.lines;
            self.cells.clear();
            self.cells.resize(n, VCell { c: ' ', zw: None, fg: pal.fg, bg: pal.bg, flags: Flags::empty(), link: None });
            for ic in content.display_iter {
                let row = ic.point.line.0 + offset as i32;
                if row < 0 || row as usize >= self.lines || ic.point.column.0 >= self.cols {
                    continue;
                }
                let cell = ic.cell;
                let mut fg = pal.resolve(cell.fg, colors, true);
                let mut bg = pal.resolve(cell.bg, colors, false);
                if cell.flags.contains(Flags::DIM) {
                    fg = blend(fg, bg, 0.4);
                }
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.flags.contains(Flags::HIDDEN) {
                    fg = bg;
                }
                if sel.is_some_and(|s| s.contains_cell(&ic, content.cursor.point, content.cursor.shape)) {
                    bg = pal.selection;
                    if fg == pal.selection {
                        fg = pal.fg;
                    }
                }
                let link = cell.hyperlink().map(|h| Arc::<str>::from(h.uri()));
                let zw = cell.zerowidth().map(|z| z.to_vec());
                self.cells[row as usize * self.cols + ic.point.column.0] = VCell { c: cell.c, zw, fg, bg, flags: cell.flags, link };
            }
            let cur = content.cursor;
            let cursor = (cur.point.line.0 + offset as i32, cur.point.column.0, cur.shape);
            (cursor, offset, t.grid().history_size())
        };
        self.detect_links();

        // ---- paint
        let painter = ui.painter_at(rect);
        let (cw, chh) = (self.cell.x, self.cell.y);
        let hover_link = hover.and_then(|p| self.link_at(p, origin)).cloned();
        let link_mod = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
        // Non-ASCII characters on screen, checked against the fonts after painting.
        let mut others: std::collections::HashSet<char> = std::collections::HashSet::new();
        for row in 0..self.lines {
            let y = origin.y + row as f32 * chh;
            let base = row * self.cols;
            // Backgrounds, merged into runs.
            let mut col = 0;
            while col < self.cols {
                let bg = self.cells[base + col].bg;
                let start = col;
                while col < self.cols && self.cells[base + col].bg == bg {
                    col += 1;
                }
                if bg != pal.bg {
                    let r = Rect::from_min_max(pos2(origin.x + start as f32 * cw, y), pos2(origin.x + col as f32 * cw, y + chh));
                    painter.rect_filled(r, 0.0, bg);
                }
            }
            // Text runs.
            let mut col = 0;
            let mut run = String::new();
            while col < self.cols {
                let c = &self.cells[base + col];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) || c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    col += 1;
                    continue;
                }
                if c.c == ' ' && c.zw.is_none() && !c.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT) {
                    col += 1;
                    continue;
                }
                let x = origin.x + col as f32 * cw;
                if c.c.is_ascii() && c.zw.is_none() {
                    // Extend a run of same-styled ASCII.
                    let (fg, fl) = (c.fg, c.flags);
                    let start = col;
                    run.clear();
                    while col < self.cols {
                        let d = &self.cells[base + col];
                        if !d.c.is_ascii() || d.zw.is_some() || d.fg != fg || d.flags != fl {
                            break;
                        }
                        run.push(if d.c == '\t' { ' ' } else { d.c });
                        col += 1;
                    }
                    let trimmed = run.trim_end();
                    self.paint_text(&painter, pos2(x, y), trimmed, &font, fg, fl, (col - start) as f32 * cw);
                } else {
                    let mut s = String::new();
                    s.push(c.c);
                    if let Some(z) = &c.zw {
                        s.extend(z.iter());
                    }
                    others.extend(s.chars());
                    let w = if c.flags.contains(Flags::WIDE_CHAR) { 2.0 } else { 1.0 } * cw;
                    self.paint_text(&painter, pos2(x, y), &s, &font, c.fg, c.flags, w);
                    col += 1;
                }
            }
        }
        // Characters no loaded font has are drawn as boxes this frame; look for a
        // system font that has them (the frame is repainted once one is added).
        if !others.is_empty() {
            let bold = self.bold_font.clone();
            let missing: Vec<char> =
                ui.fonts_mut(|f| others.into_iter().filter(|&c| !c.is_whitespace() && (!f.has_glyph(&font, c) || !f.has_glyph(&bold, c))).collect());
            if !missing.is_empty() {
                crate::style::fontfallback::request(ui.ctx(), missing);
            }
        }
        // Links: a faint underline for every link, a solid one under the hovered one.
        for l in &self.links {
            let hovered = hover_link.as_ref() == Some(l);
            let y = origin.y + (l.row as f32 + 1.0) * chh - 1.5;
            let x0 = origin.x + l.c0 as f32 * cw;
            let x1 = origin.x + (l.c1 + 1) as f32 * cw;
            let color = if hovered { th.accent } else { th.accent.gamma_multiply(0.45) };
            painter.line_segment([pos2(x0, y), pos2(x1, y)], Stroke::new(if hovered { 1.4_f32 } else { 1.0 }, color));
        }
        if let Some(l) = &hover_link {
            if link_mod {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let hint = if cfg!(target_os = "macos") { "⌘+Click" } else { "Ctrl+Click" };
            resp.clone().on_hover_text_at_pointer(format!("{}\n{hint}", l.url));
        } else if hover.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }

        // Cursor (only when the live screen is shown).
        let (crow, ccol, shape) = cursor;
        if offset == 0 && crow >= 0 && (crow as usize) < self.lines && ccol < self.cols && self.exited.is_none() {
            let wide = self.cells[crow as usize * self.cols + ccol].flags.contains(Flags::WIDE_CHAR);
            let r = Rect::from_min_size(pos2(origin.x + ccol as f32 * cw, origin.y + crow as f32 * chh), vec2(cw * if wide { 2.0 } else { 1.0 }, chh));
            let cc = pal.cursor;
            match (shape, focused) {
                (CursorShape::Hidden, _) => {}
                (CursorShape::Block, true) => {
                    painter.rect_filled(r, 1.0, cc);
                    let cell = &self.cells[crow as usize * self.cols + ccol];
                    if cell.c != ' ' {
                        let s: String = std::iter::once(cell.c).chain(cell.zw.iter().flatten().copied()).collect();
                        self.paint_text(&painter, r.min, &s, &font, pal.bg, cell.flags, r.width());
                    }
                }
                (CursorShape::Beam, _) => {
                    painter.rect_filled(Rect::from_min_size(r.min, vec2(2.0, chh)), 0.0, cc);
                }
                (CursorShape::Underline, _) => {
                    painter.rect_filled(Rect::from_min_max(pos2(r.left(), r.bottom() - 2.0), r.max), 0.0, cc);
                }
                _ => {
                    painter.rect_stroke(r.shrink(0.5), 1.0, Stroke::new(1.0_f32, cc), egui::StrokeKind::Inside);
                }
            }
        }

        // Input methods (Vietnamese Telex, Chinese, Japanese…): the text being composed
        // shows at the cursor, underlined, and the input method's window opens next to it.
        if focused && self.exited.is_none() {
            let at = if offset == 0 && crow >= 0 && (crow as usize) < self.lines {
                pos2(origin.x + ccol.min(self.cols - 1) as f32 * cw, origin.y + crow as f32 * chh)
            } else {
                origin
            };
            let mut ime_rect = Rect::from_min_size(at, vec2(cw, chh));
            if !self.preedit.is_empty() {
                let width = ui.fonts_mut(|f| f.layout_no_wrap(self.preedit.clone(), font.clone(), pal.fg).size().x).max(cw);
                ime_rect = Rect::from_min_size(at, vec2(width, chh));
                painter.rect_filled(ime_rect, 0.0, pal.bg);
                self.paint_text(&painter, at, &self.preedit, &font, pal.fg, Flags::UNDERLINE, width);
                painter.rect_filled(Rect::from_min_size(pos2(ime_rect.right(), at.y), vec2(2.0, chh)), 0.0, pal.cursor);
            }
            let to_global = ui.ctx().layer_transform_to_global(ui.layer_id()).unwrap_or_default();
            ui.ctx().output_mut(|out| {
                out.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Terminal,
                    rect: to_global * ime_rect,
                    cursor_rect: to_global * ime_rect,
                    should_interrupt_composition: false,
                })
            });
        }

        // Scrollback position indicator.
        if offset > 0 && history > 0 {
            let total = (history + self.lines) as f32;
            let h = (rect.height() * self.lines as f32 / total).max(18.0);
            let top = rect.top() + (rect.height() - h) * (1.0 - offset as f32 / history as f32);
            let bar = Rect::from_min_size(pos2(rect.right() - 5.0, top), vec2(3.0, h));
            painter.rect_filled(bar, 1.5, th.weak.gamma_multiply(0.6));
            let label = format!("↑ {offset}");
            let g = painter.layout_no_wrap(label, FontId::proportional(11.0), th.on_accent());
            let pill = Rect::from_min_size(pos2(rect.right() - g.size().x - 22.0, rect.top() + 6.0), g.size() + vec2(12.0, 4.0));
            painter.rect_filled(pill, 8.0, th.accent.gamma_multiply(0.85));
            painter.galley(pill.min + vec2(6.0, 2.0), g, th.on_accent());
        }

        // Visual bell.
        if let Some(at) = self.bell {
            let e = at.elapsed().as_secs_f32();
            if e < 0.25 {
                painter.rect_filled(rect, corners, th.accent.gamma_multiply(0.12 * (1.0 - e / 0.25)));
                ui.ctx().request_repaint();
            } else if o.active {
                self.bell = None;
            }
        }

        // Exit banner.
        if let Some(code) = self.exited {
            let text =
                format!("{}  ·  {}", crate::i18n::t("Process exited with code") + &format!(" {code}"), crate::i18n::t("Enter: restart · Esc: close tab"));
            let g = painter.layout_no_wrap(text, FontId::proportional(12.5), th.text);
            let r = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - 26.0), g.size() + vec2(24.0, 12.0));
            painter.rect_filled(r, 8.0, th.surface);
            painter.rect_stroke(r, 8.0, Stroke::new(1.0_f32, th.border), egui::StrokeKind::Inside);
            painter.galley(r.min + vec2(12.0, 6.0), g, th.text);
        }

        // Right-click menu. A program that reads the mouse (vim, htop, tmux…) gets the
        // right click instead; Shift+right-click still opens the menu.
        let program_mouse = self.exited.is_none() && self.term.lock().mode().intersects(TermMode::MOUSE_MODE) && !ui.input(|i| i.modifiers.shift);
        if resp.secondary_clicked() {
            self.menu_link = hover_link.as_ref().map(|l| l.url.clone());
        }
        if !(program_mouse && resp.secondary_clicked()) {
            resp.context_menu(|ui| self.context_menu(ui, o, &mut out));
        }
        ui.advance_cursor_after_rect(rect);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_text(&self, p: &egui::Painter, pos: Pos2, s: &str, font: &FontId, fg: Color32, fl: Flags, width: f32) {
        if !s.is_empty() {
            let f = if fl.contains(Flags::BOLD) { &self.bold_font } else { font };
            p.text(pos, Align2::LEFT_TOP, s, f.clone(), fg);
        }
        let h = self.cell.y;
        if fl.intersects(Flags::ALL_UNDERLINES) {
            let y = pos.y + h - 1.5;
            p.line_segment([pos2(pos.x, y), pos2(pos.x + width, y)], Stroke::new(1.0_f32, fg));
            if fl.contains(Flags::DOUBLE_UNDERLINE) {
                p.line_segment([pos2(pos.x, y - 2.0), pos2(pos.x + width, y - 2.0)], Stroke::new(1.0_f32, fg));
            }
        }
        if fl.contains(Flags::STRIKEOUT) {
            let y = pos.y + h * 0.52;
            p.line_segment([pos2(pos.x, y), pos2(pos.x + width, y)], Stroke::new(1.0_f32, fg));
        }
    }

    /// Find URLs (regex, also across wrapped lines) and OSC 8 hyperlinks on screen.
    fn detect_links(&mut self) {
        self.links.clear();
        let (cols, lines) = (self.cols, self.lines);
        let mut row = 0;
        while row < lines {
            // Join soft-wrapped rows into one logical line.
            let mut text = String::new();
            let mut map: Vec<(usize, usize)> = Vec::new(); // byte offset -> (row, col)
            let mut r = row;
            loop {
                for c in 0..cols {
                    let cell = &self.cells[r * cols + c];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let ch = if cell.c == '\0' { ' ' } else { cell.c };
                    for _ in 0..ch.len_utf8() {
                        map.push((r, c));
                    }
                    text.push(ch);
                }
                let wrapped = self.cells[r * cols + cols - 1].flags.contains(Flags::WRAPLINE);
                r += 1;
                if !wrapped || r >= lines {
                    break;
                }
            }
            for m in self.url_re.find_iter(&text) {
                let mut s = m.as_str();
                // Trim trailing punctuation and unbalanced closing brackets.
                while let Some(last) = s.chars().last() {
                    let unbalanced = |o: char, c: char| last == c && s.matches(o).count() < s.matches(c).count();
                    if ".,;:!?'\"".contains(last) || unbalanced('(', ')') || unbalanced('[', ']') || unbalanced('{', '}') || last == '>' {
                        s = &s[..s.len() - last.len_utf8()];
                    } else {
                        break;
                    }
                }
                if s.len() < 8 {
                    continue;
                }
                let url: Arc<str> = if s.starts_with("www.") { format!("https://{s}").into() } else { s.into() };
                let (b0, b1) = (m.start(), m.start() + s.len() - 1);
                // Split the match into one span per screen row.
                let mut i = b0;
                while i <= b1 {
                    let (sr, sc) = map[i];
                    let mut j = i;
                    while j < b1 && map[j + 1].0 == sr {
                        j += 1;
                    }
                    self.links.push(LinkSpan { row: sr, c0: sc, c1: map[j].1, url: url.clone() });
                    i = j + 1;
                }
            }
            row = r;
        }
        // OSC 8 hyperlinks.
        for r in 0..lines {
            let mut c = 0;
            while c < cols {
                if let Some(url) = self.cells[r * cols + c].link.clone() {
                    let start = c;
                    while c + 1 < cols && self.cells[r * cols + c + 1].link.as_deref() == Some(&*url) {
                        c += 1;
                    }
                    if !self.links.iter().any(|l| l.row == r && l.c0 <= start && l.c1 >= start) {
                        self.links.push(LinkSpan { row: r, c0: start, c1: c, url });
                    }
                }
                c += 1;
            }
        }
    }

    fn grid_pos(&self, p: Pos2, origin: Pos2) -> (usize, usize, Side) {
        let x = (p.x - origin.x) / self.cell.x;
        let y = (p.y - origin.y) / self.cell.y;
        let col = (x.floor().max(0.0) as usize).min(self.cols - 1);
        let row = (y.floor().max(0.0) as usize).min(self.lines - 1);
        let side = if x - x.floor() < 0.5 { Side::Left } else { Side::Right };
        (row, col, side)
    }

    fn link_at(&self, p: Pos2, origin: Pos2) -> Option<&LinkSpan> {
        let (row, col, _) = self.grid_pos(p, origin);
        self.links.iter().find(|l| l.row == row && l.c0 <= col && col <= l.c1)
    }

    fn point(&self, row: usize, col: usize, offset: usize) -> Point {
        Point::new(Line(row as i32 - offset as i32), Column(col))
    }

    // ------------------------------------------------------------ input

    /// Tell a program that asked (mode 1004) when the terminal gains or loses focus:
    /// the pane being active and the window being in front.
    fn report_focus(&mut self, has: bool) {
        if !self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) || self.exited.is_some() {
            self.reported_focus = None;
            return;
        }
        // Programs take the terminal as focused when they turn the reports on.
        let before = self.reported_focus.unwrap_or(true);
        if before != has {
            self.write(if has { &b"\x1b[I"[..] } else { &b"\x1b[O"[..] });
        }
        self.reported_focus = Some(has);
    }

    fn keyboard(&mut self, ui: &egui::Ui) {
        let (events, mods) = ui.input(|i| (i.events.clone(), i.modifiers));
        let mode = *self.term.lock().mode();
        let mac = cfg!(target_os = "macos");
        let kitty = mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
        // Ctrl+letter, in the form the program asked for.
        let ctrl = |letter: u8, legacy: u8| -> Vec<u8> {
            if kitty {
                format!("\x1b[{};5u", letter.to_ascii_lowercase()).into_bytes()
            } else {
                vec![legacy]
            }
        };
        let mut typed = false;
        for e in events {
            match e {
                egui::Event::Text(t) => {
                    // While an input method composes, the keys are its own.
                    if std::mem::take(&mut self.skip_text) || !self.preedit.is_empty() {
                        continue;
                    }
                    self.write(t.into_bytes());
                    typed = true;
                }
                // An empty one: the input method was dismissed, or nothing is composed.
                // That is not typing: on Wayland one comes after every IME cursor move,
                // which egui sends on any input (a mouse wheel too), and jumping to the
                // bottom then would undo each scroll into the history.
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                    typed |= !text.is_empty();
                    self.preedit = text;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(t)) => {
                    self.preedit.clear();
                    // An Enter that ends a composition is not sent as a line.
                    if !t.is_empty() && t != "\n" && t != "\r" {
                        self.write(t.into_bytes());
                        typed = true;
                    }
                }
                // Keys the input method also handles while it composes (like egui's text edit).
                egui::Event::Key { repeat: true, .. }
                | egui::Event::Key { key: Key::Backspace | Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight, .. }
                    if !self.preedit.is_empty() => {}
                egui::Event::Copy => {
                    // Cmd+C copies. Plain Ctrl+C copies too while text is
                    // selected (and clears the selection), otherwise it interrupts.
                    // (Shift is not reliable here: a quick chord can be released
                    // before the frame that sees the event.)
                    match self.selection_text() {
                        Some(s) => {
                            ui.ctx().copy_text(s);
                            self.term.lock().selection = None;
                        }
                        None if mac => {}
                        None => {
                            self.write(ctrl(b'c', 0x03));
                            typed = true;
                        }
                    }
                }
                egui::Event::Cut => {
                    if mac {
                        if let Some(s) = self.selection_text() {
                            ui.ctx().copy_text(s);
                        }
                    } else {
                        self.write(ctrl(b'x', 0x18));
                        typed = true;
                    }
                }
                egui::Event::Paste(s) => {
                    // Ctrl+V pastes too, except in full-screen programs (vim's
                    // block mode) where plain Ctrl+V is passed through.
                    if mac || std::mem::take(&mut self.paste_asked) || mods.shift || !mode.contains(TermMode::ALT_SCREEN) {
                        self.paste(&s);
                    } else {
                        self.write(ctrl(b'v', 0x16));
                        typed = true;
                    }
                }
                egui::Event::Key { key, pressed: false, modifiers: m, .. } => {
                    // Key releases only for programs that asked for them.
                    if kitty && !(mac && m.mac_cmd) {
                        if let Some((bytes, _)) = kitty_key_bytes(key, m, mode, mac, KeyEvent::Release) {
                            self.write(bytes);
                        }
                    }
                }
                // Ctrl+Shift+C / Ctrl+Shift+V copy and paste (egui sends Copy and Paste for
                // plain Ctrl+C / Ctrl+V only). Without a selection nothing is copied, and
                // nothing interrupts the program either.
                egui::Event::Key { key, pressed: true, modifiers: m, .. } if shift_clipboard(key, m, mac).is_some() => {
                    if shift_clipboard(key, m, mac) == Some(Clip::Copy) {
                        if let Some(s) = self.selection_text() {
                            ui.ctx().copy_text(s);
                            self.term.lock().selection = None;
                        }
                    } else {
                        self.paste_asked = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    }
                }
                egui::Event::Key { key, pressed: true, repeat, modifiers: m, .. } => {
                    // Scrollback navigation stays local unless a full-screen app runs.
                    if m.shift && !m.ctrl && !mode.contains(TermMode::ALT_SCREEN) {
                        let s = match key {
                            Key::PageUp => Some(Scroll::PageUp),
                            Key::PageDown => Some(Scroll::PageDown),
                            Key::Home => Some(Scroll::Top),
                            Key::End => Some(Scroll::Bottom),
                            _ => None,
                        };
                        if let Some(s) = s {
                            self.term.lock().scroll_display(s);
                            continue;
                        }
                    }
                    if mac && m.mac_cmd {
                        continue; // app shortcuts
                    }
                    let encoded = if kitty {
                        kitty_key_bytes(key, m, mode, mac, if repeat { KeyEvent::Repeat } else { KeyEvent::Press })
                    } else {
                        // Alt+key types its text too (not on macOS, where Option composes).
                        key_bytes(key, m, mode, mac).map(|b| (b, m.alt && !m.ctrl && !mac && is_text_key(key)))
                    };
                    if let Some((bytes, replaces_text)) = encoded {
                        self.skip_text |= replaces_text;
                        self.write(bytes);
                        typed = true;
                    }
                }
                _ => {}
            }
        }
        // The text of a key sent as a sequence comes in the same frame as the key.
        self.skip_text = false;
        if typed {
            self.scroll_to_bottom();
        }
    }

    fn mouse(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: Rect, origin: Pos2, o: &TermOpts, out: &mut TermResponse) {
        let mode = *self.term.lock().mode();
        let (mods, zoom, events, hover) = ui.input(|i| (i.modifiers, i.zoom_delta(), i.events.clone(), i.pointer.hover_pos()));
        // Scrolled lines, like Ghostty: a row of trackpad travel and a mouse wheel notch
        // each scroll their own number of lines (1 and 3 by default). With Shift held
        // egui reports the wheel as horizontal, so take x then.
        let scroll: f32 = events
            .iter()
            .map(|e| match e {
                egui::Event::MouseWheel { unit, delta, modifiers, .. } => {
                    let d = if delta.y == 0.0 && modifiers.shift { delta.x } else { delta.y };
                    match unit {
                        egui::MouseWheelUnit::Point => d / self.cell.y.max(1.0) * o.scroll[0],
                        egui::MouseWheelUnit::Line => d * o.scroll[1],
                        egui::MouseWheelUnit::Page => d * self.lines as f32,
                    }
                }
                _ => 0.0,
            })
            .sum();
        let hovered = hover.is_some_and(|p| rect.contains(p)) && resp.hovered();
        let offset = self.term.lock().grid().display_offset();
        let reporting = mode.intersects(TermMode::MOUSE_MODE) && !mods.shift;

        // Pinch (and Ctrl+wheel) scales the text with the gesture, in whole points.
        if hovered && zoom != 1.0 {
            let sizes = crate::style::fonts::TERM_SIZES;
            let (lo, hi) = (sizes.start().min(o.font_size), sizes.end().max(o.font_size));
            self.pinch *= zoom;
            let want = (o.font_size * self.pinch).round().clamp(lo, hi);
            if want != o.font_size {
                out.font_delta += want - o.font_size;
                // Keep what is left over for the next step.
                self.pinch = o.font_size * self.pinch / want;
            } else if want == lo || want == hi {
                // Past the smallest or largest size, nothing builds up.
                self.pinch = 1.0;
            }
            return;
        }

        if hovered && scroll != 0.0 {
            self.scroll_acc += scroll;
            let n = self.scroll_acc.trunc() as i32;
            if n != 0 {
                self.scroll_acc -= n as f32;
                if reporting {
                    let (row, col, _) = self.grid_pos(hover.unwrap_or(origin), origin);
                    for _ in 0..n.unsigned_abs().min(10) {
                        self.report(if n > 0 { 64 } else { 65 }, row, col, true, mode, mods);
                    }
                } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
                    let seq: &[u8] = match (n > 0, mode.contains(TermMode::APP_CURSOR)) {
                        (true, true) => b"\x1bOA",
                        (true, false) => b"\x1b[A",
                        (false, true) => b"\x1bOB",
                        (false, false) => b"\x1b[B",
                    };
                    let mut v = Vec::new();
                    for _ in 0..n.unsigned_abs().min(30) {
                        v.extend_from_slice(seq);
                    }
                    self.write(v);
                } else {
                    self.term.lock().scroll_display(Scroll::Delta(n));
                }
            }
        }

        // Mouse reporting to programs (vim, htop, tmux…). Shift bypasses it, and a
        // Cmd/Ctrl+click on a link opens the link instead (as in other terminals).
        if reporting {
            for e in &events {
                match e {
                    egui::Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers, .. }
                        if self.report_button.is_none()
                            && (modifiers.command || modifiers.ctrl)
                            && rect.contains(*pos)
                            && self.link_at(*pos, origin).is_some() =>
                    {
                        self.link_press = self.link_at(*pos, origin).map(|l| l.url.clone());
                        out.focus = true;
                    }
                    egui::Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, .. } if self.link_press.is_some() => {
                        let url = self.link_press.take().unwrap();
                        if self.link_at(*pos, origin).is_some_and(|l| l.url == url) {
                            open_link(&url, out);
                        }
                    }
                    egui::Event::PointerButton { pos, button, pressed, .. } if rect.contains(*pos) || self.report_button.is_some() => {
                        let b = match button {
                            PointerButton::Primary => 0,
                            PointerButton::Middle => 1,
                            PointerButton::Secondary => 2,
                            _ => continue,
                        };
                        let (mut row, mut col, _) = self.grid_pos(*pos, origin);
                        if *pressed {
                            self.report_press = Some((*pos, (row, col)));
                            self.report_dragging = false;
                        } else if let Some((_, cell)) = self.report_press.take().filter(|_| !self.report_dragging) {
                            // A click that wobbled into the next cell is still a click there.
                            (row, col) = cell;
                        }
                        self.report(b, row, col, *pressed, mode, mods);
                        self.report_button = pressed.then_some(b);
                        self.last_report_cell = Some((row, col));
                    }
                    egui::Event::PointerMoved(pos) if rect.contains(*pos) => {
                        // A button held is a drag only once the pointer has really moved: a
                        // few pixels of trackpad wobble across a cell's edge would otherwise
                        // turn a click into a text selection (Claude Code then drops the click).
                        if let (Some(_), Some((at, _)), false) = (self.report_button, self.report_press, self.report_dragging) {
                            if (*pos - at).length() < DRAG_THRESHOLD.max(self.cell.x) {
                                continue;
                            }
                            self.report_dragging = true;
                        }
                        let (row, col, _) = self.grid_pos(*pos, origin);
                        if self.last_report_cell == Some((row, col)) {
                            continue;
                        }
                        self.last_report_cell = Some((row, col));
                        if let Some(b) = self.report_button {
                            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                                self.report(b + 32, row, col, true, mode, mods);
                            }
                        } else if mode.contains(TermMode::MOUSE_MOTION) {
                            self.report(35, row, col, true, mode, mods);
                        }
                    }
                    _ => {}
                }
            }
            return;
        }

        // Local selection.
        let link_mod = mods.command || mods.ctrl;
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                if link_mod {
                    if let Some(l) = self.link_at(p, origin) {
                        let url = l.url.to_string();
                        open_link(&url, out);
                        return;
                    }
                }
                let (row, col, side) = self.grid_pos(p, origin);
                let point = self.point(row, col, offset);
                let mut t = self.term.lock();
                if mods.shift {
                    if let Some(sel) = t.selection.as_mut() {
                        sel.update(point, side);
                    }
                } else {
                    t.selection = None;
                }
            }
        }
        if resp.double_clicked() || resp.triple_clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let (row, col, side) = self.grid_pos(p, origin);
                let point = self.point(row, col, offset);
                let ty = if resp.triple_clicked() { SelectionType::Lines } else { SelectionType::Semantic };
                self.term.lock().selection = Some(Selection::new(ty, point, side));
                self.after_select(ui, o);
            }
        }
        if resp.drag_started_by(PointerButton::Primary) {
            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                let (row, col, side) = self.grid_pos(p, origin);
                let point = self.point(row, col, offset);
                let ty = if mods.alt { SelectionType::Block } else { SelectionType::Simple };
                self.term.lock().selection = Some(Selection::new(ty, point, side));
                self.selecting = true;
            }
        }
        if self.selecting {
            if let Some(p) = ui.input(|i| i.pointer.latest_pos()) {
                // Auto-scroll when dragging past the top or bottom edge.
                if p.y < rect.top() {
                    self.term.lock().scroll_display(Scroll::Delta(1));
                    ui.ctx().request_repaint_after(Duration::from_millis(30));
                } else if p.y > rect.bottom() {
                    self.term.lock().scroll_display(Scroll::Delta(-1));
                    ui.ctx().request_repaint_after(Duration::from_millis(30));
                }
                let offset = self.term.lock().grid().display_offset();
                let (row, col, side) = self.grid_pos(p, origin);
                let point = self.point(row, col, offset);
                if let Some(sel) = self.term.lock().selection.as_mut() {
                    sel.update(point, side);
                }
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                self.selecting = false;
                self.after_select(ui, o);
            }
        }
        // Middle click pastes (the primary selection on Linux).
        if resp.middle_clicked() {
            if let Some(text) = clipboard_get(cfg!(target_os = "linux")).or_else(|| clipboard_get(false)) {
                self.paste(&text);
            }
        }
    }

    fn after_select(&self, ui: &egui::Ui, o: &TermOpts) {
        let Some(text) = self.selection_text() else { return };
        if cfg!(target_os = "linux") {
            clipboard_set_primary(&text);
        }
        if o.copy_on_select {
            ui.ctx().copy_text(text);
        }
    }

    fn report(&self, button: u8, row: usize, col: usize, pressed: bool, mode: TermMode, m: Modifiers) {
        let mut b = button;
        if m.shift {
            b += 4;
        }
        if m.alt {
            b += 8;
        }
        if m.ctrl {
            b += 16;
        }
        if mode.contains(TermMode::SGR_MOUSE) {
            let s = format!("\x1b[<{};{};{}{}", b, col + 1, row + 1, if pressed { 'M' } else { 'm' });
            self.write(s.into_bytes());
        } else {
            let b = if pressed { b } else { 3 + (b & !3) };
            let enc = |v: usize| (32 + 1 + v).min(255) as u8;
            self.write(vec![0x1b, b'[', b'M', 32 + b, enc(col), enc(row)]);
        }
    }

    fn context_menu(&mut self, ui: &mut egui::Ui, o: &TermOpts, out: &mut TermResponse) {
        use crate::i18n::t;
        let mac = cfg!(target_os = "macos");
        let k = |linux: &str, macos: &str| if mac { macos.to_string() } else { linux.to_string() };
        if let Some(url) = self.menu_link.clone() {
            if ui.button(t("Open link")).clicked() {
                open_link(&url, out);
                ui.close_kind(egui::UiKind::Menu);
            }
            if ui.button(t("Copy link")).clicked() {
                ui.ctx().copy_text(url.to_string());
                ui.close_kind(egui::UiKind::Menu);
            }
            ui.separator();
        }
        let has_sel = self.selection_text().is_some();
        if ui.add_enabled(has_sel, egui::Button::new(t("Copy")).shortcut_text(k("Ctrl+Shift+C", "⌘C"))).clicked() {
            if let Some(s) = self.selection_text() {
                ui.ctx().copy_text(s);
            }
            ui.close_kind(egui::UiKind::Menu);
        }
        if ui.add(egui::Button::new(t("Paste")).shortcut_text(k("Ctrl+Shift+V", "⌘V"))).clicked() {
            if let Some(s) = clipboard_get(false) {
                self.paste(&s);
            }
            ui.close_kind(egui::UiKind::Menu);
        }
        if ui.button(t("Select all")).clicked() {
            self.select_all();
            ui.close_kind(egui::UiKind::Menu);
        }
        ui.separator();
        if ui.button(t("Clear")).clicked() {
            self.clear();
            ui.close_kind(egui::UiKind::Menu);
        }
        if ui.button(t("Open folder in a file tab")).clicked() {
            out.open_dir = Some(self.cwd.clone());
            ui.close_kind(egui::UiKind::Menu);
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(t("Font size"));
            if ui.small_button("−").clicked() {
                out.font_delta -= 1.0;
            }
            if ui.small_button("+").clicked() {
                out.font_delta += 1.0;
            }
        });
        ui.separator();
        if o.can_split.iter().any(|&b| b) {
            use crate::ui::layout::SplitDir as D;
            ui.menu_button(t("Layout"), |ui| {
                use crate::ui::shortcuts::{terminal_hint, Action as K};
                for (k, (d, label, key)) in [
                    (D::Right, t("Split right"), K::SplitRight),
                    (D::Left, t("Split left"), K::SplitLeft),
                    (D::Down, t("Split down"), K::SplitDown),
                    (D::Up, t("Split up"), K::SplitUp),
                ]
                .into_iter()
                .enumerate()
                {
                    if o.can_split[k] && ui.add(egui::Button::new(label).shortcut_text(terminal_hint(key))).clicked() {
                        out.split = Some((d, true));
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
                ui.separator();
                if o.can_split[0] && ui.button(t("Files to the right")).clicked() {
                    out.split = Some((D::Right, false));
                    ui.close_kind(egui::UiKind::Menu);
                }
                if o.can_split[2] && ui.button(t("Files below")).clicked() {
                    out.split = Some((D::Down, false));
                    ui.close_kind(egui::UiKind::Menu);
                }
            });
        }
        let close = if o.in_split { t("Close window") } else { t("Close tab") };
        if ui.add(egui::Button::new(close).shortcut_text(crate::ui::shortcuts::terminal_hint(crate::ui::shortcuts::Action::CloseWindow))).clicked() {
            out.close = true;
            ui.close_kind(egui::UiKind::Menu);
        }
    }
}

/// Open a link clicked in the terminal. A program decides what an OSC 8 link points
/// to, whatever text it shows, so only web and mail links go to their app; a file link
/// shows its folder here and is never opened (it could be a script or an app).
fn open_link(url: &str, out: &mut TermResponse) {
    match link_target(url) {
        Some(LinkTarget::Web) => out.open_url = Some(url.to_string()),
        Some(LinkTarget::Folder(dir)) => out.open_dir = Some(dir),
        None => {}
    }
}

#[derive(Debug, PartialEq)]
enum LinkTarget {
    Web,
    Folder(PathBuf),
}

fn link_target(url: &str) -> Option<LinkTarget> {
    let scheme = url.split_once(':').map(|(s, _)| s.to_ascii_lowercase())?;
    match scheme.as_str() {
        "http" | "https" | "mailto" => Some(LinkTarget::Web),
        "file" => {
            let path = file_url_path(url)?;
            if path.is_dir() {
                Some(LinkTarget::Folder(path))
            } else {
                path.parent().filter(|p| p.is_dir()).map(|p| LinkTarget::Folder(p.to_path_buf()))
            }
        }
        _ => None,
    }
}

/// The local path of a `file://` link: `file:///p`, `file://localhost/p` or, as `ls
/// --hyperlink`, eza and ripgrep write them, `file://<this computer's name>/p`, with
/// `%20` and the like decoded. A link to another computer has none.
fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.get(..7).filter(|s| s.eq_ignore_ascii_case("file://")).map(|_| &url[7..])?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => return None,
    };
    let local = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || this_host().is_some_and(|h| {
            // `name` or `name.local` / `name.example.org` for the same computer.
            let short = |s: &str| s.split('.').next().unwrap_or(s).to_ascii_lowercase();
            short(host) == short(&h)
        });
    if !local {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = crate::util::percent_decode(path.as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        // `file:///C:/x` on Windows.
        let s = String::from_utf8(bytes).ok()?;
        Some(PathBuf::from(s.strip_prefix('/').filter(|p| p.get(1..2) == Some(":")).unwrap_or(s.as_str())))
    }
}

/// This computer's name, as `file://` links from it give it.
fn this_host() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is writable for its length; the name ends at its first NUL.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..end].to_vec()).ok().filter(|h| !h.is_empty())
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").ok()
    }
}

/// The working folder of process `pid` (the shell): where Copy / Move to this window
/// goes. None where it cannot be read (Windows): the window is then not offered.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        // Safety: `info` is a buffer of `size` bytes, which proc_pidinfo fills.
        let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDVNODEPATHINFO, 0, (&mut info as *mut libc::proc_vnodepathinfo).cast(), size) };
        if n != size {
            return None;
        }
        // The path is a NUL-terminated C string in 32 × 32 bytes.
        let bytes: Vec<u8> = info.pvi_cdir.vip_path.iter().flatten().map(|&c| c as u8).take_while(|&b| b != 0).collect();
        use std::os::unix::ffi::OsStringExt;
        let p = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        return p.is_absolute().then_some(p);
    }
    #[allow(unreachable_code)]
    {
        let _ = pid;
        None
    }
}

/// The command name of process `pid`, if the system tells.
fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length; proc_name writes at most that much.
        let n = unsafe { libc::proc_name(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32) };
        (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

fn next_id() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Whether `line` can be typed at a shell prompt as text: no control characters.
pub fn is_typeable(line: &str) -> bool {
    !line.chars().any(|c| c.is_control())
}

/// How far (in points) the pointer moves with a button held before it is reported as
/// a drag; at least a cell's width.
const DRAG_THRESHOLD: f32 = 6.0;

fn is_text_key(k: Key) -> bool {
    letter(k).is_some()
        || digit(k).is_some()
        || matches!(
            k,
            Key::Space
                | Key::Minus
                | Key::Period
                | Key::Comma
                | Key::Slash
                | Key::Semicolon
                | Key::Equals
                | Key::OpenBracket
                | Key::CloseBracket
                | Key::Backslash
                | Key::Backtick
                | Key::Quote
        )
}

fn letter(k: Key) -> Option<u8> {
    let n = k.name();
    (n.len() == 1 && n.as_bytes()[0].is_ascii_uppercase()).then(|| n.as_bytes()[0])
}

fn digit(k: Key) -> Option<u8> {
    use Key::*;
    Some(match k {
        Num0 => b'0',
        Num1 => b'1',
        Num2 => b'2',
        Num3 => b'3',
        Num4 => b'4',
        Num5 => b'5',
        Num6 => b'6',
        Num7 => b'7',
        Num8 => b'8',
        Num9 => b'9',
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq)]
enum KeyEvent {
    Press = 1,
    Repeat = 2,
    Release = 3,
}

/// The character a text key types without Shift (US layout): its kitty key code.
fn key_char(k: Key) -> Option<u8> {
    if let Some(l) = letter(k) {
        return Some(l.to_ascii_lowercase());
    }
    digit(k).or(Some(match k {
        Key::Space => b' ',
        Key::Minus => b'-',
        Key::Period => b'.',
        Key::Comma => b',',
        Key::Slash => b'/',
        Key::Semicolon => b';',
        Key::Equals => b'=',
        Key::OpenBracket => b'[',
        Key::CloseBracket => b']',
        Key::Backslash => b'\\',
        Key::Backtick => b'`',
        Key::Quote => b'\'',
        _ => return None,
    }))
}

/// Bytes for a key under the kitty keyboard protocol, as far as the program turned it
/// on (`CSI code ; modifiers u`), and whether they stand for the key's text too (which
/// then is not typed). `None` = no bytes: the key types its text, or the event is not
/// reported. See <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>.
fn kitty_key_bytes(key: Key, m: Modifiers, mode: TermMode, mac: bool, event: KeyEvent) -> Option<(Vec<u8>, bool)> {
    let all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    // Without event types a held key repeats as presses; only releases are left out.
    let event = if event == KeyEvent::Repeat && !events { KeyEvent::Press } else { event };
    if event == KeyEvent::Release && !events {
        return None;
    }
    let text_key = key_char(key);
    // On macOS, Option with a text key composes a character (é, ∑): that is text.
    if mac && m.alt && !m.ctrl && text_key.is_some() && !all {
        return None;
    }
    let mods = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let ev = if events && event != KeyEvent::Press { format!(":{}", event as u8) } else { String::new() };
    // `;modifiers[:event]`, left out when there is nothing to say.
    let tail = if mods > 1 || !ev.is_empty() { format!(";{mods}{ev}") } else { String::new() };
    let csi_u = |code: u32, alternate: Option<u8>| -> Vec<u8> {
        let alt = alternate.filter(|_| mode.contains(TermMode::REPORT_ALTERNATE_KEYS)).map(|a| format!(":{a}")).unwrap_or_default();
        format!("\x1b[{code}{alt}{tail}u").into_bytes()
    };
    // Keys that keep their legacy sequences, with modifiers and event types added.
    let functional = |legacy: Option<Vec<u8>>, ending: &str| -> Option<(Vec<u8>, bool)> {
        if tail.is_empty() {
            return legacy.map(|b| (b, false));
        }
        let number = if ending.ends_with('~') { ending.trim_end_matches('~') } else { "1" };
        let last = if ending.ends_with('~') { "~" } else { ending };
        Some((format!("\x1b[{number}{tail}{last}").into_bytes(), false))
    };
    let legacy = || key_bytes(key, Modifiers::NONE, mode, mac);
    match key {
        Key::ArrowUp => functional(legacy(), "A"),
        Key::ArrowDown => functional(legacy(), "B"),
        Key::ArrowRight => functional(legacy(), "C"),
        Key::ArrowLeft => functional(legacy(), "D"),
        Key::Home => functional(legacy(), "H"),
        Key::End => functional(legacy(), "F"),
        Key::F1 => functional(legacy(), "P"),
        Key::F2 => functional(legacy(), "Q"),
        Key::F3 => functional(legacy(), "13~"),
        Key::F4 => functional(legacy(), "S"),
        Key::Insert => functional(legacy(), "2~"),
        Key::Delete => functional(legacy(), "3~"),
        Key::PageUp => functional(legacy(), "5~"),
        Key::PageDown => functional(legacy(), "6~"),
        Key::F5 => functional(legacy(), "15~"),
        Key::F6 => functional(legacy(), "17~"),
        Key::F7 => functional(legacy(), "18~"),
        Key::F8 => functional(legacy(), "19~"),
        Key::F9 => functional(legacy(), "20~"),
        Key::F10 => functional(legacy(), "21~"),
        Key::F11 => functional(legacy(), "23~"),
        Key::F12 => functional(legacy(), "24~"),
        Key::Escape => Some((csi_u(27, None), false)),
        // Plain Enter, Tab and Backspace stay as they were, so a shell left in this
        // mode by a program that crashed still works; with a modifier they are told apart.
        Key::Enter | Key::Tab | Key::Backspace => {
            let code = match key {
                Key::Enter => 13,
                Key::Tab => 9,
                _ => 127,
            };
            if !all && mods == 1 {
                return (event == KeyEvent::Press || event == KeyEvent::Repeat).then(|| (legacy().unwrap_or_default(), false));
            }
            Some((csi_u(code, None), false))
        }
        _ => {
            let code = text_key?;
            // Shift alone types a capital or a symbol: text, unless every key is reported.
            if !all && !m.ctrl && !m.alt {
                return None;
            }
            let shifted = (m.shift && code.is_ascii_lowercase()).then(|| code.to_ascii_uppercase());
            let mut bytes = csi_u(u32::from(code), shifted);
            // The text it types, with every key reported and text asked for.
            if all && mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) && event != KeyEvent::Release && !m.ctrl && code.is_ascii_graphic() {
                let text = shifted.unwrap_or(code);
                bytes.pop();
                if tail.is_empty() {
                    bytes.extend(b";1");
                }
                bytes.extend(format!(";{text}u").into_bytes());
            }
            // Without Ctrl the key also types its text, which these bytes replace.
            Some((bytes, !m.ctrl))
        }
    }
}

/// Bytes sent for a key press (xterm conventions). `None` = handled as text.
fn key_bytes(key: Key, m: Modifiers, mode: TermMode, mac: bool) -> Option<Vec<u8>> {
    let modn = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let cursor = |f: char| -> Vec<u8> {
        if modn > 1 {
            format!("\x1b[1;{modn}{f}")
        } else if app_cursor {
            format!("\x1bO{f}")
        } else {
            format!("\x1b[{f}")
        }
        .into_bytes()
    };
    let tilde = |n: u8| -> Vec<u8> { if modn > 1 { format!("\x1b[{n};{modn}~") } else { format!("\x1b[{n}~") }.into_bytes() };
    let ss3 = |f: char| -> Vec<u8> { if modn > 1 { format!("\x1b[1;{modn}{f}") } else { format!("\x1bO{f}") }.into_bytes() };
    let esc = |b: &[u8]| -> Vec<u8> {
        if m.alt {
            [&[0x1b], b].concat()
        } else {
            b.to_vec()
        }
    };
    Some(match key {
        Key::ArrowUp => cursor('A'),
        Key::ArrowDown => cursor('B'),
        Key::ArrowRight => cursor('C'),
        Key::ArrowLeft => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => ss3('P'),
        Key::F2 => ss3('Q'),
        Key::F3 => ss3('R'),
        Key::F4 => ss3('S'),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        Key::Enter => esc(b"\r"),
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => esc(b"\t"),
        Key::Backspace if m.ctrl => esc(b"\x08"),
        Key::Backspace => esc(b"\x7f"),
        Key::Escape => b"\x1b".to_vec(),
        _ if m.ctrl => {
            let c = if let Some(l) = letter(key) {
                l - b'A' + 1
            } else {
                match key {
                    Key::Space | Key::Num2 => 0,
                    Key::OpenBracket | Key::Num3 => 0x1b,
                    Key::Backslash | Key::Num4 => 0x1c,
                    Key::CloseBracket | Key::Num5 => 0x1d,
                    Key::Num6 => 0x1e,
                    Key::Minus | Key::Slash | Key::Num7 => 0x1f,
                    Key::Num8 => 0x7f,
                    _ => return None,
                }
            };
            esc(&[c])
        }
        _ if m.alt && !mac => {
            let c = if let Some(l) = letter(key) {
                if m.shift {
                    l
                } else {
                    l.to_ascii_lowercase()
                }
            } else if let Some(d) = digit(key) {
                d
            } else {
                match key {
                    Key::Period => b'.',
                    Key::Comma => b',',
                    Key::Minus => b'-',
                    Key::Slash => b'/',
                    Key::Semicolon => b';',
                    Key::Equals => b'=',
                    Key::Backtick => b'`',
                    Key::Quote => b'\'',
                    Key::OpenBracket => b'[',
                    Key::CloseBracket => b']',
                    Key::Backslash => b'\\',
                    Key::Space => b' ',
                    _ => return None,
                }
            };
            vec![0x1b, c]
        }
        _ => return None,
    })
}

// ------------------------------------------------------------ colours

struct Palette {
    fg: Color32,
    bg: Color32,
    cursor: Color32,
    selection: Color32,
    ansi: &'static [u32; 16],
}

const DARK_ANSI: [u32; 16] = [
    0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de, //
    0x6c7086, 0xf7a1b8, 0xb9eab5, 0xfbe9c0, 0xa5c5fb, 0xf8d2ec, 0xabeadf, 0xdee2f0,
];
const LIGHT_ANSI: [u32; 16] = [
    0x24292f, 0xcf222e, 0x116329, 0x9a6700, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781, //
    0x57606a, 0xa40e26, 0x1a7f37, 0x7d4e00, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
];

fn hex(c: u32) -> Color32 {
    Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// Colour of palette entry `i` (0..=255).
fn palette_color(i: usize, ansi: &[u32; 16]) -> Color32 {
    match i {
        0..=15 => hex(ansi[i]),
        16..=231 => {
            let i = i - 16;
            let v = |x: usize| if x == 0 { 0 } else { (55 + 40 * x) as u8 };
            Color32::from_rgb(v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        232..=255 => {
            let g = (8 + 10 * (i - 232)) as u8;
            Color32::from_rgb(g, g, g)
        }
        _ => Color32::GRAY,
    }
}

impl Palette {
    fn new(th: &Theme) -> Self {
        Self {
            fg: th.text,
            bg: th.bg,
            cursor: th.accent,
            selection: blend(th.bg, th.accent, if th.dark { 0.35 } else { 0.28 }),
            ansi: th.ansi.unwrap_or(if th.dark { &DARK_ANSI } else { &LIGHT_ANSI }),
        }
    }

    fn resolve(&self, c: AColor, colors: &Colors, is_fg: bool) -> Color32 {
        let rgb = |r: Rgb| Color32::from_rgb(r.r, r.g, r.b);
        match c {
            AColor::Spec(r) => rgb(r),
            AColor::Indexed(i) => colors[i as usize].map(rgb).unwrap_or_else(|| palette_color(i as usize, self.ansi)),
            AColor::Named(n) => {
                if let Some(r) = colors[n] {
                    return rgb(r);
                }
                match n {
                    NamedColor::Foreground | NamedColor::BrightForeground => self.fg,
                    NamedColor::Background => self.bg,
                    NamedColor::Cursor => self.cursor,
                    NamedColor::DimForeground => blend(self.fg, self.bg, 0.4),
                    n => {
                        let i = n as usize;
                        if i < 16 {
                            palette_color(i, self.ansi)
                        } else if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) {
                            blend(palette_color(i - NamedColor::DimBlack as usize, self.ansi), self.bg, 0.35)
                        } else if is_fg {
                            self.fg
                        } else {
                            self.bg
                        }
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------ previews

/// A small made-up terminal session in the colours of `th`, with the terminal font.
pub fn preview(ui: &mut egui::Ui, th: &Theme, font_size: f32, width: f32) -> egui::Response {
    use egui::{pos2, CornerRadius, FontFamily};
    const RED: usize = 1;
    const GREEN: usize = 2;
    const YELLOW: usize = 3;
    const BLUE: usize = 4;
    let pal = Palette::new(th);
    let ansi = |i: usize| hex(pal.ansi[i]);
    let font = FontId::new(font_size, FontFamily::Name("term".into()));
    let bold = FontId::new(font_size, FontFamily::Name("term-bold".into()));
    let lines: [&[(&str, Color32, bool)]; 6] = [
        &[("~/projects ", ansi(BLUE), true), ("$ ", ansi(GREEN), true), ("ls -l", pal.fg, false)],
        &[("drwxr-xr-x  ", pal.fg, false), ("assets", ansi(BLUE), true)],
        &[("-rwxr-xr-x  ", pal.fg, false), ("build.sh", ansi(GREEN), true)],
        &[("-rw-r--r--  ", pal.fg, false), ("README.md", pal.fg, false)],
        &[
            ("[ok] ", ansi(GREEN), false),
            ("build  ", pal.fg, false),
            ("[!] ", ansi(YELLOW), false),
            ("2 warnings  ", pal.fg, false),
            ("[x] ", ansi(RED), false),
            ("0 errors", pal.fg, false),
        ],
        &[("~/projects ", ansi(BLUE), true), ("$ ", ansi(GREEN), true)],
    ];
    let (cell_w, row_h) = ui.fonts_mut(|f| (f.layout_no_wrap("M".repeat(100), font.clone(), pal.fg).size().x / 100.0, f.row_height(&font).ceil()));
    let swatch = (font_size * 0.9).max(10.0);
    let height = row_h * lines.len() as f32 + swatch * 2.0 + 30.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(8), pal.bg);
    let origin = rect.min + vec2(12.0, 10.0);
    for (y, line) in lines.iter().enumerate() {
        let mut col = 0usize;
        for (text, color, is_bold) in line.iter() {
            let at = pos2(origin.x + col as f32 * cell_w, origin.y + y as f32 * row_h);
            p.text(at, egui::Align2::LEFT_TOP, text, if *is_bold { bold.clone() } else { font.clone() }, *color);
            col += text.chars().count();
        }
        if y == lines.len() - 1 {
            let at = pos2(origin.x + col as f32 * cell_w, origin.y + y as f32 * row_h);
            p.rect_filled(egui::Rect::from_min_size(at, vec2(cell_w, row_h)), 0.0, pal.cursor);
        }
    }
    // The 16 colours, as a terminal's palette table shows them.
    let top = origin.y + lines.len() as f32 * row_h + 8.0;
    for (i, c) in pal.ansi.iter().enumerate() {
        let at = pos2(origin.x + (i % 8) as f32 * (swatch + 4.0), top + (i / 8) as f32 * (swatch + 2.0));
        p.rect_filled(egui::Rect::from_min_size(at, vec2(swatch, swatch)), 2.0, hex(*c));
    }
    resp
}

// ------------------------------------------------------------ clipboard

fn clipboard() -> &'static Mutex<Option<arboard::Clipboard>> {
    // Kept alive for the whole run: on X11 the selection is served from it.
    static CB: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();
    CB.get_or_init(|| Mutex::new(arboard::Clipboard::new().ok()))
}

/// Read the clipboard (or the primary selection on Linux).
pub fn clipboard_get(primary: bool) -> Option<String> {
    let mut g = clipboard().lock().ok()?;
    let cb = g.as_mut()?;
    #[cfg(target_os = "linux")]
    if primary {
        use arboard::{GetExtLinux, LinuxClipboardKind};
        return cb.get().clipboard(LinuxClipboardKind::Primary).text().ok().filter(|s| !s.is_empty());
    }
    let _ = primary;
    cb.get_text().ok().filter(|s| !s.is_empty())
}

fn clipboard_set_primary(_text: &str) {
    #[cfg(target_os = "linux")]
    {
        use arboard::{LinuxClipboardKind, SetExtLinux};
        if let Ok(mut g) = clipboard().lock() {
            if let Some(cb) = g.as_mut() {
                let _ = cb.set().clipboard(LinuxClipboardKind::Primary).text(_text.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn ctrl_shift_c_and_v_copy_and_paste_off_macos() {
        let cs = egui::Modifiers { ctrl: true, shift: true, ..Default::default() };
        assert_eq!(shift_clipboard(Key::C, cs, false), Some(Clip::Copy));
        assert_eq!(shift_clipboard(Key::V, cs, false), Some(Clip::Paste));
        assert_eq!(shift_clipboard(Key::C, egui::Modifiers::CTRL, false), None, "plain Ctrl+C interrupts");
        assert_eq!(shift_clipboard(Key::C, cs, true), None, "macOS uses ⌘C");
        assert_eq!(shift_clipboard(Key::C, egui::Modifiers { alt: true, ..cs }, false), None);
        assert_eq!(shift_clipboard(Key::X, cs, false), None);
    }

    use super::*;

    #[test]
    fn keys() {
        let none = TermMode::empty();
        let ctrl = Modifiers { ctrl: true, command: true, ..Default::default() };
        let alt = Modifiers { alt: true, ..Default::default() };
        assert_eq!(key_bytes(Key::C, ctrl, none, false), Some(vec![3]));
        assert_eq!(key_bytes(Key::ArrowUp, Modifiers::NONE, none, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(Key::ArrowUp, Modifiers::NONE, TermMode::APP_CURSOR, false), Some(b"\x1bOA".to_vec()));
        assert_eq!(key_bytes(Key::ArrowLeft, ctrl, none, false), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(key_bytes(Key::B, alt, none, false), Some(b"\x1bb".to_vec()));
        assert_eq!(key_bytes(Key::A, Modifiers::NONE, none, false), None, "plain letters arrive as text");
        assert_eq!(key_bytes(Key::F5, Modifiers::NONE, none, false), Some(b"\x1b[15~".to_vec()));
        assert_eq!(key_bytes(Key::Tab, Modifiers::SHIFT, none, false), Some(b"\x1b[Z".to_vec()));
    }

    #[test]
    fn links_and_typed_lines() {
        assert_eq!(link_target("https://example.com/x"), Some(LinkTarget::Web));
        assert_eq!(link_target("MAILTO:a@b.c"), Some(LinkTarget::Web));
        assert_eq!(link_target("vscode://some/action"), None, "other apps' schemes are not opened");
        assert_eq!(link_target("smb://server/share"), None);
        let tmp = std::env::temp_dir();
        assert_eq!(link_target(&format!("file://{}", tmp.display())), Some(LinkTarget::Folder(tmp.clone())));
        // A file (a script, an app) is never opened: its folder is shown.
        let script = tmp.join("matrix-finder-link-test.command");
        assert_eq!(link_target(&format!("file://{}", script.display())), Some(LinkTarget::Folder(tmp.clone())));
        // As `ls --hyperlink` and eza write them: this computer's name, `%20` for spaces.
        let spaced = tmp.join("a b");
        std::fs::create_dir_all(&spaced).unwrap();
        let escaped = spaced.to_string_lossy().replace(' ', "%20");
        if let Some(host) = this_host() {
            assert_eq!(link_target(&format!("file://{host}{escaped}")), Some(LinkTarget::Folder(spaced.clone())));
        }
        assert_eq!(link_target(&format!("file://localhost{escaped}")), Some(LinkTarget::Folder(spaced.clone())));
        assert_eq!(link_target(&format!("file://some-other-computer{escaped}")), None, "not on this computer");
        assert_eq!(crate::util::percent_decode(b"a%2Fb%zz%4"), b"a/b%zz%4");
        assert!(is_typeable("cd '/tmp/a b'"));
        assert!(!is_typeable("cd '/tmp/x\u{3}touch PWN #'"));
        assert!(!is_typeable("cd '/tmp/x\ny'"));
    }

    #[test]
    fn kitty_keys() {
        let k = |key, m, mode| kitty_key_bytes(key, m, mode, false, KeyEvent::Press).map(|(b, t)| (String::from_utf8(b).unwrap(), t));
        let shift = Modifiers::SHIFT;
        let ctrl = Modifiers::CTRL;
        let flags = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS;
        // What Claude Code asks for (flags 1 and 4).
        assert_eq!(k(Key::Enter, shift, flags), Some(("\x1b[13;2u".into(), false)));
        assert_eq!(k(Key::Enter, Modifiers::NONE, flags), Some(("\r".into(), false)), "plain Enter stays legacy");
        assert_eq!(k(Key::Tab, shift, flags), Some(("\x1b[9;2u".into(), false)));
        assert_eq!(k(Key::Backspace, Modifiers::ALT, flags), Some(("\x1b[127;3u".into(), false)));
        assert_eq!(k(Key::Escape, Modifiers::NONE, flags), Some(("\x1b[27u".into(), false)));
        assert_eq!(k(Key::C, ctrl, flags), Some(("\x1b[99;5u".into(), false)));
        assert_eq!(k(Key::A, Modifiers { alt: true, shift: true, ..Default::default() }, flags), Some(("\x1b[97:65;4u".into(), true)), "with its shifted key");
        assert_eq!(k(Key::A, shift, flags), None, "Shift alone types text");
        assert_eq!(k(Key::A, Modifiers::NONE, flags), None);
        assert_eq!(k(Key::ArrowUp, Modifiers::NONE, flags), Some(("\x1b[A".into(), false)));
        assert_eq!(k(Key::ArrowUp, ctrl, flags), Some(("\x1b[1;5A".into(), false)));
        assert_eq!(k(Key::PageDown, shift, flags), Some(("\x1b[6;2~".into(), false)));
        // Every key as a sequence, with the text it types.
        let all = flags | TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(k(Key::A, Modifiers::NONE, all), Some(("\x1b[97;1;97u".into(), true)));
        assert_eq!(k(Key::A, shift, all), Some(("\x1b[97:65;2;65u".into(), true)));
        assert_eq!(k(Key::Enter, Modifiers::NONE, all), Some(("\x1b[13u".into(), false)));
        // Releases only when asked for, and not of plain Enter.
        let ev = flags | TermMode::REPORT_EVENT_TYPES;
        let release = |key, m, mode| kitty_key_bytes(key, m, mode, false, KeyEvent::Release).map(|(b, _)| String::from_utf8(b).unwrap());
        assert_eq!(release(Key::Escape, Modifiers::NONE, flags), None);
        assert_eq!(release(Key::Escape, Modifiers::NONE, ev), Some("\x1b[27;1:3u".into()));
        assert_eq!(release(Key::Enter, Modifiers::NONE, ev), None);
        // A held key repeats as presses unless event types are reported.
        let repeat = |key, m, mode| kitty_key_bytes(key, m, mode, false, KeyEvent::Repeat).map(|(b, _)| String::from_utf8(b).unwrap());
        assert_eq!(repeat(Key::ArrowLeft, Modifiers::NONE, flags), Some("\x1b[D".into()));
        assert_eq!(repeat(Key::Backspace, Modifiers::NONE, flags), Some("\x7f".into()));
        assert_eq!(repeat(Key::ArrowLeft, Modifiers::NONE, ev), Some("\x1b[1;1:2D".into()));
        // macOS Option composes text.
        assert_eq!(kitty_key_bytes(Key::E, Modifiers::ALT, flags, true, KeyEvent::Press), None);
    }

    #[test]
    fn palette() {
        assert_eq!(palette_color(1, &DARK_ANSI), hex(DARK_ANSI[1]));
        assert_eq!(palette_color(16, &DARK_ANSI), Color32::from_rgb(0, 0, 0));
        assert_eq!(palette_color(231, &DARK_ANSI), Color32::from_rgb(255, 255, 255));
        assert_eq!(palette_color(232, &DARK_ANSI), Color32::from_rgb(8, 8, 8));
    }
}
