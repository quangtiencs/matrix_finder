//! Launch terminals and external applications.
pub mod view;
use crate::util::{es, shell_split, Res};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TerminalKind {
    /// The terminal built into Matrix Finder (opens in a tab).
    BuiltIn,
    Native,
    Ghostty,
    ITerm2,
    WindowsTerminal,
    PowerShell,
    Alacritty,
    Kitty,
    WezTerm,
    Konsole,
    GnomeTerminal,
    Custom,
}

impl TerminalKind {
    pub fn label(self) -> &'static str {
        match self {
            TerminalKind::BuiltIn => "Built-in (tab)",
            TerminalKind::Native => "Native (OS default)",
            TerminalKind::Ghostty => "Ghostty",
            TerminalKind::ITerm2 => "iTerm2",
            TerminalKind::WindowsTerminal => "Windows Terminal",
            TerminalKind::PowerShell => "PowerShell",
            TerminalKind::Alacritty => "Alacritty",
            TerminalKind::Kitty => "Kitty",
            TerminalKind::WezTerm => "WezTerm",
            TerminalKind::Konsole => "Konsole",
            TerminalKind::GnomeTerminal => "GNOME Terminal",
            TerminalKind::Custom => "Custom command…",
        }
    }

    /// Terminals that make sense on the current OS.
    pub fn available() -> Vec<TerminalKind> {
        use TerminalKind::*;
        if cfg!(target_os = "macos") {
            vec![BuiltIn, Native, Ghostty, ITerm2, Alacritty, Kitty, WezTerm, Custom]
        } else if cfg!(windows) {
            vec![BuiltIn, Native, WindowsTerminal, PowerShell, Alacritty, WezTerm, Custom]
        } else {
            vec![BuiltIn, Native, Ghostty, GnomeTerminal, Konsole, Alacritty, Kitty, WezTerm, Custom]
        }
    }

    /// Whether the terminal is on this computer (the built-in one, the OS default and a
    /// custom command always are), so Settings offers only those.
    pub fn is_installed(self) -> bool {
        use TerminalKind::*;
        match self {
            BuiltIn | Native | Custom => true,
            // Started by bundle name with `open`, so the app is all that is needed.
            Ghostty | ITerm2 if cfg!(target_os = "macos") => self.mac_app().is_some(),
            ITerm2 => false,
            PowerShell => which("pwsh") || which("powershell"),
            // `wt` is an app execution alias, which is not a regular file.
            WindowsTerminal => {
                which("wt")
                    || std::env::var_os("LOCALAPPDATA").is_some_and(|d| std::fs::symlink_metadata(Path::new(&d).join("Microsoft\\WindowsApps\\wt.exe")).is_ok())
            }
            _ => self.program().is_some(),
        }
    }

    /// The app bundle of a macOS terminal, in /Applications or ~/Applications.
    fn mac_app(self) -> Option<std::path::PathBuf> {
        let name = match self {
            TerminalKind::Ghostty => "Ghostty",
            TerminalKind::ITerm2 => "iTerm",
            TerminalKind::Alacritty => "Alacritty",
            TerminalKind::Kitty => "kitty",
            TerminalKind::WezTerm => "WezTerm",
            _ => return None,
        };
        [Some(std::path::PathBuf::from("/Applications")), dirs::home_dir().map(|h| h.join("Applications"))]
            .into_iter()
            .flatten()
            .map(|d| d.join(format!("{name}.app")))
            .find(|p| p.is_dir())
    }

    /// The command-line program of a terminal: on PATH or where package managers put
    /// it, else (macOS) inside its app bundle, since an app started from the Dock does
    /// not get the shell's PATH.
    fn program(self) -> Option<std::path::PathBuf> {
        let name = match self {
            TerminalKind::Ghostty => "ghostty",
            TerminalKind::Alacritty => "alacritty",
            TerminalKind::Kitty => "kitty",
            TerminalKind::WezTerm => "wezterm",
            TerminalKind::Konsole => "konsole",
            TerminalKind::GnomeTerminal => "gnome-terminal",
            _ => return None,
        };
        crate::util::find_tool(name).or_else(|| {
            let exe = self.mac_app().filter(|_| cfg!(target_os = "macos"))?.join("Contents/MacOS").join(name);
            exe.is_file().then_some(exe)
        })
    }

    /// The program to run for this terminal (its bare name when it was not found, so
    /// the error names it).
    fn program_or_name(self, name: &str) -> String {
        self.program().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string())
    }
}

