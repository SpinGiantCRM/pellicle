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
    /// How many buffers the sink may keep past [`Sink::frame`] with
    /// [`Frame::hold`] (0: none). Keep it small: the compositor's pool is
    /// small (xdph: 4 by default) and a held buffer can't be refilled.
    pub max_held: usize,
    /// File descriptors that wake the loop when readable (e.g. an epoll fd
    /// of the app's own sockets), so `keep_going` runs promptly.
    pub wake: Vec<std::os::fd::RawFd>,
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
            max_held: 0,
            wake: Vec::new(),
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
    hold_id: HoldId,
    hold_allowed: bool,
    hold_flag: &'a std::cell::Cell<bool>,
}

impl<'a> Frame<'a> {
    /// A frame that did not come from [`run`] (e.g. one received from the
    /// pellicle broker), so one [`Sink`] serves both. It cannot be held.
    #[allow(clippy::too_many_arguments)]
    pub fn external(
        info: &'a FormatInfo,
        planes: Vec<Plane<'a>>,
        pts_ns: Option<i64>,
        seq: Option<u64>,
        buffer: Option<BufferId>,
        sync: SyncKind,
        sync_wait: Duration,
        arrived: Instant,
        no_hold: &'a std::cell::Cell<bool>,
    ) -> Self {
        Self {
            info,
            planes,
            shm: None,
            shm_layout: None,
            pts_ns,
            seq,
            crop: None,
            damage: None,
            buffer,
            sync,
            sync_wait,
            arrived,
            hold_id: HoldId(0),
            hold_allowed: false,
            hold_flag: no_hold,
        }
    }
}

impl<'a> Frame<'a> {
    /// Make an external frame holdable, as frames from [`run`] are (for
    /// testing sinks without a compositor).
    #[doc(hidden)]
    pub fn holdable(mut self, id: HoldId, flag: &'a std::cell::Cell<bool>) -> Self {
        self.hold_id = id;
        self.hold_allowed = true;
        self.hold_flag = flag;
        self
    }
}

impl Frame<'_> {
    /// Keep this buffer after [`Sink::frame`] returns (e.g. to share it with
    /// another process). It goes back to the compositor when
    /// [`Sink::take_releases`] returns its id, or if the compositor takes it
    /// back first ([`Sink::lost`]). `None` when the `max_held` limit is
    /// reached: the buffer is requeued as usual.
    pub fn hold(&self) -> Option<HoldId> {
        if !self.hold_allowed {
            return None;
        }
        self.hold_flag.set(true);
        Some(self.hold_id)
    }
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
    /// Whether the sink will use a frame that arrived now. Asked before any
    /// sync wait or mapping, so a frame nobody wants costs nothing more than
    /// going back to the compositor. Default: every frame.
    fn wants(&mut self, _arrived: Instant) -> bool {
        true
    }
    /// A frame. Returning an error stops the stream.
    fn frame(&mut self, frame: &Frame<'_>) -> Result<()>;
    fn invalidate(&mut self, _why: Invalidate) {}
    /// Held buffers the sink is done with (polled after every wake-up).
    fn take_releases(&mut self) -> Vec<HoldId> {
        Vec::new()
    }
    /// The compositor took back a held buffer (renegotiation): stop using it.
    fn lost(&mut self, _id: HoldId) {}
}

/// Counters for a stream's life.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames handed to the sink.
    pub frames: u64,
    /// Buffers requeued unused because a newer one was queued.
    pub drained: u64,
    /// Buffers requeued unused because the sink didn't want them.
    pub skipped: u64,
    /// Buffers the producer numbered but never delivered.
    pub sequence_gaps: u64,
    pub corrupt: u64,
    pub streaming: bool,
}

/// A buffer the sink kept past [`Sink::frame`] with [`Frame::hold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HoldId(pub u64);

/// A dequeued PipeWire buffer that is requeued only on purpose (pipewire-rs'
/// own `Buffer` requeues when dropped, which rules out holding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawBuf(std::ptr::NonNull<pw::sys::pw_buffer>);

