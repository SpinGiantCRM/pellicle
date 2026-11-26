//! Capture on each swap (no faster than the recorder's fps): GL blits the back
//! buffer into the window's staging image, Vulkan copies it into a free export
//! image, and the recorder gets a Frame with a sync file. Images go back with
//! Release. A busy image or a full socket drops the frame; nothing waits.
//!
//! The protocol, Hello and policy are the Vulkan layer's (`pellicle_gamecap`).

use std::collections::HashMap;
use std::ffi::{c_int, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pellicle_gamecap::{self as proto, Config, Hello, Msg};

use crate::{Lib, Real, gl, log, vk};

const RETRY: Duration = Duration::from_secs(2);
const REJECT_BACKOFF: Duration = Duration::from_secs(30);
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;

/// A window being captured: (API, context, drawable).
type Key = (Lib, usize, usize);

struct Target {
    id: u64,
    width: u32,
    height: u32,
    /// The connection these images were announced on.
    generation: u64,
    /// Images, or `None` when this window can't be captured at this size.
    live: Option<(gl::Target, vk::Chain)>,
}

struct Conn {
    sock: OwnedFd,
    config: Option<Config>,
}

#[derive(Default)]
struct State {
    conn: Option<Conn>,
    next_try: Option<Instant>,
    last_copy: Option<Instant>,
    /// Bumped on every disconnect; older targets are rebuilt.
    generation: u64,
    /// The shim's Vulkan device on the game's GPU, once known.
    gpu: Option<vk::Gpu>,
    fns: HashMap<Lib, gl::Fns>,
    targets: HashMap<Key, Target>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// ------------------------------------------------------------ entry points

/// The window being swapped, as the window system names it.
#[derive(Clone, Copy)]
enum Window {
    Glx {
        dpy: *mut c_void,
        drawable: c_ulong,
    },
    Egl {
        dpy: *mut c_void,
        surface: *mut c_void,
    },
}

static GLX_CONTEXT: Real = Real::new(c"glXGetCurrentContext", Lib::Glx);
static GLX_DRAWABLE: Real = Real::new(c"glXGetCurrentDrawable", Lib::Glx);
static GLX_QUERY: Real = Real::new(c"glXQueryDrawable", Lib::Glx);
static EGL_CONTEXT: Real = Real::new(c"eglGetCurrentContext", Lib::Egl);
static EGL_SURFACE: Real = Real::new(c"eglGetCurrentSurface", Lib::Egl);
static EGL_QUERY: Real = Real::new(c"eglQuerySurface", Lib::Egl);

type GetPtr = unsafe extern "C" fn() -> *mut c_void;

impl Window {
    fn lib(self) -> Lib {
        match self {
            Window::Glx { .. } => Lib::Glx,
            Window::Egl { .. } => Lib::Egl,
        }
    }

    fn drawable(self) -> usize {
        match self {
            Window::Glx { drawable, .. } => drawable as usize,
            Window::Egl { surface, .. } => surface as usize,
        }
    }

    /// The current context, when it's bound to this window (only then can
    /// its back buffer be read). Client-side calls only.
    fn context(self) -> Option<usize> {
        unsafe {
            match self {
                Window::Glx { drawable, .. } => {
                    type Drawable = unsafe extern "C" fn() -> c_ulong;
                    let (c, d) = (GLX_CONTEXT.get(), GLX_DRAWABLE.get());
                    if c.is_null() || d.is_null() {
                        return None;
                    }
                    let ctx = std::mem::transmute::<*mut c_void, GetPtr>(c)() as usize;
                    (ctx != 0 && std::mem::transmute::<*mut c_void, Drawable>(d)() == drawable)
                        .then_some(ctx)
                }
                Window::Egl { surface, .. } => {
                    type Surface = unsafe extern "C" fn(c_int) -> *mut c_void;
                    const EGL_DRAW: c_int = 0x3059;
                    let (c, d) = (EGL_CONTEXT.get(), EGL_SURFACE.get());
                    if c.is_null() || d.is_null() {
                        return None;
                    }
                    let ctx = std::mem::transmute::<*mut c_void, GetPtr>(c)() as usize;
                    (ctx != 0
                        && std::mem::transmute::<*mut c_void, Surface>(d)(EGL_DRAW) == surface)
                        .then_some(ctx)
                }
            }
        }
    }

    /// The window's size (a round trip to the X server for GLX).
    fn size(self) -> Option<(u32, u32)> {
        unsafe {
            match self {
                Window::Glx { dpy, drawable } => {
                    type Query = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, *mut c_uint);
                    const GLX_WIDTH: c_int = 0x801D;
                    const GLX_HEIGHT: c_int = 0x801E;
                    let q = GLX_QUERY.get();
                    if q.is_null() {
                        return None;
                    }
                    let q = std::mem::transmute::<*mut c_void, Query>(q);
                    let (mut w, mut h) = (0, 0);
                    q(dpy, drawable, GLX_WIDTH, &mut w);
                    q(dpy, drawable, GLX_HEIGHT, &mut h);
                    Some((w, h))
                }
                Window::Egl { dpy, surface } => {
                    type Query =
                        unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_int) -> c_uint;
                    const EGL_WIDTH: c_int = 0x3057;
                    const EGL_HEIGHT: c_int = 0x3056;
                    let q = EGL_QUERY.get();
                    if q.is_null() {
                        return None;
                    }
                    let q = std::mem::transmute::<*mut c_void, Query>(q);
                    let (mut w, mut h) = (0, 0);
                    if q(dpy, surface, EGL_WIDTH, &mut w) == 0
                        || q(dpy, surface, EGL_HEIGHT, &mut h) == 0
                    {
                        return None;
                    }
                    Some((w.max(0) as u32, h.max(0) as u32))
                }
            }
        }
        .filter(|(w, h)| *w > 0 && *h > 0)
    }
}