/// A saved way to open a terminal: which app, which shell, and a startup script.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TerminalProfile {
    pub name: String,
    pub terminal: TerminalKind,
    /// Command template for `TerminalKind::Custom` (`{dir}`, `{cmd}`).
    pub custom: String,
    /// Shell to start (empty = the user's default shell).
    pub shell: String,
    /// Commands run when the terminal starts (one per line), then the shell stays open.
    pub startup: String,
    /// Colour theme of the built-in terminal (empty = same as the app).
    pub theme: String,
}

/// Colour theme of a new built-in terminal profile.
pub const DEFAULT_TERM_THEME: &str = "Breeze Dark";

impl Default for TerminalProfile {
    fn default() -> Self {
        Self {
            name: "Default".into(),
            terminal: TerminalKind::BuiltIn,
            custom: String::new(),
            shell: String::new(),
            startup: String::new(),
            theme: DEFAULT_TERM_THEME.into(),
        }
    }
}

/// The user's login shell (or the platform default).
pub fn default_shell() -> String {
    if cfg!(windows) {
        if which("pwsh") {
            "pwsh".into()
        } else {
            "powershell".into()
        }
    } else {
        std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())
    }
}

/// Shells offered in the profile editor (from /etc/shells on Unix).
pub fn known_shells() -> Vec<String> {
    if cfg!(windows) {
        return ["pwsh", "powershell", "cmd", "bash", "nu"].iter().filter(|s| which(s)).map(|s| s.to_string()).collect();
    }
    let mut v: Vec<String> = std::fs::read_to_string("/etc/shells")
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.contains("nologin") && !l.ends_with("/false"))
        .map(String::from)
        .collect();
    for extra in ["fish", "nu", "pwsh"] {
        if which(extra) && !v.iter().any(|s| s.ends_with(&format!("/{extra}"))) {
            v.push(extra.into());
        }
    }
    v.dedup();
    v
}

/// Built-in terminal: the command line that starts the profile's shell, as a login
/// shell like the default one (`None`: the default shell). Its startup script is
/// typed at the prompt once the shell has started (`startup_lines`), so the shell's
/// own startup files (PATH, conda, nvm, aliases…) have run by then.
pub fn shell_argv(p: &TerminalProfile) -> Option<Vec<String>> {
    let shell = p.shell.trim();
    if shell.is_empty() {
        return None;
    }
    let base = shell.rsplit(['/', '\\']).next().unwrap_or(shell).to_lowercase();
    Some(match base.trim_end_matches(".exe") {
        "pwsh" | "powershell" | "cmd" => vec![shell.to_string()],
        _ => vec![shell.to_string(), "-l".into()],
    })
}

