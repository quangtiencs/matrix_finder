//! Server connections (FTP, SFTP) and drives: connecting, disconnecting, ejecting.
use super::*;

impl App {
    pub(super) fn open_connect_url(&mut self, url: &str) {
        let Some(u) = parse_server_url(url) else {
            if url.starts_with("sftp://") || url.starts_with("ftp://") {
                self.toast(format!("{}: {url}", t("Not a server address")), true);
            }
            return;
        };
        let ServerUrl { protocol: proto, user, password, host, port, path } = u;
        // Reuse a saved profile (key file) and this session's password when one matches.
        let profile = self
            .cfg
            .connections
            .iter()
            .find(|c| c.protocol == proto && c.host == host && c.port == port && c.user == user)
            .cloned()
            .unwrap_or(ConnectionProfile { name: format!("{user}@{host}"), protocol: proto, host, port, user, ..Default::default() });
        let mut profile = remote::with_known_password(profile);
        // A password in the link is used for this connection only (never saved).
        if let Some(p) = password {
            profile.password = p;
        }
        profile.initial_path = path;
        self.show_dialog(Dialog::Connect { profile, save: false }, true);
    }

    pub(super) fn open_connect_dialog(&mut self, profile: Option<ConnectionProfile>) {
        self.show_dialog(Dialog::Connect { profile: profile.unwrap_or_default(), save: true }, true);
    }

    /// Connect with `profile`, saved first when `save` (never with its password).
    pub(super) fn start_connect(&mut self, profile: ConnectionProfile, save: bool) {
        if save {
            let mut stored = profile.clone();
            stored.password.clear();
            if stored.name.trim().is_empty() {
                stored.name = format!("{}@{}", stored.user, stored.host);
            }
            let same_server = |c: &ConnectionProfile| c.protocol == stored.protocol && c.host == stored.host && c.port == stored.port && c.user == stored.user;
            match self.cfg.connections.iter().position(|c| c.name == stored.name) {
                // The saved one, connected to again (its key file or folder may have changed).
                Some(i) if same_server(&self.cfg.connections[i]) => self.cfg.connections[i] = stored,
                // Another server under that name: both are kept, the new one numbered (it
                // replaced the other one, host, user and key file, without a word).
                Some(_) => {
                    let base = stored.name.clone();
                    stored.name = (2..).map(|n| format!("{base} ({n})")).find(|n| !self.cfg.connections.iter().any(|c| &c.name == n)).unwrap_or(base);
                    self.cfg.connections.push(stored);
                }
                None => self.cfg.connections.push(stored),
            }
            self.save_cfg();
        }
        self.spawn_connect(profile, save, None);
    }

    /// Connect in the background. `trusted_key` is a host key fingerprint the user accepted.
    pub(super) fn spawn_connect(&mut self, profile: ConnectionProfile, save: bool, trusted_key: Option<String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = profile.clone();
        std::thread::spawn(move || {
            let r = remote::connect(&p, trusted_key.as_deref()).map(|mut fs| {
                let home = if p.initial_path.is_empty() { fs.home() } else { p.initial_path.clone() };
                (fs, home)
            });
            let _ = tx.send(r);
        });
        self.connecting = Some((profile, save, rx));
    }

    pub(super) fn poll_connect(&mut self) {
        // Not while a dialog is open: it would lose the folder it acts on, or be replaced.
        if self.dialog.is_some() {
            return;
        }
        let Some((profile, _, rx)) = &self.connecting else { return };
        let Ok(r) = rx.try_recv() else { return };
        let profile = profile.clone();
        self.connecting = None;
        match r {
            Ok((fs, home)) => {
                remote::remember_password(&profile);
                let id = self.next_remote;
                self.next_remote += 1;
                let label = format!("{}://{}@{}:{}", profile.protocol.scheme(), profile.user, profile.host, profile.port);
                self.remotes.insert(id, (label.clone(), Arc::new(Mutex::new(fs))));
                self.toast(format!("{} {label}", t("Connected to")), false);
                let home = if home.is_empty() { "/".to_string() } else { home };
                self.navigate_active(Location::Remote { id, path: home });
            }
            Err(remote::ConnectError::UnknownHostKey { fingerprint }) => {
                self.show_dialog(Dialog::TrustHostKey { profile, fingerprint }, false);
            }
            Err(remote::ConnectError::Other(e)) => {
                self.toast(format!("{}: {e}", t("Connection failed")), true);
                self.show_dialog(Dialog::Connect { profile, save: false }, false);
            }
        }
    }

