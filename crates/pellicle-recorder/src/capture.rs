//! The capture thread: a PipeWire stream negotiated for DMA-BUF, each buffer
//! handed to the encoder backend (NVENC or VA-API, see `backend`) and the
//! packets pushed into the replay ring.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::VideoFormat;
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::backend::{self, Backend};
use crate::egl;
use crate::encoder::StreamParams;
use crate::game;
use crate::mux::VideoTrack;
use crate::ring::{Packet, Ring};

/// State shared between the capture thread and the controller.
pub struct Shared {
    pub ring: Mutex<Ring>,
    /// The first video track's encoder parameters.
    pub params: Mutex<Option<Arc<StreamParams>>>,
    /// Further video tracks' (other monitors') parameters, by index - 1;
    /// `None` while that track's encoder (re)starts.
    pub extra_params: Mutex<Vec<Option<Arc<StreamParams>>>>,
    /// Each video track's title (monitor name) when several are recorded;
    /// empty with one.
    pub video_titles: Mutex<Vec<String>>,
    /// (stream index, track title, parameters) for each audio track.
    pub audio_params: Mutex<Vec<(u8, String, Arc<StreamParams>)>>,
    pub failed: Mutex<Option<String>>,
    pub frames: AtomicU64,
    /// Counters for the stats (see `Stats`).
    pub stats: Stats,
    /// The first video track's encoder, once chosen.
    pub encoder: Mutex<Option<backend::EncoderInfo>>,
    /// The game the Game audio track follows.
    pub game_audio: Mutex<crate::audio::GameAudio>,
    /// Game mode: what the game socket tells games (shared with its server).
    pub game_cfg: Arc<Mutex<game::ServerConfig>>,
    /// The player's game choices when changed since the start (else the
    /// settings' own).
    pub policy: Mutex<Option<pellicle_gamecap::policy::Local>>,
    /// The first track's next free slot (µs on the recorder clock), so a
    /// restart can continue the buffer on the same grid.
    pub next_slot: std::sync::atomic::AtomicI64,
    /// Parameters of the encoder whose packets this ring was carried over
    /// with: the first new encoder must match them, or the video is cleared.
    pub carried: Mutex<Option<Arc<StreamParams>>>,
}

/// Running totals since the recorder started.
#[derive(Default)]
pub struct Stats {
    /// Pictures that arrived to be encoded (screen, window or game).
    pub pictures_in: AtomicU64,
    /// Slots filled by repeating the last picture.
    pub repeats: AtomicU64,
    /// Pictures dropped because their slot already had one.
    pub drops: AtomicU64,
    /// Time spent encoding real pictures (import, convert, submit).
    pub encode_ns: AtomicU64,
}

impl Shared {
    pub fn new(buffer_secs: u32) -> Self {
        Self {
            ring: Mutex::new(Ring::new(buffer_secs)),
            params: Mutex::new(None),
            extra_params: Mutex::new(Vec::new()),
            video_titles: Mutex::new(Vec::new()),
            audio_params: Mutex::new(Vec::new()),
            failed: Mutex::new(None),
            frames: AtomicU64::new(0),
            stats: Stats::default(),
            encoder: Mutex::new(None),
            game_audio: Default::default(),
            game_cfg: Default::default(),
            policy: Mutex::new(None),
            next_slot: std::sync::atomic::AtomicI64::new(0),
            carried: Mutex::new(None),
        }
    }

    /// Video tracks to write, given the first track's parameters: the first,
    /// then every other track whose encoder is running.
    pub fn video_tracks(&self, first: Arc<StreamParams>) -> Vec<VideoTrack> {
        let titles = self.video_titles.lock().expect("titles").clone();
        let title = |i: usize| titles.get(i).cloned();
        let mut out = vec![VideoTrack {
            stream: 0,
            title: title(0),
            params: first,
        }];
        let extra = self.extra_params.lock().expect("extra params").clone();
        for (k, p) in extra.into_iter().enumerate() {
            if let Some(params) = p {
                out.push(VideoTrack {
                    stream: crate::ring::video_stream(k + 1),
                    title: title(k + 1),
                    params,
                });
            }
        }
        out
    }

    /// Video track `index`'s current parameters.
    fn current_params(&self, index: usize) -> Option<Arc<StreamParams>> {
        if index == 0 {
            self.params.lock().expect("params").clone()
        } else {
            self.extra_params
                .lock()
                .expect("extra params")
                .get(index - 1)
                .cloned()
                .flatten()
        }
    }

    /// Store video track `index`'s parameters (`None`: restarting).
    fn set_params(&self, index: usize, p: Option<Arc<StreamParams>>) {
        if index == 0 {
            if p.is_some() {
                *self.params.lock().expect("params") = p;
            }
            return;
        }
        let mut extra = self.extra_params.lock().expect("extra params");
        if extra.len() < index {
            extra.resize(index, None);
        }
        extra[index - 1] = p;
    }
}

/// Whether a picture at `at` must be a keyframe, given the last one at
/// `last`. With several monitors keyframes fall on the same whole seconds of
/// the shared clock for every track, so a save can start them together.
fn key_due(last: Option<i64>, at: i64, aligned: bool, gop: i64) -> bool {
    let gop = if gop > 0 { gop } else { KEYFRAME_US };
    match last {
        None => true,
        Some(k) if aligned => at.div_euclid(gop) != k.div_euclid(gop),
        Some(k) => at - k >= gop,
    }
}

#[derive(Clone)]
pub struct Settings {
    pub codec: String,
    pub quality: String,
    pub fps: u32,
    /// Audio tracks, in order (see `RecorderConfig::audio_sources`).
    pub audio_sources: Vec<crate::config::AudioSource>,
    /// Game mode (the app track is "Game"; else "Desktop").
    pub game_mode: bool,
    /// "auto", "nvenc" or "vaapi".
    pub encoder: String,
    /// Render node for VA-API (default: the first one that can encode).
    pub device: Option<String>,
    /// Game mode: the player's choices of which apps may be recorded.
    pub games: pellicle_gamecap::policy::Local,
    /// The recorder clock's zero (a restart that carries the buffer over
    /// continues the old clock); `None`: now.
    pub clock: Option<Instant>,
    /// A carried-over buffer's next free slot: the first picture goes there
    /// and the gap is filled from it, so the grid has no hole.
    pub carry_slot: Option<i64>,
    /// NVENC settings (`None`: what the quality setting implies).
    pub tuning: Option<Vec<(String, crate::encoder::Tuning)>>,
    /// Keyframe interval (µs).
    pub gop_us: i64,
    /// Window mode: which window to record.
    pub window: crate::window::Target,
}

const KEYFRAME_US: i64 = 1_000_000;
const MAX_CONSECUTIVE_ERRORS: u32 = 120;

fn pod_bytes(obj: Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .expect("serialise pod")
    .0
    .into_inner()
}

/// A video format offer; with no modifiers it's a shared-memory offer. The
/// compositor is asked for at most `fps` frames a second (the recording's
/// rate): faster ones would only be dropped after it made them.
fn format_pod(fmt: VideoFormat, mods: &[u64], fixate: bool, fps: u32) -> Vec<u8> {
    let mods: Vec<i64> = mods.iter().map(|m| *m as i64).collect();
    let key = FormatProperties::VideoModifier.as_raw();
    let modifier = if mods.is_empty() {
        None
    } else if fixate || mods.len() == 1 {
        Some(Property {
            key,
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(mods[0]),
        })
    } else {
        Some(Property {
            key,
            flags: PropertyFlags::MANDATORY
                | PropertyFlags::from_bits_retain(spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE),
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: mods[0],
                    alternatives: mods.clone(),
                },
            ))),
        })
    };
    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(
            FormatProperties::VideoFormat.as_raw(),
            Value::Id(Id(fmt.as_raw())),
        ),
        Property::new(
            FormatProperties::VideoSize.as_raw(),
            Value::Choice(ChoiceValue::Rectangle(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: Rectangle {
                        width: 1,
                        height: 1,
                    },
                    max: Rectangle {
                        width: 8192,
                        height: 8192,
                    },
                },
            ))),
        ),
        Property::new(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: 0, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction {
                        num: 1000,
                        denom: 1,
                    },
                },
            ))),
        ),
    ];
    let fps = fps.max(1);
    properties.push(Property::new(
        FormatProperties::VideoMaxFramerate.as_raw(),
        Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: Fraction { num: fps, denom: 1 },
                min: Fraction { num: 1, denom: 1 },
                max: Fraction { num: fps, denom: 1 },
            },
        ))),
    ));
    properties.extend(modifier);
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    })
}

fn buffers_pod(shm: bool) -> Vec<u8> {
    let types = if shm {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    } else {
        1 << spa::sys::SPA_DATA_DmaBuf
    };
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Int(types),
        )],
    })
}

/// Ask for each buffer's header (its presentation time).
fn header_meta_pod() -> Vec<u8> {
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_META_type,
                Value::Id(Id(spa::sys::SPA_META_Header)),
            ),
            Property::new(
                spa::sys::SPA_PARAM_META_size,
                Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
            ),
        ],
    })
}

/// A frame's time (µs since `start`) from its header's presentation time
/// (CLOCK_MONOTONIC ns) when that is plausible: not in the future and at most
/// `MAX_PTS_AGE_US` old. Otherwise (no header, another clock) arrival time.
fn frame_time(pts_ns: Option<i64>, start_ns: u64, arrival_us: i64) -> i64 {
    match pts_ns {
        Some(ns) if ns > 0 => {
            let t = (ns - start_ns as i64) / 1000;
            if t <= arrival_us && arrival_us - t <= MAX_PTS_AGE_US {
                t
            } else {
                arrival_us
            }
        }
        _ => arrival_us,
    }
}

/// Oldest a buffer's presentation time may be relative to its arrival.
const MAX_PTS_AGE_US: i64 = 100_000;

/// The modifier property of a negotiated Format pod: (needs fixation, candidates).
fn modifier_prop(param: &Pod) -> Option<(bool, Vec<u64>)> {
    let (_, v) =
        spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes()).ok()?;
    let Value::Object(o) = v else { return None };
    let p = o
        .properties
        .iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())?;
    let dont_fixate = p.flags.bits() & spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE != 0;
    let mods = match &p.value {
        Value::Long(m) => vec![*m as u64],
        Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::None(m)))) => vec![*m as u64],
        Value::Choice(ChoiceValue::Long(Choice(
            _,
            ChoiceEnum::Enum {
                default,
                alternatives,
            },
        ))) => {
            let mut v = vec![*default as u64];
            v.extend(
                alternatives
                    .iter()
                    .map(|m| *m as u64)
                    .filter(|m| *m != *default as u64),
            );
            v
        }
        _ => return None,
    };
    Some((dont_fixate && mods.len() > 1, mods))
}

/// Wait (briefly) for writers of a DMA-BUF to finish, via its implicit fence.
/// Best effort: drivers that don't export fences return at once.
pub(crate) fn wait_for_writers(fd: i32) {
    #[repr(C)]
    struct ExportSync {
        flags: u32,
        fd: i32,
    }
    const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
    const DMA_BUF_SYNC_READ: u32 = 1;
    let mut s = ExportSync {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    // SAFETY: ioctl on a DMA-BUF fd we were handed, with the documented struct.
    let r = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut s) };
    if r != 0 || s.fd < 0 {
        return;
    }
    let mut p = libc::pollfd {
        fd: s.fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe {
        libc::poll(&mut p, 1, 16);
        libc::close(s.fd);
    }
}

