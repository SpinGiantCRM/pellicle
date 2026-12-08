//! What the recorder is asked to do, and what it reports back.
//!
//! These types hold only recorder settings. An app keeps its own settings
//! file and fills every field of a [`RecorderConfig`] from it: pellicle
//! ships no defaults.

use std::path::PathBuf;

/// Recorder settings, all chosen by the app.
#[derive(Debug, Clone, PartialEq)]
pub struct RecorderConfig {
    /// Names the recorder goes by on the desktop.
    pub app: AppIdentity,
    /// What to record: `screen` (a monitor, through the screen-cast portal),
    /// `game` (games, through the Vulkan layer or GL shim; no screen
    /// fallback) or `window` (one window, by app id or title).
    pub native_source: String,
    /// Screen mode: `one` monitor, or `all` (each on its own synchronised
    /// video track).
    pub native_monitors: String,
    /// Window mode: app ids of the window to record.
    pub native_window: Vec<String>,
    /// Window mode: else a window whose title contains this.
    pub native_window_title: String,
    /// Game mode: Steam app ids not to record (e.g. strict anti-cheat).
    pub games_off: Vec<u64>,
    /// Game mode: Steam games with anti-cheat recorded anyway.
    pub games_force: Vec<u64>,
    /// Game mode: Flatpak games to record (app ids, e.g. `org.vinegarhq.Sober`).
    pub games_flatpak: Vec<String>,
    /// Game mode: Flatpak games with anti-cheat recorded anyway.
    pub games_flatpak_force: Vec<String>,
    /// Game mode: program names to record although Steam didn't launch them.
    pub games_allow: Vec<String>,
    /// Encoder: `auto`, `nvenc` or `vaapi`.
    pub native_encoder: String,
    /// Render node for VA-API; empty picks the first that can encode.
    pub native_device: String,
    pub fps: u32,
    /// Replay buffer length in seconds.
    pub buffer_secs: u32,
    /// MB of buffer kept in RAM before the oldest part moves to disk.
    /// 0: automatic (the smaller of 1.5 GB and a tenth of the memory).
    pub buffer_memory_mb: u32,
    /// Where the buffer spills to (each instance uses `<spill_dir>/<pid>/`).
    pub spill_dir: String,
    /// `av1`, `hevc`, `hevc_10bit` (10-bit encodes, where the GPU can) or
    /// `h264`.
    pub codec: String,
    /// Encoder profile, what the encoder favours: `quality`, `balanced`,
    /// `small` (files), `low_gpu` or `lossless` (see
    /// [`crate::config::PROFILES`]).
    pub profile: String,
    /// NVENC settings chosen by hand, over the profile's (empty fields keep
    /// them).
    pub encoder_advanced: EncoderAdvanced,
    /// The recorded audio tracks, in order.
    pub audio_sources: Vec<AudioSource>,
}

impl RecorderConfig {
    /// The audio tracks to record.
    pub fn sources(&self) -> Vec<AudioSource> {
        self.audio_sources.clone()
    }
}

/// The encoder profiles: what the encoder favours. `quality`, `balanced`,
/// `small` (files), `low_gpu` (encoder load), or `lossless` (reference
/// captures).
pub const PROFILES: &[&str] = &["quality", "balanced", "small", "low_gpu", "lossless"];

/// The names a recorder goes by: its PipeWire audio nodes are
/// `<id>-<track>`, described as `<name> (<track>)`, and its screen stream is
/// `<id>-recorder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    /// Short lowercase name (`[a-z0-9-]`), e.g. `myapp`.
    pub id: String,
    /// Display name, e.g. `My App`.
    pub name: String,
    /// PipeWire `application.name`s whose audio is never recorded: the app's
    /// own other processes (a clip player, say).
    pub ignore_audio_apps: Vec<String>,
}

impl AppIdentity {
    #[cfg(test)]
    pub(crate) fn test() -> Self {
        Self {
            id: "pellicle-test".into(),
            name: "pellicle test".into(),
            ignore_audio_apps: Vec::new(),
        }
    }
}

/// NVENC settings chosen by hand (names as FFmpeg's `av1_nvenc` options).
/// Empty or `None` fields keep what the profile gives.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EncoderAdvanced {
    /// `p1`..`p7`.
    pub preset: String,
    /// `hq`, `uhq`, `ll` or `ull`.
    pub tune: String,
    /// Constant-quality level; 0 keeps the profile's.
    pub cq: u32,
    pub spatial_aq: Option<bool>,
    pub temporal_aq: Option<bool>,
    pub lookahead: Option<u32>,
    /// `disabled`, `qres` or `fullres`.
    pub multipass: String,
    pub high_bit_depth: Option<bool>,
}

/// One recorded audio track: what it records, and apps it also includes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioSource {
    /// `game`, `voice`, `apps`, `mic` or `all`.
    pub kind: String,
    /// App names (PipeWire application name or program) the track records
    /// too (for `apps`: the only ones it records).
    pub apps: Vec<String>,
}

impl AudioSource {
    pub fn of(kind: &str) -> Self {
        Self {
            kind: kind.into(),
            apps: Vec::new(),
        }
    }
}

/// Application audio names of voice-chat apps, as PipeWire reports them.
/// Discord and other Electron/Chromium apps use "WEBRTC VoiceEngine".
pub const VOICE_APPS: &[&str] = &[
    "WEBRTC VoiceEngine",
    "discord",
    "vesktop",
    "webcord",
    "TeamSpeak",
    "TeamSpeak3",
    "Mumble",
    "zoom",
    "Signal",
    "Element",
    "Slack",
    "steamwebhelper",
];

/// What a running recorder reports.
#[derive(Debug, Clone)]
pub enum RecorderEvent {
    /// A replay was saved to this file.
    Saved(PathBuf),
    /// A full session recording finished.
    SessionSaved(PathBuf),
    /// The recorder stopped by itself (capture lost, encoder failure...).
    Exited {
        code: Option<i32>,
        stderr_tail: String,
    },
}
