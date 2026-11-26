//! The PipeWire video stream of a portal session.
//!
//! [`run`] connects to the session's node, negotiates format and modifiers,
//! and hands each usable frame to a [`Sink`]. It owns the details both
//! Clipfall and Nanoleaf learned the hard way:
//!
//! - Modifier negotiation from the importer's list, with the consumer-side
//!   fixation step PipeWire expects (offer several with `DONT_FIXATE`, then
//!   re-offer the chosen one), and buffer/meta parameters sent only once the
//!   format has settled.
//! - The compositor is asked for at most `max_fps` (`VideoMaxFramerate`).
//!   Some compositors deliver more anyway (see the quirk table), so
//!   [`Delivery::Newest`] drains to the newest buffer and requeues the rest.
//! - CORRUPTED and GAP buffers are never handed over; DISCONT and format
//!   changes are reported through [`Sink::invalidate`], so consumers can drop
//!   temporal state.
//! - Explicit sync: the acquire point is waited for before the sink sees a
//!   frame and the release point is signalled after it returns, also for
//!   drained, corrupt and skipped buffers. Implicit sync: optional bounded
//!   fence wait.
//! - A buffer is requeued only after the sink returns. **Contract:** when
//!   [`Sink::frame`] returns, the consumer no longer reads the buffer (GPU
//!   work finished or waited for).

use std::cell::RefCell;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use pipewire::{self as pw, properties::properties, spa};
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::sync::{self, Lease, Syncobjs};

/// SPA's buffers `metaType` key (7); older headers lack the Rust binding.
const PARAM_BUFFERS_META_TYPE: u32 = 7;
/// At most this many queued buffers are drained per wake-up.
const MAX_DRAIN: usize = 16;

/// Where a session's PipeWire node is. The serial (portal 1.x v6+) is
/// preferred when present; a node id can be reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub node: u32,
    pub serial: Option<u64>,
}

/// Packed 8-bit RGB layouts. DRM fourccs: `Bgra` = ARGB8888, `Bgrx` =
/// XRGB8888, `Rgba` = ABGR8888, `Rgbx` = XBGR8888.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Bgra,
    Bgrx,
    Rgba,
    Rgbx,
}

impl PixelFormat {
    fn spa(self) -> VideoFormat {
        match self {
            PixelFormat::Bgra => VideoFormat::BGRA,
            PixelFormat::Bgrx => VideoFormat::BGRx,
            PixelFormat::Rgba => VideoFormat::RGBA,
            PixelFormat::Rgbx => VideoFormat::RGBx,
        }
    }

    fn from_spa(f: VideoFormat) -> Option<Self> {
        Some(match f {
            VideoFormat::BGRA => PixelFormat::Bgra,
            VideoFormat::BGRx => PixelFormat::Bgrx,
            VideoFormat::RGBA => PixelFormat::Rgba,
            VideoFormat::RGBx => PixelFormat::Rgbx,
            _ => return None,
        })
    }

    /// The DRM fourcc code.
    pub fn fourcc(self) -> u32 {
        let code = |s: &[u8; 4]| u32::from_le_bytes(*s);
        match self {
            PixelFormat::Bgra => code(b"AR24"),
            PixelFormat::Bgrx => code(b"XR24"),
            PixelFormat::Rgba => code(b"AB24"),
            PixelFormat::Rgbx => code(b"XB24"),
        }
    }
}

/// Which frames the sink gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Only the newest queued buffer; older ones go straight back.
    Newest,
    /// Every buffer, in order.
    Every,
}

