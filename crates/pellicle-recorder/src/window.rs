//! Window capture: one window, without a picker, through the standard
//! `ext-foreign-toplevel-list` + `ext-image-copy-capture` protocols
//! (Hyprland, wlroots compositors, niri…). Used when game capture stays out
//! of a game (anti-cheat, Waydroid): unlike recording the monitor, bars,
//! notifications and other windows aren't in the clip.
//!
//! Frames are copied by the compositor into buffers we allocate: DMA-BUFs
//! from GBM on the compositor's GPU (zero-copy into the encoder) when the
//! encoder can import a format the compositor offers, else shared memory.

use std::cell::RefCell;
use std::ffi::c_void;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as handle_v1, ext_foreign_toplevel_list_v1 as list_v1,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as src_mgr_v1,
    ext_image_capture_source_v1 as source_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame_v1, ext_image_copy_capture_manager_v1 as mgr_v1,
    ext_image_copy_capture_session_v1 as session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1 as params_v1, zwp_linux_dmabuf_v1 as dmabuf_v1,
};

use crate::egl;

/// Which window to record: the first whose app id is one of `app_ids`
/// (case-insensitive), else the first whose title contains `title`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Target {
    pub app_ids: Vec<String>,
    pub title: Option<String>,
}

impl Target {
    pub fn matches(&self, app_id: &str) -> bool {
        self.app_ids.iter().any(|a| a.eq_ignore_ascii_case(app_id))
    }

    fn matches_title(&self, title: &str) -> bool {
        self.title
            .as_deref()
            .is_some_and(|t| !t.is_empty() && title.to_lowercase().contains(&t.to_lowercase()))
    }
}

/// Whether the compositor offers what window capture needs.
pub fn available() -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let Ok((globals, _queue)) = registry_queue_init::<Probe>(&conn) else {
        return false;
    };
    let names: Vec<String> = globals
        .contents()
        .clone_list()
        .into_iter()
        .map(|g| g.interface)
        .collect();
    [
        "ext_foreign_toplevel_list_v1",
        "ext_foreign_toplevel_image_capture_source_manager_v1",
        "ext_image_copy_capture_manager_v1",
    ]
    .iter()
    .all(|n| names.iter().any(|g| g == n))
}

struct Probe;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// ------------------------------------------------------------------ GBM

type GbmCreateDevice = unsafe extern "C" fn(i32) -> *mut c_void;
type GbmDeviceDestroy = unsafe extern "C" fn(*mut c_void);
type GbmBoCreateWithModifiers =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32) -> *mut c_void;
type GbmBoCreateWithModifiers2 =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32, u32) -> *mut c_void;
/// GBM_BO_USE_RENDERING: the compositor renders (copies) into it.
const GBM_BO_USE_RENDERING: u32 = 1 << 2;
type GbmBoDestroy = unsafe extern "C" fn(*mut c_void);
type GbmBoI32 = unsafe extern "C" fn(*mut c_void) -> i32;
type GbmBoU64 = unsafe extern "C" fn(*mut c_void) -> u64;
type GbmBoPlaneI32 = unsafe extern "C" fn(*mut c_void, i32) -> i32;
type GbmBoPlaneU32 = unsafe extern "C" fn(*mut c_void, i32) -> u32;

/// A buffer plane: (fd, offset, stride).
type Plane = (OwnedFd, u32, u32);

/// libgbm, loaded at run time, with a device on one render node.
struct Gbm {
    _lib: libloading::Library,
    _node: std::fs::File,
    dev: *mut c_void,
    device_destroy: GbmDeviceDestroy,
    bo_create: GbmBoCreateWithModifiers,
    bo_create2: Option<GbmBoCreateWithModifiers2>,
    bo_destroy: GbmBoDestroy,
    plane_count: GbmBoI32,
    fd_for_plane: GbmBoPlaneI32,
    stride_for_plane: GbmBoPlaneU32,
    offset: GbmBoPlaneU32,
    modifier: GbmBoU64,
}

