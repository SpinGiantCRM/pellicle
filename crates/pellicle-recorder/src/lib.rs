//! pellicle's recorder: captures a screen (xdg-desktop-portal ScreenCast →
//! PipeWire DMA-BUF), a window (ext-image-copy-capture) or a game (the
//! Vulkan layer / GL shim over the game-capture socket), encodes on the GPU
//! (EGL → CUDA → NVENC on NVIDIA, GLES → VA-API on AMD and Intel), keeps a
//! replay ring that spills to disk, and writes MKV clips and sessions.
//!
//! [`NativeReplay`] is the controller apps drive; [`config::RecorderConfig`]
//! says what to record. History: `docs/history/clipfall/`.

mod audio;
mod backend;
mod capture;
pub mod config;
mod convert;
mod cuda;
mod egl;
mod encoder;
mod game;
mod mux;
mod outputs;
pub mod ring;
pub mod spill;
mod vaapi;
#[cfg(test)]
mod vkprobe;
#[cfg(test)]
mod vram_probe;
pub mod window;

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use crate::config::RecorderConfig;
use crate::config::RecorderEvent;
use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use tokio::sync::mpsc;

use crate::capture::{Settings, Shared};

static PW_INIT: Once = Once::new();

/// Whether this machine can run the native backend at all (NVIDIA CUDA driver present).
/// Whether this machine has a hardware encoder the native recorder can use:
/// the NVIDIA driver (NVENC) or libva with a GPU render node (VA-API).
pub fn available() -> bool {
    let cuda = [
        "/usr/lib/libcuda.so.1",
        "/usr/lib64/libcuda.so.1",
        "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
    ]
    .iter()
    .any(|p| Path::new(p).exists());
    cuda || (vaapi::libva_present() && vaapi::render_nodes().next().is_some())
}

/// See [`NativeReplay::stats`] and `GET /api/capture/stats`.
#[derive(Clone, Debug)]
pub struct CaptureStats {
    pub fps_in: f64,
    pub fps_out: f64,
    pub repeats: u64,
    pub drops: u64,
    /// Mean time to encode a real picture (import, convert, submit).
    pub encode_ms: f64,
    pub ram_bytes: u64,
    pub disk_bytes: u64,
    pub buffered_secs: f64,
    pub encoder: Option<EncoderInfo>,
}

pub use backend::EncoderInfo;

/// When rates were last computed, the totals then, and the rates
/// (pictures in/s, pictures out/s, encode ms).
type RateState = ((std::time::Instant, [u64; 4]), (f64, f64, f64));

pub struct NativeReplay {
    rate: Mutex<RateState>,
    thread: Option<std::thread::JoinHandle<()>>,
    stop: pipewire::channel::Sender<()>,
    shared: Arc<Shared>,
    /// Where saves go (changeable while recording).
    output_dir: Mutex<PathBuf>,
    events: mpsc::UnboundedSender<RecorderEvent>,
    fps: u32,
    /// The full-session writer thread while a session records.
    session: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The screen grant (screen mode only).
    _portal: Option<(Screencast, ashpd::desktop::Session<Screencast>)>,
}

/// A monitor the portal shares: its PipeWire node, position and size.
struct Monitor {
    node: u32,
    pos: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

/// The screen grant: the portal, its session, the monitors shared and the
/// PipeWire connection for them.
type Grant = (
    Screencast,
    ashpd::desktop::Session<Screencast>,
    Vec<Monitor>,
    OwnedFd,
);

/// Ask for one monitor, or (`multiple`) any number of them.
async fn portal(token_file: &Path, multiple: bool) -> Result<Grant> {
    let proxy = Screencast::new().await.context("screen-cast portal")?;
    let session = proxy.create_session(Default::default()).await?;
    let token = std::fs::read_to_string(token_file).ok();
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR)
                .set_multiple(multiple)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref().map(str::trim)),
        )
        .await?;
    let resp = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen sharing was cancelled")?;
    if let Some(t) = resp.restore_token() {
        if let Some(dir) = token_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(token_file, t)?;
    }
    let mut monitors: Vec<Monitor> = resp
        .streams()
        .iter()
        .map(|s| Monitor {
            node: s.pipe_wire_node_id(),
            pos: s.position(),
            size: s.size(),
        })
        .collect();
    if monitors.is_empty() {
        bail!("the portal returned no stream");
    }
    // One monitor asked for: never more, whatever the grant holds.
    if !multiple {
        monitors.truncate(1);
    }
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok((proxy, session, monitors, fd))
}