/// What to ask the compositor for.
#[derive(Clone, Debug)]
pub struct Config {
    /// PipeWire stream name (shows in `pw-top`).
    pub name: String,
    /// Maximum frames a second to request.
    pub max_fps: u32,
    /// DMA-BUF offers, in preference order: each format with the modifiers
    /// the importing device can use (one-plane modifiers for packed RGB).
    pub dmabuf: Vec<(PixelFormat, Vec<u64>)>,
    /// Shared-memory offers after the DMA-BUF ones (empty: DMA-BUF only).
    pub shm: Vec<PixelFormat>,
    /// Request explicit sync (SyncTimeline), using this render node's
    /// syncobjs. Only for compositors that support it (see the quirks).
    pub explicit_sync: Option<PathBuf>,
    /// Wait for each DMA-BUF's implicit fence before handing it over.
    pub wait_implicit: bool,
    /// Ask for damage regions (up to 16 rectangles a frame).
    pub damage: bool,
    pub delivery: Delivery,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: "pellicle".into(),
            max_fps: 60,
            dmabuf: Vec::new(),
            shm: vec![
                PixelFormat::Bgra,
                PixelFormat::Bgrx,
                PixelFormat::Rgba,
                PixelFormat::Rgbx,
            ],
            explicit_sync: None,
            wait_implicit: false,
            damage: false,
            delivery: Delivery::Newest,
        }
    }
}

/// The negotiated format and its colour metadata (0 = unspecified).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatInfo {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// `None`: shared memory.
    pub modifier: Option<u64>,
    pub max_framerate: (u32, u32),
    pub premultiplied: bool,
    pub transfer_function: u32,
    pub color_primaries: u32,
    pub color_range: u32,
    pub color_matrix: u32,
}

impl FormatInfo {
    /// Whether the colour metadata is either unspecified or sRGB/BT.709
    /// full-range RGB (what SDR screen capture should carry).
    pub fn srgb_or_unspecified(&self) -> bool {
        (self.transfer_function == 0 || self.transfer_function == spa::sys::SPA_VIDEO_TRANSFER_SRGB)
            && (self.color_primaries == 0
                || self.color_primaries == spa::sys::SPA_VIDEO_COLOR_PRIMARIES_BT709)
            && (self.color_range == 0 || self.color_range == spa::sys::SPA_VIDEO_COLOR_RANGE_0_255)
            && (self.color_matrix == 0 || self.color_matrix == spa::sys::SPA_VIDEO_COLOR_MATRIX_RGB)
    }
}

/// A rectangle in frame pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One image plane of a DMA-BUF frame.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub fd: BorrowedFd<'a>,
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
}

/// Identifies the memory behind a buffer, so consumers can cache imports
/// (the compositor reuses a small pool).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferId {
    pub dev: u64,
    pub ino: u64,
}

/// How the frame was synchronised before it was handed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncKind {
    /// Nothing waited for.
    None,
    /// The DMA-BUF's implicit fence was waited for.
    Implicit,
    /// The SyncTimeline acquire point was waited for.
    Explicit,
}

/// A frame, valid during [`Sink::frame`].
#[derive(Debug)]
pub struct Frame<'a> {
    pub info: &'a FormatInfo,
    /// DMA-BUF image planes (empty for shared memory).
    pub planes: Vec<Plane<'a>>,
    /// Shared-memory pixels (with `stride` and `offset` in `shm_layout`).
    pub shm: Option<&'a [u8]>,
    /// (offset, stride, size) of the shared-memory chunk.
    pub shm_layout: Option<(u32, i32, u32)>,
    /// Presentation time (CLOCK_MONOTONIC ns), from the buffer header.
    pub pts_ns: Option<i64>,
    pub seq: Option<u64>,
    /// The compositor's crop, when it is not the whole frame.
    pub crop: Option<Rect>,
    /// Damage regions, when asked for and sent.
    pub damage: Option<Vec<Rect>>,
    pub buffer: Option<BufferId>,
    pub sync: SyncKind,
    /// Time spent waiting for the producer before handing over.
    pub sync_wait: Duration,
    pub arrived: Instant,
}

/// Why frames before this point should be forgotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidate {
    /// The format was (re)negotiated or cleared.
    Format,
    /// The producer marked a discontinuity.
    Discont,
    /// A corrupt or empty buffer was skipped.
    Corrupt,
    /// The stream stopped streaming (paused, unconnected).
    Paused,
}