impl RawBuf {
    fn dequeue(stream: &pw::stream::Stream) -> Option<Self> {
        // SAFETY: the stream is live; a null result means none is queued.
        std::ptr::NonNull::new(unsafe { stream.dequeue_raw_buffer() }).map(Self)
    }

    /// Give the buffer back to the producer. Each dequeued buffer is queued
    /// exactly once (callers drop their `RawBuf` after this).
    fn queue(self, stream: &pw::stream::Stream) {
        // SAFETY: dequeued from this stream, not yet queued, and not removed
        // (removed buffers are dropped from `held` in `remove_buffer`).
        unsafe { stream.queue_raw_buffer(self.0.as_ptr()) };
    }

    fn spa(&self) -> *mut spa::sys::spa_buffer {
        // SAFETY: a dequeued pw_buffer stays valid until queued or removed.
        unsafe { self.0.as_ref().buffer }
    }

    fn datas(&mut self) -> &mut [spa::buffer::Data] {
        let b = self.spa();
        // SAFETY: spa::buffer::Data is a transparent wrapper of spa_data (as
        // pipewire-rs' own Buffer::datas_mut relies on); the array has
        // n_datas entries for as long as the buffer is dequeued.
        unsafe {
            if b.is_null() || (*b).n_datas == 0 || (*b).datas.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(
                    (*b).datas as *mut spa::buffer::Data,
                    (*b).n_datas as usize,
                )
            }
        }
    }

    fn meta<T: spa::buffer::meta::Metadata>(&self) -> Option<&T> {
        let b = self.spa();
        // SAFETY: as in pipewire-rs' Buffer::find_meta: SPA returns a pointer
        // into the buffer's meta area (or null), valid while it is dequeued.
        unsafe {
            if b.is_null() || (*b).n_metas == 0 {
                return None;
            }
            let p = if T::META_TYPE == spa::sys::SPA_META_VideoDamage {
                spa::sys::spa_buffer_find_meta(b, T::META_TYPE) as *const T
            } else {
                spa::sys::spa_buffer_find_meta_data(b, T::META_TYPE, std::mem::size_of::<T>())
                    as *const T
            };
            p.as_ref()
        }
    }
}

struct Held {
    buf: RawBuf,
    lease: Option<Lease>,
}

/// Called with the reason when a stream fails or ends.
pub type OnError = Box<dyn Fn(&str)>;

struct State<S> {
    sink: S,
    config: Config,
    info: Option<FormatInfo>,
    stats: Stats,
    sequence: Option<u64>,
    syncobjs: Option<std::rc::Rc<Syncobjs>>,
    held: std::collections::BTreeMap<HoldId, Held>,
    next_hold: u64,
    errors: Vec<String>,
    closing: bool,
    on_error: Option<OnError>,
}

impl<S: Sink> State<S> {
    fn fail(&mut self, error: impl std::fmt::Display) {
        let error = error.to_string();
        if let Some(f) = &self.on_error {
            f(&error);
        }
        if self.errors.len() < 16 {
            self.errors.push(error);
        }
    }

    fn invalidate(&mut self, why: Invalidate) {
        self.sink.invalidate(why);
    }

    /// Give back a buffer the sink won't see: explicit-sync buffers must
    /// still have their release point signalled after their acquire point.
    fn discard(&mut self, mut buf: RawBuf, stream: &pw::stream::Stream) {
        if let (Some(objs), Some(meta)) = (&self.syncobjs, buf.meta::<sync::Meta>().copied())
            && !(meta.acquire == 0 && meta.release == 0)
        {
            let result =
                Lease::acquire(meta, &descriptors(&mut buf), objs).and_then(Lease::release);
            if let Err(e) = result {
                self.fail(format!("discarding an explicit-sync buffer: {e:#}"));
            }
        }
        buf.queue(stream);
    }

    /// Requeue held buffers the sink has finished with.
    fn release_held(&mut self, stream: &pw::stream::Stream) {
        for id in self.sink.take_releases() {
            if let Some(h) = self.held.remove(&id) {
                if let Some(l) = h.lease
                    && let Err(e) = l.release()
                {
                    self.fail(format!("{e:#}"));
                }
                h.buf.queue(stream);
            }
        }
    }