/// Make a DMA-BUF's readers wait for `sync_file` (the writer's fence), as
/// implicit sync would: `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (Linux 6.0+).
pub(crate) fn import_sync_file(dmabuf: i32, sync_file: i32) -> bool {
    #[repr(C)]
    struct ImportSync {
        flags: u32,
        fd: i32,
    }
    const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;
    const DMA_BUF_SYNC_WRITE: u32 = 2;
    let mut s = ImportSync {
        flags: DMA_BUF_SYNC_WRITE,
        fd: sync_file,
    };
    // SAFETY: ioctl on a DMA-BUF fd we own, with the documented struct.
    unsafe { libc::ioctl(dmabuf, DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &mut s) == 0 }
}

struct Pipeline {
    settings: Settings,
    shared: Arc<Shared>,
    /// Encoders still in the running; after negotiation only the chosen one.
    backends: Vec<Box<dyn Backend>>,
    fourcc: u32,
    modifier: u64,
    size: (u32, u32),
    /// Shared-memory frames (no usable DMA-BUF format was agreed).
    shm: bool,
    /// Mapped MemFd buffers, by fd.
    maps: HashMap<i32, (*mut libc::c_void, usize)>,
    start: Instant,
    /// CLOCK_MONOTONIC at `start`, for game frames' present times.
    start_ns: u64,
    /// Constant-rate grid: (time of slot 0, next free slot). Frames go out
    /// on slots, so files have an even frame rate (GStreamer's AV1 decoders
    /// ignore uneven timestamps and play by frame count).
    grid: Option<(i64, i64)>,
    /// Whether the encoder holds a picture that can be repeated.
    can_repeat: bool,
    last_key: Option<i64>,
    /// Last encoded timestamp, so the two sources never go backwards.
    last_t: i64,
    /// Picture size of the open encoder and of the video in the ring.
    size_now: Option<(u32, u32)>,
    ready: bool,
    errors: u32,
    game: game::GameState,
    game_cfg: Arc<Mutex<game::ServerConfig>>,
    /// Which video track this pipeline records (0 unless several monitors).
    track: usize,
    /// Several monitors at once: keyframes on shared seconds, idle slots
    /// filled, and the encoder made current before each use.
    multi: bool,
    /// The ring's generation this encoder's GOP belongs to.
    generation: u64,
    /// See `Settings::carry_slot` (first track only, until its first picture).
    carry_slot: Option<i64>,
}

impl Pipeline {
    fn new(
        settings: Settings,
        shared: Arc<Shared>,
        backends: Vec<Box<dyn Backend>>,
        start: Instant,
        game_cfg: Arc<Mutex<game::ServerConfig>>,
    ) -> Self {
        let settings_carry = settings.carry_slot;
        Self {
            settings,
            shared,
            backends,
            fourcc: 0,
            modifier: 0,
            size: (0, 0),
            shm: false,
            maps: HashMap::new(),
            start,
            // CLOCK_MONOTONIC at `start` (which a carried-over restart moves
            // back), so game frames and buffer headers land on the same clock.
            start_ns: pellicle_gamecap::monotonic_ns()
                .saturating_sub(start.elapsed().as_nanos() as u64),
            grid: None,
            can_repeat: false,
            last_key: None,
            last_t: 0,
            size_now: None,
            ready: false,
            errors: 0,
            game: game::GameState::default(),
            game_cfg,
            track: 0,
            multi: false,
            generation: 0,
            carry_slot: settings_carry,
        }
    }

    /// Record video track `track` of several.
    fn for_track(mut self, track: usize) -> Self {
        self.track = track;
        self.multi = true;
        self.carry_slot = None;
        self
    }

    fn reset(&mut self) {
        let stream = crate::ring::video_stream(self.track);
        if let Some(b) = self.backends.first_mut() {
            if self.multi {
                let _ = b.activate();
            }
            let mut out = Vec::new();
            b.reset(&mut |p: Packet| out.push(p));
            push_all(
                &mut self.shared.ring.lock().expect("ring"),
                stream,
                out.into_iter(),
            );
        }
        self.last_key = None;
        // The encoder is closed: nothing to repeat until the next picture.
        self.can_repeat = false;
        for (_, (ptr, len)) in self.maps.drain() {
            unsafe { libc::munmap(ptr, len) };
        }
    }

    /// Map a MemFd buffer once and reuse the mapping.
    fn map(&mut self, fd: i32, offset: u32, len: usize) -> Option<*const u8> {
        if let Some((p, _)) = self.maps.get(&fd) {
            return Some(*p as *const u8);
        }
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len + offset as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        self.maps.insert(fd, (p, len + offset as usize));
        Some(p as *const u8)
    }

    /// Keep the encoder on the GPU that made the negotiated buffers.
    fn settle(&mut self, chosen: Option<u64>) {
        if self.backends.len() > 1 {
            let mods: Vec<Vec<u64>> = self
                .backends
                .iter()
                .map(|b| b.modifiers(self.fourcc))
                .collect();
            let i = backend::pick(&mods, chosen);
            let keep = self.backends.swap_remove(i);
            // Drop the others first: releasing their contexts would unbind ours.
            self.backends.clear();
            self.backends.push(keep);
            tracing::info!(
                "native recorder: encoding with {}",
                self.backends[0].describe()
            );
        }
        if let Err(e) = self.backends[0].activate() {
            tracing::warn!("native recorder: {e:#}");
        }
        self.note_encoder();
        self.publish();
    }

    /// Keep only encoder `i` (game mode: the one on the game's GPU).
    fn settle_to(&mut self, i: usize) {
        if self.backends.len() > 1 && i < self.backends.len() {
            let keep = self.backends.swap_remove(i);
            self.backends.clear();
            self.backends.push(keep);
            tracing::info!(
                "native recorder: encoding with {}",
                self.backends[0].describe()
            );
        }
        if let Err(e) = self.backends[0].activate() {
            tracing::warn!("native recorder: {e:#}");
        }
        self.note_encoder();
        self.publish();
    }

    /// Report the first track's encoder in the stats.
    fn note_encoder(&self) {
        if self.track == 0
            && let Some(b) = self.backends.first()
        {
            *self.shared.encoder.lock().expect("encoder") = Some(b.info());
        }
    }

    /// Tell the game server what each remaining encoder needs.
    fn publish(&self) {
        let candidates = self
            .backends
            .iter()
            .map(|b| game::Candidate {
                opaque: b.takes_opaque(),
                modifiers: b.modifiers(egl::DRM_FORMAT_XRGB8888),
                render: b.node().as_deref().and_then(game::render_numbers),
            })
            .collect();
        let policy = self
            .shared
            .policy
            .lock()
            .expect("policy")
            .clone()
            .unwrap_or_else(|| self.settings.games.clone());
        *self.game_cfg.lock().expect("game config") = game::ServerConfig {
            ready: true,
            fps: self.settings.fps,
            candidates,
            policy,
        };
    }

    /// A screen (PipeWire) frame, presented at `pts_ns` (its header's time).
    fn frame(&mut self, pixels: backend::Pixels, pts_ns: Option<i64>) -> Result<()> {
        let arrival = self.start.elapsed().as_micros() as i64;
        let t = frame_time(pts_ns, self.start_ns, arrival);
        let (size, fourcc, modifier) = (self.size, self.fourcc, self.modifier);
        self.encode_at(t, size, fourcc, modifier, pixels)
            .map(|_| ())
    }

    fn game_event(&mut self, ev: game::Event) {
        use game::Event;
        let current = self.game.client.as_ref().map(|c| c.id);
        match ev {
            Event::Connected(c, candidate) => {
                self.game_gone();
                self.settle_to(candidate);
                self.game.client = Some(c);
            }
            Event::Swapchain { client, sc, fds } if Some(client) == current => {
                if fds.len() < sc.images as usize {
                    tracing::warn!("native recorder: game swapchain without its images");
                    return;
                }
                tracing::info!(
                    "native recorder: game swapchain {}x{} ({:?}, {} images)",
                    sc.width,
                    sc.height,
                    sc.kind,
                    sc.images
                );
                self.retire(sc.id);
                self.game.swapchains.insert(sc.id, (sc, fds));
            }
            Event::Frame {
                client,
                swapchain,
                index,
                present_ns,
                sync,
            } if Some(client) == current => {
                // A frame for a slot that already has one is dropped anyway:
                // don't wait for the GPU to finish it.
                let t = (present_ns.saturating_sub(self.start_ns) / 1000) as i64;
                let taken = self.slot_taken(t);
                if taken {
                    let stats = &self.shared.stats;
                    stats.pictures_in.fetch_add(1, Ordering::Relaxed);
                    stats.drops.fetch_add(1, Ordering::Relaxed);
                }
                let ok = !taken && sync.as_ref().is_none_or(|f| game::wait_sync(f, 50));
                if ok {
                    if let Err(e) = self.game_frame(swapchain, index, present_ns) {
                        self.errors += 1;
                        if self.errors == 1 {
                            tracing::warn!("native recorder game frame: {e:#}");
                        }
                    } else {
                        self.errors = 0;
                    }
                }
                if let Some(c) = &self.game.client {
                    c.release(swapchain, index);
                }
            }
            Event::Retire { client, swapchain } if Some(client) == current => {
                self.retire(swapchain)
            }
            Event::Gone { client } if Some(client) == current => self.game_gone(),
            _ => {}
        }
    }

    fn game_frame(&mut self, swapchain: u64, index: u32, present_ns: u64) -> Result<()> {
        let Some((sc, fds)) = self.game.swapchains.get(&swapchain) else {
            return Ok(());
        };
        let Some(fd) = fds.get(index as usize).map(|f| f.as_raw_fd()) else {
            return Ok(());
        };
        let (size, fourcc, modifier, kind, mem) = (
            (sc.width, sc.height),
            sc.fourcc,
            sc.modifier,
            sc.kind,
            sc.size,
        );
        let planes: Vec<egl::Plane> = sc
            .planes
            .iter()
            .map(|p| egl::Plane {
                fd,
                offset: p.offset,
                stride: p.stride,
            })
            .collect();
        let t = (present_ns.saturating_sub(self.start_ns) / 1000) as i64;
        let pixels = match kind {
            pellicle_gamecap::MemoryKind::DmaBuf => backend::Pixels::DmaBuf(&planes),
            pellicle_gamecap::MemoryKind::Opaque => backend::Pixels::Opaque {
                key: game::opaque_key(swapchain, index),
                fd,
                size: mem,
            },
        };
        self.encode_at(t, size, fourcc, modifier, pixels)
            .map(|_| ())
    }

    /// Drop a game swapchain's images (forgetting the encoder's imports first).
    fn retire(&mut self, swapchain: u64) {
        if let Some((sc, fds)) = self.game.swapchains.remove(&swapchain)
            && let Some(b) = self.backends.first_mut()
        {
            for (i, fd) in fds.iter().enumerate() {
                match sc.kind {
                    pellicle_gamecap::MemoryKind::DmaBuf => {
                        b.forget(backend::Key::Fd(fd.as_raw_fd()))
                    }
                    pellicle_gamecap::MemoryKind::Opaque => {
                        b.forget(backend::Key::Opaque(game::opaque_key(swapchain, i as u32)))
                    }
                }
            }
        }
    }