/// Receives frames.
pub trait Sink {
    /// The format settled (`Some`) or was cleared (`None`).
    fn format(&mut self, _info: Option<&FormatInfo>) {}
    /// A frame. Returning an error stops the stream.
    fn frame(&mut self, frame: &Frame<'_>) -> Result<()>;
    fn invalidate(&mut self, _why: Invalidate) {}
}

/// Counters for a stream's life.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames handed to the sink.
    pub frames: u64,
    /// Buffers requeued unused because a newer one was queued.
    pub drained: u64,
    /// Buffers the producer numbered but never delivered.
    pub sequence_gaps: u64,
    pub corrupt: u64,
    pub streaming: bool,
}

struct State<S> {
    sink: S,
    config: Config,
    info: Option<FormatInfo>,
    stats: Stats,
    sequence: Option<u64>,
    syncobjs: Option<Syncobjs>,
    errors: Vec<String>,
    closing: bool,
}

impl<S: Sink> State<S> {
    fn fail(&mut self, error: impl std::fmt::Display) {
        if self.errors.len() < 16 {
            self.errors.push(error.to_string());
        }
    }

    fn invalidate(&mut self, why: Invalidate) {
        self.sink.invalidate(why);
    }

    /// Give back a buffer the sink won't see: explicit-sync buffers must
    /// still have their release point signalled after their acquire point.
    fn discard(&mut self, buffer: &mut pw::buffer::Buffer<'_>) {
        let Some(objs) = &self.syncobjs else { return };
        let Some(meta) = buffer.find_meta::<sync::Meta>().copied() else {
            return;
        };
        if meta.acquire == 0 && meta.release == 0 {
            return;
        }
        let descriptors = descriptors(buffer);
        let result = Lease::acquire(meta, &descriptors, objs).and_then(Lease::release);
        if let Err(e) = result {
            self.fail(format!("discarding an explicit-sync buffer: {e:#}"));
        }
    }

    fn deliver(&mut self, buffer: &mut pw::buffer::Buffer<'_>) -> Result<()> {
        let arrived = Instant::now();
        let info = self.info.clone().context("No negotiated video format")?;
        let header = buffer.find_meta::<spa::buffer::meta::MetaHeader>().cloned();
        if let Some(h) = &header {
            if let Some(previous) = self.sequence
                && h.seq() > previous
            {
                self.stats.sequence_gaps += h.seq().saturating_sub(previous + 1);
            }
            self.sequence = Some(h.seq());
        }
        let crop = buffer
            .find_meta::<spa::buffer::meta::MetaVideoCrop>()
            .map(|c| c.meta_region())
            .filter(|r| r.is_valid())
            .map(|r| Rect {
                x: r.position().x,
                y: r.position().y,
                width: r.size().width,
                height: r.size().height,
            })
            .filter(|r| {
                !(r.x == 0 && r.y == 0 && r.width == info.width && r.height == info.height)
            });
        let damage = self.config.damage.then(|| damage(buffer)).flatten();
        let descriptors = descriptors(buffer);

        // Explicit sync: wait for the acquire point; the lease signals the
        // release point when dropped, after the sink has returned.
        let timeline = buffer.find_meta::<sync::Meta>().copied();
        let mut lease = None;
        let mut sync_kind = SyncKind::None;
        let mut sync_wait = Duration::ZERO;
        if let (Some(objs), Some(meta)) = (&self.syncobjs, timeline) {
            let l = Lease::acquire(meta, &descriptors, objs)?;
            sync_wait = l.wait;
            sync_kind = SyncKind::Explicit;
            lease = Some(l);
        }

        let datas = buffer.datas_mut();
        let first = datas.first().context("Buffer without data")?;
        let mut planes = Vec::new();
        let mut shm = None;
        let mut shm_layout = None;
        let mut id = None;
        if info.modifier.is_some() {
            let image_blocks = if lease.is_some() { 1 } else { datas.len() };
            for d in datas.iter().take(image_blocks) {
                if d.type_() != spa::buffer::DataType::DmaBuf || d.fd() < 0 {
                    bail!("Expected DMA-BUF image data");
                }
                // SAFETY: the fd belongs to the dequeued buffer, which stays
                // dequeued (and the fd open) until after the sink returns;
                // `Frame` cannot outlive this call.
                let fd = unsafe { BorrowedFd::borrow_raw(d.fd()) };
                planes.push(Plane {
                    fd,
                    offset: d.chunk().offset(),
                    stride: d.chunk().stride(),
                    size: d.chunk().size(),
                });
            }
            if let Some(p) = planes.first() {
                id = rustix::fs::fstat(p.fd).ok().map(|st| BufferId {
                    dev: st.st_dev,
                    ino: st.st_ino,
                });
                if lease.is_none() && self.config.wait_implicit {
                    sync_wait = sync::wait_implicit(p.fd, Duration::from_secs(2))?;
                    sync_kind = SyncKind::Implicit;
                }
            }
        } else {
            let _ = first;
            let d = &mut datas[0];
            if !matches!(
                d.type_(),
                spa::buffer::DataType::MemPtr | spa::buffer::DataType::MemFd
            ) {
                bail!("Shared-memory format but the buffer is not mappable memory");
            }
            shm_layout = Some((d.chunk().offset(), d.chunk().stride(), d.chunk().size()));
            shm = d.data().map(|s| &*s);
        }

        let frame = Frame {
            info: &info,
            planes,
            shm,
            shm_layout,
            pts_ns: header.as_ref().map(|h| h.pts()).filter(|p| *p > 0),
            seq: header.as_ref().map(|h| h.seq()),
            crop,
            damage,
            buffer: id,
            sync: sync_kind,
            sync_wait,
            arrived,
        };
        let result = self.sink.frame(&frame);
        drop(frame);
        if let Some(l) = lease {
            l.release()?;
        }
        self.stats.frames += 1;
        result
    }
}

