//! Who may watch the screen through the broker.
//!
//! The portal asked the user about the broker, not about each app that later
//! connects. So the broker asks once per new app (by executable path, or by
//! Flatpak app id) and remembers the answer in
//! `$XDG_CONFIG_HOME/pellicle/broker-allowed`. Only processes of the same user
//! can connect at all (`SO_PEERCRED`, a 0700 socket directory).
//!
//! Sandboxed (Flatpak) apps are identified by app id, never by a path inside
//! their sandbox, so a sandbox can't pass itself off as an approved host app.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A connecting app, as the user is shown it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Identity {
    /// A host program.
    Exe(PathBuf),
    /// A Flatpak app.
    Flatpak(String),
}

impl Identity {
    /// Identify a process by pid.
    pub fn of_pid(pid: i32) -> Option<Self> {
        let root = PathBuf::from(format!("/proc/{pid}"));
        if let Ok(info) = std::fs::read_to_string(root.join("root/.flatpak-info")) {
            let id = info
                .lines()
                .skip_while(|l| l.trim() != "[Application]")
                .find_map(|l| l.strip_prefix("name="))
                .map(|s| s.trim().to_owned());
            return Some(Identity::Flatpak(id.unwrap_or_else(|| "unknown".into())));
        }
        std::fs::read_link(root.join("exe")).ok().map(Identity::Exe)
    }

    fn line(&self) -> String {
        match self {
            Identity::Exe(p) => p.display().to_string(),
            Identity::Flatpak(id) => format!("flatpak:{id}"),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        Some(match line.strip_prefix("flatpak:") {
            Some(id) => Identity::Flatpak(id.to_owned()),
            None => Identity::Exe(PathBuf::from(line)),
        })
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Identity::Exe(p) => write!(f, "{}", p.display()),
            Identity::Flatpak(id) => write!(f, "{id} (Flatpak)"),
        }
    }
}

/// The remembered approvals.
pub struct AllowList {
    path: PathBuf,
}

impl AllowList {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `$XDG_CONFIG_HOME/pellicle/broker-allowed`.
    pub fn user() -> Option<Self> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(Self::at(config.join("pellicle").join("broker-allowed")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entries(&self) -> Vec<Identity> {
        std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(Identity::parse)
            .collect()
    }

    pub fn allows(&self, who: &Identity) -> bool {
        self.entries().contains(who)
    }

    pub fn allow(&self, who: &Identity) -> std::io::Result<()> {
        if self.allows(who) {
            return Ok(());
        }
        let mut entries = self.entries();
        entries.push(who.clone());
        self.write(&entries)
    }

    pub fn revoke(&self, who: &Identity) -> std::io::Result<bool> {
        let entries = self.entries();
        let kept: Vec<_> = entries.iter().filter(|e| *e != who).cloned().collect();
        let removed = kept.len() != entries.len();
        if removed {
            self.write(&kept)?;
        }
        Ok(removed)
    }

    fn write(&self, entries: &[Identity]) -> std::io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let temp = self
            .path
            .with_extension(format!("tmp{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        writeln!(
            f,
            "# Apps allowed to watch the screen through pellicle's broker, one per line.\n# Remove a line (or run `pellicle-broker revoke`) to ask again."
        )?;
        for e in entries {
            writeln!(f, "{}", e.line())?;
        }
        f.sync_all()?;
        std::fs::rename(temp, &self.path)
    }
}

/// Ask the user on the desktop (a notification with Allow/Deny actions).
/// Blocks up to `timeout`; `Err` when no notification service can ask.
pub fn ask(app: &str, who: &Identity, timeout: Duration) -> Result<bool, String> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;
    let connection = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
    let proxy = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .map_err(|e| e.to_string())?;
    let mut actions = proxy
        .receive_signal("ActionInvoked")
        .map_err(|e| e.to_string())?;
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::U8(2));
    let id: u32 = proxy
        .call(
            "Notify",
            &(
                "pellicle",
                0u32,
                "video-display",
                format!("Let {app} see your screen?"),
                format!(
                    "{who} wants to use the screen capture pellicle is already sharing with other apps. Your choice is remembered."
                ),
                vec!["allow", "Allow", "deny", "Deny"],
                hints,
                (timeout.as_millis().min(i32::MAX as u128)) as i32,
            ),
        )
        .map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    let listener = std::thread::spawn(move || {
        for signal in actions.by_ref() {
            if let Ok((nid, key)) = signal.body().deserialize::<(u32, String)>()
                && nid == id
            {
                let _ = tx.send(key == "allow");
                return;
            }
        }
    });
    let answer = rx.recv_timeout(timeout).unwrap_or(false);
    let _ = proxy.call::<_, _, ()>("CloseNotification", &(id,));
    // Close this prompt's own bus connection: that ends the signal stream,
    // so the listener thread exits and nothing stays on the user's bus.
    drop(proxy);
    let _ = connection.close();
    let _ = listener.join();
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_list_round_trip() {
        let dir = std::env::temp_dir().join(format!("pellicle-consent-{}", std::process::id()));
        let list = AllowList::at(dir.join("broker-allowed"));
        let a = Identity::Exe("/usr/bin/clipfalld".into());
        let b = Identity::Flatpak("org.example.App".into());
        assert!(!list.allows(&a));
        list.allow(&a).unwrap();
        list.allow(&b).unwrap();
        list.allow(&a).unwrap();
        assert_eq!(list.entries(), vec![a.clone(), b.clone()]);
        assert!(list.revoke(&a).unwrap());
        assert!(!list.allows(&a) && list.allows(&b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flatpak_entries_never_match_host_paths() {
        assert_eq!(
            Identity::parse("flatpak:org.x.Y"),
            Some(Identity::Flatpak("org.x.Y".into()))
        );
        assert_ne!(
            Identity::parse("/app/bin/y"),
            Identity::parse("flatpak:/app/bin/y")
        );
        assert_eq!(Identity::parse("# comment"), None);
    }

    #[test]
    fn identifies_this_process() {
        let me = Identity::of_pid(std::process::id() as i32).unwrap();
        assert!(matches!(me, Identity::Exe(_)));
    }
}