impl Gbm {
    fn open(node: &Path) -> Result<Self> {
        unsafe {
            let lib = libloading::Library::new("libgbm.so.1").context("libgbm")?;
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes()).context($name)?
                };
            }
            let create_device: GbmCreateDevice = sym!("gbm_create_device");
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(node)?;
            let dev = create_device(file.as_raw_fd());
            if dev.is_null() {
                bail!("gbm_create_device on {}", node.display());
            }
            let bo_create2: Option<GbmBoCreateWithModifiers2> =
                lib.get(b"gbm_bo_create_with_modifiers2\0").ok().map(|f| *f);
            Ok(Self {
                device_destroy: sym!("gbm_device_destroy"),
                bo_create: sym!("gbm_bo_create_with_modifiers"),
                bo_create2,
                bo_destroy: sym!("gbm_bo_destroy"),
                plane_count: sym!("gbm_bo_get_plane_count"),
                fd_for_plane: sym!("gbm_bo_get_fd_for_plane"),
                stride_for_plane: sym!("gbm_bo_get_stride_for_plane"),
                offset: sym!("gbm_bo_get_offset"),
                modifier: sym!("gbm_bo_get_modifier"),
                dev,
                _node: file,
                _lib: lib,
            })
        }
    }

    /// A buffer object and its planes (fds owned by the caller).
    fn alloc(
        &self,
        w: u32,
        h: u32,
        fourcc: u32,
        mods: &[u64],
    ) -> Result<(*mut c_void, Vec<Plane>, u64)> {
        unsafe {
            let bo = match self.bo_create2 {
                Some(f) => f(
                    self.dev,
                    w,
                    h,
                    fourcc,
                    mods.as_ptr(),
                    mods.len() as u32,
                    GBM_BO_USE_RENDERING,
                ),
                None => (self.bo_create)(self.dev, w, h, fourcc, mods.as_ptr(), mods.len() as u32),
            };
            if bo.is_null() {
                bail!("gbm_bo_create_with_modifiers {w}x{h}");
            }
            let n = (self.plane_count)(bo).max(1);
            let mut planes = Vec::new();
            for p in 0..n {
                let fd = (self.fd_for_plane)(bo, p);
                if fd < 0 {
                    (self.bo_destroy)(bo);
                    bail!("gbm_bo_get_fd_for_plane");
                }
                planes.push((
                    OwnedFd::from_raw_fd(fd),
                    (self.offset)(bo, p),
                    (self.stride_for_plane)(bo, p),
                ));
            }
            Ok((bo, planes, (self.modifier)(bo)))
        }
    }
}

impl Drop for Gbm {
    fn drop(&mut self) {
        unsafe { (self.device_destroy)(self.dev) };
    }
}

/// The render node of a `dev_t` the compositor named (primary or render node).
fn render_node_of(dev: u64) -> Option<PathBuf> {
    let (maj, min) = (libc::major(dev), libc::minor(dev));
    let want = std::fs::canonicalize(format!("/sys/dev/char/{maj}:{min}/device")).ok()?;
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().find(|p| {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::canonicalize(format!("/sys/class/drm/{name}/device")).is_ok_and(|d| d == want)
    })
}

// ------------------------------------------------------------------ capture

/// What the encoder needs from window capture.
pub trait Sink {
    /// Pick an encoder for buffers made on `node` (if known), and say which
    /// modifiers it can import for `fourcc`.
    fn modifiers_for(&mut self, node: Option<&str>, fourcc: u32) -> Vec<u64>;
    /// A captured picture. False when the encoder couldn't take it.
    fn frame(
        &mut self,
        size: (u32, u32),
        fourcc: u32,
        modifier: u64,
        pixels: crate::backend::Pixels,
    ) -> bool;
    /// Buffers are being replaced: drop imports of these fds.
    fn forget(&mut self, fds: &[i32]);
}

struct Buf {
    wl: wl_buffer::WlBuffer,
    planes: Vec<Plane>,
    bo: Option<*mut c_void>,
    /// Shared memory: the mapping and its length.
    map: Option<(*mut c_void, usize)>,
    /// What changed on screen since this buffer was last filled (so the
    /// compositor copies only that): `None` when it is up to date.
    stale: Option<Rect>,
}

/// How early a paced picture request may go out.
const EARLY: std::time::Duration = std::time::Duration::from_millis(2);

