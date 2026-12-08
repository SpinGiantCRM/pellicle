//! OpenGL capture shim, preloaded into OpenGL games by the `pellicle-gl`
//! launcher (`LD_PRELOAD`). Its names (log prefix, environment variables)
//! are the app's, chosen at build time: see [`pellicle_gamecap::brand`].
//!
//! Written from the GLX 1.4, EGL 1.5, `GL_EXT_memory_object(_fd)`,
//! `GL_EXT_semaphore(_fd)` and Vulkan specifications; no other capture
//! code was read.
//!
//! It hooks the swap functions (`glXSwapBuffers`, `eglSwapBuffers` and the
//! damage variants). Games reach them in three ways, so all three are covered:
//! - linking libGL/libEGL directly: this library's exports come first;
//! - `dlopen` + `dlsym(handle, ..)` (GLFW, SDL, LWJGL): `dlsym` is hooked;
//! - `glXGetProcAddress(ARB)` / `eglGetProcAddress`: hooked too.
//!
//! Rules, because this runs inside someone else's game:
//! - nothing happens at load: work starts at the first swap, and only when
//!   the game policy allows recording this process;
//! - the real swap is always called, whatever capture does;
//! - never block (no CPU waits on the GPU, non-blocking sockets), never
//!   raise SIGPIPE, never leave GL state changed or GL errors behind;
//! - never let a panic cross an `extern "C"` boundary.

#![allow(clippy::missing_safety_doc, non_snake_case)]

mod capture;
mod gl;
mod vk;

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

// ------------------------------------------------------------ logging

/// Debug log, only when `<ENV>_LAYER_LOG` names a file (shared with the
/// Vulkan layer, so one setting covers both).
pub(crate) fn log(msg: &str) {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    let Some(p) = PATH.get_or_init(|| {
        pellicle_gamecap::brand::var_os("LAYER_LOG").and_then(|v| v.into_string().ok())
    }) else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        let _ = writeln!(
            f,
            "[{}-gl {}] {msg}",
            pellicle_gamecap::brand::NAME,
            std::process::id()
        );
    }
}

/// Run `f`, turning a panic into `None` (and a log line) instead of an abort.
pub(crate) fn guard<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => Some(r),
        Err(_) => {
            log(&format!("panic in {what}; capture disabled"));
            GATE.store(GATE_OFF, Ordering::Relaxed);
            None
        }
    }
}

// ------------------------------------------------------------ policy gate

const GATE_UNKNOWN: u8 = 0;
const GATE_ON: u8 = 1;
const GATE_OFF: u8 = 2;
static GATE: AtomicU8 = AtomicU8::new(GATE_UNKNOWN);

/// Why this process shouldn't be captured, if it shouldn't. The launcher
/// checked already; this repeats it for the process the library ended up in
/// (`LD_PRELOAD` is inherited by every child).
fn skip_reason() -> Option<String> {
    use pellicle_gamecap::policy::{self, Decision};
    if pellicle_gamecap::brand::flag("CAPTURE_DISABLE") {
        return Some(format!(
            "{}=1",
            pellicle_gamecap::brand::var("CAPTURE_DISABLE")
        ));
    }
    let who = policy::Who::current();
    match policy::decide(&who, &policy::Local::load(), policy::forced_by_env()) {
        Decision::Record => None,
        Decision::Skip(r) => Some(r),
    }
}