/// A window to capture this frame, once the cheap checks have passed.
struct Swap {
    lib: Lib,
    context: usize,
    drawable: usize,
    width: u32,
    height: u32,
}

pub fn swap_glx(dpy: *mut c_void, drawable: c_ulong) {
    on_swap(Window::Glx { dpy, drawable });
}

pub fn swap_egl(dpy: *mut c_void, surface: *mut c_void) {
    on_swap(Window::Egl { dpy, surface });
}

/// A context is going away: forget its windows. If it's current here its
/// GL objects are deleted; otherwise they go with the context.
pub fn context_destroyed(lib: Lib, context: usize) {
    let Ok(mut g) = STATE.lock() else { return };
    let Some(st) = g.as_mut() else { return };
    let keys: Vec<Key> = st
        .targets
        .keys()
        .filter(|k| k.0 == lib && k.1 == context)
        .copied()
        .collect();
    let current = current_context(lib) == context;
    for k in keys {
        if let Some(t) = st.targets.remove(&k) {
            st.drop_target(t, current.then_some(lib));
        }
    }
}

fn current_context(lib: Lib) -> usize {
    let f = match lib {
        Lib::Glx => GLX_CONTEXT.get(),
        Lib::Egl => EGL_CONTEXT.get(),
    };
    if f.is_null() {
        return 0;
    }
    unsafe { std::mem::transmute::<*mut c_void, GetPtr>(f)() as usize }
}

fn on_swap(w: Window) {
    let present_ns = proto::monotonic_ns();
    let Some(context) = w.context() else { return };
    let Ok(mut g) = STATE.lock() else { return };
    let st = g.get_or_insert_with(State::default);
    st.swap(w, context, present_ns);
}

// ------------------------------------------------------------ state