/// Where the grant for `multiple` monitors is kept: apart from the
/// one-monitor grant, so switching never restores the other's selection.
fn token_path(token_file: &Path, multiple: bool) -> PathBuf {
    if !multiple {
        return token_file.to_path_buf();
    }
    let mut name = token_file.file_name().unwrap_or_default().to_os_string();
    name.push(".all");
    token_file.with_file_name(name)
}

/// The encoder priority this config asks for (`lossless`: reference
/// captures for the encoder study).
fn priority_of_cfg(cfg: &RecorderConfig) -> String {
    if cfg.quality == "lossless" {
        return "lossless".into();
    }
    encoder::priority_of(&cfg.priority, &cfg.quality).into()
}

/// NVENC settings to try, best first: the priority's list (then HEVC for
/// GPUs without AV1), or exactly what was chosen by hand.
fn nvenc_settings(cfg: &RecorderConfig) -> Vec<(String, encoder::Tuning)> {
    let p = priority_of_cfg(cfg);
    if p == "lossless" {
        return vec![("hevc".into(), encoder::Tuning::for_quality("lossless"))];
    }
    if let Some(t) = tuning_of(cfg) {
        return vec![(cfg.codec.clone(), t)];
    }
    // "HEVC 10-bit" (and HDR, until HDR capture exists): 10-bit encodes of
    // the 8-bit picture, where the GPU can.
    let ten_bit = matches!(cfg.codec.as_str(), "hevc_10bit" | "hevc_hdr");
    let mut v: Vec<(String, encoder::Tuning)> = encoder::tunings_for(&p, &cfg.codec)
        .into_iter()
        .map(|t| (cfg.codec.clone(), t))
        .collect();
    if ten_bit {
        let n = v.len();
        for (_, t) in v.iter_mut().take(n.saturating_sub(1)) {
            t.high_bit_depth = true;
        }
    }
    if encoder::encoder_name(&cfg.codec) == "av1_nvenc" {
        v.extend(
            encoder::tunings_for(&p, "hevc")
                .into_iter()
                .map(|t| ("hevc".to_string(), t)),
        );
    }
    v
}

/// VA-API's quality level for the priority (it has no presets or tools).
fn vaapi_quality(cfg: &RecorderConfig) -> String {
    match priority_of_cfg(cfg).as_str() {
        "quality" => "ultra",
        "small" => "high",
        "lossless" => "ultra",
        _ => "very_high",
    }
    .into()
}

/// NVENC settings: the quality's, with any chosen by hand on top (`None`
/// when nothing was chosen).
fn tuning_of(cfg: &RecorderConfig) -> Option<encoder::Tuning> {
    let a = &cfg.encoder_advanced;
    if *a == Default::default() {
        return None;
    }
    let mut t = encoder::tunings_for(&priority_of_cfg(cfg), &cfg.codec).remove(0);
    if !a.preset.is_empty() {
        t.preset = a.preset.clone();
    }
    if !a.tune.is_empty() {
        t.tune = a.tune.clone();
    }
    if a.cq > 0 {
        t.cq = a.cq;
    }
    t.spatial_aq = a.spatial_aq.unwrap_or(t.spatial_aq);
    t.temporal_aq = a.temporal_aq.unwrap_or(t.temporal_aq);
    t.lookahead = a.lookahead.unwrap_or(t.lookahead);
    if !a.multipass.is_empty() {
        t.multipass = a.multipass.clone();
    }
    t.high_bit_depth = a.high_bit_depth.unwrap_or(t.high_bit_depth);
    Some(t)
}

/// Bytes of the buffer kept in RAM before the rest spills to disk.
fn ram_limit(cfg: &RecorderConfig) -> usize {
    if cfg.buffer_memory_mb > 0 {
        (cfg.buffer_memory_mb as usize) << 20
    } else {
        spill::default_limit() as usize
    }
}

/// The player's game-capture choices from the config, as the layer reads them.
pub fn policy_of(cfg: &RecorderConfig) -> pellicle_gamecap::policy::Local {
    pellicle_gamecap::policy::Local {
        off: cfg.games_off.clone(),
        force: cfg.games_force.clone(),
        allow: cfg.games_allow.clone(),
        flatpak: cfg.games_flatpak.clone(),
        flatpak_force: cfg.games_flatpak_force.clone(),
    }
}