/// A rectangle in buffer pixels: (x0, y0, x1, y1), exclusive ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect(i32, i32, i32, i32);

impl Rect {
    fn full((w, h): (u32, u32)) -> Self {
        Rect(0, 0, w as i32, h as i32)
    }

    fn union(a: Option<Rect>, b: Rect) -> Rect {
        match a {
            None => b,
            Some(a) => Rect(a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        }
    }
}

#[derive(Default)]
struct Constraints {
    size: (u32, u32),
    shm: Vec<u32>,
    device: Option<u64>,
    dmabuf: Vec<(u32, Vec<u64>)>,
}

#[derive(Default)]
struct Toplevel {
    app_id: String,
    title: String,
    closed: bool,
}

pub struct State {
    target: Target,
    sink: Rc<RefCell<dyn Sink>>,
    shm: Option<wl_shm::WlShm>,
    dmabuf: Option<dmabuf_v1::ZwpLinuxDmabufV1>,
    src_mgr: src_mgr_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    mgr: mgr_v1::ExtImageCopyCaptureManagerV1,
    toplevels: Vec<(handle_v1::ExtForeignToplevelHandleV1, Toplevel)>,
    /// The window being recorded and its session.
    session: Option<(
        handle_v1::ExtForeignToplevelHandleV1,
        session_v1::ExtImageCopyCaptureSessionV1,
    )>,
    pending: Constraints,
    current: Constraints,
    gbm: Option<(PathBuf, Gbm)>,
    bufs: Vec<Buf>,
    /// fourcc and modifier of the buffers.
    format: (u32, u64),
    next_buf: usize,
    in_flight: Option<(frame_v1::ExtImageCopyCaptureFrameV1, usize)>,
    logged: Option<String>,
    /// Consecutive pictures the encoder couldn't take.
    failures: u32,
    /// DMA-BUF didn't work with this encoder: shared memory from now on.
    shm_only: bool,
    /// Shared memory didn't work either: give up (the caller records the screen).
    pub failed: bool,
    /// The compositor connection broke (a protocol error, or it went
    /// away): nothing more will arrive on it.
    pub dead: Option<String>,
    /// Shortest time between picture requests (the recording's frame time):
    /// a faster window isn't copied more often than it's encoded.
    interval: std::time::Duration,
    /// When the next request is due (one frame time after the last was).
    next_due: Option<std::time::Instant>,
    /// A request is waiting for its turn (see `WindowCapture::pump`).
    want: bool,
    /// What the compositor reported changed in the frame in flight.
    damage: Option<Rect>,
    /// Pictures the compositor copied for us.
    pub copies: u64,
    /// Pixels it was asked to refresh (the damage hints), for the stats.
    pub damaged_px: u64,
}

/// The connection, its queue and the capture state.
pub struct WindowCapture {
    pub conn: Connection,
    pub queue: EventQueue<State>,
    pub state: State,
}

impl WindowCapture {
    pub fn new(target: Target, sink: Rc<RefCell<dyn Sink>>) -> Result<Self> {
        let conn = Connection::connect_to_env().context("Wayland connection")?;
        let (globals, queue) = registry_queue_init::<State>(&conn).context("Wayland globals")?;
        let qh = queue.handle();
        let _list: list_v1::ExtForeignToplevelListV1 = globals
            .bind(&qh, 1..=1, ())
            .context("ext_foreign_toplevel_list_v1")?;
        let src_mgr = globals
            .bind(&qh, 1..=1, ())
            .context("ext_foreign_toplevel_image_capture_source_manager_v1")?;
        let mgr = globals
            .bind(&qh, 1..=1, ())
            .context("ext_image_copy_capture_manager_v1")?;
        let shm = globals.bind(&qh, 1..=1, ()).ok();
        let dmabuf = globals.bind(&qh, 3..=4, ()).ok();
        let mut me = Self {
            conn,
            queue,
            state: State {
                target,
                sink,
                shm,
                dmabuf,
                src_mgr,
                mgr,
                toplevels: Vec::new(),
                session: None,
                pending: Constraints::default(),
                current: Constraints::default(),
                gbm: None,
                bufs: Vec::new(),
                format: (0, 0),
                next_buf: 0,
                in_flight: None,
                logged: None,
                failures: 0,
                shm_only: false,
                failed: false,
                dead: None,
                interval: std::time::Duration::ZERO,
                next_due: None,
                want: false,
                damage: None,
                copies: 0,
                damaged_px: 0,
            },
        };
        // Learn the current windows.
        me.queue.roundtrip(&mut me.state)?;
        me.tick();
        Ok(me)
    }

