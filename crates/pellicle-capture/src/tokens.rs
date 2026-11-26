//! Portal restore tokens: remembered screen-sharing permission.
//!
//! A token lets the next session skip the picker. Tokens are single-use (a
//! successful start returns a replacement), issued per desktop's portal
//! backend, and bound to the calling app's identity, so the directory always
//! comes from the app. Files are private (0600 in a 0700 directory), bounded
//! (4 KiB), written atomically, and symlinks are refused.

use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// One token file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenFile {
    path: PathBuf,
}

/// A directory of per-compositor token files.
///
/// File names: `portal-token` for KWin and unknown desktops (the name
/// Nanoleaf has always used), `portal-token-<name>` otherwise, where `<name>`
/// is the quirk table's `token_name` (e.g. `portal-token-hyprland`). Keeping
/// them apart means alternating Plasma and Hyprland logins never discard each
/// other's permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenStore {
    dir: PathBuf,
}

impl TokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$XDG_CONFIG_HOME/<app_dir>` (or `~/.config/<app_dir>`).
    pub fn in_config_dir(app_dir: &str) -> Result<Self> {
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .context("No config directory")?;
        Ok(Self::new(root.join(app_dir)))
    }

    /// The token file for a compositor's `token_name` (from the quirks).
    pub fn file(&self, token_name: &str) -> TokenFile {
        let name = match token_name {
            "" | "kwin" | "default" => "portal-token".to_owned(),
            other => format!("portal-token-{other}"),
        };
        TokenFile {
            path: self.dir.join(name),
        }
    }
}

impl TokenFile {
    /// A token file at an exact path (an app with its own naming).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<String>> {
        let fd = match rustix::fs::open(
            &self.path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let file = File::from(fd);
        ensure!(file.metadata()?.is_file(), "Invalid portal token storage");
        let mut value = String::new();
        file.take(4097).read_to_string(&mut value)?;
        ensure!(
            !value.is_empty() && value.len() <= 4096 && value.trim() == value,
            "Invalid portal token"
        );
        Ok(Some(value))
    }

    pub fn save(&self, value: &str) -> Result<()> {
        ensure!(
            !value.is_empty() && value.len() <= 4096 && value.trim() == value,
            "Invalid returned portal token"
        );
        let dir = self.path.parent().context("Invalid token path")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        ensure!(
            !std::fs::symlink_metadata(dir)?.file_type().is_symlink(),
            "Token directory is a symlink"
        );
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "Token path is not a regular file"
            );
        }
        let temp = dir.join(format!(".portal-token-{}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let result = (|| -> Result<()> {
            file.write_all(value.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)?;
            File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result
    }

    pub fn invalidate(&self) -> Result<()> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(m) => {
                ensure!(
                    m.is_file() && !m.file_type().is_symlink(),
                    "Invalid token path"
                );
                std::fs::remove_file(&self.path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn plasma_keeps_its_token_and_hyprland_has_its_own() {
        let store = TokenStore::new("/x");
        assert_eq!(store.file("kwin").path(), Path::new("/x/portal-token"));
        assert_eq!(store.file("default").path(), Path::new("/x/portal-token"));
        assert_eq!(
            store.file("hyprland").path(),
            Path::new("/x/portal-token-hyprland")
        );
    }

    #[test]
    fn private_bounded_separate_token_store() {
        let dir = std::env::temp_dir().join(format!("pellicle-tokens-{}", std::process::id()));
        let token = TokenFile::at(dir.join("native/portal-token"));
        assert!(token.load().unwrap().is_none());
        token.save("test-permission-one").unwrap();
        assert_eq!(
            token.load().unwrap().as_deref(),
            Some("test-permission-one")
        );
        assert_eq!(
            std::fs::metadata(token.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        token.save("test-permission-two").unwrap();
        assert_eq!(
            token.load().unwrap().as_deref(),
            Some("test-permission-two")
        );
        assert!(token.save(&"a".repeat(4097)).is_err());
        token.invalidate().unwrap();
        assert!(token.load().unwrap().is_none());
        symlink("missing", token.path()).unwrap();
        assert!(token.load().is_err());
        assert!(token.save("test").is_err());
        assert!(token.invalidate().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