    fn release_all(&mut self, stream: &pw::stream::Stream) {
        for (_, h) in std::mem::take(&mut self.held) {
            drop(h.lease);
            h.buf.queue(stream);
        }
    }

    fn deliver(&mut self, mut buf: RawBuf, stream: &pw::stream::Stream) -> Result<()> {
        let arrived = Instant::now();
        let Some(info) = self.info.clone() else {
            buf.queue(stream);
            bail!("No negotiated video format");
        };
        let header = buf.meta::<spa::buffer::meta::MetaHeader>().cloned();
        if let Some(h) = &header {
            if let Some(previous) = self.sequence
                && h.seq() > previous
            {
                self.stats.sequence_gaps += h.seq().saturating_sub(previous + 1);
            }
            self.sequence = Some(h.seq());
        }
        let crop = buf
            .meta::<spa::buffer::meta::MetaVideoCrop>()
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
        let damage = if self.config.damage {
            damage(&buf)
        } else {
            None
        };
        let descriptors = descriptors(&mut buf);

        // Explicit sync: wait for the acquire point; the release point is
        // signalled once the sink is done with the buffer.
        let mut lease = None;
        let mut sync_kind = SyncKind::None;
        let mut sync_wait = Duration::ZERO;
        if let (Some(objs), Some(meta)) = (&self.syncobjs, buf.meta::<sync::Meta>().copied()) {
            match Lease::acquire(meta, &descriptors, objs) {
                Ok(l) => {
                    sync_wait = l.wait;
                    sync_kind = SyncKind::Explicit;
                    lease = Some(l);
                }
                Err(e) => {
                    buf.queue(stream);
                    return Err(e);
                }
            }
        }

        let datas = buf.datas();
        let mut planes = Vec::new();
        let mut shm = None;
        let mut shm_layout = None;
        let mut id = None;
        let mut problem = None;
        if info.modifier.is_some() {
            let image_blocks = if lease.is_some() { 1 } else { datas.len() };
            for d in datas.iter().take(image_blocks) {
                if d.type_() != spa::buffer::DataType::DmaBuf || d.fd() < 0 {
                    problem = Some("Expected DMA-BUF image data");
                    break;
                }
                // SAFETY: the fd belongs to the dequeued buffer, which stays
                // dequeued (and the fd open) until the sink returns or, when
                // held, until it releases the hold.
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
                    match sync::wait_implicit(p.fd, Duration::from_secs(2)) {
                        Ok(w) => {
                            sync_wait = w;
                            sync_kind = SyncKind::Implicit;
                        }
                        Err(_) => problem = Some("DMA-BUF producer fence not ready"),
                    }
                }
            }
        } else if let Some(d) = datas.first_mut() {
            if matches!(
                d.type_(),
                spa::buffer::DataType::MemPtr | spa::buffer::DataType::MemFd
            ) {
                shm_layout = Some((d.chunk().offset(), d.chunk().stride(), d.chunk().size()));
                shm = d.data().map(|s| &*s);
            } else {
                problem = Some("Shared-memory format but the buffer is not mappable memory");
            }
        }
        if let Some(p) = problem {
            drop(lease);
            buf.queue(stream);
            bail!("{p}");
        }

        let hold_id = HoldId(self.next_hold);
        let hold_flag = std::cell::Cell::new(false);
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
            hold_id,
            hold_allowed: self.held.len() < self.config.max_held,
            hold_flag: &hold_flag,
        };
        let result = self.sink.frame(&frame);
        drop(frame);
        self.stats.frames += 1;
        if hold_flag.get() {
            self.next_hold += 1;
            self.held.insert(hold_id, Held { buf, lease });
        } else {
            if let Some(l) = lease {
                l.release()?;
            }
            buf.queue(stream);
        }
        result
    }
}

/// (data type, fd) of a buffer's first blocks, without allocating.
struct Descriptors {
    items: [(u32, i32); 4],
    len: usize,
}

impl std::ops::Deref for Descriptors {
    type Target = [(u32, i32)];
    fn deref(&self) -> &Self::Target {
        &self.items[..self.len]
    }
}