    /// The fd to wait on for events.
    pub fn fd(&self) -> Result<OwnedFd> {
        Ok(self.conn.as_fd().try_clone_to_owned()?)
    }

    /// Read and handle what arrived, then send what we queued.
    pub fn dispatch(&mut self) {
        if self.state.dead.is_some() {
            return;
        }
        let mut err = self
            .queue
            .dispatch_pending(&mut self.state)
            .err()
            .map(|e| e.to_string());
        if let Some(guard) = self.queue.prepare_read()
            && let Err(e) = guard.read()
            && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
        {
            err.get_or_insert(e.to_string());
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            err.get_or_insert(e.to_string());
        }
        if let Err(e) = self.conn.flush() {
            err.get_or_insert(e.to_string());
        }
        if let Some(e) = self.conn.protocol_error() {
            err = Some(format!("protocol error: {}", e.message));
        }
        // Any error here leaves the connection unusable: say so, so the
        // recorder stops instead of buffering nothing.
        if let Some(e) = err {
            tracing::warn!("window capture: lost the compositor connection: {e}");
            self.state.dead = Some(e);
        }
    }

    /// Copy at most `fps` pictures a second.
    pub fn set_fps(&mut self, fps: u32) {
        self.state.interval = std::time::Duration::from_micros(1_000_000 / fps.max(1) as u64);
    }

    /// Send a picture request that was waiting for its turn: call at the
    /// frame cadence.
    pub fn pump(&mut self) {
        if self.state.want {
            let qh = self.queue.handle();
            self.state.capture(&qh);
            let _ = self.conn.flush();
        }
    }

    /// Start recording the target window if it's there and not yet recorded.
    pub fn tick(&mut self) {
        let qh = self.queue.handle();
        self.state.start_if_found(&qh);
        let _ = self.conn.flush();
    }
}

impl State {
    fn start_if_found(&mut self, qh: &QueueHandle<Self>) {
        if self.session.is_some() || self.failed {
            return;
        }
        let open = || self.toplevels.iter().filter(|(_, t)| !t.closed);
        let found = open()
            .find(|(_, t)| self.target.matches(&t.app_id))
            .or_else(|| open().find(|(_, t)| self.target.matches_title(&t.title)));
        let Some((handle, t)) = found else {
            return;
        };
        tracing::info!("window capture: recording \"{}\" ({})", t.title, t.app_id);
        let source = self.src_mgr.create_source(handle, qh, ());
        let session = self
            .mgr
            .create_session(&source, mgr_v1::Options::PaintCursors, qh, ());
        source.destroy();
        self.pending = Constraints::default();
        self.session = Some((handle.clone(), session));
    }

    fn stop_session(&mut self) {
        if let Some((frame, _)) = self.in_flight.take() {
            frame.destroy();
        }
        if let Some((_, s)) = self.session.take() {
            s.destroy();
        }
        self.free_bufs();
    }

    fn free_bufs(&mut self) {
        let fds: Vec<i32> = self
            .bufs
            .iter()
            .filter_map(|b| b.planes.first().map(|p| p.0.as_raw_fd()))
            .collect();
        self.sink.borrow_mut().forget(&fds);
        for b in self.bufs.drain(..) {
            b.wl.destroy();
            if let (Some(bo), Some((_, g))) = (b.bo, self.gbm.as_ref()) {
                unsafe { (g.bo_destroy)(bo) };
            }
            if let Some((p, len)) = b.map {
                unsafe { libc::munmap(p, len) };
            }
        }
    }

