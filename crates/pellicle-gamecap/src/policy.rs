//! Which programs get recorded, shared by the layer (which declines to
//! load) and the recorder (which refuses the connection), so both agree.
//!
//! - Steam games: recorded unless switched off, or on the anti-cheat list
//!   (then only when the player turns that game on).
//! - Flatpak games: only ones the player enabled; anti-cheat ones also need
//!   turning on.
//! - Anything else: only programs on the allow list.
//! - `<ENV>_CAPTURE=1` in the environment always records (see [`crate::brand`]).
//!
//! The daemon writes the player's choices to a small text file the layer can
//! read without parsing the app's config (see [`Local`]).

use std::path::PathBuf;

use crate::anticheat;

/// The player's choices, as written for the layer: one `key value` per line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Local {
    /// Steam app ids switched off.
    pub off: Vec<u64>,
    /// Anti-cheat Steam games the player turned on anyway.
    pub force: Vec<u64>,
    /// Program names recorded although Steam didn't launch them.
    pub allow: Vec<String>,
    /// Flatpak app ids enabled.
    pub flatpak: Vec<String>,
    /// Anti-cheat Flatpak games turned on anyway.
    pub flatpak_force: Vec<String>,
}

impl Local {
    pub fn parse(text: &str) -> Self {
        let mut l = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.trim().split_once(' ') else {
                continue;
            };
            let v = v.trim();
            match k {
                "off" => l.off.extend(v.parse::<u64>().ok()),
                "force" => l.force.extend(v.parse::<u64>().ok()),
                "allow" if !v.is_empty() => l.allow.push(v.to_string()),
                "flatpak" if !v.is_empty() => l.flatpak.push(v.to_string()),
                "flatpak-force" if !v.is_empty() => l.flatpak_force.push(v.to_string()),
                _ => {}
            }
        }
        l
    }

    pub fn format(&self) -> String {
        let mut s = String::from("# Game capture choices for the capture layer and GL shim.\n");
        for v in &self.off {
            s += &format!("off {v}\n");
        }
        for v in &self.force {
            s += &format!("force {v}\n");
        }
        for v in &self.allow {
            s += &format!("allow {}\n", v.replace('\n', " "));
        }
        for v in &self.flatpak {
            s += &format!("flatpak {}\n", v.replace('\n', " "));
        }
        for v in &self.flatpak_force {
            s += &format!("flatpak-force {}\n", v.replace('\n', " "));
        }
        s
    }

    /// The choices visible to this process (host config, or inside a Flatpak
    /// the copy the app writes into its data folder).
    pub fn load() -> Self {
        policy_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| Self::parse(&t))
            .unwrap_or_default()
    }
}

/// Anti-cheat of a Steam game, if it's on the list: (game, anti-cheats).
pub fn steam_anticheat(app: u64) -> Option<(&'static str, &'static str)> {
    anticheat::STEAM
        .binary_search_by_key(&app, |e| e.0)
        .ok()
        .map(|i| (anticheat::STEAM[i].1, anticheat::STEAM[i].2))
}

/// Anti-cheat of a Flatpak game, if known: (game, anti-cheats).
pub fn flatpak_anticheat(id: &str) -> Option<(&'static str, &'static str)> {
    anticheat::FLATPAK
        .iter()
        .find(|e| e.0 == id)
        .map(|e| (e.1, e.2))
}

/// Who a process is, as far as capture cares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Who {
    /// `SteamAppId`, else `SteamGameId` (non-Steam shortcuts); 0 when not from Steam.
    pub steam_app_id: u64,
    /// `/proc/self/comm` (at most 15 bytes).
    pub exe: String,
    /// `FLATPAK_ID` inside a Flatpak sandbox.
    pub flatpak_id: String,
}

impl Who {
    pub fn current() -> Self {
        let num = |k: &str| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v != 0)
        };
        Self {
            steam_app_id: num("SteamAppId")
                .or_else(|| num("SteamGameId"))
                .unwrap_or(0),
            exe: std::fs::read_to_string("/proc/self/comm")
                .unwrap_or_default()
                .trim()
                .to_string(),
            flatpak_id: std::env::var("FLATPAK_ID").unwrap_or_default(),
        }
    }
}

/// Whether `<ENV>_CAPTURE=1` is set (record regardless).
pub fn forced_by_env() -> bool {
    crate::brand::flag("CAPTURE")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Record,
    Skip(String),
}

