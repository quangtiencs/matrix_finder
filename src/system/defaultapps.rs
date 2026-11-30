//! Which app opens which file type. Files open with the operating system's default
//! app unless the user chose another one for that type (`Settings::default_apps`);
//! this never changes the system's own settings.
use crate::util::shell_split;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// File types listed in Settings even when nobody has chosen an app for them.
pub const COMMON: [&str; 14] = ["pdf", "txt", "md", "html", "jpg", "png", "mp4", "mp3", "docx", "xlsx", "pptx", "csv", "json", "zip"];

/// `.PDF`, `*.pdf` and ` pdf ` all mean the type `pdf`.
pub fn normalize_ext(text: &str) -> String {
    text.trim().trim_start_matches('*').trim_start_matches('.').trim().to_lowercase()
}

/// The app chosen for a file, trying longer extensions first (`tar.gz` before `gz`).
pub fn program_for<'a>(apps: &'a BTreeMap<String, String>, file_name: &str) -> Option<&'a str> {
    extensions(file_name).find_map(|ext| apps.get(&ext)).map(String::as_str)
}

/// A file's extensions in lower case, longest first: `a.tar.gz` gives `tar.gz`, then `gz`.
fn extensions(file_name: &str) -> impl Iterator<Item = String> {
    let name = file_name.to_lowercase();
    // A leading dot marks a hidden file, not an extension.
    let body_start = usize::from(name.starts_with('.'));
    let starts: Vec<usize> = name[body_start..].match_indices('.').map(|(i, _)| body_start + i + 1).collect();
    starts.into_iter().map(move |i| name[i..].to_string()).filter(|e| !e.is_empty())
}

/// The type "always open with" applies to: the file's last extension.
pub fn type_of(file_name: &str) -> Option<String> {
    extensions(file_name).last()
}

/// A chosen program as its command line: the program, then its arguments. A path with
/// spaces and no quotes is one program, as the browser list keeps an app
/// (`/Applications/Google Chrome.app`) and older settings saved it.
pub fn program_parts(program: &str) -> Vec<String> {
    let p = program.trim();
    if p.contains(char::is_whitespace) && !p.starts_with(['"', '\'']) && (p.ends_with(".app") || Path::new(p).is_file()) {
        return vec![p.to_string()];
    }
    shell_split(p)
}

/// Whether a chosen app certainly cannot start. `.app` names are left to macOS to find.
pub fn program_missing(program: &str) -> bool {
    let parts = program_parts(program);
    let Some(first) = parts.first() else { return false };
    let path = Path::new(first);
    if path.components().count() > 1 {
        return !path.exists();
    }
    if cfg!(target_os = "macos") && first.ends_with(".app") {
        return false;
    }
    !crate::terminal::which(first)
}

/// The web browsers installed here: (name, program), the program as `open_url` takes it.
pub fn browsers() -> Vec<(String, String)> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        const APPS: [&str; 13] = [
            "Safari",
            "Google Chrome",
            "Firefox",
            "Arc",
            "Brave Browser",
            "Microsoft Edge",
            "Opera",
            "Vivaldi",
            "Orion",
            "Zen",
            "Chromium",
            "DuckDuckGo",
            "Firefox Developer Edition",
        ];
        let dirs: Vec<PathBuf> = ["/Applications", "/System/Cryptexes/App/System/Applications"]
            .iter()
            .map(PathBuf::from)
            .chain(dirs::home_dir().map(|h| h.join("Applications")))
            .collect();
        for name in APPS {
            if let Some(app) = dirs.iter().map(|d| d.join(format!("{name}.app"))).find(|p| p.is_dir()) {
                found.push((name.to_string(), app.to_string_lossy().into_owned()));
            }
        }
    } else if cfg!(windows) {
        const EXES: [(&str, &str); 4] = [
            ("Microsoft Edge", "Microsoft\\Edge\\Application\\msedge.exe"),
            ("Google Chrome", "Google\\Chrome\\Application\\chrome.exe"),
            ("Firefox", "Mozilla Firefox\\firefox.exe"),
            ("Brave", "BraveSoftware\\Brave-Browser\\Application\\brave.exe"),
        ];
        let roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect();
        for (name, rel) in EXES {
            if let Some(exe) = roots.iter().map(|r| r.join(rel)).find(|p| p.is_file()) {
                found.push((name.to_string(), format!("\"{}\"", exe.to_string_lossy())));
            }
        }
    } else {
        const CMDS: [(&str, &str); 10] = [
            ("Firefox", "firefox"),
            ("Google Chrome", "google-chrome"),
            ("Google Chrome", "google-chrome-stable"),
            ("Chromium", "chromium"),
            ("Chromium", "chromium-browser"),
            ("Brave", "brave-browser"),
            ("Microsoft Edge", "microsoft-edge"),
            ("Vivaldi", "vivaldi"),
            ("Opera", "opera"),
            ("GNOME Web", "epiphany"),
        ];
        for (name, cmd) in CMDS {
            if !found.iter().any(|(n, _)| n == name) && crate::util::find_tool(cmd).is_some() {
                found.push((name.to_string(), cmd.to_string()));
            }
        }
    }
    found
}