fn descriptors(buf: &mut RawBuf) -> Descriptors {
    let mut d = Descriptors {
        items: [(0, -1); 4],
        len: 0,
    };
    for data in buf.datas().iter().take(4) {
        d.items[d.len] = (data.type_().as_raw(), data.fd());
        d.len += 1;
    }
    d
}

fn damage(buf: &RawBuf) -> Option<Vec<Rect>> {
    let meta = buf.meta::<spa::buffer::meta::MetaVideoDamage>()?;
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

fn bad(buf: &mut RawBuf) -> bool {
    let bad_header = buf
        .meta::<spa::buffer::meta::MetaHeader>()
        .is_some_and(|h| {
            h.flags().intersects(
                spa::buffer::meta::MetaHeaderFlags::CORRUPTED
                    | spa::buffer::meta::MetaHeaderFlags::GAP,
            )
        });
    let bad_chunk = buf.datas().first().is_none_or(|d| {
        d.as_raw().chunk.is_null()
            || d.chunk()
                .flags()
                .contains(spa::buffer::ChunkFlags::CORRUPTED)
            || d.chunk().size() == 0
            || d.chunk().stride() == 0
    });
    bad_header || bad_chunk
}

fn discont(buf: &RawBuf) -> bool {
    buf.meta::<spa::buffer::meta::MetaHeader>()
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

/// Wraps a raw fd for the loop's IO sources.
struct WakeFd(std::os::fd::RawFd);

impl std::os::fd::AsRawFd for WakeFd {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

/// A stream attached to a PipeWire core the caller owns (and whose loop the
/// caller runs). Several can share one loop, e.g. one per monitor.
pub struct Attached<'c, S: Sink + 'static> {
    stream: pw::stream::StreamBox<'c>,
    listener: Option<pw::stream::StreamListener<Rc<RefCell<State<S>>>>>,
    state: Rc<RefCell<State<S>>>,
}

impl<S: Sink + 'static> Attached<'_, S> {
    /// The first error the stream hit, if any (it stops delivering then).
    pub fn error(&self) -> Option<String> {
        self.state.borrow().errors.first().cloned()
    }

    /// Run `f` with the sink and the counters.
    pub fn with_sink<R>(&self, f: impl FnOnce(&mut S, &Stats) -> R) -> R {
        let mut guard = self.state.borrow_mut();
        let s = &mut *guard;
        f(&mut s.sink, &s.stats)
    }

    /// Requeue held buffers the sink has released ([`Sink::take_releases`]).
    /// Also done at the start of every `process`; call it from the loop when
    /// releases can happen between frames.
    pub fn release_held(&self) {
        self.state.borrow_mut().release_held(&self.stream);
    }

    /// Disconnect, returning the sink, the counters and the first error.
    pub fn close(mut self) -> (S, Stats, Option<String>) {
        {
            let mut s = self.state.borrow_mut();
            s.closing = true;
            s.release_all(&self.stream);
        }
        let _ = self.stream.disconnect();
        drop(self.listener.take());
        let state = self.state.clone();
        drop(self);
        let state = match Rc::try_unwrap(state) {
            Ok(cell) => cell.into_inner(),
            Err(_) => unreachable!("the stream listener held the only other reference"),
        };
        let error = state.errors.first().cloned();
        (state.sink, state.stats, error)
    }
}

/// Attach a stream for `target` to `core` (a core connected with the portal
/// session's PipeWire fd). Frames reach `sink` while the caller runs the
/// core's loop. `on_error` is called when the stream fails or ends, so a
/// caller running `MainLoop::run` can quit it.
pub fn attach<'c, S: Sink + 'static>(
    core: &'c pw::core::Core,
    target: Target,
    config: Config,
    sink: S,
    on_error: Option<OnError>,
) -> Result<Attached<'c, S>> {
    if config.dmabuf.iter().all(|(_, m)| m.is_empty()) && config.shm.is_empty() {
        bail!("Nothing to offer: no DMA-BUF modifiers and no shared-memory formats");
    }
    let syncobjs = match &config.explicit_sync {
        Some(node) => Some(Rc::new(
            Syncobjs::open(node).context("opening the render node for explicit sync")?,
        )),
        None => None,
    };
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::NODE_DONT_RECONNECT => "true",
    };
    if let Some(serial) = target.serial {
        props.insert(*pw::keys::TARGET_OBJECT, serial.to_string());
    }
    let stream = pw::stream::StreamBox::new(core, &config.name, props)?;
    let fps = config.max_fps;
    let explicit = syncobjs.is_some();
    let damage_wanted = config.damage;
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
        held: Default::default(),
        next_hold: 0,
        errors: Vec::new(),
        closing: false,
        on_error,
    }));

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
        .remove_buffer(|_, state, raw| {
            // PipeWire is freeing this buffer (renegotiation, disconnect): a
            // held one must never be queued again.
            let mut s = state.borrow_mut();
            let gone: Vec<_> = s
                .held
                .iter()
                .filter(|(_, h)| h.buf.0.as_ptr() == raw)
                .map(|(id, _)| *id)
                .collect();
            for id in gone {
                s.held.remove(&id);
                s.sink.lost(id);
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
            s.release_held(stream);
            match delivery {
                Delivery::Newest => {
                    let Some(mut newest) = RawBuf::dequeue(stream) else {
                        return;
                    };
                    for _ in 0..MAX_DRAIN {
                        let Some(later) = RawBuf::dequeue(stream) else {
                            break;
                        };
                        s.discard(newest, stream);
                        newest = later;
                        s.stats.drained += 1;
                    }
                    handle(&mut s, newest, stream);
                }
                Delivery::Every => {
                    for _ in 0..=MAX_DRAIN {
                        let Some(b) = RawBuf::dequeue(stream) else {
                            break;
                        };
                        handle(&mut s, b, stream);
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
    Ok(Attached {
        stream,
        listener: Some(listener),
        state: shared,
    })
}

/// Run a stream on its own loop until `keep_going` returns false, the sink
/// fails, or the stream ends. `keep_going` gets the sink and the counters
/// after every loop wake-up (at least every 100 ms, sooner with
/// `Config::wake`); check the portal session's `closed()` there.
///
/// Returns the sink and the stream's counters.
pub fn run<S: Sink + 'static>(
    remote: OwnedFd,
    target: Target,
    config: Config,
    sink: S,
    mut keep_going: impl FnMut(&mut S, &Stats) -> bool,
) -> Result<(S, Stats)> {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(pw::init);
    let tick =
        Duration::from_secs_f64(1.0 / config.max_fps.max(1) as f64).min(Duration::from_millis(100));
    let wake_fds = config.wake.clone();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(remote, None)?;
    let attached = attach(&core, target, config, sink, None)?;
    let failed = attached.state.clone();
    let core_listener = core
        .add_listener_local()
        .error(move |_, _, code, message| {
            failed
                .borrow_mut()
                .fail(format!("PipeWire connection failed ({code}): {message}"));
        })
        .register();
    let wake: Vec<_> = wake_fds
        .iter()
        .map(|fd| {
            mainloop
                .loop_()
                .add_io(WakeFd(*fd), spa::support::system::IoFlags::IN, |_| {})
        })
        .collect();
    loop {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(tick));
        if attached.error().is_some() {
            break;
        }
        let go = attached.with_sink(|sink, stats| keep_going(sink, stats));
        attached.release_held();
        if !go {
            break;
        }
    }
    drop(wake);
    drop(core_listener);
    let (sink, stats, error) = attached.close();
    if let Some(e) = error {
        bail!("{e}");
    }
    Ok((sink, stats))
}

fn handle<S: Sink>(s: &mut State<S>, mut buf: RawBuf, stream: &pw::stream::Stream) {
    if bad(&mut buf) {
        s.stats.corrupt += 1;
        s.discard(buf, stream);
        s.invalidate(Invalidate::Corrupt);
        return;
    }
    if discont(&buf) {
        s.invalidate(Invalidate::Discont);
    }
    if !s.sink.wants(Instant::now()) {
        s.stats.skipped += 1;
        s.discard(buf, stream);
        return;
    }
    if let Err(e) = s.deliver(buf, stream) {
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
        assert!(run(a.into(), target, config, Null, |_, _| false).is_err());
    }
}