pub fn decide(who: &Who, local: &Local, forced: bool) -> Decision {
    if forced {
        return Decision::Record;
    }
    if who.steam_app_id != 0 {
        let id = who.steam_app_id;
        if local.off.contains(&id) {
            return Decision::Skip(format!("switched off (Steam app {id})"));
        }
        if let Some((game, ac)) = steam_anticheat(id)
            && !local.force.contains(&id)
        {
            return Decision::Skip(format!("{game} has anti-cheat ({ac})"));
        }
        return Decision::Record;
    }
    if !who.flatpak_id.is_empty() {
        let id = &who.flatpak_id;
        if !local.flatpak.contains(id) {
            return Decision::Skip(format!("Flatpak {id} isn't enabled"));
        }
        if let Some((game, ac)) = flatpak_anticheat(id)
            && !local.flatpak_force.contains(id)
        {
            return Decision::Skip(format!("{game} has anti-cheat ({ac})"));
        }
        return Decision::Record;
    }
    // comm is cut to 15 bytes, so a prefix match either way counts.
    let exe = who.exe.to_lowercase();
    let allowed = !exe.is_empty()
        && local
            .allow
            .iter()
            .map(|a| a.trim().to_lowercase())
            .any(|a| {
                !a.is_empty() && (exe.starts_with(&a) || (exe.len() >= 15 && a.starts_with(&exe)))
            });
    if allowed {
        Decision::Record
    } else {
        Decision::Skip(format!(
            "{} isn't a Steam game or on the allow list",
            who.exe
        ))
    }
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The app's folder for the layer: inside a Flatpak the game's own data
/// folder (`$XDG_DATA_HOME/<DIR>`, which the app reaches as
/// `~/.var/app/ID/data/<DIR>`); otherwise the app's config folder
/// (`$<ENV>_CONFIG_DIR`, else `$XDG_CONFIG_HOME/<DIR>`). Names from
/// [`crate::brand`].
fn dir() -> Option<PathBuf> {
    use crate::brand;
    if std::env::var_os("FLATPAK_ID").is_some() {
        return env_path("XDG_DATA_HOME").map(|d| d.join(brand::DIR));
    }
    brand::var_os("CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env_path("XDG_CONFIG_HOME").map(|d| d.join(brand::DIR)))
        .or_else(|| env_path("HOME").map(|h| h.join(".config").join(brand::DIR)))
}

/// Where the player's choices are written for the layer.
pub fn policy_path() -> Option<PathBuf> {
    dir().map(|d| d.join("game-capture"))
}

/// The app's folder inside a Flatpak game's data (host path).
pub fn flatpak_dir(app_id: &str) -> Option<PathBuf> {
    env_path("HOME").map(|h| {
        h.join(".var/app")
            .join(app_id)
            .join("data")
            .join(crate::brand::DIR)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(app: u64, exe: &str, flatpak: &str) -> Who {
        Who {
            steam_app_id: app,
            exe: exe.into(),
            flatpak_id: flatpak.into(),
        }
    }

    #[test]
    fn list_is_sorted_and_has_known_games() {
        assert!(
            anticheat::STEAM.windows(2).all(|w| w[0].0 < w[1].0),
            "STEAM must be sorted for binary search"
        );
        assert!(
            steam_anticheat(236390)
                .is_some_and(|(g, ac)| g == "War Thunder" && ac.contains("BattlEye"))
        );
        assert!(steam_anticheat(553850).is_some());
        assert!(steam_anticheat(2767030).is_some());
        assert!(steam_anticheat(1).is_none());
        assert!(flatpak_anticheat("org.vinegarhq.Sober").is_some());
    }

    #[test]
    fn decisions() {
        let l = Local {
            off: vec![1_091_500],
            force: vec![230_410],
            allow: vec!["mygame".into()],
            flatpak: vec!["org.vinegarhq.Sober".into(), "com.example.Game".into()],
            flatpak_force: vec![],
        };
        // Steam: plain games record; anti-cheat ones skip unless forced; off skips.
        assert_eq!(
            decide(&who(105_600, "Terraria", ""), &l, false),
            Decision::Record
        );
        assert!(
            matches!(decide(&who(236_390, "aces", ""), &l, false), Decision::Skip(s) if s.contains("BattlEye"))
        );
        assert_eq!(
            decide(&who(230_410, "Warframe.x64.ex", ""), &l, false),
            Decision::Record
        );
        assert!(matches!(
            decide(&who(1_091_500, "x", ""), &l, false),
            Decision::Skip(_)
        ));
        // Flatpak: enabled only; anti-cheat ones need forcing.
        assert!(
            matches!(decide(&who(0, "sober", "org.vinegarhq.Sober"), &l, false), Decision::Skip(s) if s.contains("Hyperion"))
        );
        assert_eq!(
            decide(&who(0, "game", "com.example.Game"), &l, false),
            Decision::Record
        );
        assert!(matches!(
            decide(&who(0, "x", "org.other.App"), &l, false),
            Decision::Skip(_)
        ));
        // Others: allow list only (unknown apps are skipped).
        assert_eq!(decide(&who(0, "mygame", ""), &l, false), Decision::Record);
        assert!(matches!(
            decide(&who(0, "firefox", ""), &l, false),
            Decision::Skip(_)
        ));
        // The environment overrides everything.
        assert_eq!(
            decide(&who(236_390, "aces", ""), &l, true),
            Decision::Record
        );
    }

    #[test]
    fn local_round_trips() {
        let l = Local {
            off: vec![1, 2],
            force: vec![3],
            allow: vec!["sober".into()],
            flatpak: vec!["org.vinegarhq.Sober".into()],
            flatpak_force: vec!["org.vinegarhq.Sober".into()],
        };
        assert_eq!(Local::parse(&l.format()), l);
        assert_eq!(
            Local::parse("junk\noff x\nforce 5\n"),
            Local {
                force: vec![5],
                ..Default::default()
            }
        );
    }
}