/// A short name for a program chosen as in `default_apps`: "Firefox" for
/// `/Applications/Firefox.app`, `firefox` for `firefox --new-window`.
pub fn program_name(program: &str) -> String {
    let parts = program_parts(program);
    let Some(first) = parts.first() else { return String::new() };
    let path = Path::new(first);
    let name = if first.ends_with(".app") || first.to_ascii_lowercase().ends_with(".exe") { path.file_stem() } else { path.file_name() };
    name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| first.clone())
}

// ------------------------------------------------------------ the system's choice

/// The system's default app for a type, looked up in the background. `None` while
/// that first lookup runs; inner `None` when the system has none or will not say.
pub fn system_app(ctx: &egui::Context, ext: &str) -> Option<Option<String>> {
    lookup(ctx, ext).map(|app| app.map(|(name, _)| name))
}

/// The system's default web browser, looked up in the background like `system_app`:
/// its name and the program that starts it, as `open_url` takes it (empty when unknown).
pub fn system_browser(ctx: &egui::Context) -> Option<Option<(String, String)>> {
    lookup(ctx, WEB)
}

/// The key `lookup` asks the default web browser by (no file type looks like it).
const WEB: &str = "//web";

fn lookup(ctx: &egui::Context, key: &str) -> Option<Option<(String, String)>> {
    /// How long an answer is shown before it is checked again (it can change in the system's settings).
    const FRESH: Duration = Duration::from_secs(30);
    type App = Option<(String, String)>;
    struct Lookups {
        known: HashMap<String, (Instant, App)>,
        pending: HashSet<String>,
        tx: Sender<String>,
    }
    static LOOKUPS: OnceLock<Mutex<Lookups>> = OnceLock::new();
    let lookups = LOOKUPS.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("default-apps".into()).spawn(move || {
            while let Ok(key) = rx.recv() {
                let app = if key == WEB { default_browser() } else { system_app_name(&key).map(|name| (name, String::new())) };
                if let Some(Ok(mut l)) = LOOKUPS.get().map(Mutex::lock) {
                    l.pending.remove(&key);
                    l.known.insert(key, (Instant::now(), app));
                }
                ctx.request_repaint();
            }
        });
        Mutex::new(Lookups { known: HashMap::new(), pending: HashSet::new(), tx })
    });
    let mut l = lookups.lock().ok()?;
    let answer = l.known.get(key).cloned();
    if answer.as_ref().is_none_or(|(at, _)| at.elapsed() > FRESH) && l.pending.insert(key.to_string()) {
        let _ = l.tx.send(key.to_string());
    }
    answer.map(|(_, app)| app)
}

fn system_app_name(ext: &str) -> Option<String> {
    if cfg!(target_os = "macos") {
        macos_app(ext)
    } else if cfg!(windows) {
        windows_app(ext)
    } else {
        linux_app(ext)
    }
}

/// The system's default web browser (the one that opens https links, which can differ
/// from the one for `.html` files): its name and program, the program empty when it is
/// not known. Asks the system right away.
pub fn default_browser() -> Option<(String, String)> {
    if cfg!(target_os = "macos") {
        let app = macos_app_path("https://example.com", false)?;
        let name = Path::new(&app).file_stem()?.to_string_lossy().into_owned();
        Some((name, app))
    } else if cfg!(windows) {
        windows_browser()
    } else {
        linux_browser()
    }
}