impl NativeReplay {
    /// Start capturing. Screen mode: the first start (or a revoked grant)
    /// shows the desktop's screen picker; later starts reuse the saved grant.
    /// Game mode: no picker; frames come from Clipfall's Vulkan layer in games.
    pub async fn start(
        cfg: &RecorderConfig,
        token_file: &Path,
        output_dir: &Path,
        events: mpsc::UnboundedSender<RecorderEvent>,
    ) -> Result<Self> {
        Self::start_carrying(cfg, token_file, output_dir, events, None).await
    }

    /// [`NativeReplay::start`], continuing the buffer a stopped recorder
    /// handed over ([`NativeReplay::stop_keep`]) when the new one makes the
    /// same stream: same codec, frame rate, audio tracks and one monitor,
    /// checked again (picture size, headers) at the first frame. Otherwise
    /// the buffer starts empty, as after a plain start.
    pub async fn start_carrying(
        cfg: &RecorderConfig,
        token_file: &Path,
        output_dir: &Path,
        events: mpsc::UnboundedSender<RecorderEvent>,
        carry: Option<Carry>,
    ) -> Result<Self> {
        std::fs::create_dir_all(output_dir)?;
        // Window mode needs the compositor's window capture; without it,
        // record the monitor instead.
        let window_mode = cfg.native_source == "window" && {
            let ok = window::available();
            if !ok {
                tracing::info!("native recorder: no window capture here; recording the screen");
            }
            ok
        };
        let game_mode = cfg.native_source == "game" || window_mode;
        // Several monitors only in screen mode (never game or window mode,
        // which must not widen to other screens).
        let multiple = !game_mode && cfg.native_source == "screen" && cfg.native_monitors == "all";
        let token_file = &token_path(token_file, multiple);
        let screen = if game_mode {
            None
        } else {
            Some(match portal(token_file, multiple).await {
                Ok(v) => v,
                Err(e) if token_file.exists() => {
                    tracing::info!("restoring screen grant failed ({e:#}); asking again");
                    let _ = std::fs::remove_file(token_file);
                    portal(token_file, multiple).await?
                }
                Err(e) => return Err(e),
            })
        };
        PW_INIT.call_once(pipewire::init);
        if let Some((_, _, monitors, _)) = &screen
            && multiple
            && monitors.len() == 1
        {
            tracing::info!("native recorder: all monitors asked for; the portal shared one");
        }
        let audio_titles: Vec<String> =
            audio::tracks(&cfg.sources(), cfg.native_source != "screen")
                .into_iter()
                .map(|t| t.title)
                .collect();
        let carry = carry.filter(|c| {
            let ok = c.codec == cfg.codec
                && c.fps == cfg.fps.max(1)
                && c.audio == audio_titles
                && !multiple;
            if !ok {
                tracing::info!(
                    "native recorder: the new settings change the stream; the buffer starts again"
                );
            }
            ok
        });
        let shared = Arc::new(Shared::new(cfg.buffer_secs));
        let (clock, carry_slot) = match carry {
            Some(c) => {
                let mut ring = c.ring;
                ring.set_max_secs(cfg.buffer_secs);
                *shared.ring.lock().expect("ring") = ring;
                *shared.carried.lock().expect("carried") = Some(c.params.clone());
                *shared.params.lock().expect("params") = Some(c.params);
                tracing::info!("native recorder: carrying the buffer over");
                // The clock continues where the old one stopped.
                let clock = std::time::Instant::now()
                    .checked_sub(Duration::from_micros(c.next_us.max(0) as u64));
                (clock, clock.map(|_| c.next_us))
            }
            None => (None, None),
        };
        // Past the memory limit the oldest GOPs go to this instance's own
        // spill folder (a carried-over ring keeps the one it has).
        if !cfg.spill_dir.is_empty() {
            match spill::prepare(Path::new(&cfg.spill_dir)).and_then(|d| spill::Spill::new(&d)) {
                Ok(s) => shared
                    .ring
                    .lock()
                    .expect("ring")
                    .set_spill(s, ram_limit(cfg)),
                Err(e) => tracing::warn!("replay buffer: no spill folder ({e}); RAM only"),
            }
        }
        if let Some((_, _, monitors, _)) = &screen
            && monitors.len() > 1
        {
            let outs = tokio::task::spawn_blocking(outputs::list)
                .await
                .unwrap_or_default();
            let titles: Vec<String> = monitors
                .iter()
                .enumerate()
                .map(|(i, m)| outputs::title_for(&outs, m.pos, m.size, i))
                .collect();
            tracing::info!("native recorder: monitors {}", titles.join(", "));
            *shared.video_titles.lock().expect("titles") = titles;
        }
        let (stop_tx, stop_rx) = pipewire::channel::channel::<()>();
        let settings = Settings {
            codec: cfg.codec.clone(),
            quality: vaapi_quality(cfg),
            fps: cfg.fps.max(1),
            audio_sources: cfg.sources(),
            game_mode: cfg.native_source != "screen",
            encoder: cfg.native_encoder.clone(),
            device: (!cfg.native_device.is_empty()).then(|| cfg.native_device.clone()),
            games: policy_of(cfg),
            window: window::Target {
                app_ids: cfg.native_window.clone(),
                title: (!cfg.native_window_title.is_empty())
                    .then(|| cfg.native_window_title.clone()),
            },
            clock,
            carry_slot,
            tuning: Some(nvenc_settings(cfg)),
            gop_us: encoder::gop_us(&priority_of_cfg(cfg)),
        };
        let sh = shared.clone();
        let ev = events.clone();
        let (portal_keep, stream) = match screen {
            Some((proxy, session, monitors, fd)) => (
                Some((proxy, session)),
                Some((fd, monitors.iter().map(|m| m.node).collect::<Vec<_>>())),
            ),
            None => (None, None),
        };
        let thread = std::thread::Builder::new()
            .name("clipfall-recorder".into())
            .spawn(move || {
                match stream {
                    Some((fd, nodes)) => capture::run(fd, nodes, settings, sh.clone(), stop_rx),
                    None if window_mode => capture::run_window(settings, sh.clone(), stop_rx),
                    None => capture::run_game(settings, sh.clone(), stop_rx),
                }
                if let Some(msg) = sh.failed.lock().expect("failed").clone() {
                    let _ = ev.send(RecorderEvent::Exited {
                        code: None,
                        stderr_tail: msg,
                    });
                }
            })?;
        let me = Self {
            rate: Mutex::new(((std::time::Instant::now(), [0; 4]), (0.0, 0.0, 0.0))),
            thread: Some(thread),
            stop: stop_tx,
            shared,
            output_dir: Mutex::new(output_dir.to_path_buf()),
            events,
            fps: cfg.fps.max(1),
            session: Mutex::new(None),
            _portal: portal_keep,
        };
        // Wait for the first encoded frame (or a failure) so start errors
        // surface here. Game mode has no frames until a game runs.
        for _ in 0..(if game_mode { 10 } else { 80 }) {
            if let Some(msg) = me.shared.failed.lock().expect("failed").clone() {
                me.shutdown();
                bail!(msg);
            }
            if me.shared.frames.load(Ordering::Relaxed) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(me)
    }

    /// Save the last `seconds` (or the whole buffer). Writing happens off the
    /// capture thread; the result is reported as `RecorderEvent::Saved`.
    pub fn save(&self, seconds: Option<u32>) -> Result<()> {
        let params = self
            .shared
            .params
            .lock()
            .expect("params")
            .clone()
            .context("nothing recorded yet")?;
        let audio = self
            .shared
            .audio_params
            .lock()
            .expect("audio params")
            .clone();
        let video = self.shared.video_tracks(params);
        // Copy the packet handles under the lock; sort outside it.
        let mut packets = self
            .shared
            .ring
            .lock()
            .expect("ring")
            .window_unsorted(seconds);
        ring::sort_packets(&mut packets);
        if packets.is_empty() {
            bail!("nothing recorded yet");
        }
        let name = chrono::Local::now()
            .format("Replay_%Y-%m-%d_%H-%M-%S.mkv")
            .to_string();
        let out = self.output_dir.lock().expect("output dir").clone();
        let mut path = out.join(&name);
        let mut n = 1;
        while path.exists() {
            path = out.join(name.replace(".mkv", &format!("_{n}.mkv")));
            n += 1;
        }
        let events = self.events.clone();
        let fps = self.fps;
        std::thread::Builder::new()
            .name("clipfall-save".into())
            .spawn(
                move || match mux::write_mkv_at(&path, &video, &audio, &packets, Some(fps)) {
                    Ok(()) => {
                        let _ = events.send(RecorderEvent::Saved(path));
                    }
                    Err(e) => tracing::warn!("saving replay: {e:#}"),
                },
            )?;
        Ok(())
    }

    /// Start recording the whole session to `<output>/Sessions/Session_<time>.mkv`
    /// alongside the replay buffer. A picture-size change mid-session closes
    /// the file and starts another. Each finished file is reported as
    /// `RecorderEvent::SessionSaved`.
    pub fn start_session(&self) -> Result<()> {
        let mut slot = self.session.lock().expect("session");
        if slot.is_some() {
            return Ok(());
        }
        let dir = self.output_dir.lock().expect("output dir").join("Sessions");
        std::fs::create_dir_all(&dir)?;
        let (tx, rx) = std::sync::mpsc::sync_channel(ring::TAP_BACKLOG);
        let shared = self.shared.clone();
        let events = self.events.clone();
        let fps = self.fps;
        let handle = std::thread::Builder::new()
            .name("clipfall-session".into())
            .spawn(move || session_thread(rx, shared, dir, fps, events))?;
        self.shared.ring.lock().expect("ring").set_tap(Some(tx));
        *slot = Some(handle);
        tracing::info!("native recorder: full-session recording on");
        Ok(())
    }

    /// Stop the full-session recording; its file is finished in the background.
    pub fn stop_session(&self) {
        self.shared.ring.lock().expect("ring").set_tap(None);
        if self.session.lock().expect("session").take().is_some() {
            tracing::info!("native recorder: full-session recording off");
        }
    }

    /// Apply settings that don't change the stream (see
    /// `RecorderConfig::restart_needed`): the buffer length, where saves go
    /// and the player's game choices.
    pub fn apply_live(&self, cfg: &RecorderConfig, output_dir: &Path) -> Result<()> {
        {
            let mut ring = self.shared.ring.lock().expect("ring");
            ring.set_max_secs(cfg.buffer_secs);
            ring.set_ram_cap(ram_limit(cfg));
        }
        std::fs::create_dir_all(output_dir)?;
        *self.output_dir.lock().expect("output dir") = output_dir.to_path_buf();
        let policy = policy_of(cfg);
        self.shared.game_cfg.lock().expect("game config").policy = policy.clone();
        *self.shared.policy.lock().expect("policy") = Some(policy);
        Ok(())
    }

    /// The game whose audio the Game track records (`None`: no game).
    pub fn set_game_audio(&self, pid: Option<u32>, names: Vec<String>) {
        let mut g = self.shared.game_audio.lock().expect("game audio");
        if g.pid != pid || g.names != names {
            g.pid = pid;
            g.names = names;
            g.version += 1;
        }
    }

    pub fn session_running(&self) -> bool {
        self.session.lock().expect("session").is_some()
    }

    /// Video frames encoded since the recorder started.
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// Recorder statistics: rates over the time since the last call that
    /// was at least a second earlier (totals since the start for the first).
    pub fn stats(&self) -> CaptureStats {
        let st = &self.shared.stats;
        let now = [
            st.pictures_in.load(Ordering::Relaxed),
            self.shared.frames.load(Ordering::Relaxed) + st.repeats.load(Ordering::Relaxed),
            st.encode_ns.load(Ordering::Relaxed),
            self.shared.frames.load(Ordering::Relaxed),
        ];
        let mut rate = self.rate.lock().expect("rate");
        let t = std::time::Instant::now();
        let (since, before) = rate.0;
        let secs = t.duration_since(since).as_secs_f64();
        if secs >= 1.0 {
            let d = |i: usize| now[i].saturating_sub(before[i]);
            rate.1 = (
                d(0) as f64 / secs,
                d(1) as f64 / secs,
                if d(3) > 0 {
                    d(2) as f64 / d(3) as f64 / 1e6
                } else {
                    0.0
                },
            );
            rate.0 = (t, now);
        }
        let (fps_in, fps_out, encode_ms) = rate.1;
        let ring = self.shared.ring.lock().expect("ring");
        let (ram_bytes, disk_bytes, buffered_secs) = (
            ring.bytes() as u64,
            ring.disk_bytes(),
            ring.span_us() as f64 / 1e6,
        );
        drop(ring);
        CaptureStats {
            fps_in,
            fps_out,
            repeats: st.repeats.load(Ordering::Relaxed),
            drops: st.drops.load(Ordering::Relaxed),
            encode_ms,
            ram_bytes,
            disk_bytes,
            buffered_secs,
            encoder: self.shared.encoder.lock().expect("encoder").clone(),
        }
    }

    /// Seconds of video currently buffered.
    pub fn buffered_secs(&self) -> f64 {
        self.shared.ring.lock().expect("ring").span_us() as f64 / 1e6
    }

    fn shutdown(&self) {
        // Stopping the tap lets the session file finish.
        self.stop_session();
        let _ = self.stop.send(());
    }

    pub async fn stop(mut self) {
        self.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || t.join()).await;
        }
    }

    /// Stop, handing over the buffer so a restarted recorder can continue
    /// it ([`NativeReplay::start_carrying`]). `None` when there's nothing to
    /// carry (no video yet, or several monitors).
    pub async fn stop_keep(mut self, cfg: &RecorderConfig) -> Option<Carry> {
        self.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || t.join()).await;
        }
        let params = self.shared.params.lock().expect("params").clone()?;
        if !self
            .shared
            .extra_params
            .lock()
            .expect("extra params")
            .is_empty()
        {
            return None;
        }
        let ring = std::mem::replace(
            &mut *self.shared.ring.lock().expect("ring"),
            ring::Ring::new(1),
        );
        if ring.is_empty() {
            return None;
        }
        let audio = self
            .shared
            .audio_params
            .lock()
            .expect("audio params")
            .iter()
            .map(|(_, t, _)| t.clone())
            .collect();
        Some(Carry {
            ring,
            params,
            audio,
            codec: cfg.codec.clone(),
            fps: self.fps,
            next_us: self.shared.next_slot.load(Ordering::Relaxed),
        })
    }
}