    fn game_gone(&mut self) {
        let ids: Vec<u64> = self.game.swapchains.keys().copied().collect();
        for id in ids {
            self.retire(id);
        }
        if let Some(c) = self.game.client.take() {
            tracing::info!("native recorder: game capture ended: {}", c.hello.exe);
            // Stop repeating its last picture: it ages out with the buffer
            // and audio stays bounded.
            self.can_repeat = false;
            self.shared.ring.lock().expect("ring").set_video_gone(true);
        }
    }

    /// Whether a picture taken at `t` would land on a slot that already has
    /// one (and so be dropped by `encode_at`).
    fn slot_taken(&self, t: i64) -> bool {
        let Some((origin, next)) = self.grid else {
            return false;
        };
        let t = t.max(self.last_t + 1);
        let fps = self.settings.fps.max(1) as i64;
        ((t - origin) * fps + 500_000) / 1_000_000 < next
    }

    /// Encode a picture taken at `t` microseconds since start on the next
    /// slot of the constant-rate grid.
    fn encode_at(
        &mut self,
        t: i64,
        size: (u32, u32),
        fourcc: u32,
        modifier: u64,
        pixels: backend::Pixels,
    ) -> Result<bool> {
        let t = t.max(self.last_t + 1);
        let fps = self.settings.fps.max(1) as i64;
        let slot_time = |origin: i64, n: i64| origin + n * 1_000_000 / fps;
        let stats = &self.shared.stats;
        stats.pictures_in.fetch_add(1, Ordering::Relaxed);
        // The nearest slot; a frame for a slot that already has one is dropped.
        let (mut origin, next) = *self.grid.get_or_insert((t, 0));
        let mut n = ((t - origin) * fps + 500_000) / 1_000_000;
        if n < next {
            stats.drops.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        let stream = crate::ring::video_stream(self.track);
        if self.multi {
            self.backends[0].activate()?;
        }
        // Packets are collected here and pushed under a short ring lock, so
        // encoding (and its GPU waits) never blocks saves or audio.
        let mut out: Vec<Packet> = Vec::new();
        // A different picture size (desktop <-> game, or a resolution change)
        // needs a new encoder, and the ring can't mix sizes in one clip.
        if self.size_now.is_some_and(|s| s != size) {
            self.backends[0].reset(&mut |p: Packet| out.push(p));
            {
                let mut ring = self.shared.ring.lock().expect("ring");
                push_all(&mut ring, stream, out.drain(..));
                ring.clear_video();
            }
            self.shared.set_params(self.track, None);
            self.last_key = None;
            self.size_now = None;
            self.can_repeat = false;
        }
        let generation = self.shared.ring.lock().expect("ring").generation();
        let mut push = |p: Packet| out.push(p);
        let mut last_key = self.last_key;
        // Another track cleared the video: start a GOP so this one is kept.
        if generation != self.generation {
            last_key = None;
        }
        let multi = self.multi;
        // A carried-over buffer: start on its next slot if the gap is short
        // enough to fill, else drop it.
        let mut clear = false;
        if let Some(slot) = self.carry_slot.take() {
            if (0..=MAX_CARRY_GAP_US).contains(&(t - slot)) {
                (origin, n) = (slot, 0);
            } else {
                clear = true;
                (origin, n) = (t, 0);
            }
        } else if !self.can_repeat || n - next > MAX_REPEAT_SECS * fps {
            // Nothing to repeat (new encoder) or a long stall: new grid from here.
            origin = t;
            n = 0;
        } else {
            // Missed slots show the last picture again.
            self.shared
                .stats
                .repeats
                .fetch_add((n - next).max(0) as u64, Ordering::Relaxed);
            for k in next..n {
                let at = slot_time(origin, k);
                let key = multi && key_due(last_key, at, true, self.settings.gop_us);
                self.backends[0].repeat(at, key, &mut push)?;
                if key {
                    last_key = Some(at);
                }
            }
        }
        let at = slot_time(origin, n);
        let force = key_due(last_key, at, multi, self.settings.gop_us);
        let f = backend::Frame {
            size,
            fourcc,
            modifier,
            pixels,
        };
        let began = Instant::now();
        let params = self.backends[0].encode(&f, at, force, &mut push)?;
        self.shared
            .stats
            .encode_ns
            .fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // The first encoder after a restart must make the same stream as the
        // packets carried over, or they can't share a file.
        // Any new encoder (a restart's, a renegotiation's, or a fallback
        // entry after a reopen) must make the same stream as the packets in
        // the buffer, or they can't share a file.
        if let Some(p) = &params {
            let carried = if self.track == 0 {
                self.shared.carried.lock().expect("carried").take()
            } else {
                None
            };
            let previous = carried.or_else(|| self.shared.current_params(self.track));
            if previous.is_some_and(|old| !old.same_stream(p)) {
                tracing::info!("native recorder: the stream changed; the buffer starts again");
                clear = true;
            }
        }
        {
            let mut ring = self.shared.ring.lock().expect("ring");
            if clear {
                ring.clear_video();
            }
            push_all(&mut ring, stream, out.into_iter());
        }
        // The generation this GOP started in: a clear since then is seen on
        // the next frame, which then starts a GOP.
        self.generation = generation;
        self.size_now = Some(size);
        self.last_t = t;
        self.grid = Some((origin, n + 1));
        self.can_repeat = true;
        if self.track == 0 {
            self.shared
                .next_slot
                .store(slot_time(origin, n + 1), Ordering::Relaxed);
        }
        self.last_key = if force { Some(at) } else { last_key };
        if let Some(p) = params {
            self.shared.set_params(self.track, Some(p));
            self.note_encoder();
        }
        self.shared.frames.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Repeat the last picture into slots that passed without a frame (a
    /// still screen or an idle monitor sends none), at the frame cadence, so
    /// the file keeps a constant rate and its keyframes without bursts of
    /// repeats when the next frame arrives. The newest `FILL_MARGIN` slots
    /// stay open for real frames still on their way.
    fn fill_idle(&mut self) -> Result<()> {
        let Some((origin, next)) = self.grid else {
            return Ok(());
        };
        if !self.can_repeat {
            return Ok(());
        }
        let now = self.start.elapsed().as_micros() as i64;
        let fps = self.settings.fps.max(1) as i64;
        let upto = (now - origin) * fps / 1_000_000 - FILL_MARGIN;
        if upto < next {
            return Ok(());
        }
        let generation = self.shared.ring.lock().expect("ring").generation();
        let mut last_key = self.last_key;
        // Another track cleared the video: start a GOP so this one is kept.
        if generation != self.generation {
            last_key = None;
        }
        let stream = crate::ring::video_stream(self.track);
        let mut out: Vec<Packet> = Vec::new();
        let mut push = |p: Packet| out.push(p);
        if self.multi {
            self.backends[0].activate()?;
        }
        self.shared
            .stats
            .repeats
            .fetch_add((upto + 1 - next) as u64, Ordering::Relaxed);
        let mut at = 0;
        for k in next..=upto {
            at = origin + k * 1_000_000 / fps;
            let key = key_due(last_key, at, self.multi, self.settings.gop_us);
            self.backends[0].repeat(at, key, &mut push)?;
            if key {
                last_key = Some(at);
            }
        }
        push_all(
            &mut self.shared.ring.lock().expect("ring"),
            stream,
            out.into_iter(),
        );
        self.generation = generation;
        self.last_key = last_key;
        self.last_t = self.last_t.max(at);
        self.grid = Some((origin, upto + 1));
        if self.track == 0 {
            self.shared
                .next_slot
                .store(origin + (upto + 1) * 1_000_000 / fps, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// Push encoded packets into the ring as video track `stream`.
fn push_all(ring: &mut Ring, stream: u8, packets: impl Iterator<Item = Packet>) {
    for mut p in packets {
        p.stream = stream;
        ring.push(p);
    }
}

/// Longest gap filled by repeating the last picture; longer stalls restart the grid.
const MAX_REPEAT_SECS: i64 = 2;
/// Longest restart a carried-over buffer survives (a game's layer takes about
/// 2 s to reconnect); the gap shows the first new picture.
const MAX_CARRY_GAP_US: i64 = 5_000_000;
/// Slots behind "now" that the cadence timer leaves for real frames (their
/// times can lag their arrival a little).
const FILL_MARGIN: i64 = 3;

/// A timer at the frame cadence that fills idle slots on every pipeline.
fn fill_timer<'l>(
    mainloop: &'l pw::main_loop::MainLoopRc,
    pipes: Vec<Rc<RefCell<Pipeline>>>,
    fps: u32,
) -> pw::loop_::TimerSource<'l> {
    let timer = mainloop.loop_().add_timer(move |_| {
        for p in &pipes {
            if let Err(e) = p.borrow_mut().fill_idle() {
                tracing::debug!("native recorder: filling idle slots: {e:#}");
            }
        }
    });
    let period = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    timer.update_timer(Some(period), Some(period));
    timer
}

fn fail(shared: &Shared, msg: String) {
    let mut f = shared.failed.lock().expect("failed");
    if f.is_none() {
        tracing::warn!("native recorder: {msg}");
        *f = Some(msg);
    }
}

/// Run the capture loop until `stop` fires or the stream fails.
/// Screen mode: one PipeWire node per monitor (several: one video track each).
pub fn run(
    fd: OwnedFd,
    nodes: Vec<u32>,
    settings: Settings,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
) {
    if let Err(e) = run_inner(fd, nodes, settings, shared.clone(), stop) {
        fail(&shared, format!("{e:#}"));
    }
}

/// Open every usable encoder, preferred first.
fn open_backends(settings: &Settings) -> Result<Vec<Box<dyn Backend>>> {
    let mut backends = Vec::new();
    let mut errors = Vec::new();
    for c in backend::candidates(&settings.encoder, settings.device.as_deref())? {
        match backend::open_tuned(
            &c,
            &settings.codec,
            &settings.quality,
            settings.tuning.as_deref(),
            settings.fps,
        ) {
            Ok(b) => backends.push(b),
            Err(e) => errors.push(format!("{c:?}: {e:#}")),
        }
    }
    if backends.is_empty() {
        anyhow::bail!("no usable encoder ({})", errors.join("; "));
    }
    let names: Vec<String> = backends.iter().map(|b| b.describe()).collect();
    tracing::info!("native recorder: candidates {}", names.join(", "));
    Ok(backends)
}

impl crate::window::Sink for Pipeline {
    fn modifiers_for(&mut self, node: Option<&str>, fourcc: u32) -> Vec<u64> {
        self.fourcc = fourcc;
        if self.backends.len() > 1 {
            // The encoder on the GPU the compositor allocates on: zero-copy.
            match self
                .backends
                .iter()
                .position(|b| node.is_some() && b.node().as_deref() == node)
            {
                Some(i) => self.settle_to(i),
                None => self.settle(None),
            }
        }
        self.backends[0].modifiers(fourcc)
    }

    fn frame(
        &mut self,
        size: (u32, u32),
        fourcc: u32,
        modifier: u64,
        pixels: backend::Pixels,
    ) -> bool {
        let t = self.start.elapsed().as_micros() as i64;
        match self.encode_at(t, size, fourcc, modifier, pixels) {
            Ok(_) => {
                self.errors = 0;
                true
            }
            Err(e) => {
                self.errors += 1;
                if self.errors == 1 {
                    tracing::warn!("native recorder window frame: {e:#}");
                }
                false
            }
        }
    }

    fn forget(&mut self, fds: &[i32]) {
        if let Some(b) = self.backends.first_mut() {
            for fd in fds {
                b.forget(backend::Key::Fd(*fd));
            }
        }
    }
}

/// Window mode: one window, through the compositor's window capture.
pub fn run_window(settings: Settings, shared: Arc<Shared>, stop: pw::channel::Receiver<()>) {
    if let Err(e) = run_window_inner(settings, shared.clone(), stop) {
        fail(&shared, format!("{e:#}"));
    }
}

fn run_window_inner(
    settings: Settings,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
) -> Result<()> {
    let backends = open_backends(&settings)?;
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let start = settings.clock.unwrap_or_else(Instant::now);
    let audio_tracks = crate::audio::tracks(&settings.audio_sources, settings.game_mode);
    let target = settings.window.clone();
    let pipe = Rc::new(RefCell::new(Pipeline::new(
        settings,
        shared.clone(),
        backends,
        start,
        Arc::new(Mutex::new(game::ServerConfig::default())),
    )));
    let sink: Rc<RefCell<dyn crate::window::Sink>> = pipe.clone();
    let win = Rc::new(RefCell::new(crate::window::WindowCapture::new(
        target, sink,
    )?));
    let fd = win.borrow().fd()?;
    let w = win.clone();
    let _io = mainloop
        .loop_()
        .add_io(fd, pw::spa::support::system::IoFlags::IN, move |_| {
            w.borrow_mut().dispatch()
        });
    // Look again for the window while it isn't open.
    let w = win.clone();
    let quit = mainloop.clone();
    let failed_shared = shared.clone();
    let finder = mainloop.loop_().add_timer(move |_| {
        let mut w = w.borrow_mut();
        if w.state.failed {
            // Neither buffer kind worked: stop, so the daemon records the screen.
            fail(
                &failed_shared,
                "window capture: the encoder takes no pictures".into(),
            );
            quit.quit();
            return;
        }
        w.tick();
    });
    finder.update_timer(Some(Duration::from_secs(1)), Some(Duration::from_secs(1)));
    let ml_quit = mainloop.clone();
    let _stop = stop.attach(mainloop.loop_(), move |_| ml_quit.quit());
    let audio = crate::audio::AudioThread::spawn(audio_tracks, start, shared.clone());
    let fps = pipe.borrow().settings.fps;
    let fill = fill_timer(&mainloop, vec![pipe.clone()], fps);
    // Pictures are asked for at the recording's frame rate, not as fast as
    // the window draws.
    win.borrow_mut().set_fps(fps);
    let w = win.clone();
    let pump = mainloop.loop_().add_timer(move |_| w.borrow_mut().pump());
    let period = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    pump.update_timer(Some(period), Some(period));
    mainloop.run();
    drop(pump);
    drop(fill);
    drop(audio);
    drop(finder);
    drop(_io);
    drop(win);
    pipe.borrow_mut().reset();
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

/// Game mode: frames only from Clipfall's Vulkan layer, no screen capture.
pub fn run_game(settings: Settings, shared: Arc<Shared>, stop: pw::channel::Receiver<()>) {
    if let Err(e) = run_game_inner(settings, shared.clone(), stop) {
        fail(&shared, format!("{e:#}"));
    }
}

fn run_game_inner(
    settings: Settings,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
) -> Result<()> {
    let backends = open_backends(&settings)?;
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let start = settings.clock.unwrap_or_else(Instant::now);
    let game_cfg = shared.game_cfg.clone();
    let audio_tracks = crate::audio::tracks(&settings.audio_sources, settings.game_mode);
    let pipe = Rc::new(RefCell::new(Pipeline::new(
        settings,
        shared.clone(),
        backends,
        start,
        game_cfg.clone(),
    )));
    pipe.borrow().publish();
    let (game_tx, game_rx) = pw::channel::channel::<game::Event>();
    let pg = pipe.clone();
    let _game_rx = game_rx.attach(mainloop.loop_(), move |ev| pg.borrow_mut().game_event(ev));
    let path =
        pellicle_gamecap::socket_path().context("no runtime directory for the game socket")?;
    // Flatpak games can't reach the runtime dir; each enabled one gets a
    // socket inside its own data folder (which the sandbox already sees).
    let mut paths = vec![path];
    // Games in Steam's container see the home folder, not the runtime dir.
    if let Some(p) = pellicle_gamecap::shared_socket_path()
        && p.parent().is_some_and(|d| d.is_dir())
    {
        paths.push(p);
    }
    for id in &pipe.borrow().settings.games.flatpak {
        if let Some(d) = pellicle_gamecap::policy::flatpak_dir(id)
            && d.parent().is_some_and(|p| p.is_dir())
        {
            paths.push(d.join("game.sock"));
        }
    }
    let _server = game::Server::spawn_many(&paths, game_cfg, move |ev| {
        let _ = game_tx.send(ev);
    })?;
    let ml_quit = mainloop.clone();
    let _stop = stop.attach(mainloop.loop_(), move |_| ml_quit.quit());
    let audio = crate::audio::AudioThread::spawn(audio_tracks, start, shared.clone());
    let fps = pipe.borrow().settings.fps;
    let fill = fill_timer(&mainloop, vec![pipe.clone()], fps);
    mainloop.run();
    drop(fill);
    drop(audio);
    drop(_server);
    pipe.borrow_mut().reset();
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

fn run_inner(
    fd: OwnedFd,
    nodes: Vec<u32>,
    settings: Settings,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
) -> Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd(fd, None)?;
    let start = settings.clock.unwrap_or_else(Instant::now);
    let audio_tracks = crate::audio::tracks(&settings.audio_sources, settings.game_mode);

    let ml_quit = mainloop.clone();
    // Set when we stop on request, so the resulting disconnect isn't reported as a failure.
    let stopping = Rc::new(std::cell::Cell::new(false));
    let stopping_set = stopping.clone();
    let _stop = stop.attach(mainloop.loop_(), move |_| {
        stopping_set.set(true);
        ml_quit.quit()
    });

    // One pipeline (encoder) per monitor, all on one clock.
    let multi = nodes.len() > 1;
    let mut pipes = Vec::new();
    let mut streams = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let backends = open_backends(&settings)?;
        let mut pipe = Pipeline::new(
            settings.clone(),
            shared.clone(),
            backends,
            start,
            Arc::new(Mutex::new(game::ServerConfig::default())),
        );
        if multi {
            pipe = pipe.for_track(i);
        }
        let pipe = Rc::new(RefCell::new(pipe));
        streams.push(screen_stream(
            &core,
            *node,
            pipe.clone(),
            &mainloop,
            shared.clone(),
            stopping.clone(),
        )?);
        pipes.push(pipe);
    }
    // A still screen or an idle monitor sends no frames: keep every track going.
    let idle_timer = fill_timer(&mainloop, pipes.clone(), settings.fps);

    let audio = crate::audio::AudioThread::spawn(audio_tracks, start, shared.clone());

    mainloop.run();
    drop(idle_timer);
    drop(audio);
    for (stream, listener) in streams {
        let _ = stream.disconnect();
        drop(listener);
    }
    for p in &pipes {
        p.borrow_mut().reset();
    }
    // Give PipeWire a moment to flush the disconnect before tearing down.
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

/// Connect a screen-capture stream for `node`, feeding `pipe`.
fn screen_stream<'c>(
    core: &'c pw::core::Core,
    node: u32,
    pipe: Rc<RefCell<Pipeline>>,
    mainloop: &pw::main_loop::MainLoopRc,
    shared: Arc<Shared>,
    stopping: Rc<std::cell::Cell<bool>>,
) -> Result<(pw::stream::StreamBox<'c>, pw::stream::StreamListener<()>)> {
    let (ar, xr) = {
        let p = pipe.borrow();
        let mods_for = |fourcc| {
            let lists: Vec<Vec<u64>> = p.backends.iter().map(|b| b.modifiers(fourcc)).collect();
            backend::merged(&lists)
        };
        (
            mods_for(egl::DRM_FORMAT_ARGB8888),
            mods_for(egl::DRM_FORMAT_XRGB8888),
        )
    };
    let stream = pw::stream::StreamBox::new(
        core,
        "clipfall-recorder",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let (p1, p2) = (pipe.clone(), pipe.clone());
    let (ml1, ml2) = (mainloop.clone(), mainloop.clone());
    let (sh1, sh2) = (shared.clone(), shared.clone());
    let streamed = Rc::new(RefCell::new(false));
    let streamed2 = streamed.clone();
    let stopping2 = stopping.clone();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _old, new| match new {
            pw::stream::StreamState::Streaming => *streamed2.borrow_mut() = true,
            pw::stream::StreamState::Error(e) => {
                fail(&sh1, format!("screen capture stream failed: {e}"));
                ml1.quit();
            }
            pw::stream::StreamState::Unconnected if *streamed2.borrow() && !stopping2.get() => {
                fail(&sh1, "screen sharing ended".into());
                ml1.quit();
            }
            _ => {}
        })
        .param_changed(move |stream, _, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            let mut p = p1.borrow_mut();
            p.reset();
            p.ready = false;
            let Some((needs_fixation, mods)) = modifier_prop(param) else {
                // No modifier: the compositor chose our shared-memory offer.
                p.size = (info.size().width, info.size().height);
                p.shm = true;
                p.settle(None);
                p.ready = true;
                tracing::info!(
                    "native recorder: {}x{} {:?} in shared memory (CPU copy)",
                    p.size.0,
                    p.size.1,
                    info.format()
                );
                let (b, m) = (buffers_pod(true), header_meta_pod());
                let mut params = [
                    Pod::from_bytes(&b).expect("pod"),
                    Pod::from_bytes(&m).expect("pod"),
                ];
                let _ = stream.update_params(&mut params);
                return;
            };
            p.shm = false;
            p.size = (info.size().width, info.size().height);
            p.fourcc = if info.format() == VideoFormat::BGRA {
                egl::DRM_FORMAT_ARGB8888
            } else {
                egl::DRM_FORMAT_XRGB8888
            };
            if needs_fixation {
                let b = format_pod(info.format(), &mods[..1], true, p.settings.fps);
                let mut params = [Pod::from_bytes(&b).expect("pod")];
                let _ = stream.update_params(&mut params);
                return;
            }
            p.modifier = mods[0];
            p.settle(Some(mods[0]));
            p.ready = true;
            tracing::info!(
                "native recorder: {}x{} {:?} modifier {:#x}",
                p.size.0,
                p.size.1,
                info.format(),
                p.modifier
            );
            let (b, m) = (buffers_pod(false), header_meta_pod());
            let mut params = [
                Pod::from_bytes(&b).expect("pod"),
                Pod::from_bytes(&m).expect("pod"),
            ];
            let _ = stream.update_params(&mut params);
        })
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else {
                return;
            };
            let pts_ns = buf
                .find_meta::<spa::buffer::meta::MetaHeader>()
                .map(|h| h.pts());
            let datas = buf.datas_mut();
            if datas.is_empty() {
                return;
            }
            let mut p = p2.borrow_mut();
            if !p.ready {
                return;
            }
            let r = match datas[0].type_() {
                spa::buffer::DataType::DmaBuf if !p.shm => {
                    let planes: Vec<egl::Plane> = datas
                        .iter()
                        .map(|d| egl::Plane {
                            fd: d.fd(),
                            offset: d.chunk().offset(),
                            stride: d.chunk().stride() as u32,
                        })
                        .collect();
                    p.frame(backend::Pixels::DmaBuf(&planes), pts_ns)
                }
                spa::buffer::DataType::MemFd | spa::buffer::DataType::MemPtr if p.shm => {
                    let d = &mut datas[0];
                    let (offset, stride, size) = (
                        d.chunk().offset(),
                        d.chunk().stride().max(0) as u32,
                        d.chunk().size() as usize,
                    );
                    let need = stride as usize * p.size.1 as usize;
                    if size < need || stride < p.size.0 * 4 {
                        return; // empty or damaged-only buffer
                    }
                    let base = if d.type_() == spa::buffer::DataType::MemPtr {
                        d.data().map(|s| s.as_ptr())
                    } else {
                        let fd = d.fd();
                        let (mapoffset, maxsize) =
                            (d.as_raw().mapoffset, d.as_raw().maxsize as usize);
                        p.map(fd, mapoffset, maxsize)
                            .map(|b| unsafe { b.add(mapoffset as usize) })
                    };
                    let Some(base) = base else { return };
                    // SAFETY: the buffer stays queued with us until this callback returns.
                    let data =
                        unsafe { std::slice::from_raw_parts(base.add(offset as usize), need) };
                    p.frame(backend::Pixels::Shm { data, stride }, pts_ns)
                }
                _ => return,
            };
            match r {
                Ok(()) => p.errors = 0,
                Err(e) => {
                    p.errors += 1;
                    if p.errors == 1 {
                        tracing::warn!("native recorder frame: {e:#}");
                    }
                    if p.errors >= MAX_CONSECUTIVE_ERRORS {
                        fail(&sh2, format!("{e:#}"));
                        ml2.quit();
                    }
                }
            }
        })
        .register()?;

    let fps = pipe.borrow().settings.fps;
    let mut fmts: Vec<Vec<u8>> = Vec::new();
    if !ar.is_empty() {
        fmts.push(format_pod(VideoFormat::BGRA, &ar, false, fps));
    }
    if !xr.is_empty() {
        fmts.push(format_pod(VideoFormat::BGRx, &xr, false, fps));
    }
    // Shared memory last: only when no DMA-BUF layout is shared with the
    // compositor (another GPU, or a compositor without DMA-BUF screencast).
    fmts.push(format_pod(VideoFormat::BGRx, &[], false, fps));
    fmts.push(format_pod(VideoFormat::BGRA, &[], false, fps));
    let mut params: Vec<&Pod> = fmts
        .iter()
        .map(|b| Pod::from_bytes(b).expect("pod"))
        .collect();
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT,
        &mut params,
    )?;

    Ok((stream, listener))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::fd::AsRawFd;
    use std::sync::mpsc::RecvTimeoutError;

    use pellicle_gamecap::{self as proto, Hello, MemoryKind, Msg, PlaneLayout};

    use super::*;
    use crate::backend::tests::{BARS, H, W};
    use crate::backend::{Choice, Pixels};
    use crate::vkprobe::VkGpu;

    #[test]
    fn frame_time_trusts_only_plausible_headers() {
        let start = 1_000_000_000u64;
        // Presented 8 ms before it arrived.
        assert_eq!(frame_time(Some(1_992_000_000), start, 1_000_000), 992_000);
        // No header, a zero time, the future, or another clock: arrival.
        assert_eq!(frame_time(None, start, 1_000_000), 1_000_000);
        assert_eq!(frame_time(Some(0), start, 1_000_000), 1_000_000);
        assert_eq!(frame_time(Some(2_005_000_000), start, 1_000_000), 1_000_000);
        assert_eq!(frame_time(Some(1_700_000_000), start, 1_000_000), 1_000_000);
    }

    #[test]
    fn keyframes_fall_on_shared_seconds_with_several_monitors() {
        // One monitor: a keyframe a second after the last.
        assert!(key_due(None, 5, false, KEYFRAME_US));
        assert!(!key_due(Some(400_000), 1_300_000, false, KEYFRAME_US));
        assert!(key_due(Some(400_000), 1_400_000, false, KEYFRAME_US));
        // Several: on each new whole second, whatever the grid's offset, so
        // two tracks 7 ms apart key the same second.
        for offset in [0, 7_000] {
            let keys: Vec<i64> = (0..120)
                .scan(None, |last, n| {
                    let at = offset + n * 1_000_000 / 30;
                    let k = key_due(*last, at, true, KEYFRAME_US);
                    if k {
                        *last = Some(at);
                    }
                    Some(k.then_some(at / 1_000_000))
                })
                .flatten()
                .collect();
            assert_eq!(keys, vec![0, 1, 2, 3], "offset {offset}");
        }
    }

    /// One fake-game run: desktop frames of `desktop` size, then a producer
    /// thread streams W x H colour bars over the socket like the layer would.
    pub(crate) fn fake_game_run(index: usize, name: &str, choice: &Choice, desktop: (u32, u32)) {
        let label = format!("{name}, desktop {}x{}", desktop.0, desktop.1);
        let shared = Arc::new(Shared::new(60));
        let settings = Settings {
            codec: "hevc".into(),
            quality: "ultra".into(),
            fps: 30,
            audio_sources: vec![],
            game_mode: true,
            encoder: "auto".into(),
            device: None,
            games: pellicle_gamecap::policy::Local {
                allow: vec!["vkgears".into()],
                ..Default::default()
            },
            window: Default::default(),
            clock: None,
            carry_slot: None,
            tuning: None,
            gop_us: KEYFRAME_US,
        };
        let be = backend::open(choice, "hevc", "ultra", 30).unwrap();
        let game_cfg = Arc::new(Mutex::new(game::ServerConfig::default()));
        let mut p = Pipeline::new(
            settings,
            shared.clone(),
            vec![be],
            Instant::now(),
            game_cfg.clone(),
        );
        p.fourcc = egl::DRM_FORMAT_XRGB8888;
        p.modifier = egl::DRM_FORMAT_MOD_INVALID;
        p.size = desktop;
        p.shm = true;
        p.settle(None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.sock");
        let (tx, rx) = std::sync::mpsc::channel();
        let server = game::Server::spawn(&path, game_cfg, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();

        // Desktop: plain grey.
        let grey = vec![128u8; (desktop.0 * desktop.1 * 4) as usize];
        for _ in 0..15 {
            p.frame(
                Pixels::Shm {
                    data: &grey,
                    stride: desktop.0 * 4,
                },
                None,
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(34));
        }

        let sock_path = path.clone();
        let producer = std::thread::spawn(move || produce(index, &sock_path, 45));
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ev) => p.game_event(ev),
                Err(RecvTimeoutError::Timeout) if producer.is_finished() => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let sent = producer.join().unwrap();
        drop(server);
        while let Ok(ev) = rx.try_recv() {
            p.game_event(ev);
        }
        assert!(
            p.game.client.is_none() && p.game.swapchains.is_empty(),
            "{label}: game state left over"
        );
        p.reset();

        // Save everything buffered and decode it fully.
        let packets = shared.ring.lock().unwrap().window(None);
        let params = shared.params.lock().unwrap().clone().unwrap();
        let out = dir.path().join("clip.mkv");
        crate::mux::write_mkv(
            &out,
            &crate::mux::VideoTrack::only(params.clone()),
            &[],
            &packets,
        )
        .unwrap();
        let errs = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out)
            // Keep the clip's own (variable) timestamps; a constant-rate
            // output would round neighbouring frames onto one tick.
            .args([
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1:1000000",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            errs.stderr.is_empty(),
            "{label}: decode errors: {}",
            String::from_utf8_lossy(&errs.stderr)
        );
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v",
                "-show_entries",
                "stream=width,height,nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(&out)
            .output()
            .unwrap();
        let info = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        let f: Vec<u32> = info.split(',').map(|x| x.parse().unwrap_or(0)).collect();
        eprintln!("{label}: sent {sent} game frames; clip {info}");
        assert_eq!((f[0], f[1]), (W, H), "{label}: clip size");
        let expect_min = if desktop == (W, H) {
            sent * 2 / 3 + 10
        } else {
            sent * 2 / 3
        };
        assert!(f[2] >= expect_min, "{label}: only {} frames", f[2]);
        // The last frame shows the bars.
        let raw = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-sseof", "-0.2", "-i"])
            .arg(&out)
            .args([
                "-vf",
                "scale=out_range=full",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap()
            .stdout;
        assert_eq!(raw.len(), (W * H * 3) as usize, "{label}: last frame");
        for (i, want) in BARS.iter().enumerate() {
            let x = (i as u32 * W / 8) + W / 16;
            let o = (((H / 2) * W + x) * 3) as usize;
            for c in 0..3 {
                assert!(
                    (raw[o + c] as i32 - want[c] as i32).abs() <= 6,
                    "{label}: bar {i} {:?}",
                    &raw[o..o + 3]
                );
            }
        }
    }

    /// The layer's side of the protocol, with real exported images.
    fn produce(index: usize, path: &std::path::Path, frames: u32) -> u32 {
        let gpu = VkGpu::open(index);
        let sock = proto::connect(path).unwrap();
        let fd = sock.as_raw_fd();
        proto::send(
            fd,
            &Msg::Hello(Hello {
                version: proto::VERSION,
                pid: std::process::id(),
                render_major: gpu.render.0,
                render_minor: gpu.render.1,
                steam_app_id: 1,
                flatpak_id: String::new(),
                forced: false,
                exe: "fake-game".into(),
            }),
            &[],
        )
        .unwrap();
        let wait_msg = |ms: i32| -> Option<Msg> {
            let mut p = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut p, 1, ms) } != 1 {
                return None;
            }
            proto::recv(fd).ok().flatten().map(|(m, _)| m)
        };
        let cfg = match wait_msg(5000) {
            Some(Msg::Config(c)) => c,
            other => panic!("no config: {other:?}"),
        };
        let modifier = match cfg.kind {
            MemoryKind::Opaque => None,
            MemoryKind::DmaBuf => Some(
                gpu.exportable_modifiers()
                    .into_iter()
                    .find(|(m, _)| cfg.modifiers.contains(m))
                    .expect("shared modifier"),
            ),
        };
        let images: Vec<_> = (0..3).map(|_| gpu.export_bars(modifier)).collect();
        let fds: Vec<i32> = images.iter().map(|e| e.fd.as_raw_fd()).collect();
        proto::send(
            fd,
            &Msg::Swapchain(proto::Swapchain {
                id: 1,
                width: W,
                height: H,
                fourcc: egl::DRM_FORMAT_XRGB8888,
                kind: cfg.kind,
                modifier: images[0].modifier,
                size: images[0].size,
                images: 3,
                planes: images[0]
                    .planes
                    .iter()
                    .map(|(o, s)| PlaneLayout {
                        offset: *o,
                        stride: *s,
                    })
                    .collect(),
            }),
            &fds,
        )
        .unwrap();
        let mut free = [true; 3];
        let mut sent = 0;
        let started = Instant::now();
        while sent < frames && started.elapsed() < Duration::from_secs(20) {
            while let Ok(Some((m, _))) = proto::recv(fd) {
                if let Msg::Release { index, .. } = m {
                    free[index as usize] = true;
                }
            }
            let Some(i) = free.iter().position(|f| *f) else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            let sync = gpu.frame_signal();
            if proto::send(
                fd,
                &Msg::Frame {
                    swapchain: 1,
                    index: i as u32,
                    present_ns: proto::monotonic_ns(),
                    sync: true,
                },
                &[sync.as_raw_fd()],
            )
            .is_ok()
            {
                free[i] = false;
                sent += 1;
            }
            std::thread::sleep(Duration::from_millis(33));
        }
        std::thread::sleep(Duration::from_millis(200));
        let _ = proto::send(fd, &Msg::Retire { swapchain: 1 }, &[]);
        std::thread::sleep(Duration::from_millis(200));
        for e in images {
            gpu.destroy(e);
        }
        sent
    }

    /// What [`record_game`] leaves: the clip (`None` when no game frame
    /// arrived) and the test's folder (capture log and anything the game wrote).
    struct Recorded {
        clip: Option<std::path::PathBuf>,
        dir: tempfile::TempDir,
    }

    /// A game-mode pipeline on `node` recording whatever `game` starts under
    /// headless gamescope (for `secs`). Panics when the clip doesn't decode
    /// cleanly.
    fn record_game(
        node: &str,
        allow: &str,
        secs: u64,
        game: impl FnOnce(&std::path::Path, &mut std::process::Command),
        out_name: &str,
    ) -> Recorded {
        let choice = crate::vkprobe::backend_for(node).expect("encoder for the GPU");
        let shared = Arc::new(Shared::new(60));
        let settings = Settings {
            codec: std::env::var("CLIPFALL_TEST_CODEC").unwrap_or_else(|_| "hevc".into()),
            quality: "ultra".into(),
            fps: std::env::var("CLIPFALL_TEST_FPS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            audio_sources: vec![],
            game_mode: true,
            encoder: "auto".into(),
            device: None,
            games: pellicle_gamecap::policy::Local {
                allow: vec![allow.into()],
                ..Default::default()
            },
            window: Default::default(),
            clock: None,
            carry_slot: None,
            tuning: None,
            gop_us: KEYFRAME_US,
        };
        let be = backend::open(&choice, &settings.codec, "ultra", settings.fps).unwrap();
        let game_cfg = Arc::new(Mutex::new(game::ServerConfig::default()));
        let mut p = Pipeline::new(
            settings,
            shared.clone(),
            vec![be],
            Instant::now(),
            game_cfg.clone(),
        );
        p.fourcc = egl::DRM_FORMAT_XRGB8888;
        p.settle(None);
        let dir = tempfile::tempdir().unwrap();
        // CLIPFALL_TEST_SESSION=1 also records the whole run as a full session.
        let session = std::env::var_os("CLIPFALL_TEST_SESSION").map(|_| {
            let (tap_tx, tap_rx) = std::sync::mpsc::sync_channel(crate::ring::TAP_BACKLOG);
            let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
            shared.ring.lock().unwrap().set_tap(Some(tap_tx));
            let (sh, sdir) = (shared.clone(), dir.path().join("Sessions"));
            std::fs::create_dir_all(&sdir).unwrap();
            let fps = p.settings.fps;
            let t = std::thread::spawn(move || crate::session_thread(tap_rx, sh, sdir, fps, ev_tx));
            (t, ev_rx, Instant::now())
        });
        let runtime = dir.path().join("run");
        let (tx, rx) = std::sync::mpsc::channel();
        let server = game::Server::spawn(&runtime.join("game.sock"), game_cfg, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();

        // gamescope on the GPU under test, so the game renders there too.
        let id = |f: &str| {
            let dev = node.trim_start_matches("/dev/dri/");
            std::fs::read_to_string(format!("/sys/class/drm/{dev}/device/{f}"))
                .unwrap()
                .trim()
                .trim_start_matches("0x")
                .to_string()
        };
        let mut cmd = std::process::Command::new("gamescope");
        cmd.args(["--backend", "headless", "--prefer-vk-device"])
            .arg(format!("{}:{}", id("vendor"), id("device")))
            .args(["-W", "1280", "-H", "720", "--", "env"])
            .arg(format!("CLIPFALL_RUNTIME_DIR={}", runtime.display()))
            // Keep the player's real choices out of the test.
            .arg(format!("CLIPFALL_CONFIG_DIR={}", dir.path().display()));
        game(dir.path(), &mut cmd);
        cmd.env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("gamescope");
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
                p.game_event(ev);
            }
        }
        // Only stop what this test started.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let _ = child.wait();
        let t_end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < t_end {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
                p.game_event(ev);
            }
        }
        drop(server);
        while let Ok(ev) = rx.try_recv() {
            p.game_event(ev);
        }
        let log = std::fs::read_to_string(dir.path().join("capture.log")).unwrap_or_default();
        eprintln!("--- capture log ---\n{log}-------------------");
        p.reset();
        if let Some((t, mut ev_rx, started)) = session {
            let ran = started.elapsed().as_secs_f64();
            shared.ring.lock().unwrap().set_tap(None);
            t.join().unwrap();
            let mut files = vec![];
            while let Ok(ev) = ev_rx.try_recv() {
                if let crate::config::RecorderEvent::SessionSaved(f) = ev {
                    files.push(f);
                }
            }
            assert_eq!(files.len(), 1, "one session file: {files:?}");
            let f = &files[0];
            let errs = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(f)
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            assert!(
                errs.stderr.is_empty(),
                "session decode errors: {}",
                String::from_utf8_lossy(&errs.stderr)
            );
            let probe = |what: &str| {
                let o = std::process::Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-select_streams",
                        "v",
                        "-show_entries",
                        what,
                        "-of",
                        "csv=p=0",
                    ])
                    .arg(f)
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&o.stdout).trim().to_string()
            };
            let dur: f64 = probe("format=duration").parse().unwrap();
            let pts: Vec<i64> = probe("packet=pts")
                .lines()
                .filter_map(|l| l.parse().ok())
                .collect();
            let gaps: std::collections::BTreeSet<i64> =
                pts.windows(2).map(|w| w[1] - w[0]).collect();
            eprintln!(
                "session {} : {dur:.1} s of a {ran:.1} s run, frame gaps {gaps:?} ms, rate {}",
                f.display(),
                probe("stream=avg_frame_rate")
            );
            // The game starts a moment after the session does.
            assert!(
                dur > ran - 4.0 && dur <= ran + 0.5,
                "session covers the run ({dur} of {ran} s)"
            );
            assert!(gaps.len() <= 2, "constant frame rate: {gaps:?}");
        }
        let packets = shared.ring.lock().unwrap().window(None);
        if packets.is_empty() {
            return Recorded { clip: None, dir };
        }
        let params = shared.params.lock().unwrap().clone().unwrap();
        let out = std::env::temp_dir().join(out_name);
        crate::mux::write_mkv(
            &out,
            &crate::mux::VideoTrack::only(params.clone()),
            &[],
            &packets,
        )
        .unwrap();
        let errs = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args([
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1:1000000",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            errs.stderr.is_empty(),
            "decode errors: {}",
            String::from_utf8_lossy(&errs.stderr)
        );
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v",
                "-show_entries",
                "stream=width,height,nb_read_frames:format=duration",
                "-of",
                "compact=p=0",
            ])
            .arg(&out)
            .output()
            .unwrap();
        eprintln!(
            "clip {} : {}",
            out.display(),
            String::from_utf8_lossy(&probe.stdout).trim()
        );
        Recorded {
            clip: Some(out),
            dir,
        }
    }

    /// One frame of `clip` (at `at` seconds), scaled down to `w`x`h`, as `fmt` bytes.
    fn frame_of(clip: &std::path::Path, at: &str, w: u32, h: u32, fmt: &str) -> Vec<u8> {
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-ss", at, "-i"])
            .arg(clip)
            .args(["-frames:v", "1", "-vf"])
            .arg(format!("scale={w}:{h}:flags=area,format={fmt}"))
            .args(["-f", "rawvideo", "-"])
            .output()
            .unwrap()
            .stdout
    }

    /// Where the shim and test app were built: `target/debug`, or the
    /// profile in `CLIPFALL_TEST_PROFILE` (`release` to test what installs ship).
    fn built(name: &str) -> std::path::PathBuf {
        let profile = std::env::var("CLIPFALL_TEST_PROFILE").unwrap_or_else(|_| "debug".into());
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(profile)
            .join(name)
    }

    /// `CLIPFALL_TEST_E2E_DRIVER=radeon` picks the AMD iGPU, else NVIDIA.
    fn e2e_node() -> (&'static str, bool) {
        let radeon = std::env::var("CLIPFALL_TEST_E2E_DRIVER").is_ok_and(|v| v == "radeon");
        if radeon {
            ("/dev/dri/renderD129", true)
        } else {
            ("/dev/dri/renderD128", false)
        }
    }

    /// The real layer, in vkgears under headless gamescope, into a real
    /// pipeline. Needs GPUs, gamescope, vkgears and the built layer:
    ///   cargo build -p pellicle-vklayer && \
    ///   cargo test -p pellicle-recorder vk_layer_e2e -- --ignored --nocapture
    /// `CLIPFALL_TEST_E2E_DRIVER=radeon` runs vkgears on RADV instead of NVIDIA.
    #[test]
    #[ignore]
    fn vk_layer_e2e() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lib = root.join("target/debug/libclipfall_vklayer.so");
        assert!(lib.exists(), "build clipfall-vklayer first");
        let (node, radeon) = e2e_node();
        let out = record_game(
            node,
            "vkgears",
            8,
            |dir, cmd| {
                let layer_dir = dir.join("layer");
                std::fs::create_dir_all(&layer_dir).unwrap();
                std::fs::copy(&lib, layer_dir.join("libclipfall_vklayer.so")).unwrap();
                std::fs::copy(
                    root.join("crates/pellicle-vklayer/manifest/clipfall_capture_test.json"),
                    layer_dir.join("clipfall_capture_test.json"),
                )
                .unwrap();
                cmd.arg(format!("VK_LAYER_PATH={}", layer_dir.display()))
                    .arg("VK_INSTANCE_LAYERS=VK_LAYER_CLIPFALL_capture_test")
                    // vkgears isn't a Steam game: force capture, as a player would.
                    .arg("CLIPFALL_CAPTURE=1")
                    // Keep an installed copy of the layer (implicit) out of the test.
                    .arg("CLIPFALL_CAPTURE_DISABLE=1")
                    .arg(format!(
                        "CLIPFALL_LAYER_LOG={}",
                        dir.join("capture.log").display()
                    ));
                if radeon {
                    cmd.arg("VK_DRIVER_FILES=/usr/share/vulkan/icd.d/radeon_icd.json");
                }
                cmd.arg("vkgears");
            },
            "clipfall-layer-e2e.mkv",
        )
        .clip
        .expect("no game frames arrived");
        // vkgears isn't black.
        let stats = frame_of(&out, "2", 64, 64, "gray");
        let max = stats.iter().copied().max().unwrap_or(0);
        assert!(max > 60, "frame looks black (max {max})");
    }

    /// One screen that goes still: the cadence fill keeps the track on the
    /// grid while no frames come, so the next frame repeats at most a few
    /// slots (no burst of up to 2 s of encodes):
    ///   cargo test -p pellicle-recorder still_screen_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn still_screen_live() {
        let size = (320u32, 180u32);
        let shared = Arc::new(Shared::new(60));
        let settings = Settings {
            codec: "hevc".into(),
            quality: "ultra".into(),
            fps: 30,
            audio_sources: vec![],
            game_mode: false,
            encoder: "auto".into(),
            device: None,
            games: Default::default(),
            window: Default::default(),
            clock: None,
            carry_slot: None,
            tuning: None,
            gop_us: KEYFRAME_US,
        };
        let choice = backend::candidates("auto", None).unwrap().remove(0);
        let be = backend::open(&choice, "hevc", "ultra", 30).unwrap();
        let mut p = Pipeline::new(
            settings,
            shared.clone(),
            vec![be],
            Instant::now(),
            Arc::new(Mutex::new(game::ServerConfig::default())),
        );
        p.fourcc = egl::DRM_FORMAT_XRGB8888;
        p.modifier = egl::DRM_FORMAT_MOD_INVALID;
        p.size = size;
        p.shm = true;
        p.settle(None);
        let grey = vec![128u8; (size.0 * size.1 * 4) as usize];
        let frame = |p: &mut Pipeline| {
            p.frame(
                Pixels::Shm {
                    data: &grey,
                    stride: size.0 * 4,
                },
                None,
            )
            .unwrap()
        };
        let held = |sh: &Shared| sh.ring.lock().unwrap().window(None).len();
        for _ in 0..10 {
            frame(&mut p);
            std::thread::sleep(Duration::from_millis(33));
        }
        // Still for 1.5 s, the timer ticking at the frame cadence.
        let mut most = 0;
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(1500) {
            let before = held(&shared);
            p.fill_idle().unwrap();
            most = most.max(held(&shared) - before);
            std::thread::sleep(Duration::from_millis(33));
        }
        let before = held(&shared);
        frame(&mut p);
        let burst = held(&shared) - before;
        p.reset();
        assert!(most <= 3, "a fill encoded {most} pictures at once");
        assert!(
            burst <= FILL_MARGIN as usize + 2,
            "the next frame encoded {burst}"
        );
        let pts: Vec<i64> = shared
            .ring
            .lock()
            .unwrap()
            .window(None)
            .iter()
            .map(|p| p.pts_us)
            .collect();
        let gaps: Vec<i64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
        eprintln!(
            "{} pictures, most per fill {most}, burst {burst}",
            pts.len()
        );
        assert!(pts.len() >= 50, "{} pictures", pts.len());
        assert!(
            gaps.iter().all(|g| (33_000..=34_000).contains(g)),
            "off the 30 fps grid: {gaps:?}"
        );
    }

    /// Two monitors through two real encoders on one thread (by default the
    /// first and last encoders found: NVENC and VA-API on the iGPU here), at
    /// different sizes. The second monitor goes idle after half a second;
    /// its track is kept going by `fill_idle`. Saves the last 2 s and checks
    /// both tracks decode, start together and run the whole length:
    ///   cargo test -p pellicle-recorder two_monitors_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn two_monitors_live() {
        let choices = backend::candidates("auto", None).unwrap();
        let picks = [choices[0].clone(), choices[choices.len() - 1].clone()];
        let sizes = [(640u32, 360u32), (480u32, 270u32)];
        let shared = Arc::new(Shared::new(60));
        *shared.video_titles.lock().unwrap() = vec!["A".into(), "B".into()];
        let settings = Settings {
            codec: "hevc".into(),
            quality: "ultra".into(),
            fps: 30,
            audio_sources: vec![],
            game_mode: false,
            encoder: "auto".into(),
            device: None,
            games: Default::default(),
            window: Default::default(),
            clock: None,
            carry_slot: None,
            tuning: None,
            gop_us: KEYFRAME_US,
        };
        let start = Instant::now();
        let mut pipes: Vec<Pipeline> = picks
            .iter()
            .zip(sizes)
            .enumerate()
            .map(|(i, (c, size))| {
                let be = backend::open(c, "hevc", "ultra", 30).unwrap();
                let mut p = Pipeline::new(
                    settings.clone(),
                    shared.clone(),
                    vec![be],
                    start,
                    Arc::new(Mutex::new(game::ServerConfig::default())),
                )
                .for_track(i);
                p.fourcc = egl::DRM_FORMAT_XRGB8888;
                p.modifier = egl::DRM_FORMAT_MOD_INVALID;
                p.size = size;
                p.shm = true;
                p.settle(None);
                p.ready = true;
                eprintln!("monitor {i}: {}", p.backends[0].describe());
                p
            })
            .collect();
        let pictures: Vec<Vec<u8>> = sizes
            .iter()
            .map(|(w, h)| vec![150u8; (w * h * 4) as usize])
            .collect();
        let mut last_fill = Instant::now();
        while start.elapsed() < Duration::from_millis(3500) {
            for (i, p) in pipes.iter_mut().enumerate() {
                if i == 0 || start.elapsed() < Duration::from_millis(500) {
                    p.frame(
                        Pixels::Shm {
                            data: &pictures[i],
                            stride: sizes[i].0 * 4,
                        },
                        None,
                    )
                    .unwrap();
                }
            }
            if last_fill.elapsed() >= Duration::from_millis(100) {
                for p in &mut pipes {
                    p.fill_idle().unwrap();
                }
                last_fill = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(33));
        }
        for p in &mut pipes {
            p.reset();
        }
        let first = shared.params.lock().unwrap().clone().unwrap();
        let video = shared.video_tracks(first);
        assert_eq!(video.len(), 2, "both encoders' parameters");
        let packets = shared.ring.lock().unwrap().window(Some(2));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("two.mkv");
        crate::mux::write_mkv_at(&out, &video, &[], &packets, Some(30)).unwrap();
        for i in 0..2 {
            let errs = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&out)
                .args(["-map", &format!("0:v:{i}"), "-f", "null", "-"])
                .output()
                .unwrap();
            if !errs.stderr.is_empty() {
                let stream = crate::ring::video_stream(i);
                let ts: Vec<(i64, bool)> = packets
                    .iter()
                    .filter(|p| p.stream == stream)
                    .map(|p| (p.pts_us, p.key))
                    .collect();
                eprintln!("track {i} packets: {ts:?}");
                let t0: Vec<i64> = packets
                    .iter()
                    .filter(|p| p.stream == 0)
                    .map(|p| p.pts_us)
                    .collect();
                let mut gaps: Vec<i64> = t0.windows(2).map(|w| w[1] - w[0]).collect();
                gaps.sort_unstable();
                eprintln!("track 0 gaps: {gaps:?}");
            }
            assert!(
                errs.stderr.is_empty(),
                "track {i}: {}",
                String::from_utf8_lossy(&errs.stderr)
            );
        }
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-show_entries"])
            .arg("stream=width,nb_read_frames,start_time:stream_tags=title")
            .args(["-of", "csv=p=0"])
            .arg(&out)
            .output()
            .unwrap();
        let info = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        eprintln!("two monitors: {info}");
        let rows: Vec<Vec<String>> = info
            .lines()
            .map(|l| l.split(',').map(String::from).collect())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0][0].as_str(), rows[1][0].as_str()), ("640", "480"));
        let starts: Vec<f64> = rows.iter().map(|r| r[1].parse().unwrap()).collect();
        assert!(
            (starts[0] - starts[1]).abs() < 0.05,
            "start together: {starts:?}"
        );
        let frames: Vec<i64> = rows.iter().map(|r| r[2].parse().unwrap()).collect();
        // The idle monitor still covers the clip (repeated pictures).
        assert!(frames[0] >= 55, "{frames:?}");
        assert!((frames[0] - frames[1]).abs() <= 6, "{frames:?}");
    }

    /// A PipeWire video node from GStreamer's test source (like a portal's
    /// monitor stream, in shared memory). Killed on drop.
    struct TestNode(std::process::Child);

    impl Drop for TestNode {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn test_node(name: &str, pattern: &str, size: (u32, u32)) -> (TestNode, u32) {
        let child = std::process::Command::new("gst-launch-1.0")
            .args(["-q", "videotestsrc", "is-live=true"])
            .arg(format!("pattern={pattern}"))
            .arg("!")
            .arg(format!(
                "video/x-raw,format=BGRx,width={},height={},framerate=30/1",
                size.0, size.1
            ))
            .args(["!", "pipewiresink", "mode=provide"])
            .arg(format!("stream-properties=props,node.name={name}"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("gst-launch-1.0 with pipewiresink");
        let node = TestNode(child);
        for _ in 0..50 {
            let out = std::process::Command::new("pw-cli")
                .args(["ls", "Node"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let mut id = None;
            for line in text.lines() {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("id ") {
                    id = rest.split(',').next().and_then(|x| x.parse::<u32>().ok());
                } else if l == format!("node.name = \"{name}\"") {
                    return (node, id.unwrap());
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("{name} never appeared");
    }

    /// Screen mode's real path (`run`) on synthetic PipeWire nodes in the
    /// session's PipeWire (no portal): one node as before, then two at
    /// different sizes, each on its own encoder and track. Short and small.
    ///   cargo test -p pellicle-recorder screen_streams_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn screen_streams_live() {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::INFO)
            .try_init();
        crate::PW_INIT.call_once(pipewire::init);
        let runtime = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let sizes = [(320u32, 180u32), (256u32, 144u32)];
        let (_a, a) = test_node("clipfall-test-a", "smpte", sizes[0]);
        let (_b, b) = test_node("clipfall-test-b", "ball", sizes[1]);
        for nodes in [vec![a], vec![a, b]] {
            let n = nodes.len();
            let shared = Arc::new(Shared::new(60));
            if n > 1 {
                *shared.video_titles.lock().unwrap() = vec!["A".into(), "B".into()];
            }
            let settings = Settings {
                codec: "hevc".into(),
                quality: "ultra".into(),
                fps: 30,
                audio_sources: vec![],
                game_mode: false,
                encoder: std::env::var("CLIPFALL_TEST_ENCODER").unwrap_or_else(|_| "auto".into()),
                device: None,
                games: Default::default(),
                window: Default::default(),
                clock: None,
                carry_slot: None,
                tuning: None,
                gop_us: KEYFRAME_US,
            };
            let sock = std::os::unix::net::UnixStream::connect(format!("{runtime}/pipewire-0"))
                .expect("session PipeWire");
            let fd: OwnedFd = sock.into();
            let (stop_tx, stop_rx) = pw::channel::channel::<()>();
            let sh = shared.clone();
            let t = std::thread::spawn(move || run(fd, nodes, settings, sh, stop_rx));
            std::thread::sleep(Duration::from_millis(3500));
            let _ = stop_tx.send(());
            t.join().unwrap();
            assert!(
                shared.failed.lock().unwrap().is_none(),
                "{:?}",
                shared.failed.lock().unwrap()
            );
            let first = shared
                .params
                .lock()
                .unwrap()
                .clone()
                .expect("frames arrived");
            let video = shared.video_tracks(first);
            assert_eq!(video.len(), n, "a track per node");
            let packets = shared.ring.lock().unwrap().window(None);
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("screen.mkv");
            crate::mux::write_mkv(&out, &video, &[], &packets).unwrap();
            let probe = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-count_frames", "-show_entries"])
                .arg("stream=width,nb_read_frames,start_time")
                .args(["-of", "csv=p=0"])
                .arg(&out)
                .output()
                .unwrap();
            let info = String::from_utf8_lossy(&probe.stdout).trim().to_string();
            eprintln!("{n} node(s): {info}");
            let rows: Vec<Vec<String>> = info
                .lines()
                .map(|l| l.split(',').map(String::from).collect())
                .collect();
            assert_eq!(rows.len(), n);
            for (i, r) in rows.iter().enumerate() {
                assert_eq!(r[0], sizes[i].0.to_string());
                let frames: u32 = r[2].parse().unwrap();
                assert!(frames >= 45, "track {i}: {frames} frames");
                let errs = std::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&out)
                    .args(["-map", &format!("0:v:{i}"), "-f", "null", "-"])
                    .output()
                    .unwrap();
                assert!(
                    errs.stderr.is_empty(),
                    "track {i}: {}",
                    String::from_utf8_lossy(&errs.stderr)
                );
            }
        }
    }

    /// Window capture of a real window (read-only), e.g.
    ///   CLIPFALL_TEST_WINDOW=Waydroid cargo test -p pellicle-recorder window_capture_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn window_capture_live() {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::DEBUG)
            .try_init();
        let app = std::env::var("CLIPFALL_TEST_WINDOW").expect("CLIPFALL_TEST_WINDOW=<app id>");
        assert!(
            crate::window::available(),
            "compositor lacks window capture"
        );
        let shared = Arc::new(Shared::new(60));
        let settings = Settings {
            codec: std::env::var("CLIPFALL_TEST_CODEC").unwrap_or_else(|_| "hevc".into()),
            quality: "ultra".into(),
            fps: 60,
            audio_sources: vec![],
            game_mode: true,
            encoder: std::env::var("CLIPFALL_TEST_ENCODER").unwrap_or_else(|_| "auto".into()),
            device: None,
            games: Default::default(),
            window: crate::window::Target {
                app_ids: vec![app],
                title: None,
            },
            clock: None,
            carry_slot: None,
            tuning: None,
            gop_us: KEYFRAME_US,
        };
        let target = settings.window.clone();
        let backends = open_backends(&settings).unwrap();
        let pipe = Rc::new(RefCell::new(Pipeline::new(
            settings,
            shared.clone(),
            backends,
            Instant::now(),
            Arc::new(Mutex::new(game::ServerConfig::default())),
        )));
        let sink: Rc<RefCell<dyn crate::window::Sink>> = pipe.clone();
        let mut win = crate::window::WindowCapture::new(target, sink).unwrap();
        // CLIPFALL_TEST_UNPACED=1: copy as fast as the window draws (the old
        // behaviour), for comparison.
        let paced = std::env::var_os("CLIPFALL_TEST_UNPACED").is_none();
        if paced {
            win.set_fps(60);
        }
        let fd = win.fd().unwrap();
        let start = Instant::now();
        let until = start + Duration::from_secs(5);
        while Instant::now() < until {
            let mut p = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Wake at least every frame time, like the cadence timer.
            unsafe { libc::poll(&mut p, 1, 16) };
            win.dispatch();
            win.pump();
        }
        let secs = start.elapsed().as_secs_f64();
        let (copies, px) = (win.state.copies, win.state.damaged_px);
        eprintln!(
            "{:.1} copies/s, {:.2} Mpx hinted per copy",
            copies as f64 / secs,
            px as f64 / copies.max(1) as f64 / 1e6
        );
        assert!(
            !paced || copies as f64 / secs <= 63.0,
            "copies outpace 60 fps"
        );
        drop(win);
        pipe.borrow_mut().reset();
        let frames = shared.frames.load(Ordering::Relaxed);
        let packets = shared.ring.lock().unwrap().window(None);
        assert!(
            frames > 0 && !packets.is_empty(),
            "no frames from the window"
        );
        let params = shared.params.lock().unwrap().clone().unwrap();
        let out = std::env::temp_dir().join("clipfall-window-test.mkv");
        crate::mux::write_mkv(
            &out,
            &crate::mux::VideoTrack::only(params.clone()),
            &[],
            &packets,
        )
        .unwrap();
        let errs = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            errs.stderr.is_empty(),
            "decode errors: {}",
            String::from_utf8_lossy(&errs.stderr)
        );
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v",
                "-count_frames",
                "-show_entries",
                "stream=width,height,nb_read_frames,avg_frame_rate:format=duration",
                "-of",
                "compact=p=0",
            ])
            .arg(&out)
            .output()
            .unwrap();
        eprintln!(
            "window clip {} : {} ({frames} pictures in)",
            out.display(),
            String::from_utf8_lossy(&probe.stdout)
                .trim()
                .replace('\n', " ")
        );
    }

    /// The OpenGL shim, through its launcher, in a test app that draws four
    /// coloured quadrants under headless gamescope. Checks the colours land in
    /// the right corners (no red/blue swap, no upside-down frame). Needs GPUs,
    /// gamescope and the built shim:
    ///   cargo build -p pellicle-glcap --bins --examples && \
    ///   cargo test -p pellicle-recorder gl_shim_e2e -- --ignored --nocapture
    /// `CLIPFALL_TEST_E2E_DRIVER=radeon` renders on the AMD iGPU (radeonsi);
    /// `CLIPFALL_TEST_GL_MODE` is `glx` (default), `glx-gpa`, `glx-core` or `egl`.
    /// `CLIPFALL_TEST_GL_APP=glxgears` (any program) records that instead and
    /// only checks the clip isn't black; another build of the test app (such
    /// as the i686 one) gets the colour check too.
    #[test]
    #[ignore]
    fn gl_shim_e2e() {
        let launcher = built("clipfall-gl");
        let app = built("examples/gl_quadrants");
        assert!(
            launcher.exists() && app.exists() && built("libclipfall_glcap.so").exists(),
            "build clipfall-glcap (bins and examples) first"
        );
        let mode = std::env::var("CLIPFALL_TEST_GL_MODE").unwrap_or_else(|_| "glx".into());
        let other = std::env::var("CLIPFALL_TEST_GL_APP").ok();
        let name = other
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "gl_quadrants".into());
        let (node, radeon) = e2e_node();
        let rec = record_game(
            node,
            &name,
            8,
            |dir, cmd| {
                // The player put the app on the allow list: the launcher and
                // the shim read this (CLIPFALL_CONFIG_DIR is `dir`).
                let local = pellicle_gamecap::policy::Local {
                    allow: vec![name.clone()],
                    ..Default::default()
                };
                std::fs::write(dir.join("game-capture"), local.format()).unwrap();
                cmd.arg(format!(
                    "CLIPFALL_LAYER_LOG={}",
                    dir.join("capture.log").display()
                ))
                .arg(format!(
                    "GL_QUADRANTS_STATUS={}",
                    dir.join("status").display()
                ));
                if radeon {
                    // Mesa's EGL for the EGL mode (glvnd would try NVIDIA's first).
                    cmd.arg(
                        "__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json",
                    );
                }
                match &other {
                    Some(prog) => cmd.arg(&launcher).arg(prog),
                    None => cmd.arg(&launcher).arg(&app).arg(&mode).arg("20"),
                };
            },
            &format!("clipfall-gl-e2e-{name}-{mode}.mkv"),
        );
        let out = rec.clip.clone().expect("no game frames arrived");
        if name == "gl_quadrants" {
            // The test app checks GL state and errors after every swap.
            let status = std::fs::read_to_string(rec.dir.path().join("status")).unwrap_or_default();
            assert!(status.starts_with("ok"), "test app: {status}");
            eprintln!("test app: {status}");
        }
        if name != "gl_quadrants" {
            let max = frame_of(&out, "2", 64, 64, "gray")
                .into_iter()
                .max()
                .unwrap_or(0);
            assert!(max > 60, "frame looks black (max {max})");
            return;
        }
        // Corners: top left red, top right green, bottom left blue, bottom right white.
        let px = frame_of(&out, "3", 4, 4, "rgb24");
        assert_eq!(px.len(), 48, "no frame decoded");
        let want = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        for (i, (w, at)) in want.iter().zip([0, 3, 12, 15]).enumerate() {
            let got = &px[at * 3..at * 3 + 3];
            let off = got
                .iter()
                .zip(w)
                .map(|(g, w)| (*g as i32 - *w).abs())
                .max()
                .unwrap();
            assert!(off <= 48, "corner {i}: got {got:?}, want {w:?}");
        }
        eprintln!(
            "corners ok: {:?}",
            [0, 3, 12, 15].map(|i| &px[i * 3..i * 3 + 3])
        );
    }

    /// The shim's own policy check, without the launcher: preloaded straight
    /// into an app that isn't on the allow list, and into an allowed one
    /// started with `CLIPFALL_CAPTURE_DISABLE=1`. The recorder is listening
    /// and would accept both; neither may connect. Same requirements as
    /// `gl_shim_e2e`.
    #[test]
    #[ignore]
    fn gl_shim_policy_e2e() {
        let shim = built("libclipfall_glcap.so");
        let app = built("examples/gl_quadrants");
        assert!(shim.exists() && app.exists(), "build clipfall-glcap first");
        let (node, _) = e2e_node();
        for (case, allowed, disable) in [("unlisted", false, false), ("disabled", true, true)] {
            let rec = record_game(
                node,
                "gl_quadrants",
                5,
                |dir, cmd| {
                    if allowed {
                        let local = pellicle_gamecap::policy::Local {
                            allow: vec!["gl_quadrants".into()],
                            ..Default::default()
                        };
                        std::fs::write(dir.join("game-capture"), local.format()).unwrap();
                    }
                    if disable {
                        cmd.arg("CLIPFALL_CAPTURE_DISABLE=1");
                    }
                    cmd.arg(format!("LD_PRELOAD={}", shim.display()))
                        .arg(format!(
                            "CLIPFALL_LAYER_LOG={}",
                            dir.join("capture.log").display()
                        ))
                        .arg(&app)
                        .args(["glx", "20"]);
                },
                "clipfall-gl-policy.mkv",
            );
            let log =
                std::fs::read_to_string(rec.dir.path().join("capture.log")).unwrap_or_default();
            assert!(rec.clip.is_none(), "{case}: frames arrived");
            assert!(log.contains("not capturing"), "{case}: {log}");
            assert!(!log.contains("connected"), "{case}: {log}");
            eprintln!("{case}: {}", log.trim());
        }
    }
}