#[cfg(target_os = "macos")]
fn macos_app(ext: &str) -> Option<String> {
    // Launch Services answers for a file, so ask about an empty one of this type.
    let dir = std::env::temp_dir().join(format!("matrix_finder-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let probe = dir.join(format!("probe.{ext}"));
    std::fs::write(&probe, b"").ok()?;
    let app = macos_app_path(&probe.to_string_lossy(), true);
    let _ = std::fs::remove_file(&probe);
    let _ = std::fs::remove_dir(&dir);
    Path::new(&app?).file_stem().map(|s| s.to_string_lossy().into_owned())
}

/// The path of the app macOS opens `target` with: a file's path, or a link.
#[cfg(target_os = "macos")]
fn macos_app_path(target: &str, is_file: bool) -> Option<String> {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use std::ffi::{c_char, CStr, CString};
    let c_target = CString::new(target.as_bytes()).ok()?;
    // SAFETY: plain Foundation/AppKit calls; every returned pointer is checked before use,
    // and the strings stay valid inside the pool.
    objc2::rc::autoreleasepool(|_| unsafe {
        let ns_target: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c_target.as_ptr()];
        if ns_target.is_null() {
            return None;
        }
        let url: *mut AnyObject =
            if is_file { msg_send![class!(NSURL), fileURLWithPath: ns_target] } else { msg_send![class!(NSURL), URLWithString: ns_target] };
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if url.is_null() || workspace.is_null() {
            return None;
        }
        let app_url: *mut AnyObject = msg_send![workspace, URLForApplicationToOpenURL: url];
        if app_url.is_null() {
            return None;
        }
        let app_path: *mut AnyObject = msg_send![app_url, path];
        if app_path.is_null() {
            return None;
        }
        let bytes: *const c_char = msg_send![app_path, UTF8String];
        (!bytes.is_null()).then(|| CStr::from_ptr(bytes).to_string_lossy().into_owned())
    })
}

#[cfg(not(target_os = "macos"))]
fn macos_app(_ext: &str) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
fn macos_app_path(_target: &str, _is_file: bool) -> Option<String> {
    None
}

/// Run a helper program quietly and return what it printed.
fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new(program);
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = c.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn windows_app(ext: &str) -> Option<String> {
    // The user's choice, then the machine's association.
    let choice = format!("HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.{ext}\\UserChoice");
    let prog_id = output_of("reg", &["query", &choice, "/v", "ProgId"])
        .and_then(|o| reg_value(&o))
        .or_else(|| output_of("reg", &["query", &format!("HKCR\\.{ext}"), "/ve"]).and_then(|o| reg_value(&o)))?;
    let command = output_of("reg", &["query", &format!("HKCR\\{prog_id}\\shell\\open\\command"), "/ve"]).and_then(|o| reg_value(&o));
    Some(command.and_then(|c| exe_stem(&c)).unwrap_or(prog_id))
}

/// The value in `reg query` output: `    ProgId    REG_SZ    AcroExch.Document`.
fn reg_value(output: &str) -> Option<String> {
    output.lines().find_map(|l| {
        let (_, rest) = l.split_once("REG_")?;
        let (_, value) = rest.split_once(char::is_whitespace)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// The program in a registry command: `"C:\Apps\foo.exe" "%1"` gives `C:\Apps\foo.exe`.
fn command_exe(command: &str) -> Option<&str> {
    let command = command.trim();
    match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next(),
        None => command.split_whitespace().next(),
    }
    .filter(|p| !p.is_empty())
}

/// The program's name in a registry command: `"C:\Apps\foo.exe" "%1"` gives `foo`.
fn exe_stem(command: &str) -> Option<String> {
    let file = command_exe(command)?.rsplit(['\\', '/']).next()?;
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    (!stem.is_empty()).then(|| stem.to_string())
}

/// The browser Windows opens https links with, from the user's choice for them.
fn windows_browser() -> Option<(String, String)> {
    let choice = "HKCU\\Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\https\\UserChoice";
    let prog_id = output_of("reg", &["query", choice, "/v", "ProgId"]).and_then(|o| reg_value(&o))?;
    let command = output_of("reg", &["query", &format!("HKCR\\{prog_id}\\shell\\open\\command"), "/ve"]).and_then(|o| reg_value(&o));
    let Some(command) = command else { return Some((prog_id, String::new())) };
    let program = command_exe(&command).map(|exe| format!("\"{exe}\"")).unwrap_or_default();
    Some((exe_stem(&command).unwrap_or(prog_id), program))
}

/// The browser `xdg-open` opens https links with: its `.desktop` file's name and command.
fn linux_browser() -> Option<(String, String)> {
    let desktop = output_of("xdg-settings", &["get", "default-web-browser"])
        .filter(|d| d.trim().ends_with(".desktop"))
        .or_else(|| output_of("xdg-mime", &["query", "default", "x-scheme-handler/https"]))?;
    let desktop = desktop.trim();
    if desktop.is_empty() {
        return None;
    }
    let file = xdg_data_dirs().iter().find_map(|d| std::fs::read_to_string(d.join("applications").join(desktop)).ok());
    let name = file.as_deref().and_then(desktop_name).unwrap_or_else(|| desktop.trim_end_matches(".desktop").to_string());
    Some((name, file.as_deref().and_then(desktop_command).unwrap_or_default()))
}

fn linux_app(ext: &str) -> Option<String> {
    let dirs = xdg_data_dirs();
    let mime = dirs.iter().find_map(|d| std::fs::read_to_string(d.join("mime/globs2")).ok().and_then(|g| mime_of(&g, ext)))?;
    let desktop = output_of("xdg-mime", &["query", "default", &mime])?;
    let desktop = desktop.trim();
    if desktop.is_empty() {
        return None;
    }
    let name = dirs.iter().find_map(|d| std::fs::read_to_string(d.join("applications").join(desktop)).ok().and_then(|f| desktop_name(&f)));
    Some(name.unwrap_or_else(|| desktop.trim_end_matches(".desktop").to_string()))
}

fn xdg_data_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec![];
    if let Some(home) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| dirs::home_dir().map(|h| h.join(".local/share"))) {
        dirs.push(home);
    }
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.extend(system.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs
}

/// The MIME type of an extension in a `globs2` file (`50:application/pdf:*.pdf`, heaviest first).
fn mime_of(globs2: &str, ext: &str) -> Option<String> {
    let glob = format!("*.{ext}");
    globs2.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let mut parts = l.split(':');
        let (_weight, mime, pattern) = (parts.next()?, parts.next()?, parts.next()?);
        pattern.eq_ignore_ascii_case(&glob).then(|| mime.to_string())
    })
}