    /// New constraints arrived: make buffers that satisfy them.
    fn allocate(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        self.free_bufs();
        let (w, h) = self.current.size;
        if w == 0 || h == 0 {
            bail!("no buffer size");
        }
        // DMA-BUF in a format the encoder imports, BGRA byte order (NVENC
        // reads it as is). ARGB first: NVIDIA's CUDA-EGL interop registers
        // AR24 images but not XR24 ones.
        let node = self.current.device.and_then(render_node_of);
        if let Some(dmabuf) = self.dmabuf.clone().filter(|_| !self.shm_only) {
            for fourcc in [egl::DRM_FORMAT_ARGB8888, egl::DRM_FORMAT_XRGB8888] {
                let Some((_, offered)) = self.current.dmabuf.iter().find(|(f, _)| *f == fourcc)
                else {
                    continue;
                };
                let importable = self
                    .sink
                    .borrow_mut()
                    .modifiers_for(node.as_deref().and_then(Path::to_str), fourcc);
                let common: Vec<u64> = offered
                    .iter()
                    .copied()
                    .filter(|m| importable.contains(m))
                    .collect();
                let Some(node) = node.clone() else { break };
                if common.is_empty() {
                    continue;
                }
                if self.gbm.as_ref().is_none_or(|(n, _)| *n != node) {
                    self.gbm = Some((node.clone(), Gbm::open(&node)?));
                }
                let gbm = &self.gbm.as_ref().expect("gbm").1;
                for _ in 0..3 {
                    let (bo, planes, modifier) = gbm.alloc(w, h, fourcc, &common)?;
                    let params = dmabuf.create_params(qh, ());
                    for (i, (fd, offset, stride)) in planes.iter().enumerate() {
                        params.add(
                            fd.as_fd(),
                            i as u32,
                            *offset,
                            *stride,
                            (modifier >> 32) as u32,
                            modifier as u32,
                        );
                    }
                    let wl = params.create_immed(
                        w as i32,
                        h as i32,
                        fourcc,
                        params_v1::Flags::empty(),
                        qh,
                        (),
                    );
                    params.destroy();
                    self.format = (fourcc, modifier);
                    self.bufs.push(Buf {
                        wl,
                        planes,
                        bo: Some(bo),
                        map: None,
                        stale: Some(Rect::full((w, h))),
                    });
                }
                self.log_once(format!(
                    "{w}x{h} DMA-BUF on {} ({fourcc:08x}, modifier {:#x}, {} plane(s), stride {})",
                    node.display(),
                    self.format.1,
                    self.bufs[0].planes.len(),
                    self.bufs[0].planes[0].2
                ));
                return Ok(());
            }
        }
        // Shared memory.
        let shm = self.shm.clone().context("no wl_shm")?;
        let (wl_format, fourcc) = if self
            .current
            .shm
            .contains(&(wl_shm::Format::Xrgb8888 as u32))
        {
            (wl_shm::Format::Xrgb8888, egl::DRM_FORMAT_XRGB8888)
        } else if self
            .current
            .shm
            .contains(&(wl_shm::Format::Argb8888 as u32))
        {
            (wl_shm::Format::Argb8888, egl::DRM_FORMAT_ARGB8888)
        } else {
            bail!("no shared-memory format the encoder takes");
        };
        let _ = self.sink.borrow_mut().modifiers_for(None, fourcc);
        let stride = w * 4;
        let len = (stride * h) as usize;
        for _ in 0..3 {
            let fd = unsafe { libc::memfd_create(c"clipfall-window".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                bail!("memfd_create");
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if unsafe { libc::ftruncate(fd.as_raw_fd(), len as i64) } < 0 {
                bail!("ftruncate");
            }
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                bail!("mmap");
            }
            let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
            let wl = pool.create_buffer(0, w as i32, h as i32, stride as i32, wl_format, qh, ());
            pool.destroy();
            self.format = (fourcc, egl::DRM_FORMAT_MOD_INVALID);
            self.bufs.push(Buf {
                wl,
                planes: vec![(fd, 0, stride)],
                bo: None,
                map: Some((p, len)),
                stale: Some(Rect::full((w, h))),
            });
        }
        self.log_once(format!("{w}x{h} shared memory"));
        Ok(())
    }

    fn log_once(&mut self, what: String) {
        if self.logged.as_deref() != Some(&what) {
            tracing::info!("window capture: {what}");
            self.logged = Some(what);
        }
    }

    /// Ask for the next picture, once a frame time has passed since the
    /// last request (else `pump` sends it when it's due).
    fn capture(&mut self, qh: &QueueHandle<Self>) {
        self.want = false;
        if self.in_flight.is_some() || self.bufs.is_empty() {
            return;
        }
        let Some((_, session)) = &self.session else {
            return;
        };
        // On a fixed schedule, a little early allowed (the timers jitter).
        let now = std::time::Instant::now();
        if self.next_due.is_some_and(|d| now + EARLY < d) {
            self.want = true;
            return;
        }
        let i = self.next_buf % self.bufs.len();
        self.next_buf = i + 1;
        let frame = session.create_frame(qh, ());
        frame.attach_buffer(&self.bufs[i].wl);
        if let Some(Rect(x0, y0, x1, y1)) = self.bufs[i].stale {
            frame.damage_buffer(x0, y0, x1 - x0, y1 - y0);
            self.damaged_px += ((x1 - x0) as u64) * ((y1 - y0) as u64);
        }
        frame.capture();
        self.damage = None;
        // The next is due a frame time after this one was; after a pause,
        // a frame time from now.
        let due = self.next_due.map_or(now, |d| d.max(now - self.interval));
        self.next_due = Some(due + self.interval);
        self.in_flight = Some((frame, i));
    }

    /// Picture `i` arrived: it's current, and the others missed what changed.
    fn filled(&mut self, i: usize) {
        let changed = self.damage.take().unwrap_or(Rect::full(self.current.size));
        for (k, b) in self.bufs.iter_mut().enumerate() {
            b.stale = if k == i {
                None
            } else {
                Some(Rect::union(b.stale, changed))
            };
        }
    }

    /// Hand picture `i` to the encoder; false when it couldn't take it.
    fn deliver(&mut self, i: usize) -> bool {
        let Some(b) = self.bufs.get(i) else {
            return true;
        };
        let size = self.current.size;
        let (fourcc, modifier) = self.format;
        let mut sink = self.sink.borrow_mut();
        match b.map {
            Some((p, len)) => {
                let data = unsafe { std::slice::from_raw_parts(p as *const u8, len) };
                sink.frame(
                    size,
                    fourcc,
                    modifier,
                    crate::backend::Pixels::Shm {
                        data,
                        stride: b.planes[0].2,
                    },
                )
            }
            None => {
                let planes: Vec<egl::Plane> = b
                    .planes
                    .iter()
                    .map(|(fd, offset, stride)| egl::Plane {
                        fd: fd.as_raw_fd(),
                        offset: *offset,
                        stride: *stride,
                    })
                    .collect();
                sink.frame(
                    size,
                    fourcc,
                    modifier,
                    crate::backend::Pixels::DmaBuf(&planes),
                )
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<list_v1::ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &list_v1::ExtForeignToplevelListV1,
        event: list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let list_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.push((toplevel, Toplevel::default()));
        }
    }
    event_created_child!(State, list_v1::ExtForeignToplevelListV1, [
        list_v1::EVT_TOPLEVEL_OPCODE => (handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<handle_v1::ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &handle_v1::ExtForeignToplevelHandleV1,
        event: handle_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(i) = state.toplevels.iter().position(|(h, _)| h == handle) else {
            return;
        };
        match event {
            handle_v1::Event::Title { title } => state.toplevels[i].1.title = title,
            handle_v1::Event::AppId { app_id } => state.toplevels[i].1.app_id = app_id,
            handle_v1::Event::Done => state.start_if_found(qh),
            handle_v1::Event::Closed => {
                state.toplevels[i].1.closed = true;
                if state.session.as_ref().is_some_and(|(h, _)| h == handle) {
                    tracing::info!("window capture: the window closed");
                    state.stop_session();
                }
                let (h, _) = state.toplevels.remove(i);
                h.destroy();
                state.start_if_found(qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &session_v1::ExtImageCopyCaptureSessionV1,
        event: session_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            session_v1::Event::BufferSize { width, height } => state.pending.size = (width, height),
            session_v1::Event::ShmFormat {
                format: WEnum::Value(f),
            } => state.pending.shm.push(f as u32),
            session_v1::Event::DmabufDevice { device } => {
                state.pending.device = device
                    .get(..8)
                    .map(|b| u64::from_ne_bytes(b.try_into().expect("8 bytes")));
            }
            session_v1::Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_ne_bytes(*c))
                    .collect();
                state.pending.dmabuf.push((format, mods));
            }
            session_v1::Event::Done => {
                state.current = std::mem::take(&mut state.pending);
                tracing::debug!(
                    "window capture: constraints {:?}, shm {:?}, device {:?}, dmabuf {:?}",
                    state.current.size,
                    state.current.shm,
                    state.current.device,
                    state
                        .current
                        .dmabuf
                        .iter()
                        .map(|(f, m)| (format!("{f:08x}"), m.len()))
                        .collect::<Vec<_>>()
                );
                if let Some((frame, _)) = state.in_flight.take() {
                    frame.destroy();
                }
                match state.allocate(qh) {
                    Ok(()) => state.capture(qh),
                    Err(e) => tracing::warn!("window capture: {e:#}"),
                }
            }
            session_v1::Event::Stopped => {
                tracing::info!("window capture: stopped by the compositor");
                state.stop_session();
                // Not again right away: the window is often closing, and a
                // capture of a closed window is a protocol error that ends
                // the connection. The once-a-second look for the window
                // starts it again after its close has arrived.
            }
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &frame_v1::ExtImageCopyCaptureFrameV1,
        event: frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let ours = state.in_flight.as_ref().is_some_and(|(f, _)| f == frame);
        match event {
            frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } if ours => {
                state.damage = Some(Rect::union(state.damage, Rect(x, y, x + width, y + height)));
            }
            frame_v1::Event::Ready if ours => {
                let (f, i) = state.in_flight.take().expect("in flight");
                f.destroy();
                state.copies += 1;
                state.filled(i);
                if state.deliver(i) {
                    state.failures = 0;
                } else {
                    state.failures += 1;
                }
                if state.failures >= 10 {
                    state.failures = 0;
                    if state.shm_only {
                        tracing::warn!("window capture: the encoder takes no pictures; giving up");
                        state.failed = true;
                        state.stop_session();
                        return;
                    }
                    tracing::warn!(
                        "window capture: the encoder can't import these buffers; using shared memory"
                    );
                    state.shm_only = true;
                    if let Err(e) = state.allocate(qh) {
                        tracing::warn!("window capture: {e:#}");
                    }
                }
                state.capture(qh);
            }
            frame_v1::Event::Failed { reason } if ours => {
                tracing::debug!("window capture: frame failed: {reason:?}");
                let (f, _) = state.in_flight.take().expect("in flight");
                f.destroy();
                match reason {
                    // New constraints follow (a resize); Done reallocates.
                    WEnum::Value(frame_v1::FailureReason::BufferConstraints) => {}
                    WEnum::Value(frame_v1::FailureReason::Stopped) => {}
                    _ => state.capture(qh),
                }
            }
            _ => {}
        }
    }
}

macro_rules! no_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
no_events!(
    src_mgr_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    source_v1::ExtImageCaptureSourceV1,
    mgr_v1::ExtImageCopyCaptureManagerV1,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    dmabuf_v1::ZwpLinuxDmabufV1,
    params_v1::ZwpLinuxBufferParamsV1
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_grow_to_cover_both() {
        let a = Rect(10, 10, 20, 20);
        assert_eq!(Rect::union(None, a), a);
        assert_eq!(
            Rect::union(Some(a), Rect(0, 15, 12, 40)),
            Rect(0, 10, 20, 40)
        );
        assert_eq!(Rect::full((1920, 1080)), Rect(0, 0, 1920, 1080));
    }

    #[test]
    fn targets_match_app_id_then_title() {
        let t = Target {
            app_ids: vec!["steam_app_438100".into()],
            title: Some("VRChat".into()),
        };
        assert!(t.matches("STEAM_APP_438100"));
        assert!(!t.matches("discord"));
        assert!(t.matches_title("VRChat"));
        assert!(!Target::default().matches_title("VRChat"));
    }
}
