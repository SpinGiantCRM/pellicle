//! The quirk table: entries, matching and resolution.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::detect::System;
use crate::version::{Version, in_ranges};

/// The built-in table (TOML), shipped with the crate.
pub const BUILTIN: &str = include_str!("builtin.toml");

/// The newest table format this crate reads.
const SCHEMA: u32 = 1;

/// What a compositor does with a consumer's requested maximum frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateBehaviour {
    /// Not known: enforce rates on the consumer side.
    Unknown,
    /// Delivery stays at or below the negotiated rate.
    Honoured,
    /// The rate is negotiated, but delivery can exceed it.
    NegotiatedButExceeded,
    /// The request is ignored.
    Ignored,
}

/// How a portal stream is matched to a compositor output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMatch {
    /// The stream's `mapping_id` names the connector (e.g. `DP-1`).
    MappingId,
    /// The stream's logical position and size match the output's.
    PositionSize,
}

/// Portal cursor modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorMode {
    Hidden,
    Embedded,
    Metadata,
}

/// The resolved quirks for one system. `Default` is the safest set of
/// assumptions, used for anything the table doesn't know.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Quirks {
    /// Request SyncTimeline (explicit sync) buffers.
    pub explicit_sync: bool,
    /// Wait for the producer's implicit fence before reading a buffer.
    pub acquire_wait_needed: bool,
    pub max_framerate: RateBehaviour,
    /// Pixels can be trusted as display-referred sRGB, as verified for this
    /// version. Consumers that need exact colour decide what to do otherwise.
    pub colour_contract_verified: bool,
    /// The compositor returns SDR sRGB bytes even on an HDR output (never
    /// decode PQ/HLG from them).
    pub sdr_under_hdr: bool,
    pub output_match: OutputMatch,
    /// Cursor modes the portal offers.
    pub cursor_modes: Vec<CursorMode>,
    /// An active monitor stream stops the compositor scanning a fullscreen
    /// app out directly.
    pub blocks_direct_scanout: bool,
    /// Each stream costs its own render pass per frame (so sharing one
    /// stream between apps saves GPU time).
    pub render_per_stream: bool,
    /// Prefer formats with alpha (ARGB8888) for zero-copy import.
    pub prefer_alpha_format: bool,
    /// Restore tokens are kept per compositor under this name.
    pub token_name: String,
    /// Ids of the entries that applied, in order.
    pub applied: Vec<String>,
}

impl Default for Quirks {
    fn default() -> Self {
        Self {
            explicit_sync: false,
            acquire_wait_needed: true,
            max_framerate: RateBehaviour::Unknown,
            colour_contract_verified: false,
            sdr_under_hdr: false,
            output_match: OutputMatch::PositionSize,
            cursor_modes: vec![CursorMode::Hidden, CursorMode::Embedded],
            blocks_direct_scanout: true,
            render_per_stream: true,
            prefer_alpha_format: false,
            token_name: "default".into(),
            applied: Vec::new(),
        }
    }
}

/// What an entry applies to. Every given key must match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    compositor: Option<String>,
    /// `[first, end)` version ranges of the compositor.
    version: Option<Vec<(String, String)>>,
    gpu_vendor: Option<String>,
}

/// One table entry. Unset fields leave the value earlier entries gave.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    #[serde(default)]
    note: String,
    #[serde(rename = "match", default)]
    when: Match,
    explicit_sync: Option<bool>,
    acquire_wait_needed: Option<bool>,
    max_framerate: Option<RateBehaviour>,
    colour_contract_verified: Option<bool>,
    sdr_under_hdr: Option<bool>,
    output_match: Option<OutputMatch>,
    cursor_modes: Option<Vec<CursorMode>>,
    blocks_direct_scanout: Option<bool>,
    render_per_stream: Option<bool>,
    prefer_alpha_format: Option<bool>,
    token_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    #[serde(default)]
    quirk: Vec<Entry>,
}