fn descriptors(buffer: &mut pw::buffer::Buffer<'_>) -> Vec<(u32, i32)> {
    buffer
        .datas_mut()
        .iter()
        .map(|d| (d.type_().as_raw(), d.fd()))
        .collect()
}

fn damage(buffer: &pw::buffer::Buffer<'_>) -> Option<Vec<Rect>> {
    let meta = buffer.find_meta::<spa::buffer::meta::MetaVideoDamage>()?;
    let raw = meta.as_raw();
    let region = std::mem::size_of::<spa::sys::spa_meta_region>();
    let valid = !raw.data.is_null()
        && raw.size > 0
        && (raw.size as usize).is_multiple_of(region)
        && raw.size as usize <= 16 * region;
    valid.then(|| {
        meta.iter()
            .filter(|r| r.size().width > 0 && r.size().height > 0)
            .map(|r| Rect {
                x: r.position().x,
                y: r.position().y,
                width: r.size().width,
                height: r.size().height,
            })
            .collect()
    })
}

fn bad(buffer: &mut pw::buffer::Buffer<'_>) -> bool {
    let bad_header = buffer
        .find_meta::<spa::buffer::meta::MetaHeader>()
        .is_some_and(|h| {
            h.flags().intersects(
                spa::buffer::meta::MetaHeaderFlags::CORRUPTED
                    | spa::buffer::meta::MetaHeaderFlags::GAP,
            )
        });
    let datas = buffer.datas_mut();
    let bad_chunk = datas.first().is_none_or(|d| {
        d.as_raw().chunk.is_null()
            || d.chunk()
                .flags()
                .contains(spa::buffer::ChunkFlags::CORRUPTED)
            || d.chunk().size() == 0
            || d.chunk().stride() == 0
    });
    bad_header || bad_chunk
}

fn discont(buffer: &pw::buffer::Buffer<'_>) -> bool {
    buffer
        .find_meta::<spa::buffer::meta::MetaHeader>()
        .is_some_and(|h| {
            h.flags()
                .contains(spa::buffer::meta::MetaHeaderFlags::DISCONT)
        })
}

