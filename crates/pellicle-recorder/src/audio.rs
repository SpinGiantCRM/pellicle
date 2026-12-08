//! Audio capture on its own thread and PipeWire loop, so a stalled video
//! encode never delays it.
//!
//! The player picks the tracks (`capture.audio_sources`): game/apps (every
//! app's audio except voice chat), voice chat (only voice-chat apps), the
//! microphone, or everything you hear (the default output's monitor). For the
//! app tracks the recorder links each matching app's output ports straight into
//! its own capture stream (an input node, which PipeWire mixes), so no virtual
//! device appears in the user's sound settings and nothing about their default
//! output changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use pipewire as pw;
use pw::spa;
use spa::pod::Pod;

use crate::capture::Shared;
use crate::encoder::{AUDIO_CHANNELS, AUDIO_RATE, AudioEncoder};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Source {
    /// The running game's audio (its process and children), plus listed apps.
    Game,
    /// Voice-chat apps (Discord, TeamSpeak…), plus listed apps.
    Voice,
    /// Only the listed apps.
    Apps,
    /// The default output's monitor (everything you hear).
    Monitor,
    /// The default input.
    Mic,
}

impl Source {
    /// Fed by links the recorder makes to matching apps (not a device).
    fn linked(self) -> bool {
        matches!(self, Source::Game | Source::Voice | Source::Apps)
    }
}

/// The game whose audio the Game track records (set by the daemon).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GameAudio {
    pub pid: Option<u32>,
    /// App names its audio may come under (e.g. `Waydroid`).
    pub names: Vec<String>,
    pub version: u64,
}

pub struct TrackSpec {
    pub stream: u8,
    pub source: Source,
    pub title: String,
    /// Extra app names (lowercase) the track records.
    pub apps: Vec<String>,
}