/// Why a quirk file could not be used.
#[derive(Debug)]
pub enum LoadError {
    Read(PathBuf, std::io::Error),
    Parse(String),
    /// The file needs a newer pellicle.
    Schema(u32),
    BadVersion(String, String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Read(p, e) => write!(f, "reading {}: {e}", p.display()),
            LoadError::Parse(e) => write!(f, "quirk file: {e}"),
            LoadError::Schema(s) => write!(
                f,
                "quirk file schema {s} is newer than this pellicle reads ({SCHEMA})"
            ),
            LoadError::BadVersion(id, v) => {
                write!(f, "quirk `{id}`: `{v}` is not a major.minor.patch version")
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// An ordered list of quirk entries.
#[derive(Clone, Debug, Default)]
pub struct Table {
    entries: Vec<Entry>,
    /// Problems met while loading overrides (the built-in table still applies).
    pub warnings: Vec<String>,
}

/// `$XDG_CONFIG_HOME/pellicle/quirks.toml` (or `~/.config/...`).
pub fn override_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|c| c.join("pellicle").join("quirks.toml"))
}

impl Table {
    /// The built-in table only.
    pub fn builtin() -> Self {
        Self::parse(BUILTIN).expect("built-in quirk table is valid")
    }

    /// The built-in table plus the user's override file, if there is one.
    /// A broken override file is reported in `warnings` and skipped, never
    /// fatal.
    pub fn load() -> Self {
        let mut table = Self::builtin();
        if let Some(path) = override_path().filter(|p| p.exists()) {
            match Self::from_file(&path) {
                Ok(extra) => table.extend(extra),
                Err(e) => table.warnings.push(e.to_string()),
            }
        }
        table
    }