fn pod_bytes(object: Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(object),
    )
    .expect("pod serialises")
    .0
    .into_inner()
}

/// An EnumFormat offer. `mods` empty: shared memory. Several modifiers are
/// offered with DONT_FIXATE; `fixate` (or a single one) offers exactly one.
fn format_pod(fmt: PixelFormat, mods: &[u64], fixate: bool, fps: u32) -> Vec<u8> {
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
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: mods[0],
                    alternatives: mods.clone(),
                },
            ))),
        })
    };
    let fps = fps.max(1);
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
            Value::Id(Id(fmt.spa().as_raw())),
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
        Property::new(
            FormatProperties::VideoMaxFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: fps, denom: 1 },
                    min: Fraction { num: 1, denom: 1 },
                    max: Fraction { num: fps, denom: 1 },
                },
            ))),
        ),
    ];
    properties.extend(modifier);
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    })
}

fn buffers_pod(shm: bool, explicit: bool) -> Vec<u8> {
    let types = if shm {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    } else {
        1 << spa::sys::SPA_DATA_DmaBuf
    };
    let mut properties = vec![Property::new(
        spa::sys::SPA_PARAM_BUFFERS_dataType,
        Value::Int(types),
    )];
    if explicit {
        // One image block plus the acquire and release syncobjs.
        properties.push(Property::new(
            spa::sys::SPA_PARAM_BUFFERS_blocks,
            Value::Int(3),
        ));
        properties.push(Property {
            key: PARAM_BUFFERS_META_TYPE,
            flags: PropertyFlags::MANDATORY,
            value: Value::Int(1 << sync::META_TYPE),
        });
    }
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties,
    })
}

fn meta_pod(kind: u32, size: usize) -> Vec<u8> {
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
            Property::new(spa::sys::SPA_PARAM_META_size, Value::Int(size as i32)),
        ],
    })
}

/// The modifier property of a negotiated Format pod: (needs fixation,
/// candidates). `None`: no modifier (shared memory).
fn modifier_prop(param: &Pod) -> Option<(bool, Vec<u64>)> {
    let (_, v) =
        spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes()).ok()?;
    let Value::Object(o) = v else { return None };
    let p = o
        .properties
        .iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())?;
    let dont_fixate = p.flags.contains(PropertyFlags::DONT_FIXATE);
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