/// The lines of the profile's startup script that the built-in terminal types at
/// the prompt, one at a time (blank lines left out).
pub fn startup_lines(p: &TerminalProfile) -> Vec<String> {
    p.startup.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// External terminals: the command line (argv) that starts the profile's shell
/// (`None`: the terminal's default). They get no startup script: only the built-in
/// terminal can type it once the shell has started.
pub fn external_argv(p: &TerminalProfile) -> Option<Vec<String>> {
    let shell = p.shell.trim();
    (!shell.is_empty()).then(|| vec![shell.to_string()])
}

/// Quote for POSIX sh (bash, zsh, dash) and fish alike. Inside single quotes fish
/// reads `\'` and `\\` as escapes where sh reads them as they are, so a name with a
/// backslash before a quote could end the string early in fish and run the rest as a
/// command. Quotes and backslashes are therefore written outside the single quotes,
/// escaped, which every one of these shells reads the same.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@".contains(c)) {
        return s.to_string();
    }
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("'\\\\'"),
            '\'' => out.push_str("'\\''"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Quote one argument for the shell `shell` (its program name: "zsh", "pwsh", …) to
/// read at its prompt.
pub fn quote_for(shell: &str, s: &str) -> String {
    match shell.to_lowercase().as_str() {
        // cmd has no escape inside quotes, and `"` cannot be in a Windows name.
        "cmd" => format!("\"{s}\""),
        // PowerShell ends a single-quoted string at any of its single quotes, the
        // curly ones too; doubled, each is itself.
        "pwsh" | "powershell" => {
            let mut out = String::from("'");
            for c in s.chars() {
                if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('\'');
            out
        }
        // In nu, a plain double-quoted string expands nothing; `\` and `"` are escaped.
        "nu" | "nushell" => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
        _ => sh_quote(s),
    }
}

fn sh_join(argv: &[String]) -> String {
    argv.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ")
}

/// AppleScript string literal.
fn as_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn spawn(mut cmd: Command) -> Res<()> {
    cmd.spawn().map(|_| ()).map_err(|e| format!("{}: {}", cmd.get_program().to_string_lossy(), e))
}

fn command(program: &str, args: &[String], dir: &Path) -> Command {
    let mut c = Command::new(program);
    c.args(args).current_dir(dir);
    c
}

fn sv(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn open_profile(p: &TerminalProfile, dir: &Path) -> Res<()> {
    open_terminal_with(p.terminal, &p.custom, dir, external_argv(p))
}

pub fn open_terminal_with(kind: TerminalKind, custom: &str, dir: &Path, run: Option<Vec<String>>) -> Res<()> {
    let d = dir.to_string_lossy().to_string();
    let wd = format!("--working-directory={d}");
    let with = |mut base: Vec<String>, sep: &[&str]| -> Vec<String> {
        if let Some(r) = &run {
            base.extend(sv(sep));
            base.extend(r.iter().cloned());
        }
        base
    };
    match kind {
        TerminalKind::BuiltIn => return Err("the built-in terminal opens in a tab".into()),
        TerminalKind::Custom => {
            let mut argv = Vec::new();
            for tok in shell_split(custom) {
                if tok == "{cmd}" {
                    argv.extend(run.clone().unwrap_or_default());
                } else {
                    // `{dir}` alone is one argument as it is; inside a longer one (a
                    // command line, `sh -c "cd {dir} && …"`) it is quoted, as `{cmd}` is.
                    let dir_text = if tok == "{dir}" { d.clone() } else { sh_quote(&d) };
                    argv.push(tok.replace("{dir}", &dir_text).replace("{cmd}", &run.as_deref().map(sh_join).unwrap_or_default()));
                }
            }
            let (prog, args) = argv.split_first().ok_or("Custom terminal command is empty")?;
            spawn(command(prog, args, dir))
        }
        TerminalKind::Ghostty if cfg!(target_os = "macos") => spawn(command("open", &with(sv(&["-na", "Ghostty", "--args", &wd]), &["-e"]), dir)),
        TerminalKind::Ghostty => spawn(command(&kind.program_or_name("ghostty"), &with(sv(&[&wd]), &["-e"]), dir)),
        TerminalKind::ITerm2 => match &run {
            None => spawn(command("open", &sv(&["-a", "iTerm", &d]), dir)),
            Some(r) => {
                let line = format!("/bin/sh -c {}", sh_quote(&format!("cd {} && exec {}", sh_quote(&d), sh_join(r))));
                let script = format!("tell application \"iTerm\" to create window with default profile command {}", as_quote(&line));
                spawn(command("osascript", &sv(&["-e", &script]), dir))
            }
        },
        TerminalKind::WindowsTerminal => spawn(command("wt", &with(sv(&["-d", &d]), &[]), dir)),
        TerminalKind::PowerShell => {
            let ps = if which("pwsh") { "pwsh" } else { "powershell" };
            let args = match &run {
                Some(r) => [sv(&["/C", "start", "\"\""]), r.clone()].concat(),
                None => sv(&["/C", "start", "\"\"", ps, "-NoExit"]),
            };
            spawn(command("cmd", &args, dir))
        }
        TerminalKind::Alacritty => spawn(command(&kind.program_or_name("alacritty"), &with(sv(&["--working-directory", &d]), &["-e"]), dir)),
        TerminalKind::Kitty => spawn(command(&kind.program_or_name("kitty"), &with(sv(&["--directory", &d]), &[]), dir)),
        TerminalKind::WezTerm => spawn(command(&kind.program_or_name("wezterm"), &with(sv(&["start", "--cwd", &d]), &["--"]), dir)),
        TerminalKind::Konsole => spawn(command(&kind.program_or_name("konsole"), &with(sv(&["--workdir", &d]), &["-e"]), dir)),
        TerminalKind::GnomeTerminal => spawn(command(&kind.program_or_name("gnome-terminal"), &with(sv(&[&wd]), &["--"]), dir)),
        TerminalKind::Native => native_terminal(dir, run),
    }
}

#[cfg(target_os = "macos")]
fn native_terminal(dir: &Path, run: Option<Vec<String>>) -> Res<()> {
    let d = dir.to_string_lossy().to_string();
    match run {
        None => spawn(command("open", &sv(&["-a", "Terminal", &d]), dir)),
        // Terminal types the script's line into its shell, where a control character
        // would be a key press.
        Some(r) if !crate::terminal::view::is_typeable(&format!("{d} {}", sh_join(&r))) => {
            Err(crate::i18n::t("This folder's name has control characters: it is not typed into the terminal"))
        }
        Some(r) => {
            let line = format!("cd {} && exec {}", sh_quote(&d), sh_join(&r));
            let script = format!("tell application \"Terminal\"\nactivate\ndo script {}\nend tell", as_quote(&line));
            spawn(command("osascript", &sv(&["-e", &script]), dir))
        }
    }
}

#[cfg(windows)]
fn native_terminal(dir: &Path, run: Option<Vec<String>>) -> Res<()> {
    let d = dir.to_string_lossy().to_string();
    if which("wt") {
        let mut args = sv(&["-d", &d]);
        args.extend(run.unwrap_or_default());
        return spawn(command("wt", &args, dir));
    }
    let args = match run {
        Some(r) => [sv(&["/C", "start", "\"\""]), r].concat(),
        None => sv(&["/C", "start", "cmd", "/K"]),
    };
    spawn(command("cmd", &args, dir))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn native_terminal(dir: &Path, run: Option<Vec<String>>) -> Res<()> {
    let d = dir.to_string_lossy().to_string();
    let wd = format!("--working-directory={d}");
    // (program, args before the command, separator before the command)
    let candidates: Vec<(String, Vec<String>, Vec<String>)> = {
        let mut v = Vec::new();
        if let Ok(t) = std::env::var("TERMINAL") {
            if !t.is_empty() {
                v.push((t, vec![], sv(&["-e"])));
            }
        }
        v.extend([
            ("x-terminal-emulator".to_string(), vec![], sv(&["-e"])),
            ("gnome-terminal".into(), vec![wd.clone()], sv(&["--"])),
            ("konsole".into(), sv(&["--workdir", &d]), sv(&["-e"])),
            ("xfce4-terminal".into(), vec![wd.clone()], sv(&["-x"])),
            ("tilix".into(), vec![wd.clone()], sv(&["-e"])),
            ("ghostty".into(), vec![wd.clone()], sv(&["-e"])),
            ("kitty".into(), sv(&["--directory", &d]), vec![]),
            ("alacritty".into(), sv(&["--working-directory", &d]), sv(&["-e"])),
            ("wezterm".into(), sv(&["start", "--cwd", &d]), sv(&["--"])),
            ("xterm".into(), vec![], sv(&["-e"])),
        ]);
        v
    };
    for (prog, mut args, sep) in candidates {
        if which(&prog) {
            if let Some(r) = &run {
                args.extend(sep);
                args.extend(r.iter().cloned());
            }
            return spawn(command(&prog, &args, dir));
        }
    }
    Err("No terminal emulator found. Choose one in Settings.".into())
}

pub fn which(prog: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&paths).any(|d| {
        let p = d.join(prog);
        p.is_file() || (cfg!(windows) && d.join(format!("{prog}.exe")).is_file())
    })
}

/// Open with the operating system's default application.
pub fn open_default(path: &Path) -> Res<()> {
    open::that_detached(path).map_err(es)
}

/// Open with a specific program (path or command name).
pub fn open_with(program: &str, path: &Path) -> Res<()> {
    let parts = crate::system::defaultapps::program_parts(program);
    let (prog, args) = parts.split_first().ok_or("No program given")?;
    if cfg!(target_os = "macos") && prog.ends_with(".app") {
        return spawn({
            let mut c = Command::new("open");
            c.arg("-a").arg(prog).arg(path);
            c
        });
    }
    let mut c = Command::new(prog);
    c.args(args).arg(path);
    if let Some(parent) = path.parent() {
        c.current_dir(parent);
    }
    spawn(c)
}

/// Open a web or mail link with `browser` (a program as in `open_with`) started with
/// `extra` arguments (a profile), or with the system's default app for it when `browser`
/// is empty. The link is one argument, never read by a shell.
pub fn open_url(browser: &str, extra: &[String], url: &str) -> Res<()> {
    let Some(argv) = url_argv(browser, extra, url, cfg!(target_os = "macos")) else { return open::that_detached(url).map_err(es) };
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    spawn(c)
}

/// The command that opens `url` with `browser` and `extra` arguments (`None`: the
/// system's default). On macOS an app bundle is opened with `open`; given arguments, as
/// a new launch (`-n`) that hands the link to the running browser with them.
fn url_argv(browser: &str, extra: &[String], url: &str, macos: bool) -> Option<Vec<String>> {
    let parts = crate::system::defaultapps::program_parts(browser);
    let (prog, args) = parts.split_first()?;
    let mut argv: Vec<String> = Vec::new();
    if macos && prog.ends_with(".app") {
        argv.push("open".into());
        if extra.is_empty() {
            argv.extend(["-a".into(), prog.clone()]);
        } else {
            argv.extend(["-na".into(), prog.clone(), "--args".into()]);
            argv.extend(extra.iter().cloned());
        }
    } else {
        argv.push(prog.clone());
        argv.extend(args.iter().cloned());
        argv.extend(extra.iter().cloned());
    }
    argv.push(url.to_string());
    Some(argv)
}

/// Show the file in the OS file manager.
pub fn reveal(path: &Path) -> Res<()> {
    if cfg!(target_os = "macos") {
        spawn({
            let mut c = Command::new("open");
            c.arg("-R").arg(path);
            c
        })
    } else if cfg!(windows) {
        spawn({
            let mut c = Command::new("explorer");
            c.arg(format!("/select,{}", path.to_string_lossy()));
            c
        })
    } else {
        open::that_detached(path.parent().unwrap_or(path)).map_err(es)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_offered_terminals_count_as_installed() {
        for k in [TerminalKind::BuiltIn, TerminalKind::Native, TerminalKind::Custom] {
            assert!(k.is_installed(), "{k:?}");
        }
        assert!(!TerminalKind::ITerm2.is_installed() || cfg!(target_os = "macos"));
    }

    #[test]
    fn links_open_in_the_browser_and_profile() {
        let v = |b: &str, extra: &[&str], mac: bool| url_argv(b, &extra.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "https://x.y/?a=1&b", mac);
        assert_eq!(v("", &[], true), None, "the system's default");
        assert_eq!(v("/Applications/Safari.app", &[], true).unwrap(), ["open", "-a", "/Applications/Safari.app", "https://x.y/?a=1&b"]);
        assert_eq!(
            v("/Applications/Google Chrome.app", &["--profile-directory=Profile 1"], true).unwrap(),
            ["open", "-na", "/Applications/Google Chrome.app", "--args", "--profile-directory=Profile 1", "https://x.y/?a=1&b"]
        );
        assert_eq!(v("firefox --new-window", &["-P", "work"], false).unwrap(), ["firefox", "--new-window", "-P", "work", "https://x.y/?a=1&b"]);
        assert_eq!(v("\"C:\\Program Files\\Chrome\\chrome.exe\"", &[], false).unwrap(), ["C:\\Program Files\\Chrome\\chrome.exe", "https://x.y/?a=1&b"]);
    }

    #[test]
    fn external_terminals_start_the_shell_only() {
        let mut p = TerminalProfile { terminal: TerminalKind::Native, ..Default::default() };
        assert_eq!(external_argv(&p), None);
        p.startup = "source .venv/bin/activate\nclear".into();
        assert_eq!(external_argv(&p), None);
        p.shell = " /bin/zsh ".into();
        assert_eq!(external_argv(&p), Some(vec!["/bin/zsh".to_string()]));
    }

    #[test]
    fn builtin_shell_then_typed_script() {
        let mut p = TerminalProfile::default();
        assert_eq!(shell_argv(&p), None);
        p.startup = "  source .venv/bin/activate\n\n  clear  \n".into();
        // The script never goes on the command line: the default login shell starts.
        assert_eq!(shell_argv(&p), None);
        assert_eq!(startup_lines(&p), ["source .venv/bin/activate", "clear"]);
        p.shell = "/bin/zsh".into();
        assert_eq!(shell_argv(&p), Some(vec!["/bin/zsh".to_string(), "-l".into()]));
        p.shell = "pwsh".into();
        assert_eq!(shell_argv(&p), Some(vec!["pwsh".to_string()]));
        p.shell = "C:\\Windows\\System32\\cmd.exe".into();
        assert_eq!(shell_argv(&p), Some(vec!["C:\\Windows\\System32\\cmd.exe".to_string()]));
        p.startup = String::new();
        assert!(startup_lines(&p).is_empty());
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/usr/bin/fish"), "/usr/bin/fish");
        assert_eq!(sh_quote("it's here"), "'it'\\''s here'");
        // A backslash before a quote ends a single-quoted string in fish: both are
        // written outside the quotes.
        assert_eq!(sh_quote("x\\'; touch PWN; #"), "'x'\\\\''\\''; touch PWN; #'");
        assert_eq!(quote_for("fish", "a\\b"), "'a'\\\\'b'");
        assert_eq!(quote_for("pwsh", "O\u{2019}Brien's"), "'O\u{2019}\u{2019}Brien''s'");
        assert_eq!(quote_for("powershell", "$(calc).txt"), "'$(calc).txt'");
        assert_eq!(quote_for("nu", "a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(quote_for("cmd", "C:\\a b"), "\"C:\\a b\"");
    }

    /// The quoted names read back as they were, in every shell found on this computer
    /// (sh, bash, zsh, dash, fish; those missing are skipped).
    #[cfg(unix)]
    #[test]
    fn quoted_names_read_back_in_each_shell() {
        let names = ["plain", "it's", "x\\'; echo INJECTED; #", "a\\\\b", "$(echo no)", "`echo no`", "tab\tand space", "\\", "'", "Thư mục"];
        for shell in ["sh", "bash", "zsh", "dash", "fish"] {
            if std::process::Command::new(shell).arg("-c").arg("true").output().is_err() {
                continue;
            }
            for name in names {
                let line = format!("printf '%s' {}", quote_for(shell, name));
                let out = std::process::Command::new(shell).arg("-c").arg(&line).output().unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout), name, "{shell}: {line}");
            }
        }
    }
}