/// A key of a `.desktop` file's main section (`Name`, `Exec`).
fn desktop_key<'a>(file: &'a str, key: &str) -> Option<&'a str> {
    file.lines()
        .skip_while(|l| l.trim() != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('='))
        .map(str::trim)
}

/// The `Name=` of a `.desktop` file's main section.
fn desktop_name(file: &str) -> Option<String> {
    desktop_key(file, "Name").map(str::to_string)
}

/// The command a `.desktop` file starts its app with, as a program setting: without
/// the `%U`-like places for files and links, nor an `env VAR=…` in front.
fn desktop_command(file: &str) -> Option<String> {
    let words = shell_split(desktop_key(file, "Exec")?);
    let mut words = words.into_iter().peekable();
    if words.peek().is_some_and(|w| w == "env") {
        words.next();
        while words.next_if(|w| !w.starts_with('-') && w.contains('=')).is_some() {}
    }
    let words: Vec<String> = words
        .filter(|w| !(w.len() == 2 && w.starts_with('%')) && !w.starts_with("@@"))
        .map(|w| match (w.contains(char::is_whitespace) || w.contains(['"', '\'']), w.contains('\'')) {
            (false, _) => w,
            (true, false) => format!("'{w}'"),
            (true, true) => format!("\"{w}\""),
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_paths_with_spaces_are_one_program() {
        // As the browser list keeps them, and older settings saved them.
        assert_eq!(program_parts("/Applications/Google Chrome.app"), ["/Applications/Google Chrome.app"]);
        assert_eq!(program_name("/Applications/Google Chrome.app"), "Google Chrome");
        assert_eq!(program_parts("\"/Applications/Brave Browser.app\""), ["/Applications/Brave Browser.app"]);
        assert_eq!(program_parts(" firefox --new-window "), ["firefox", "--new-window"]);
        assert_eq!(program_parts("code -n"), ["code", "-n"]);
    }

    #[test]
    fn file_types() {
        assert_eq!(normalize_ext(" *.PDF "), "pdf");
        assert_eq!(normalize_ext(".Tar.GZ"), "tar.gz");
        assert_eq!(type_of("Report.final.PDF").as_deref(), Some("pdf"));
        assert_eq!(type_of("Makefile"), None);
        assert_eq!(type_of(".zshrc"), None, "a hidden file has no extension");
        assert_eq!(type_of(".config.json").as_deref(), Some("json"));
    }

    #[test]
    fn chosen_apps_win_by_longest_extension() {
        let apps: BTreeMap<String, String> =
            [("gz".to_string(), "gunzip-app".to_string()), ("tar.gz".to_string(), "tar-app".to_string()), ("pdf".to_string(), "reader".to_string())].into();
        assert_eq!(program_for(&apps, "a.tar.gz"), Some("tar-app"));
        assert_eq!(program_for(&apps, "notes.GZ"), Some("gunzip-app"));
        assert_eq!(program_for(&apps, "x.y.PDF"), Some("reader"));
        assert_eq!(program_for(&apps, "photo.jpg"), None);
        assert_eq!(program_for(&apps, "pdf"), None, "a file called pdf is not of type pdf");
    }

    #[test]
    fn missing_programs() {
        assert!(program_missing("/no/such/program --flag"));
        assert!(program_missing("no-such-program-123"));
        assert!(!program_missing(""));
        if cfg!(unix) {
            assert!(!program_missing("sh -c true"));
            assert!(!program_missing("\"/bin/sh\""));
        }
    }

    #[test]
    fn system_answers_are_parsed() {
        let globs = "# comment\n80:application/x-foo:*.foo\n50:application/pdf:*.pdf\n10:text/plain:*.PDF\n";
        assert_eq!(mime_of(globs, "pdf").as_deref(), Some("application/pdf"));
        assert_eq!(mime_of(globs, "nope"), None);
        let desktop = "[Other]\nName=Wrong\n[Desktop Entry]\nType=Application\nName=Evince\nName[vi]=Khac\n[Desktop Action x]\nName=Later\n";
        assert_eq!(desktop_name(desktop).as_deref(), Some("Evince"));
        assert_eq!(reg_value("\r\nHKEY_CURRENT_USER\\x\r\n    ProgId    REG_SZ    MSEdgePDF\r\n\r\n").as_deref(), Some("MSEdgePDF"));
        assert_eq!(reg_value("HKEY\\x\r\n"), None);
        assert_eq!(exe_stem("\"C:\\Program Files\\Foo Bar\\foo.exe\" \"%1\"").as_deref(), Some("foo"));
        assert_eq!(exe_stem("C:\\Windows\\notepad.exe %1").as_deref(), Some("notepad"));
    }

    #[test]
    fn browsers_are_started_by_their_desktop_files_command() {
        let entry = |exec: &str| format!("[Desktop Entry]\nName=Google Chrome\nExec={exec}\n[Desktop Action new-window]\nExec=/usr/bin/other --new-window\n");
        let cmd = |exec: &str| desktop_command(&entry(exec));
        assert_eq!(cmd("/usr/bin/google-chrome-stable %U").as_deref(), Some("/usr/bin/google-chrome-stable"));
        assert_eq!(cmd("env BAMF_DESKTOP_FILE_HINT=/x/chromium.desktop /snap/bin/chromium %U").as_deref(), Some("/snap/bin/chromium"));
        assert_eq!(cmd("firefox --name=x %u").as_deref(), Some("firefox --name=x"));
        assert_eq!(
            cmd("/usr/bin/flatpak run --branch=stable --command=brave com.brave.Browser @@u %U @@").as_deref(),
            Some("/usr/bin/flatpak run --branch=stable --command=brave com.brave.Browser")
        );
        assert_eq!(cmd("\"/opt/My Browser/browser\" %U").as_deref(), Some("'/opt/My Browser/browser'"));
        assert_eq!(program_parts(&cmd("\"/opt/My Browser/browser\" %U").unwrap()), ["/opt/My Browser/browser"]);
        assert_eq!(cmd(" %U"), None);
        assert_eq!(desktop_command("[Desktop Entry]\nName=x\n"), None);
        // What the profiles are found by: Chrome's own program.
        assert_eq!(program_name(&cmd("/usr/bin/google-chrome-stable %U").unwrap()), "google-chrome-stable");
        assert_eq!(
            command_exe("\"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\" --single-argument %1"),
            Some("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reports_its_default_app() {
        let app = macos_app("txt").expect("macOS has an app for text files");
        assert!(!app.is_empty() && !app.ends_with(".app"), "{app}");
        assert_eq!(macos_app("zzqqxx-no-such-type"), None);
        let (name, app) = default_browser().expect("macOS has a browser");
        assert!(app.ends_with(".app") && !name.is_empty(), "{name}: {app}");
    }
}