/// Run a stream until `keep_going` returns false, the sink fails, or the
/// stream ends. `keep_going` is called after every loop wake-up (at least
/// every 100 ms); check the portal session's `closed()` there.
///
/// Returns the sink and the stream's counters.
pub fn run<S: Sink + 'static>(
    remote: OwnedFd,
    target: Target,
    config: Config,
    sink: S,
    mut keep_going: impl FnMut(&Stats) -> bool,
) -> Result<(S, Stats)> {
    if config.dmabuf.iter().all(|(_, m)| m.is_empty()) && config.shm.is_empty() {
        bail!("Nothing to offer: no DMA-BUF modifiers and no shared-memory formats");
    }
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(pw::init);

    let syncobjs = match &config.explicit_sync {
        Some(node) => {
            Some(Syncobjs::open(node).context("opening the render node for explicit sync")?)
        }
        None => None,
    };
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(remote, None)?;
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::NODE_DONT_RECONNECT => "true",
    };
    if let Some(serial) = target.serial {
        props.insert(*pw::keys::TARGET_OBJECT, serial.to_string());
    }
    let stream = pw::stream::StreamBox::new(&core, &config.name, props)?;
    let fps = config.max_fps;
    let explicit = syncobjs.is_some();
    let damage_wanted = config.damage;
    let tick = Duration::from_secs_f64(1.0 / fps.max(1) as f64).min(Duration::from_millis(100));
    let offers: Vec<Vec<u8>> = config
        .dmabuf
        .iter()
        .filter(|(_, m)| !m.is_empty())
        .map(|(f, m)| format_pod(*f, m, false, fps))
        .chain(config.shm.iter().map(|f| format_pod(*f, &[], false, fps)))
        .collect();
    let delivery = config.delivery;

    let shared = Rc::new(RefCell::new(State {
        sink,
        config,
        info: None,
        stats: Stats::default(),
        sequence: None,
        syncobjs,
        errors: Vec::new(),
        closing: false,
    }));

    let failed = shared.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, code, message| {
            failed
                .borrow_mut()
                .fail(format!("PipeWire connection failed ({code}): {message}"));
        })
        .register();

    let listener = stream
        .add_local_listener_with_user_data(shared.clone())
        .state_changed(|_, state, old, new| {
            let mut s = state.borrow_mut();
            let streaming = matches!(new, pw::stream::StreamState::Streaming);
            if s.stats.streaming && !streaming {
                s.invalidate(Invalidate::Paused);
            }
            s.stats.streaming = streaming;
            match new {
                pw::stream::StreamState::Error(e) => s.fail(e),
                pw::stream::StreamState::Unconnected
                    if !s.closing
                        && matches!(
                            old,
                            pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused
                        ) =>
                {
                    s.fail("Screen sharing ended")
                }
                _ => {}
            }
        })
        .param_changed(move |stream, state, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut s = state.borrow_mut();
            s.invalidate(Invalidate::Format);
            let Some(param) = param else {
                s.info = None;
                s.sink.format(None);
                return;
            };
            let mut raw = VideoInfoRaw::default();
            if let Err(e) = raw.parse(param) {
                s.fail(format!("Invalid video format: {e:?}"));
                return;
            }
            let Some(format) = PixelFormat::from_spa(raw.format()) else {
                s.fail(format!("Unsupported video format {:?}", raw.format()));
                return;
            };
            let modifier = match modifier_prop(param) {
                None => None,
                Some((true, mods)) => {
                    // Fixate: re-offer only the producer's first choice.
                    let b = format_pod(format, &mods[..1], true, fps);
                    let mut params = [Pod::from_bytes(&b).expect("pod")];
                    if let Err(e) = stream.update_params(&mut params) {
                        s.fail(format!("Fixating the modifier: {e}"));
                    }
                    return;
                }
                Some((false, mods)) => Some(mods[0]),
            };
            let max = raw.max_framerate();
            let info = FormatInfo {
                width: raw.size().width,
                height: raw.size().height,
                format,
                modifier,
                max_framerate: (max.num, max.denom),
                premultiplied: raw
                    .flags()
                    .contains(spa::param::video::VideoFlags::PREMULTIPLIED_ALPHA),
                transfer_function: raw.transfer_function(),
                color_primaries: raw.color_primaries(),
                color_range: raw.color_range(),
                color_matrix: raw.color_matrix(),
            };
            s.sink.format(Some(&info));
            s.info = Some(info);
            let mut pods = vec![
                buffers_pod(modifier.is_none(), explicit && modifier.is_some()),
                meta_pod(
                    spa::sys::SPA_META_Header,
                    std::mem::size_of::<spa::sys::spa_meta_header>(),
                ),
                meta_pod(
                    spa::sys::SPA_META_VideoCrop,
                    std::mem::size_of::<spa::sys::spa_meta_region>(),
                ),
            ];
            if damage_wanted {
                pods.push(meta_pod(
                    spa::sys::SPA_META_VideoDamage,
                    16 * std::mem::size_of::<spa::sys::spa_meta_region>(),
                ));
            }
            if explicit && modifier.is_some() {
                pods.push(meta_pod(sync::META_TYPE, sync::META_SIZE));
            }
            let mut params: Vec<&Pod> = pods
                .iter()
                .map(|b| Pod::from_bytes(b).expect("pod"))
                .collect();
            if let Err(e) = stream.update_params(&mut params) {
                s.fail(format!("Setting buffer parameters: {e}"));
            }
        })
        .process(move |stream, state| {
            let mut s = state.borrow_mut();
            let next = || stream.dequeue_buffer();
            match delivery {
                Delivery::Newest => {
                    let Some(mut newest) = next() else { return };
                    for _ in 0..MAX_DRAIN {
                        let Some(later) = next() else { break };
                        s.discard(&mut newest);
                        newest = later;
                        s.stats.drained += 1;
                    }
                    handle(&mut s, &mut newest);
                }
                Delivery::Every => {
                    for _ in 0..=MAX_DRAIN {
                        let Some(mut b) = next() else { break };
                        handle(&mut s, &mut b);
                        if !s.errors.is_empty() {
                            break;
                        }
                    }
                }
            }
        })
        .register()?;

    let mut params: Vec<&Pod> = offers
        .iter()
        .map(|b| Pod::from_bytes(b).context("Invalid format pod"))
        .collect::<Result<_>>()?;
    stream.connect(
        spa::utils::Direction::Input,
        if target.serial.is_none() {
            Some(target.node)
        } else {
            None
        },
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    loop {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(tick));
        let s = shared.borrow();
        if !s.errors.is_empty() || !keep_going(&s.stats) {
            break;
        }
    }
    shared.borrow_mut().closing = true;
    let _ = stream.disconnect();
    drop(listener);
    drop(stream);
    let errors = std::mem::take(&mut shared.borrow_mut().errors);
    let state = Rc::try_unwrap(shared)
        .map_err(|_| anyhow::anyhow!("stream state still shared"))?
        .into_inner();
    if let Some(first) = errors.first() {
        bail!("{first}");
    }
    Ok((state.sink, state.stats))
}