/// A stopped recorder's buffer, for the next one to continue.
pub struct Carry {
    ring: ring::Ring,
    params: Arc<encoder::StreamParams>,
    /// Audio track titles, in order.
    audio: Vec<String>,
    codec: String,
    fps: u32,
    /// The first video track's next free slot on the old clock (µs).
    next_us: i64,
}

impl Drop for NativeReplay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn session_name(dir: &Path) -> PathBuf {
    let name = chrono::Local::now()
        .format("Session_%Y-%m-%d_%H-%M-%S.mkv")
        .to_string();
    let mut path = dir.join(&name);
    let mut n = 1;
    while path.exists() || path.with_extension("mkv.part").exists() {
        path = dir.join(name.replace(".mkv", &format!("_{n}.mkv")));
        n += 1;
    }
    path
}

/// Writes tapped packets to session files until the tap closes.
pub(crate) fn session_thread(
    rx: std::sync::mpsc::Receiver<ring::Tap>,
    shared: Arc<Shared>,
    dir: PathBuf,
    fps: u32,
    events: mpsc::UnboundedSender<RecorderEvent>,
) {
    let finish = |w: mux::MkvWriter| match w.finish() {
        Ok(Some(path)) => {
            let _ = events.send(RecorderEvent::SessionSaved(path));
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("finishing a session recording: {e:#}"),
    };
    let mut writer: Option<mux::MkvWriter> = None;
    // Parameters of the encoder the last file used: after a restart, wait
    // for the new encoder's before opening the next file.
    let mut stale: Option<Arc<encoder::StreamParams>> = None;
    while let Ok(msg) = rx.recv() {
        match msg {
            ring::Tap::Restart => {
                if let Some(w) = writer.take() {
                    finish(w);
                }
            }
            ring::Tap::Packet(p) => {
                if writer.is_none() {
                    if p.stream != 0 || !p.key {
                        continue;
                    }
                    let mut params = None;
                    for _ in 0..200 {
                        let now = shared.params.lock().expect("params").clone();
                        if let Some(n) = now
                            && !stale.as_ref().is_some_and(|s| Arc::ptr_eq(s, &n))
                        {
                            params = Some(n);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let Some(params) = params else { continue };
                    // Other monitors' encoders restarting with this one: give
                    // them a moment to come back so the file has their tracks.
                    let expected = shared.video_titles.lock().expect("titles").len();
                    let mut video = shared.video_tracks(params.clone());
                    for _ in 0..100 {
                        if video.len() >= expected {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        video = shared.video_tracks(params.clone());
                    }
                    let audio = shared.audio_params.lock().expect("audio params").clone();
                    match mux::MkvWriter::create(&session_name(&dir), &video, &audio, fps) {
                        Ok(w) => {
                            stale = Some(params);
                            writer = Some(w);
                        }
                        Err(e) => {
                            tracing::warn!("starting a session recording: {e:#}");
                            continue;
                        }
                    }
                }
                if let Some(w) = writer.as_mut()
                    && let Err(e) = w.push(&p)
                {
                    tracing::warn!("session recording: {e:#}; starting a new file");
                    // Keep what was written (finish names it, or removes the
                    // `.part` when it can't be finished).
                    if let Some(w) = writer.take() {
                        finish(w);
                    }
                }
            }
        }
    }
    if let Some(w) = writer.take() {
        finish(w);
    }
}