impl State {
    fn fns(&mut self, lib: Lib) -> Option<&gl::Fns> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.fns.entry(lib) {
            e.insert(gl::Fns::load(lib)?);
        }
        self.fns.get(&lib)
    }

    fn gpu(&self) -> Option<&vk::Gpu> {
        self.gpu.as_ref()
    }

    /// Free a target's images; `gl_current` when its context is current.
    fn drop_target(&mut self, t: Target, gl_current: Option<Lib>) {
        if let Some((mut glt, chain)) = t.live {
            if t.generation == self.generation
                && let Some(c) = &self.conn
            {
                let _ = proto::send(c.sock.as_raw_fd(), &Msg::Retire { swapchain: t.id }, &[]);
            }
            if let Some(lib) = gl_current
                && let Some(f) = self.fns.get(&lib)
            {
                glt.delete(f);
            }
            if let Some(gpu) = self.gpu() {
                gpu.free(chain);
            }
        }
    }

    fn disconnect(&mut self, why: &str) {
        if self.conn.take().is_some() {
            log(&format!("recorder connection closed: {why}"));
        }
        // Export images go with the connection; targets are rebuilt (with
        // their GL objects, in their own context) when they next swap.
        self.generation += 1;
        self.next_try = Some(Instant::now() + RETRY);
    }

    /// Connect if due (opening the GPU first, for the Hello), then read
    /// pending messages. True when streaming is possible.
    fn pump(&mut self, lib: Lib) -> bool {
        if self.conn.is_none() {
            if self.next_try.is_some_and(|t| Instant::now() < t) {
                return false;
            }
            self.next_try = Some(Instant::now() + RETRY);
            let mut sock = None;
            for path in proto::socket_paths() {
                match proto::connect(&path) {
                    Ok(s) => {
                        sock = Some(s);
                        break;
                    }
                    Err(e) => crate::log(&format!("no recorder at {}: {e}", path.display())),
                }
            }
            let Some(sock) = sock else {
                return false;
            };
            if self.gpu.is_none() {
                let Some(f) = self.fns(lib) else {
                    crate::give_up("GL entry points missing");
                    return false;
                };
                let info = match f.probe() {
                    Ok(i) => i,
                    Err(e) => {
                        crate::give_up(&e);
                        return false;
                    }
                };
                match vk::Gpu::open(info.device_uuid, info.driver_uuid) {
                    Ok(g) => {
                        log(&format!(
                            "GPU {} (render node {}:{}), {}",
                            g.name,
                            g.render.0,
                            g.render.1,
                            if info.gles { "OpenGL ES" } else { "OpenGL" }
                        ));
                        self.gpu = Some(g);
                    }
                    Err(e) => {
                        crate::give_up(&e);
                        return false;
                    }
                }
            }
            let render = self.gpu().map(|g| g.render).unwrap_or_default();
            let who = pellicle_gamecap::policy::Who::current();
            let hello = Msg::Hello(Hello {
                version: proto::VERSION,
                pid: std::process::id(),
                render_major: render.0,
                render_minor: render.1,
                steam_app_id: who.steam_app_id,
                exe: who.exe,
                flatpak_id: who.flatpak_id,
                forced: pellicle_gamecap::policy::forced_by_env(),
            });
            if proto::send(sock.as_raw_fd(), &hello, &[]).is_err() {
                return false;
            }
            log("connected to the recorder");
            self.conn = Some(Conn { sock, config: None });
        }
        loop {
            let fd = self.conn.as_ref().expect("conn").sock.as_raw_fd();
            match proto::recv(fd) {
                Ok(Some((msg, _))) => match msg {
                    Msg::Config(c) => {
                        log(&format!(
                            "recorder config: {:?}, {} fps, {} modifiers",
                            c.kind,
                            c.fps,
                            c.modifiers.len()
                        ));
                        self.conn.as_mut().expect("conn").config = Some(c);
                    }
                    Msg::Reject { reason } => {
                        log(&format!("recorder refused capture: {reason}"));
                        self.disconnect("refused");
                        self.next_try = Some(Instant::now() + REJECT_BACKOFF);
                        return false;
                    }
                    Msg::Release { swapchain, index } => {
                        if let Some(t) = self.targets.values_mut().find(|t| t.id == swapchain)
                            && let Some((_, chain)) = &mut t.live
                            && let Some(s) = chain.slots.get_mut(index as usize)
                        {
                            s.out = false;
                        }
                    }
                    _ => {}
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Ok(None) | Err(_) => {
                    self.disconnect("recorder went away");
                    return false;
                }
            }
        }
        self.conn.as_ref().is_some_and(|c| c.config.is_some())
    }

    /// The window's target, (re)built when new, resized or from an older
    /// connection. Returns its key when it has images.
    fn target(&mut self, s: &Swap, key: Key) -> bool {
        let stale = self.targets.get(&key).is_some_and(|t| {
            t.width != s.width || t.height != s.height || t.generation != self.generation
        });
        if stale {
            let t = self.targets.remove(&key).expect("target");
            // The context is current: this is its swap.
            self.drop_target(t, Some(s.lib));
        }
        if let Some(t) = self.targets.get(&key) {
            return t.live.is_some();
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let live = self.build(s, id);
        let ok = live.is_some();
        self.targets.insert(
            key,
            Target {
                id,
                width: s.width,
                height: s.height,
                generation: self.generation,
                live,
            },
        );
        ok
    }

    /// Make a window's images, import them into GL and announce them.
    fn build(&mut self, s: &Swap, id: u64) -> Option<(gl::Target, vk::Chain)> {
        let cfg = self.conn.as_ref()?.config.clone()?;
        let gles = self.fns(s.lib)?.probe().ok()?.gles;
        if self.fns(s.lib)?.default_multisampled() {
            log("not capturing this window: its framebuffer is multisampled");
            return None;
        }
        let gpu = self.gpu()?;
        let (chain, handles, export) = match gpu.chain(s.width, s.height, &cfg) {
            Ok(c) => c,
            Err(e) => {
                log(&format!("not capturing this window: {e}"));
                return None;
            }
        };
        let f = self.fns.get(&s.lib)?;
        let glt = match gl::Target::import(f, handles, s.width, s.height, gles) {
            Ok(t) => t,
            Err(e) => {
                log(&format!("not capturing this window: GL import: {e}"));
                gpu.free(chain);
                return None;
            }
        };
        let raw: Vec<i32> = export.fds.iter().map(|f| f.as_raw_fd()).collect();
        let msg = Msg::Swapchain(proto::Swapchain {
            id,
            width: s.width,
            height: s.height,
            fourcc: DRM_FORMAT_XRGB8888,
            kind: export.kind,
            modifier: export.modifier,
            size: export.size,
            images: vk::SLOTS as u32,
            planes: export.planes,
        });
        let sent = self
            .conn
            .as_ref()
            .is_some_and(|c| proto::send(c.sock.as_raw_fd(), &msg, &raw).is_ok());
        drop(export.fds); // the recorder has its own copies now
        if !sent {
            let mut glt = glt;
            glt.delete(f);
            gpu.free(chain);
            self.disconnect("couldn't send images");
            return None;
        }
        log(&format!(
            "capturing {}x{} via {:?}",
            s.width, s.height, cfg.kind
        ));
        Some((glt, chain))
    }

    fn swap(&mut self, w: Window, context: usize, present_ns: u64) {
        if !self.pump(w.lib()) {
            return;
        }
        let fps = self
            .conn
            .as_ref()
            .and_then(|c| c.config.as_ref())
            .map(|c| c.fps.max(1))
            .unwrap_or(60);
        // Copy no faster than the recorder keeps (with a little slack).
        let period = Duration::from_secs_f64(0.85 / fps as f64);
        if self.last_copy.is_some_and(|t| t.elapsed() < period) {
            return;
        }
        let Some((width, height)) = w.size() else {
            return;
        };
        let s = &Swap {
            lib: w.lib(),
            context,
            drawable: w.drawable(),
            width,
            height,
        };
        let key = (s.lib, s.context, s.drawable);
        if !self.target(s, key) {
            return;
        }
        let (Some(gpu), Some(f)) = (self.gpu.as_ref(), self.fns.get(&s.lib)) else {
            return;
        };
        let t = self.targets.get_mut(&key).expect("target");
        let id = t.id;
        let (glt, chain) = t.live.as_mut().expect("live");
        let Some(i) = gpu.free_slot(chain) else {
            return;
        };
        glt.capture(f);
        let sync = match gpu.copy(chain, i) {
            Ok(sync) => sync,
            Err(e) => {
                // GL's signal is now unmatched: drop this window's images.
                log(&format!("copy failed ({e:?}); dropping this window"));
                let t = self.targets.remove(&key).expect("target");
                self.drop_target(t, Some(s.lib));
                return;
            }
        };
        glt.from_vk_pending = true;
        let msg = Msg::Frame {
            swapchain: id,
            index: i as u32,
            present_ns,
            sync: sync.is_some(),
        };
        let fds: Vec<i32> = sync.iter().map(|f| f.as_raw_fd()).collect();
        let sent = self
            .conn
            .as_ref()
            .is_some_and(|c| proto::send(c.sock.as_raw_fd(), &msg, &fds).is_ok());
        chain.slots[i].out = sent;
        self.last_copy = Some(Instant::now());
        count_capture();
    }
}

static CAPTURES: AtomicU64 = AtomicU64::new(0);

fn count_capture() {
    let n = CAPTURES.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(300) {
        log(&format!("frames sent {n}"));
    }
}