/// Whether capture is on in this process (decided once, lazily).
pub(crate) fn hooking() -> bool {
    match GATE.load(Ordering::Relaxed) {
        GATE_ON => true,
        GATE_OFF => false,
        _ => {
            let on = std::panic::catch_unwind(|| match skip_reason() {
                None => true,
                Some(r) => {
                    log(&format!("not capturing: {r}"));
                    false
                }
            })
            .unwrap_or(false);
            if on {
                log("capture allowed; waiting for the first swap");
            }
            GATE.store(if on { GATE_ON } else { GATE_OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// Capture gave up for good in this process (no usable GPU path).
pub(crate) fn give_up(why: &str) {
    log(&format!("capture off: {why}"));
    GATE.store(GATE_OFF, Ordering::Relaxed);
}

// ------------------------------------------------------------ real symbols

type DlsymFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;

static REAL_DLSYM: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// glibc's `dlsym` (2.34 moved it into libc; older ones keep the base version).
extern "C" fn real_dlsym_ptr() -> *mut c_void {
    let p = REAL_DLSYM.load(Ordering::Relaxed);
    if !p.is_null() {
        return p;
    }
    #[cfg(target_arch = "x86_64")]
    const BASE: &CStr = c"GLIBC_2.2.5";
    #[cfg(not(target_arch = "x86_64"))]
    const BASE: &CStr = c"GLIBC_2.0";
    for v in [c"GLIBC_2.34", BASE] {
        let p = unsafe { libc::dlvsym(libc::RTLD_NEXT, c"dlsym".as_ptr(), v.as_ptr()) };
        if !p.is_null() {
            REAL_DLSYM.store(p, Ordering::Relaxed);
            return p;
        }
    }
    null_mut()
}

fn real_dlsym(handle: *mut c_void, name: &CStr) -> *mut c_void {
    let p = real_dlsym_ptr();
    if p.is_null() {
        return null_mut();
    }
    unsafe { std::mem::transmute::<*mut c_void, DlsymFn>(p)(handle, name.as_ptr()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Lib {
    Glx,
    Egl,
}

impl Lib {
    fn sonames(self) -> &'static [&'static CStr] {
        match self {
            Lib::Glx => &[c"libGL.so.1", c"libGLX.so.0", c"libGL.so"],
            Lib::Egl => &[c"libEGL.so.1", c"libEGL.so"],
        }
    }
}

/// A function from the real GL/EGL libraries (never one of ours): the next
/// definition after this library, else from the library if it's loaded.
pub(crate) fn lookup(lib: Lib, name: &CStr) -> *mut c_void {
    let p = real_dlsym(libc::RTLD_NEXT, name);
    if !p.is_null() && !is_ours(p) {
        return p;
    }
    for so in lib.sonames() {
        let h = unsafe { libc::dlopen(so.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
        if h.is_null() {
            continue;
        }
        let p = real_dlsym(h, name);
        if !p.is_null() && !is_ours(p) {
            return p;
        }
    }
    null_mut()
}

/// The real function behind one of our hooks, remembered once seen.
pub(crate) struct Real {
    name: &'static CStr,
    lib: Lib,
    ptr: AtomicPtr<c_void>,
}

impl Real {
    pub(crate) const fn new(name: &'static CStr, lib: Lib) -> Self {
        Self {
            name,
            lib,
            ptr: AtomicPtr::new(null_mut()),
        }
    }

    fn remember(&self, p: *mut c_void) {
        if !p.is_null() && !is_ours(p) {
            self.ptr.store(p, Ordering::Relaxed);
        }
    }

    pub(crate) fn get(&self) -> *mut c_void {
        let p = self.ptr.load(Ordering::Relaxed);
        if !p.is_null() {
            return p;
        }
        self.remember(lookup(self.lib, self.name));
        self.ptr.load(Ordering::Relaxed)
    }
}

static GLX_SWAP: Real = Real::new(c"glXSwapBuffers", Lib::Glx);
static GLX_GPA: Real = Real::new(c"glXGetProcAddress", Lib::Glx);
static GLX_GPA_ARB: Real = Real::new(c"glXGetProcAddressARB", Lib::Glx);
static GLX_DESTROY: Real = Real::new(c"glXDestroyContext", Lib::Glx);
static EGL_SWAP: Real = Real::new(c"eglSwapBuffers", Lib::Egl);
static EGL_SWAP_KHR: Real = Real::new(c"eglSwapBuffersWithDamageKHR", Lib::Egl);
static EGL_SWAP_EXT: Real = Real::new(c"eglSwapBuffersWithDamageEXT", Lib::Egl);
static EGL_GPA: Real = Real::new(c"eglGetProcAddress", Lib::Egl);
static EGL_DESTROY: Real = Real::new(c"eglDestroyContext", Lib::Egl);

fn hooks() -> [(*mut c_void, &'static Real); 9] {
    [
        (glXSwapBuffers as *const () as *mut c_void, &GLX_SWAP),
        (glXGetProcAddress as *const () as *mut c_void, &GLX_GPA),
        (
            glXGetProcAddressARB as *const () as *mut c_void,
            &GLX_GPA_ARB,
        ),
        (glXDestroyContext as *const () as *mut c_void, &GLX_DESTROY),
        (eglSwapBuffers as *const () as *mut c_void, &EGL_SWAP),
        (
            eglSwapBuffersWithDamageKHR as *const () as *mut c_void,
            &EGL_SWAP_KHR,
        ),
        (
            eglSwapBuffersWithDamageEXT as *const () as *mut c_void,
            &EGL_SWAP_EXT,
        ),
        (eglGetProcAddress as *const () as *mut c_void, &EGL_GPA),
        (eglDestroyContext as *const () as *mut c_void, &EGL_DESTROY),
    ]
}

fn is_ours(p: *mut c_void) -> bool {
    hooks().iter().any(|(h, _)| *h == p)
}

/// Whether `p` lives in a GL/EGL front-end library (libGL, libGLX, libEGL),
/// not in a vendor driver such as `libEGL_nvidia.so.0`: glvnd looks those up
/// by the same names and must get the driver's own functions.
fn in_front_end(p: *mut c_void) -> bool {
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    if unsafe { libc::dladdr(p, &mut info) } == 0 || info.dli_fname.is_null() {
        return false;
    }
    let path = unsafe { CStr::from_ptr(info.dli_fname) }.to_bytes();
    let base = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    [&b"libGL.so"[..], b"libGLX.so", b"libEGL.so"]
        .iter()
        .any(|n| base.starts_with(n))
}

/// What to hand out for a looked-up symbol: our hook (remembering the real
/// one) when capture is on and it's one we hook, else the real one.
fn substitute(name: &CStr, real: *mut c_void) -> *mut c_void {
    if real.is_null() {
        return real;
    }
    let Some((ours, slot)) = hooks().into_iter().find(|(_, r)| r.name == name) else {
        return real;
    };
    if is_ours(real) {
        return real;
    }
    if !in_front_end(real) || !hooking() {
        return real;
    }
    slot.remember(real);
    ours
}

/// The GL function loader for an API (the real `GetProcAddress`).
pub(crate) fn gl_proc(lib: Lib, name: &CStr) -> *mut c_void {
    type Gpa = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    let gpa = match lib {
        Lib::Glx => {
            let p = GLX_GPA_ARB.get();
            if p.is_null() { GLX_GPA.get() } else { p }
        }
        Lib::Egl => EGL_GPA.get(),
    };
    if gpa.is_null() {
        return null_mut();
    }
    unsafe { std::mem::transmute::<*mut c_void, Gpa>(gpa)(name.as_ptr()) }
}

// ------------------------------------------------------------ dlsym

/// `dlsym` itself. glibc resolves `RTLD_NEXT` and `RTLD_DEFAULT` from its
/// caller's return address (the next object; the caller's own local scope),
/// so those jump straight to the real `dlsym` with the caller's frame
/// untouched. Lookups in a library handle (how GLFW, SDL and LWJGL find the
/// swap) go through `dlsym_impl`. `RTLD_DEFAULT` lookups of the hooked
/// names find this library's exports anyway.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(_handle: *mut c_void, _name: *const c_char) -> *mut c_void {
    std::arch::naked_asm!(
        "cmp rdi, -1",
        "je 2f",
        "test rdi, rdi",
        "jz 2f",
        "jmp {imp}",
        "2:",
        "push rdi",
        "push rsi",
        "sub rsp, 8",
        "call {real}",
        "add rsp, 8",
        "pop rsi",
        "pop rdi",
        "test rax, rax",
        "jz 3f",
        "jmp rax",
        "3:",
        "ret",
        imp = sym dlsym_impl,
        real = sym real_dlsym_ptr,
    )
}

#[cfg(target_arch = "x86")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(_handle: *mut c_void, _name: *const c_char) -> *mut c_void {
    std::arch::naked_asm!(
        "mov eax, dword ptr [esp + 4]",
        "cmp eax, -1",
        "je 2f",
        "test eax, eax",
        "jz 2f",
        "jmp {imp}",
        "2:",
        "sub esp, 12",
        "call {real}",
        "add esp, 12",
        "test eax, eax",
        "jz 3f",
        "jmp eax",
        "3:",
        "ret",
        imp = sym dlsym_impl,
        real = sym real_dlsym_ptr,
    )
}

extern "C" fn dlsym_impl(handle: *mut c_void, name: *const c_char) -> *mut c_void {
    let p = real_dlsym_ptr();
    if p.is_null() {
        return null_mut();
    }
    let r = unsafe { std::mem::transmute::<*mut c_void, DlsymFn>(p)(handle, name) };
    if r.is_null() || name.is_null() {
        return r;
    }
    let name = unsafe { CStr::from_ptr(name) };
    std::panic::catch_unwind(|| substitute(name, r)).unwrap_or(r)
}

// ------------------------------------------------------------ GetProcAddress

type Gpa = unsafe extern "C" fn(*const c_char) -> *mut c_void;

fn gpa_hook(real: &Real, name: *const c_char) -> *mut c_void {
    let f = real.get();
    if f.is_null() {
        return null_mut();
    }
    let r = unsafe { std::mem::transmute::<*mut c_void, Gpa>(f)(name) };
    if r.is_null() || name.is_null() {
        return r;
    }
    let name = unsafe { CStr::from_ptr(name) };
    std::panic::catch_unwind(|| substitute(name, r)).unwrap_or(r)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glXGetProcAddress(name: *const c_char) -> *mut c_void {
    gpa_hook(&GLX_GPA, name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glXGetProcAddressARB(name: *const c_char) -> *mut c_void {
    gpa_hook(&GLX_GPA_ARB, name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn eglGetProcAddress(name: *const c_char) -> *mut c_void {
    gpa_hook(&EGL_GPA, name)
}

// ------------------------------------------------------------ swaps

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glXSwapBuffers(dpy: *mut c_void, drawable: c_ulong) {
    if hooking() {
        guard("glXSwapBuffers", || capture::swap_glx(dpy, drawable));
    }
    let f = GLX_SWAP.get();
    if !f.is_null() {
        type F = unsafe extern "C" fn(*mut c_void, c_ulong);
        unsafe { std::mem::transmute::<*mut c_void, F>(f)(dpy, drawable) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn eglSwapBuffers(dpy: *mut c_void, surface: *mut c_void) -> c_uint {
    if hooking() {
        guard("eglSwapBuffers", || capture::swap_egl(dpy, surface));
    }
    let f = EGL_SWAP.get();
    if f.is_null() {
        return 0;
    }
    type F = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
    unsafe { std::mem::transmute::<*mut c_void, F>(f)(dpy, surface) }
}

unsafe fn swap_with_damage(
    real: &Real,
    dpy: *mut c_void,
    surface: *mut c_void,
    rects: *const c_int,
    n: c_int,
) -> c_uint {
    if hooking() {
        guard("eglSwapBuffersWithDamage", || {
            capture::swap_egl(dpy, surface)
        });
    }
    let f = real.get();
    if f.is_null() {
        return 0;
    }
    type F = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_int, c_int) -> c_uint;
    unsafe { std::mem::transmute::<*mut c_void, F>(f)(dpy, surface, rects, n) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn eglSwapBuffersWithDamageKHR(
    dpy: *mut c_void,
    surface: *mut c_void,
    rects: *const c_int,
    n: c_int,
) -> c_uint {
    unsafe { swap_with_damage(&EGL_SWAP_KHR, dpy, surface, rects, n) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn eglSwapBuffersWithDamageEXT(
    dpy: *mut c_void,
    surface: *mut c_void,
    rects: *const c_int,
    n: c_int,
) -> c_uint {
    unsafe { swap_with_damage(&EGL_SWAP_EXT, dpy, surface, rects, n) }
}

// ------------------------------------------------------------ context teardown

#[unsafe(no_mangle)]
pub unsafe extern "C" fn glXDestroyContext(dpy: *mut c_void, ctx: *mut c_void) {
    if GATE.load(Ordering::Relaxed) == GATE_ON {
        guard("glXDestroyContext", || {
            capture::context_destroyed(Lib::Glx, ctx as usize)
        });
    }
    let f = GLX_DESTROY.get();
    if !f.is_null() {
        type F = unsafe extern "C" fn(*mut c_void, *mut c_void);
        unsafe { std::mem::transmute::<*mut c_void, F>(f)(dpy, ctx) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn eglDestroyContext(dpy: *mut c_void, ctx: *mut c_void) -> c_uint {
    if GATE.load(Ordering::Relaxed) == GATE_ON {
        guard("eglDestroyContext", || {
            capture::context_destroyed(Lib::Egl, ctx as usize)
        });
    }
    let f = EGL_DESTROY.get();
    if f.is_null() {
        return 0;
    }
    type F = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
    unsafe { std::mem::transmute::<*mut c_void, F>(f)(dpy, ctx) }
}