/// Which tracks to record for these settings.
/// The tracks for the player's sources, in order. The game track is "Game"
/// when recording games, else "Desktop".
pub fn tracks(sources: &[crate::config::AudioSource], game_mode: bool) -> Vec<TrackSpec> {
    let mut out: Vec<TrackSpec> = Vec::new();
    for s in sources {
        let apps: Vec<String> = s
            .apps
            .iter()
            .map(|a| a.trim().to_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        let (source, title) = match s.kind.as_str() {
            "game" | "apps" if s.kind == "game" => (
                Source::Game,
                (if game_mode { "Game" } else { "Desktop" }).to_string(),
            ),
            "voice" => (Source::Voice, "Voice chat".to_string()),
            "apps" if apps.is_empty() => continue,
            "apps" => (
                Source::Apps,
                if s.apps.len() == 1 {
                    s.apps[0].trim().to_string()
                } else {
                    "Apps".to_string()
                },
            ),
            "mic" => (Source::Mic, "Microphone".to_string()),
            "all" => (Source::Monitor, "Everything".to_string()),
            _ => continue,
        };
        if source != Source::Apps && out.iter().any(|t| t.source == source) {
            continue;
        }
        out.push(TrackSpec {
            stream: out.len() as u8 + 1,
            source,
            title,
            apps,
        });
    }
    out
}

/// The names an app's audio is matched by (lowercase).
fn app_names(props: &spa::utils::dict::DictRef) -> Vec<String> {
    [
        "application.name",
        "application.process.binary",
        "node.name",
    ]
    .iter()
    .filter_map(|k| props.get(k))
    .map(|v| v.to_lowercase())
    .collect()
}

/// An app's audio node, bound for its full properties: the registry leaves
/// out the process id (and binary), which following a game's process needs.
type Bound = HashMap<u32, (pw::node::Node, pw::node::NodeListener)>;

fn is_voice_app(props: &spa::utils::dict::DictRef) -> bool {
    let fields = [
        "application.process.binary",
        "application.name",
        "node.name",
    ];
    fields.iter().filter_map(|k| props.get(k)).any(|v| {
        let v = v.to_ascii_lowercase();
        crate::config::VOICE_APPS
            .iter()
            .any(|a| v == a.to_ascii_lowercase())
    })
}

/// An app's audio output, as the Game/Voice/Apps tracks judge it.
struct AppInfo {
    pid: Option<u32>,
    /// Application name, program and node name, lowercase.
    names: Vec<String>,
    voice: bool,
}

#[derive(Default)]
struct Graph {
    /// App output nodes.
    apps: HashMap<u32, AppInfo>,
    /// port id -> (node id, is_output, channel)
    ports: HashMap<u32, (u32, bool, String)>,
    links: HashMap<(u32, u32), pw::link::Link>,
    /// Our linked capture nodes: (source, extra apps, node id once known).
    tracks: Vec<(Source, Vec<String>, Option<u32>)>,
    game: GameAudio,
    /// Whether each app pid descends from the game's (cleared when the game
    /// changes), so `/proc` is read once per app, not on every relink.
    game_children: HashMap<u32, bool>,
    /// Something changed: relink on the next `relink` (batched, so a burst
    /// of registry events relinks once).
    dirty: bool,
}

/// Whether process `pid` is `ancestor` or one of its descendants.
fn descends(pid: u32, ancestor: u32) -> bool {
    let mut p = pid;
    for _ in 0..64 {
        if p == ancestor {
            return true;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else {
            return false;
        };
        // "pid (comm) state ppid …": comm may contain spaces.
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u32>().ok())
        else {
            return false;
        };
        if ppid <= 1 {
            return false;
        }
        p = ppid;
    }
    false
}

impl Graph {
    /// Whether `pid` is the game's process or one of its children (cached).
    fn game_child(&mut self, pid: Option<u32>) -> bool {
        let (Some(game), Some(pid)) = (self.game.pid, pid) else {
            return false;
        };
        *self
            .game_children
            .entry(pid)
            .or_insert_with(|| descends(pid, game))
    }

    /// A new game to follow: forget what descended from the old one.
    fn set_game(&mut self, game: GameAudio) {
        if game.pid != self.game.pid {
            self.game_children.clear();
        }
        self.game = game;
        self.dirty = true;
    }

    /// `child`: whether the app descends from the game (see `game_child`).
    fn matches(&self, app: &AppInfo, child: bool, source: Source, extra: &[String]) -> bool {
        let listed = extra.iter().any(|a| app.names.contains(a));
        match source {
            Source::Game => {
                listed
                    || child
                    || self
                        .game
                        .names
                        .iter()
                        .any(|n| app.names.contains(&n.to_lowercase()))
            }
            Source::Voice => app.voice || listed,
            Source::Apps => listed,
            Source::Monitor | Source::Mic => false,
        }
    }

    /// Link every matching app into each linked track, and unlink what no
    /// longer matches (another game started, an app left the list).
    fn reconcile(&mut self, core: &pw::core::CoreRc) {
        self.dirty = false;
        let pids: Vec<(u32, Option<u32>)> = self.apps.iter().map(|(id, a)| (*id, a.pid)).collect();
        let children: std::collections::HashSet<u32> = pids
            .into_iter()
            .filter(|(_, pid)| self.game_child(*pid))
            .map(|(id, _)| id)
            .collect();
        let mut wanted: Vec<(u32, u32, u32, u32)> = Vec::new(); // (out port, out node, in port, our node)
        for (source, extra, node) in &self.tracks {
            let Some(ours) = *node else { continue };
            let inputs: Vec<(u32, &String)> = self
                .ports
                .iter()
                .filter(|(_, (n, out, _))| *n == ours && !*out)
                .map(|(id, (_, _, ch))| (*id, ch))
                .collect();
            for (op, (onode, out, och)) in &self.ports {
                if !*out {
                    continue;
                }
                let Some(app) = self.apps.get(onode) else {
                    continue;
                };
                if !self.matches(app, children.contains(onode), *source, extra) {
                    continue;
                }
                for (ip, ich) in &inputs {
                    if och == *ich || och == "MONO" {
                        wanted.push((*op, *onode, *ip, ours));
                    }
                }
            }
        }
        let keep: std::collections::HashSet<(u32, u32)> =
            wanted.iter().map(|w| (w.0, w.2)).collect();
        let stale: Vec<(u32, u32)> = self
            .links
            .keys()
            .filter(|k| !keep.contains(k))
            .copied()
            .collect();
        for k in stale {
            if let Some(l) = self.links.remove(&k) {
                let _ = core.destroy_object(l);
            }
        }
        for (op, onode, ip, ours) in wanted {
            if self.links.contains_key(&(op, ip)) {
                continue;
            }
            let props = pw::properties::properties! {
                "link.output.node" => onode.to_string(),
                "link.output.port" => op.to_string(),
                "link.input.node" => ours.to_string(),
                "link.input.port" => ip.to_string(),
                "object.linger" => "false",
            };
            match core.create_object::<pw::link::Link>("link-factory", &props) {
                Ok(l) => {
                    self.links.insert((op, ip), l);
                }
                Err(e) => tracing::debug!("audio link {op}->{ip}: {e}"),
            }
        }
    }

    fn forget(&mut self, id: u32) {
        self.apps.remove(&id);
        self.ports.remove(&id);
        self.ports.retain(|_, (n, _, _)| *n != id);
        let ports = &self.ports;
        self.links.retain(|(o, i), _| {
            *o != id && *i != id && ports.contains_key(o) && ports.contains_key(i)
        });
    }
}

/// The audio thread: its own PipeWire loop running the tracks, padded every
/// 250 ms. Dropping it stops audio. Audio failures leave video recording on
/// its own.
pub struct AudioThread {
    stop: pw::channel::Sender<()>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl AudioThread {
    pub fn spawn(
        tracks: Vec<TrackSpec>,
        app: crate::config::AppIdentity,
        start: Instant,
        shared: Arc<Shared>,
    ) -> Option<Self> {
        if tracks.is_empty() {
            return None;
        }
        let (stop, stop_rx) = pw::channel::channel::<()>();
        let join = std::thread::Builder::new()
            .name("pellicle-audio".into())
            .spawn(move || {
                if let Err(e) = run(&tracks, &app, start, shared, stop_rx) {
                    tracing::warn!("native recorder: audio unavailable: {e:#}");
                }
            })
            .map_err(|e| tracing::warn!("native recorder: audio thread: {e}"))
            .ok()?;
        Some(Self {
            stop,
            join: Some(join),
        })
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn run(
    tracks: &[TrackSpec],
    app: &crate::config::AppIdentity,
    start: Instant,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
) -> Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let audio = Rc::new(Audio::start(&context, tracks, app, start, shared)?);
    let tick = audio.clone();
    let timer = mainloop.loop_().add_timer(move |_| tick.tick());
    timer.update_timer(
        Some(std::time::Duration::from_millis(250)),
        Some(std::time::Duration::from_millis(250)),
    );
    // Registry events come in bursts (an app starting adds a node and its
    // ports): link once for the burst.
    let relink = audio.clone();
    let relink_timer = mainloop.loop_().add_timer(move |_| relink.relink());
    relink_timer.update_timer(
        Some(std::time::Duration::from_millis(30)),
        Some(std::time::Duration::from_millis(30)),
    );
    let quit = mainloop.clone();
    let _stop = stop.attach(mainloop.loop_(), move |_| quit.quit());
    mainloop.run();
    drop(relink_timer);
    drop(timer);
    drop(audio);
    Ok(())
}

/// CLOCK_MONOTONIC in nanoseconds (what `Instant` and PipeWire's graph use).
fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// Farthest PipeWire's capture time may be from the arrival time before it
/// is distrusted (a different clock, or a bogus report).
const MAX_CLOCK_SKEW_US: i64 = 200_000;

/// Capture time (µs on the recorder clock) of the first of `frames` samples
/// just dequeued: the graph cycle's time minus the device delay and the
/// buffer's length, from PipeWire; arrival time when it has none.
fn capture_time(
    time: Option<(i64, i64, i64, i64)>,
    frames: usize,
    start_ns: i64,
    arrival_us: i64,
) -> i64 {
    let len_us = frames as i64 * 1_000_000 / AUDIO_RATE as i64;
    let fallback = arrival_us - len_us;
    let Some((now_ns, delay, num, denom)) = time else {
        return fallback;
    };
    if now_ns <= 0 || denom <= 0 {
        return fallback;
    }
    let delay_us = (delay as i128 * num as i128 * 1_000_000 / denom as i128) as i64;
    let t = (now_ns - start_ns) / 1000 - delay_us.max(0) - len_us;
    if (t - fallback).abs() > MAX_CLOCK_SKEW_US {
        return fallback;
    }
    t
}

/// Live audio capture objects; dropping this stops audio.
pub struct Audio {
    // Fields drop in order: the bound nodes before the connection.
    _bound: Rc<RefCell<Bound>>,
    _registry: Option<(pw::registry::RegistryRc, pw::registry::Listener)>,
    _core: pw::core::CoreRc,
    _streams: Vec<(pw::stream::StreamRc, pw::stream::StreamListener<()>)>,
    encoders: Vec<Rc<RefCell<AudioEncoder>>>,
    start: Instant,
    shared: Arc<Shared>,
    _graph: Rc<RefCell<Graph>>,
}

fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(AUDIO_RATE as u32);
    info.set_channels(AUDIO_CHANNELS as u32);
    let mut pos = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialise audio format")
    .0
    .into_inner()
}

impl Audio {
    pub fn start(
        context: &pw::context::ContextRc,
        specs: &[TrackSpec],
        app: &crate::config::AppIdentity,
        start: Instant,
        shared: Arc<Shared>,
    ) -> Result<Self> {
        // The portal's PipeWire connection only exposes the screen; audio uses the
        // user's own PipeWire.
        let core = context.connect_rc(None)?;
        let graph = Rc::new(RefCell::new(Graph::default()));
        let mut streams = Vec::new();
        let mut encoders = Vec::new();
        let mut params = Vec::new();
        let fmt = format_pod();
        // CLOCK_MONOTONIC at `start`, to put PipeWire's times on our clock.
        let start_ns = monotonic_ns() - start.elapsed().as_nanos() as i64;

        for spec in specs {
            let enc = AudioEncoder::new(spec.stream)?;
            params.push((spec.stream, spec.title.clone(), Arc::new(enc.params()?)));
            let enc = Rc::new(RefCell::new(enc));
            encoders.push(enc.clone());

            let mut props = pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Production",
                *pw::keys::NODE_NAME => format!("{}-{}", app.id, spec.title.to_ascii_lowercase().replace(' ', "-")),
                "node.description" => format!("{} ({})", app.name, spec.title),
                // Each track its own name, and no remembered target or volume:
                // WirePlumber keys saved settings by media.name, so with one
                // shared name the desktop track was restored onto the mic.
                *pw::keys::MEDIA_NAME => format!("{} {}", app.name, spec.title),
                "state.restore-target" => "false",
                "state.restore-props" => "false",
            };
            let mut flags = pw::stream::StreamFlags::MAP_BUFFERS;
            match spec.source {
                Source::Game | Source::Voice | Source::Apps => {
                    // Linked by us only; never auto-connected to a device.
                    props.insert("node.autoconnect", "false");
                    props.insert("node.dont-reconnect", "true");
                }
                Source::Monitor => {
                    props.insert("stream.capture.sink", "true");
                    flags |= pw::stream::StreamFlags::AUTOCONNECT;
                }
                Source::Mic => flags |= pw::stream::StreamFlags::AUTOCONNECT,
            }
            let name = format!("{} {}", app.name, spec.title);
            let stream = pw::stream::StreamRc::new(core.clone(), &name, props)?;
            let sh = shared.clone();
            let enc_p = enc.clone();
            // Reused for every buffer: the samples and the packets they make.
            let scratch = RefCell::new(Vec::<f32>::new());
            let packets = RefCell::new(Vec::new());
            let g = graph.clone();
            // A linked track: its slot in the graph.
            let slot = spec.source.linked().then(|| {
                let mut gr = graph.borrow_mut();
                gr.tracks.push((spec.source, spec.apps.clone(), None));
                gr.tracks.len() - 1
            });
            let listener = stream
                .add_local_listener_with_user_data(())
                .state_changed(move |s, _, _, new| {
                    if let Some(slot) = slot
                        && matches!(
                            new,
                            pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming
                        )
                    {
                        let id = s.node_id();
                        let mut gr = g.borrow_mut();
                        if gr.tracks[slot].2 != Some(id) {
                            gr.tracks[slot].2 = Some(id);
                            gr.dirty = true;
                        }
                    }
                })
                .process(move |s, _| {
                    let Some(mut buf) = s.dequeue_buffer() else {
                        return;
                    };
                    let datas = buf.datas_mut();
                    let Some(d) = datas.first_mut() else { return };
                    let size = d.chunk().size() as usize;
                    let offset = d.chunk().offset() as usize;
                    let Some(bytes) = d.data() else { return };
                    let end = (offset + size).min(bytes.len());
                    let bytes = &bytes[offset.min(end)..end];
                    let mut samples = scratch.borrow_mut();
                    samples.clear();
                    samples.extend(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b)),
                    );
                    let frames = samples.len() / AUDIO_CHANNELS as usize;
                    if frames == 0 {
                        return;
                    }
                    // Capture time of the first sample, on the video clock.
                    let time = s.time().ok().map(|t| {
                        let r = t.rate();
                        (t.now(), t.delay(), r.num as i64, r.denom as i64)
                    });
                    let arrival = start.elapsed().as_micros() as i64;
                    let pts = capture_time(time, frames, start_ns, arrival);
                    let mut out = packets.borrow_mut();
                    if let Err(e) = enc_p.borrow_mut().push(&samples, pts, &mut |p| out.push(p)) {
                        tracing::warn!("audio encode: {e:#}");
                    }
                    if !out.is_empty() {
                        let mut ring = sh.ring.lock().expect("ring");
                        for p in out.drain(..) {
                            ring.push(p);
                        }
                    }
                })
                .register()?;
            let mut p = [Pod::from_bytes(&fmt).expect("pod")];
            stream.connect(spa::utils::Direction::Input, None, flags, &mut p)?;
            streams.push((stream, listener));
        }

        let bound: Rc<RefCell<Bound>> = Rc::default();
        let registry = if specs.iter().any(|s| s.source.linked()) {
            let reg = core.get_registry_rc()?;
            let (g1, g2) = (graph.clone(), graph.clone());
            let me = std::process::id().to_string();
            let ignore = app.ignore_audio_apps.clone();
            let weak = reg.downgrade();
            let (b1, b2) = (bound.clone(), bound.clone());
            let listener = reg
                .add_listener_local()
                .global(move |o| {
                    let Some(props) = o.props else { return };
                    let mut g = g1.borrow_mut();
                    match o.type_ {
                        pw::types::ObjectType::Node => {
                            let class = props.get("media.class").unwrap_or("");
                            let ours = props.get("application.process.id") == Some(me.as_str())
                                // The app's other processes (its player, say).
                                || props
                                    .get("application.name")
                                    .is_some_and(|n| ignore.iter().any(|i| i == n));
                            if class == "Stream/Output/Audio" && !ours {
                                g.apps.insert(
                                    o.id,
                                    AppInfo {
                                        pid: props
                                            .get("application.process.id")
                                            .and_then(|v| v.parse().ok()),
                                        names: app_names(props),
                                        voice: is_voice_app(props),
                                    },
                                );
                                // Its process id comes with the node's info.
                                if let Some(reg) = weak.upgrade()
                                    && let Ok(node) = reg.bind::<pw::node::Node, _>(o)
                                {
                                    let (g3, id, me) = (g1.clone(), o.id, me.clone());
                                    let listener = node
                                        .add_listener_local()
                                        .info(move |info| {
                                            // Later infos (state changes) carry no properties.
                                            if !info
                                                .change_mask()
                                                .contains(pw::node::NodeChangeMask::PROPS)
                                            {
                                                return;
                                            }
                                            let Some(p) = info.props() else { return };
                                            let mut g = g3.borrow_mut();
                                            let pid = p.get("application.process.id");
                                            if pid == Some(me.as_str()) {
                                                g.apps.remove(&id);
                                                g.dirty = true;
                                                return;
                                            }
                                            let pid = pid.and_then(|v| v.parse().ok());
                                            let names = app_names(p);
                                            let voice = is_voice_app(p);
                                            let Some(app) = g.apps.get_mut(&id) else {
                                                return;
                                            };
                                            if app.pid != pid
                                                || app.names != names
                                                || app.voice != voice
                                            {
                                                *app = AppInfo { pid, names, voice };
                                                g.dirty = true;
                                            }
                                        })
                                        .register();
                                    b1.borrow_mut().insert(id, (node, listener));
                                }
                            }
                        }
                        pw::types::ObjectType::Port => {
                            let (Some(node), Some(dir)) = (
                                props.get("node.id").and_then(|n| n.parse::<u32>().ok()),
                                props.get("port.direction"),
                            ) else {
                                return;
                            };
                            let ch = props.get("audio.channel").unwrap_or("MONO").to_string();
                            g.ports.insert(o.id, (node, dir == "out", ch));
                        }
                        _ => return,
                    }
                    g.dirty = true;
                })
                .global_remove(move |id| {
                    b2.borrow_mut().remove(&id);
                    g2.borrow_mut().forget(id);
                })
                .register();
            Some((reg, listener))
        } else {
            None
        };

        *shared.audio_params.lock().expect("audio params") = params;
        Ok(Self {
            _bound: bound,
            _registry: registry,
            _core: core,
            _streams: streams,
            encoders,
            start,
            shared,
            _graph: graph,
        })
    }

    /// Link and unlink apps if anything changed since the last call: call
    /// every few tens of milliseconds.
    pub fn relink(&self) {
        let mut g = self._graph.borrow_mut();
        if g.dirty {
            g.reconcile(&self._core);
        }
    }

    /// Keep silent tracks covering the video: call periodically.
    pub fn tick(&self) {
        // Another game: relink the Game track.
        let game = self.shared.game_audio.lock().expect("game audio").clone();
        {
            let mut g = self._graph.borrow_mut();
            if g.game.version != game.version {
                g.set_game(game);
            }
        }
        let now = self.start.elapsed().as_micros() as i64;
        let mut out = Vec::new();
        for e in &self.encoders {
            if let Err(err) = e.borrow_mut().pad_to(now, &mut |p| out.push(p)) {
                tracing::debug!("audio pad: {err:#}");
            }
        }
        if !out.is_empty() {
            let mut ring = self.shared.ring.lock().expect("ring");
            for p in out {
                ring.push(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AudioSource;

    fn src(v: &[&str]) -> Vec<AudioSource> {
        v.iter().map(|s| AudioSource::of(s)).collect()
    }

    fn titles(t: &[TrackSpec]) -> Vec<(u8, &str)> {
        t.iter().map(|t| (t.stream, t.title.as_str())).collect()
    }

    #[test]
    fn tracks_follow_the_players_choice() {
        let t = tracks(&src(&["game", "voice", "mic"]), true);
        assert_eq!(
            titles(&t),
            [(1, "Game"), (2, "Voice chat"), (3, "Microphone")]
        );
        assert_eq!(tracks(&src(&["game"]), false)[0].title, "Desktop");
        // Unknown and repeated sources are skipped; numbering stays dense.
        let t = tracks(&src(&["mic", "bogus", "mic", "all"]), true);
        assert_eq!(titles(&t), [(1, "Microphone"), (2, "Everything")]);
        // An app track records only its apps (and is named after a single one);
        // an empty one is dropped.
        let spotify = AudioSource {
            kind: "apps".into(),
            apps: vec!["Spotify".into()],
        };
        let t = tracks(&[spotify, AudioSource::of("apps")], true);
        assert_eq!(titles(&t), [(1, "Spotify")]);
        assert_eq!(t[0].apps, ["spotify"]);
    }

    #[test]
    fn capture_time_uses_pipewire_and_falls_back() {
        let start_ns = 1_000_000_000;
        // 960 frames = 20 ms; graph time 1.5 s after start, 10 ms device delay.
        let pw = Some((start_ns + 1_500_000_000, 480, 1, 48_000));
        assert_eq!(capture_time(pw, 960, start_ns, 1_503_000), 1_470_000);
        // No report, or a clock far from ours: arrival time.
        assert_eq!(capture_time(None, 960, start_ns, 1_503_000), 1_483_000);
        let wrong = Some((5_000_000_000_000, 0, 1, 48_000));
        assert_eq!(capture_time(wrong, 960, start_ns, 1_503_000), 1_483_000);
        assert_eq!(
            capture_time(Some((0, 0, 1, 48_000)), 960, start_ns, 1_503_000),
            1_483_000
        );
    }

    #[test]
    fn processes_descend_from_their_parents_only() {
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();
        assert!(descends(me, me));
        assert!(descends(me, parent));
        assert!(!descends(parent, me));
    }

    #[test]
    fn the_game_track_takes_only_the_game_and_listed_apps() {
        let mut g = Graph {
            game: GameAudio {
                pid: Some(std::os::unix::process::parent_id()),
                names: vec!["Waydroid".into()],
                version: 1,
            },
            ..Default::default()
        };
        let app = |pid: Option<u32>, name: &str, voice| AppInfo {
            pid,
            names: vec![name.to_lowercase()],
            voice,
        };
        let check = |g: &mut Graph, a: AppInfo, source, extra: &[String]| {
            let child = g.game_child(a.pid);
            g.matches(&a, child, source, extra)
        };
        let me = Some(std::process::id());
        // A child of the game's process.
        assert!(check(&mut g, app(me, "wine", false), Source::Game, &[]));
        // Waydroid's audio stream, by name.
        assert!(check(
            &mut g,
            app(Some(1), "Waydroid", false),
            Source::Game,
            &[]
        ));
        // Anything else stays out unless listed.
        assert!(!check(
            &mut g,
            app(Some(1), "lumenwall-scene", false),
            Source::Game,
            &[]
        ));
        assert!(check(
            &mut g,
            app(Some(1), "spotify", false),
            Source::Game,
            &["spotify".into()]
        ));
        assert!(check(
            &mut g,
            app(Some(1), "discord", true),
            Source::Voice,
            &[]
        ));
        assert!(!check(
            &mut g,
            app(Some(1), "discord", true),
            Source::Game,
            &[]
        ));
        assert!(!check(
            &mut g,
            app(Some(1), "spotify", false),
            Source::Apps,
            &[]
        ));
        // The descent check is cached per pid, and forgotten with the game.
        assert_eq!(g.game_children.get(&std::process::id()), Some(&true));
        g.set_game(GameAudio {
            pid: Some(1),
            ..Default::default()
        });
        assert!(g.game_children.is_empty() && g.dirty);
    }

    /// Needs a running PipeWire with an app playing sound: prints each app's
    /// audio node with the process id its bound info reports (the registry
    /// alone leaves it out). Read-only: binds, links nothing.
    #[test]
    #[ignore]
    fn app_pids_live() {
        pw::init();
        let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
        let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
        let core = ctx.connect_rc(None).unwrap();
        let reg = core.get_registry_rc().unwrap();
        let bound: Rc<RefCell<Vec<(pw::node::Node, pw::node::NodeListener)>>> = Rc::default();
        let (weak, b) = (reg.downgrade(), bound.clone());
        let _l = reg
            .add_listener_local()
            .global(move |o| {
                let Some(props) = o.props else { return };
                if o.type_ != pw::types::ObjectType::Node
                    || props.get("media.class") != Some("Stream/Output/Audio")
                {
                    return;
                }
                let global_pid = props.get("application.process.id").map(str::to_string);
                let names = app_names(props);
                let Some(reg) = weak.upgrade() else { return };
                let node = reg.bind::<pw::node::Node, _>(o).unwrap();
                let l = node
                    .add_listener_local()
                    .info(move |info| {
                        let pid = info.props().and_then(|p| p.get("application.process.id"));
                        println!("{names:?}: registry pid {global_pid:?}, info pid {pid:?}");
                    })
                    .register();
                b.borrow_mut().push((node, l));
            })
            .register();
        let quit = ml.clone();
        let t = ml.loop_().add_timer(move |_| quit.quit());
        t.update_timer(Some(std::time::Duration::from_secs(1)), None);
        ml.run();
        assert!(!bound.borrow().is_empty(), "no app is playing sound");
    }

    /// Needs PipeWire with the game (pid in PELLICLE_TEST_GAME_PID) playing
    /// sound: runs the Game and Voice tracks for two seconds and prints what
    /// the graph saw and linked. Capture only: nothing plays.
    #[test]
    #[ignore]
    fn game_track_links_live() {
        let pid: u32 = std::env::var("PELLICLE_TEST_GAME_PID")
            .unwrap()
            .parse()
            .unwrap();
        pw::init();
        let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
        let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
        let shared = Arc::new(Shared::new(10));
        shared.game_audio.lock().unwrap().pid = Some(pid);
        shared.game_audio.lock().unwrap().version = 1;
        let specs = [Source::Game, Source::Voice]
            .into_iter()
            .enumerate()
            .map(|(i, source)| TrackSpec {
                stream: i as u8 + 1,
                source,
                title: format!("test {i}"),
                apps: vec![],
            })
            .collect::<Vec<_>>();
        let audio = Rc::new(
            Audio::start(
                &ctx,
                &specs,
                &crate::config::AppIdentity::test(),
                Instant::now(),
                shared,
            )
            .unwrap(),
        );
        let (a1, a2) = (audio.clone(), audio.clone());
        let t1 = ml.loop_().add_timer(move |_| a1.tick());
        t1.update_timer(
            Some(std::time::Duration::from_millis(250)),
            Some(std::time::Duration::from_millis(250)),
        );
        let t2 = ml.loop_().add_timer(move |_| a2.relink());
        t2.update_timer(
            Some(std::time::Duration::from_millis(30)),
            Some(std::time::Duration::from_millis(30)),
        );
        let quit = ml.clone();
        let t = ml.loop_().add_timer(move |_| quit.quit());
        t.update_timer(Some(std::time::Duration::from_secs(2)), None);
        ml.run();
        let g = audio._graph.borrow();
        println!(
            "game {:?}, tracks {:?}",
            g.game.pid,
            g.tracks.iter().map(|t| (t.0, t.2)).collect::<Vec<_>>()
        );
        for (id, a) in &g.apps {
            println!(
                "app {id}: pid {:?} names {:?} voice {}",
                a.pid, a.names, a.voice
            );
        }
        println!("ports {}, links {}", g.ports.len(), g.links.len());
    }
}