    pub(super) fn disconnect(&mut self, id: u64) {
        self.remotes.remove(&id);
        let home = Location::Local(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")));
        let c = lc!(self);
        for p in all_panes!(self) {
            if matches!(p.tab().loc, Location::Remote { id: rid, .. } if rid == id) {
                p.tab_mut().navigate(home.clone(), &c);
            }
        }
    }

    /// A saved connection: straight away with a key file or this session's password,
    /// otherwise the dialog asks for the password (or leaves it to the SSH agent).
    pub(super) fn connect_saved(&mut self, c: ConnectionProfile) {
        let c = remote::with_known_password(c);
        if c.password.is_empty() && c.key_file.is_empty() {
            self.open_connect_dialog(Some(c));
        } else {
            self.start_connect(c, false);
        }
    }

    /// Ejects a drive in the background. Refused while a transfer uses it; previews of
    /// its files are closed first, and windows showing it go home once it is gone.
    pub(super) fn eject_drive(&mut self, d: crate::files::drives::Drive) {
        let mount = d.mount.clone();
        if !d.ejectable || self.ejecting.iter().any(|e| e.0 == mount) {
            return;
        }
        let name = d.name.clone();
        if self.jobs.iter().any(|j| j.paths.iter().any(|p| crate::files::drives::on_drive(p, &mount))) {
            self.toast(format!("{} {name}: {}", t("Could not eject"), t("A task is using this drive. Wait for it to finish, or cancel it.")), true);
            return;
        }
        let hashing = all_panes!(self).any(|p| p.tab().checksum.as_ref().is_some_and(|c| c.reads_under(&mount)));
        if hashing {
            self.toast(
                format!("{} {name}: {}", t("Could not eject"), t("A Checksum tab is reading files on this drive. Wait for it to finish, or close the tab.")),
                true,
            );
            return;
        }
        // Let go of what this app reads there.
        let shown = mount.to_string_lossy().to_string();
        if self.quick.as_ref().is_some_and(|q| q.key.contains(&shown)) {
            self.quick = None;
        }
        if self.viewer.as_ref().is_some_and(|q| q.key.contains(&shown)) {
            self.viewer = None;
        }
        for p in all_panes!(self) {
            let tab = p.tab_mut();
            if local_file_of(&tab.loc).is_some_and(|p| crate::files::drives::on_drive(&p, &mount)) {
                tab.dir_sizes = None;
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::files::drives::eject(&d));
        });
        self.ejecting.push((mount, name, rx));
    }

    /// Windows showing the drive at `mount` go to the home folder; with `only_gone`, only
    /// those whose folder no longer exists (the drive went away by itself).
    fn leave_drive(&mut self, mount: &Path, only_gone: bool) {
        let home = Location::Local(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")));
        let lc = lc!(self);
        for p in all_panes!(self) {
            let tab = p.tab_mut();
            if !tab.is_files() {
                continue;
            }
            let Some(path) = local_file_of(&tab.loc) else { continue };
            if crate::files::drives::on_drive(&path, mount) && (!only_gone || !path.exists()) {
                tab.navigate(home.clone(), &lc);
            }
        }
    }

    /// New drive lists from the watcher, and ejects that finished.
    pub(super) fn poll_drives(&mut self, ctx: &egui::Context) {
        if let Some(new) = self.drive_watch.poll() {
            let gone = crate::files::drives::removed(&self.drives, &new);
            self.drives = new;
            for mount in gone {
                self.leave_drive(&mount, true);
            }
        }
        if self.ejecting.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(100));
        let mut done = Vec::new();
        self.ejecting.retain(|(mount, name, rx)| match rx.try_recv() {
            Ok(r) => {
                done.push((mount.clone(), name.clone(), r));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                done.push((mount.clone(), name.clone(), Err(t("The drive could not be ejected."))));
                false
            }
        });
        for (mount, name, result) in done {
            match result {
                Ok(()) => {
                    self.drives.retain(|d| d.mount != mount);
                    self.leave_drive(&mount, false);
                    self.toast(format!("{}: {name}", t("Ejected")), false);
                }
                Err(e) => self.toast(format!("{} {name}: {e}", t("Could not eject")), true),
            }
            self.drive_watch.refresh();
        }
    }
}

/// A server link taken apart.
#[derive(Debug, PartialEq)]
struct ServerUrl {
    protocol: Protocol,
    user: String,
    password: Option<String>,
    host: String,
    port: u16,
    path: String,
}

/// `sftp://user:password@host:port/path` or `ftp://…`, with `%XX` escapes decoded and an
/// IPv6 host in brackets (`[::1]:2222`). None when it is not one (a port that is not a
/// number is refused, not replaced by the usual one).
fn parse_server_url(url: &str) -> Option<ServerUrl> {
    let decode = |s: &str| String::from_utf8_lossy(&crate::util::percent_decode(s.as_bytes())).into_owned();
    let (protocol, rest) = if let Some(r) = url.strip_prefix("sftp://") {
        (Protocol::Sftp, r)
    } else if let Some(r) = url.strip_prefix("ftp://") {
        (Protocol::Ftp, r)
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], decode(&rest[i..])),
        None => (rest, String::new()),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let (user, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((name, pass)) => (decode(name), Some(decode(pass))),
            None => (decode(u), None),
        },
        None => (String::new(), None),
    };
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        (h.to_string(), after.strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (hostport.to_string(), None),
        }
    };
    let port = match port {
        None | Some("") => protocol.default_port(),
        Some(p) => p.parse().ok().filter(|&p: &u16| p > 0)?,
    };
    (!host.is_empty()).then_some(ServerUrl { protocol, user, password, host, port, path })
}

#[cfg(test)]
mod url_tests {
    use super::*;

    #[test]
    fn server_links() {
        let u = parse_server_url("sftp://me:s%40cret@example.com:2222/My%20Docs").unwrap();
        assert_eq!((u.user.as_str(), u.password.as_deref(), u.host.as_str(), u.port, u.path.as_str()), ("me", Some("s@cret"), "example.com", 2222, "/My Docs"));
        let u = parse_server_url("sftp://[::1]:22/").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 22));
        let u = parse_server_url("ftp://[fe80::1]").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.protocol), ("fe80::1", 21, Protocol::Ftp));
        assert_eq!(parse_server_url("sftp://host:abc/").map(|u| u.port), None, "a bad port is refused");
        assert!(parse_server_url("sftp:///x").is_none());
        assert!(parse_server_url("https://x").is_none());
    }
}