fn handle<S: Sink>(s: &mut State<S>, buffer: &mut pw::buffer::Buffer<'_>) {
    if bad(buffer) {
        s.stats.corrupt += 1;
        s.discard(buffer);
        s.invalidate(Invalidate::Corrupt);
        return;
    }
    if discont(buffer) {
        s.invalidate(Invalidate::Discont);
    }
    if let Err(e) = s.deliver(buffer) {
        s.fail(format!("{e:#}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Option<(bool, Vec<u64>)> {
        modifier_prop(Pod::from_bytes(bytes).unwrap())
    }

    #[test]
    fn modifier_offers_and_fixation() {
        assert_eq!(parse(&format_pod(PixelFormat::Bgra, &[], false, 60)), None);
        assert_eq!(
            parse(&format_pod(PixelFormat::Bgra, &[7], false, 60)),
            Some((false, vec![7]))
        );
        assert_eq!(
            parse(&format_pod(PixelFormat::Bgra, &[7, 9], false, 60)),
            Some((true, vec![7, 9]))
        );
        assert_eq!(
            parse(&format_pod(PixelFormat::Bgra, &[7, 9], true, 60)),
            Some((false, vec![7]))
        );
    }

    #[test]
    fn fourccs() {
        assert_eq!(PixelFormat::Bgra.fourcc(), 0x3432_5241);
        assert_eq!(PixelFormat::Bgrx.fourcc(), 0x3432_5258);
    }

    #[test]
    fn srgb_guard() {
        let mut info = FormatInfo {
            width: 1,
            height: 1,
            format: PixelFormat::Bgra,
            modifier: None,
            max_framerate: (60, 1),
            premultiplied: false,
            transfer_function: 0,
            color_primaries: 0,
            color_range: 0,
            color_matrix: 0,
        };
        assert!(info.srgb_or_unspecified());
        info.transfer_function = spa::sys::SPA_VIDEO_TRANSFER_SRGB;
        assert!(info.srgb_or_unspecified());
        info.transfer_function = spa::sys::SPA_VIDEO_TRANSFER_SMPTE2084;
        assert!(!info.srgb_or_unspecified());
    }

    #[test]
    fn nothing_to_offer_is_an_error() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let config = Config {
            shm: Vec::new(),
            ..Default::default()
        };
        struct Null;
        impl Sink for Null {
            fn frame(&mut self, _: &Frame<'_>) -> Result<()> {
                Ok(())
            }
        }
        let target = Target {
            node: 1,
            serial: None,
        };
        assert!(run(a.into(), target, config, Null, |_| false).is_err());
    }
}