    /// Parse a table from TOML.
    pub fn parse(text: &str) -> Result<Self, LoadError> {
        let file: File = toml::from_str(text).map_err(|e| LoadError::Parse(e.to_string()))?;
        if file.schema > SCHEMA {
            return Err(LoadError::Schema(file.schema));
        }
        for e in &file.quirk {
            for (a, b) in e.when.version.iter().flatten() {
                for v in [a, b] {
                    if Version::parse(v).is_none() {
                        return Err(LoadError::BadVersion(e.id.clone(), v.clone()));
                    }
                }
            }
        }
        Ok(Self {
            entries: file.quirk,
            warnings: Vec::new(),
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, LoadError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| LoadError::Read(path.to_owned(), e))?;
        Self::parse(&text)
    }

    /// Add `other`'s entries after this table's. An entry with an id already
    /// present replaces it in place.
    pub fn extend(&mut self, other: Table) {
        for entry in other.entries {
            match self.entries.iter_mut().find(|e| e.id == entry.id) {
                Some(slot) => *slot = entry,
                None => self.entries.push(entry),
            }
        }
        self.warnings.extend(other.warnings);
    }

    /// The quirks for `system`: the defaults, overridden by each matching
    /// entry in order.
    pub fn resolve(&self, system: &System) -> Quirks {
        let mut q = Quirks::default();
        for e in self.entries.iter().filter(|e| e.matches(system)) {
            macro_rules! take {
                ($($f:ident),*) => { $( if let Some(v) = &e.$f { q.$f = v.clone(); } )* };
            }
            take!(
                explicit_sync,
                acquire_wait_needed,
                max_framerate,
                colour_contract_verified,
                sdr_under_hdr,
                output_match,
                cursor_modes,
                blocks_direct_scanout,
                render_per_stream,
                prefer_alpha_format,
                token_name
            );
            q.applied.push(e.id.clone());
        }
        q
    }
}

impl Entry {
    fn matches(&self, system: &System) -> bool {
        let w = &self.when;
        if let Some(c) = &w.compositor
            && !c.eq_ignore_ascii_case(&system.compositor.family.key())
        {
            return false;
        }
        if let Some(ranges) = &w.version {
            let Some(v) = system
                .compositor
                .version
                .as_deref()
                .and_then(Version::parse)
            else {
                return false;
            };
            let ranges: Vec<_> = ranges
                .iter()
                .filter_map(|(a, b)| Some((Version::parse(a)?, Version::parse(b)?)))
                .collect();
            if !in_ranges(v, &ranges) {
                return false;
            }
        }
        if let Some(g) = &w.gpu_vendor
            && system
                .gpu_vendor
                .as_deref()
                .is_none_or(|v| !v.eq_ignore_ascii_case(g))
        {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{Compositor, Family};

    fn system(family: Family, version: Option<&str>, gpu: Option<&str>) -> System {
        System {
            compositor: Compositor {
                family,
                version: version.map(str::to_owned),
            },
            gpu_vendor: gpu.map(str::to_owned),
        }
    }

    #[test]
    fn builtin_parses() {
        assert!(Table::builtin().entries.len() >= 5);
    }

    #[test]
    fn unknown_system_gets_safe_defaults() {
        let q = Table::builtin().resolve(&system(Family::Other("niri".into()), None, None));
        assert_eq!(q, Quirks::default());
        assert!(!q.explicit_sync && !q.colour_contract_verified);
    }

    #[test]
    fn hyprland_057_is_verified_implicit_sync() {
        let q = Table::builtin().resolve(&system(Family::Hyprland, Some("0.57.2"), None));
        assert!(!q.explicit_sync && q.acquire_wait_needed);
        assert!(q.colour_contract_verified && q.sdr_under_hdr);
        assert_eq!(q.max_framerate, RateBehaviour::NegotiatedButExceeded);
        assert_eq!(q.output_match, OutputMatch::MappingId);
        assert!(!q.cursor_modes.contains(&CursorMode::Metadata));
        assert_eq!(q.token_name, "hyprland");
    }

    #[test]
    fn later_hyprland_is_not_verified_until_reprobed() {
        let q = Table::builtin().resolve(&system(Family::Hyprland, Some("0.58.0"), None));
        assert!(!q.colour_contract_verified);
        assert!(!q.explicit_sync, "xdph quirks still apply");
    }

    #[test]
    fn kwin_ranges_match_the_shipped_contract() {
        for v in ["6.7.5", "6.7.5-3.1", "6.8.0", "6.8.1", " 6.8.0 "] {
            let q = Table::builtin().resolve(&system(Family::KWin, Some(v), None));
            assert!(q.colour_contract_verified, "{v}");
            assert!(q.explicit_sync, "{v}");
        }
        for v in [
            "6.6.5", "6.9.0", "7.0.0", "6.8", "6.8.90.1", "6.8.80", "6.80.0",
        ] {
            let q = Table::builtin().resolve(&system(Family::KWin, Some(v), None));
            assert!(!q.colour_contract_verified, "{v}");
        }
    }

    #[test]
    fn override_widens_a_range_without_rebuilding() {
        let mut t = Table::builtin();
        t.extend(
            Table::parse(
                r#"
                schema = 1
                [[quirk]]
                id = "hyprland-0.57-colour"
                match = { compositor = "hyprland", version = [["0.57.0", "0.59.0"]] }
                colour_contract_verified = true
                sdr_under_hdr = true
                "#,
            )
            .unwrap(),
        );
        let q = t.resolve(&system(Family::Hyprland, Some("0.58.1"), None));
        assert!(q.colour_contract_verified);
    }

    #[test]
    fn gpu_vendor_entries_apply_only_to_that_vendor() {
        let t = Table::builtin();
        assert!(
            t.resolve(&system(Family::KWin, Some("6.8.0"), Some("nvidia")))
                .prefer_alpha_format
        );
        assert!(
            !t.resolve(&system(Family::KWin, Some("6.8.0"), Some("amd")))
                .prefer_alpha_format
        );
    }

    #[test]
    fn bad_files_are_rejected_with_a_reason() {
        assert!(matches!(
            Table::parse("schema = 9"),
            Err(LoadError::Schema(9))
        ));
        assert!(matches!(
            Table::parse(
                "schema = 1\n[[quirk]]\nid = \"x\"\nmatch = { version = [[\"6.8\", \"7.0.0\"]] }"
            ),
            Err(LoadError::BadVersion(..))
        ));
        assert!(Table::parse("schema = 1\n[[quirk]]\nid = \"x\"\nexplcit_sync = true").is_err());
    }
}
