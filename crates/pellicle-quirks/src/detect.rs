//! Which compositor and GPU this process is running with.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A compositor family pellicle knows by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Family {
    Hyprland,
    KWin,
    /// Anything else, by its `XDG_CURRENT_DESKTOP` name (or empty).
    Other(String),
}

impl Family {
    /// The name used in quirk files: `hyprland`, `kwin` or the desktop name
    /// in lower case.
    pub fn key(&self) -> String {
        match self {
            Family::Hyprland => "hyprland".into(),
            Family::KWin => "kwin".into(),
            Family::Other(name) => name.to_ascii_lowercase(),
        }
    }
}

/// The running compositor and its version string, as it reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compositor {
    pub family: Family,
    pub version: Option<String>,
}

/// What the quirk table is matched against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct System {
    pub compositor: Compositor,
    /// `nvidia`, `amd`, `intel` or another PCI vendor id, for the GPU that
    /// imports frames.
    pub gpu_vendor: Option<String>,
}

impl System {
    /// Detect the compositor (see [`compositor`]); the GPU is left unknown.
    pub fn detect() -> Self {
        Self {
            compositor: compositor(),
            gpu_vendor: None,
        }
    }

    /// Same, with the vendor of the GPU behind `render_node`
    /// (e.g. `/dev/dri/renderD128`).
    pub fn with_render_node(mut self, render_node: &Path) -> Self {
        self.gpu_vendor = gpu_vendor(render_node);
        self
    }
}

/// Detect the compositor this process belongs to.
///
/// A live Hyprland instance (its IPC socket answers) wins over a KWin bus
/// name: a nested or virtual `kwin_wayland` started inside Hyprland can own
/// `org.kde.KWin` on the same session bus. A stale
/// `HYPRLAND_INSTANCE_SIGNATURE` without a live socket never selects
/// Hyprland. KWin is identified by its bus name and asked for its version.
pub fn compositor() -> Compositor {
    if let Some(version) = hyprland_version() {
        return Compositor {
            family: Family::Hyprland,
            version: Some(version),
        };
    }
    #[cfg(feature = "dbus")]
    if let Some(version) = kwin_version() {
        return Compositor {
            family: Family::KWin,
            version,
        };
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let family = if desktop
        .split(':')
        .any(|n| n.eq_ignore_ascii_case("Hyprland"))
    {
        // Named, but its socket did not answer: unverified, version unknown.
        Family::Hyprland
    } else if desktop.split(':').any(|n| n.eq_ignore_ascii_case("KDE")) {
        Family::KWin
    } else {
        Family::Other(desktop.split(':').next().unwrap_or_default().to_owned())
    };
    Compositor {
        family,
        version: None,
    }
}

fn hyprland_socket() -> Option<PathBuf> {
    let signature = PathBuf::from(std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?);
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    // A signature is one path component; never follow a crafted path.
    let mut components = signature.components();
    if !matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) {
        return None;
    }
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(signature)
            .join(".socket.sock"),
    )
}

/// The running Hyprland version, if this process belongs to a live instance.
pub fn hyprland_version() -> Option<String> {
    let mut stream = UnixStream::connect(hyprland_socket()?).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    stream.write_all(b"j/version").ok()?;
    let mut reply = String::new();
    stream.take(65_536).read_to_string(&mut reply).ok()?;
    parse_hyprland_version(&reply)
}

fn parse_hyprland_version(reply: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(reply).ok()?;
    value["version"]
        .as_str()
        .or_else(|| value["tag"].as_str())
        .map(str::to_owned)
}

/// `Some(version)` when KWin owns `org.kde.KWin` on the session bus
/// (`Some(None)`: running, version unreadable); `None` when it doesn't or the
/// bus can't be reached.
#[cfg(feature = "dbus")]
fn kwin_version() -> Option<Option<String>> {
    let connection = zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let bus = zbus::blocking::fdo::DBusProxy::new(&connection).ok()?;
    let name = zbus::names::BusName::try_from("org.kde.KWin").ok()?;
    if !bus.name_has_owner(name).ok()? {
        return None;
    }
    let version = (|| {
        let kwin = zbus::blocking::Proxy::new(&connection, "org.kde.KWin", "/KWin", "org.kde.KWin")
            .ok()?;
        let info: String = kwin.call("supportInformation", &()).ok()?;
        info.lines()
            .find_map(|l| l.strip_prefix("KWin version: "))
            .map(str::to_owned)
    })();
    Some(version)
}

/// The PCI vendor of a DRM device node, by name for the common ones.
pub fn gpu_vendor(render_node: &Path) -> Option<String> {
    let name = render_node.file_name()?;
    let id = std::fs::read_to_string(Path::new("/sys/class/drm").join(name).join("device/vendor"))
        .ok()?;
    Some(
        match id.trim() {
            "0x10de" => "nvidia",
            "0x1002" => "amd",
            "0x8086" => "intel",
            other => other,
        }
        .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_reply_is_parsed_from_ipc_json() {
        assert_eq!(
            parse_hyprland_version(r#"{"branch":"v0.57.2","version":"0.57.2","tag":"v0.57.2"}"#)
                .as_deref(),
            Some("0.57.2")
        );
        assert_eq!(
            parse_hyprland_version(r#"{"tag":"v0.57.1"}"#).as_deref(),
            Some("v0.57.1")
        );
        assert_eq!(parse_hyprland_version("unknown request"), None);
        assert_eq!(parse_hyprland_version(r#"{"version":57}"#), None);
    }

    #[test]
    fn family_keys() {
        assert_eq!(Family::Hyprland.key(), "hyprland");
        assert_eq!(Family::KWin.key(), "kwin");
        assert_eq!(Family::Other("GNOME".into()).key(), "gnome");
    }
}
