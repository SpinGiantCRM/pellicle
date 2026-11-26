//! Headless EGL on a chosen GPU: DMA-BUF modifier queries, DMA-BUF -> EGLImage
//! import and (for the conversion stage) a surfaceless GLES context.
//!
//! libEGL and each device's display are loaded once and kept for the life of
//! the process: NVIDIA's EGL doesn't survive being unloaded and reloaded.

use std::ffi::{CStr, c_void};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;

type EGLDisplay = *mut c_void;
type EGLDevice = *mut c_void;
type EGLContext = *mut c_void;
type EGLImage = *mut c_void;
type EGLBoolean = u32;
type EGLint = i32;
type EGLAttrib = isize;

const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
const EGL_EXTENSIONS: EGLint = 0x3055;
const EGL_VENDOR: EGLint = 0x3053;
const EGL_NONE: EGLAttrib = 0x3038;
const EGL_WIDTH: EGLAttrib = 0x3057;
const EGL_HEIGHT: EGLAttrib = 0x3056;
const EGL_DRM_DEVICE_FILE_EXT: EGLint = 0x3233;
const EGL_DRM_RENDER_NODE_FILE_EXT: EGLint = 0x3377;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_CONTEXT_MAJOR_VERSION: EGLint = 0x3098;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: EGLAttrib = 0x3271;
const PLANE_FD: [EGLAttrib; 4] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_OFFSET: [EGLAttrib; 4] = [0x3273, 0x3276, 0x3279, 0x3441];
const PLANE_PITCH: [EGLAttrib; 4] = [0x3274, 0x3277, 0x327A, 0x3442];
const PLANE_MOD_LO: [EGLAttrib; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MOD_HI: [EGLAttrib; 4] = [0x3444, 0x3446, 0x3448, 0x344A];

pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241; // AR24
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // XR24
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub struct Plane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
}

type QueryDevices = unsafe extern "C" fn(EGLint, *mut EGLDevice, *mut EGLint) -> EGLBoolean;
type QueryDeviceString = unsafe extern "C" fn(EGLDevice, EGLint) -> *const i8;
type QueryModifiers = unsafe extern "C" fn(
    EGLDisplay,
    EGLint,
    EGLint,
    *mut u64,
    *mut EGLBoolean,
    *mut EGLint,
) -> EGLBoolean;

/// libEGL entry points (shared by every display).
struct Lib {
    _lib: Library,
    get_proc: unsafe extern "C" fn(*const i8) -> *mut c_void,
    query_devices: unsafe extern "C" fn(EGLint, *mut EGLDevice, *mut EGLint) -> EGLBoolean,
    query_device_string: unsafe extern "C" fn(EGLDevice, EGLint) -> *const i8,
    get_platform_display: unsafe extern "C" fn(u32, *mut c_void, *const EGLAttrib) -> EGLDisplay,
    initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
    query_string: unsafe extern "C" fn(EGLDisplay, EGLint) -> *const i8,
    create_image: unsafe extern "C" fn(
        EGLDisplay,
        *mut c_void,
        u32,
        *mut c_void,
        *const EGLAttrib,
    ) -> EGLImage,
    destroy_image: unsafe extern "C" fn(EGLDisplay, EGLImage) -> EGLBoolean,
    query_modifiers: QueryModifiers,
    get_error: unsafe extern "C" fn() -> EGLint,
    bind_api: unsafe extern "C" fn(u32) -> EGLBoolean,
    create_context:
        unsafe extern "C" fn(EGLDisplay, *mut c_void, EGLContext, *const EGLint) -> EGLContext,
    make_current:
        unsafe extern "C" fn(EGLDisplay, *mut c_void, *mut c_void, EGLContext) -> EGLBoolean,
}

// SAFETY: function pointers into a library that is never unloaded.
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

static LIB: OnceLock<std::result::Result<Lib, String>> = OnceLock::new();

fn lib() -> Result<&'static Lib> {
    LIB.get_or_init(|| Lib::load().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

impl Lib {
    fn load() -> Result<Self> {
        unsafe {
            let lib = Library::new("libEGL.so.1")?;
            let get_proc: unsafe extern "C" fn(*const i8) -> *mut c_void =
                *lib.get(b"eglGetProcAddress\0")?;
            let proc_ = |n: &CStr| {
                let p = get_proc(n.as_ptr());
                if p.is_null() {
                    Err(anyhow!("missing {n:?}"))
                } else {
                    Ok(p)
                }
            };
            Ok(Self {
                query_devices: std::mem::transmute::<*mut c_void, QueryDevices>(proc_(
                    c"eglQueryDevicesEXT",
                )?),
                query_device_string: std::mem::transmute::<*mut c_void, QueryDeviceString>(proc_(
                    c"eglQueryDeviceStringEXT",
                )?),
                query_modifiers: std::mem::transmute::<*mut c_void, QueryModifiers>(proc_(
                    c"eglQueryDmaBufModifiersEXT",
                )?),
                get_platform_display: *lib.get(b"eglGetPlatformDisplay\0")?,
                initialize: *lib.get(b"eglInitialize\0")?,
                query_string: *lib.get(b"eglQueryString\0")?,
                create_image: *lib.get(b"eglCreateImage\0")?,
                destroy_image: *lib.get(b"eglDestroyImage\0")?,
                get_error: *lib.get(b"eglGetError\0")?,
                bind_api: *lib.get(b"eglBindAPI\0")?,
                create_context: *lib.get(b"eglCreateContext\0")?,
                make_current: *lib.get(b"eglMakeCurrent\0")?,
                get_proc,
                _lib: lib,
            })
        }
    }
}

/// One GPU's EGL display.
pub struct Egl {
    lib: &'static Lib,
    pub display: EGLDisplay,
    /// The device's render node (e.g. `/dev/dri/renderD129`), when EGL reports it.
    pub node: Option<String>,
    pub vendor: String,
    context: Mutex<Option<usize>>,
}

// SAFETY: the display is process-global EGL state; images and the context are
// used from the capture thread one session at a time.
unsafe impl Send for Egl {}
unsafe impl Sync for Egl {}

static DISPLAYS: Mutex<Option<Vec<&'static Egl>>> = Mutex::new(None);

fn displays() -> Result<Vec<&'static Egl>> {
    let mut g = DISPLAYS.lock().expect("egl displays");
    if let Some(v) = g.as_ref() {
        return Ok(v.clone());
    }
    let lib = lib()?;
    let mut found = Vec::new();
    unsafe {
        let mut devs = [std::ptr::null_mut(); 16];
        let mut n = 0;
        if (lib.query_devices)(16, devs.as_mut_ptr(), &mut n) == 0 || n == 0 {
            bail!("no EGL devices");
        }
        for d in &devs[..n as usize] {
            let s = |name| {
                let p = (lib.query_device_string)(*d, name);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            };
            let node = s(EGL_DRM_RENDER_NODE_FILE_EXT).or_else(|| s(EGL_DRM_DEVICE_FILE_EXT));
            let dpy = (lib.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, *d, [EGL_NONE].as_ptr());
            if dpy.is_null() {
                continue;
            }
            let (mut ma, mut mi) = (0, 0);
            if (lib.initialize)(dpy, &mut ma, &mut mi) == 0 {
                continue;
            }
            let ext = CStr::from_ptr((lib.query_string)(dpy, EGL_EXTENSIONS)).to_string_lossy();
            if !ext.contains("EGL_EXT_image_dma_buf_import_modifiers") {
                continue;
            }
            let vendor = CStr::from_ptr((lib.query_string)(dpy, EGL_VENDOR))
                .to_string_lossy()
                .into_owned();
            // Software devices (llvmpipe) have no DRM node; skip them.
            if node.is_none() && !vendor.contains("NVIDIA") {
                continue;
            }
            found.push(&*Box::leak(Box::new(Egl {
                lib,
                display: dpy,
                node,
                vendor,
                context: Mutex::new(None),
            })));
        }
    }
    *g = Some(found.clone());
    Ok(found)
}

impl Egl {
    /// The NVIDIA GPU's display (for the CUDA/NVENC path).
    pub fn nvidia() -> Result<&'static Egl> {
        displays()?
            .into_iter()
            .find(|e| e.vendor.contains("NVIDIA"))
            .context("no NVIDIA EGL device")
    }

    /// The display for a render node such as `/dev/dri/renderD129`.
    pub fn for_node(node: &str) -> Result<&'static Egl> {
        let want = std::fs::canonicalize(node).unwrap_or_else(|_| node.into());
        displays()?
            .into_iter()
            .find(|e| {
                e.node
                    .as_deref()
                    .is_some_and(|n| std::fs::canonicalize(n).unwrap_or_else(|_| n.into()) == want)
            })
            .with_context(|| format!("no EGL device for {node}"))
    }

    /// Modifiers this device can import for `fourcc` (excluding external-only ones).
    pub fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        unsafe {
            let mut n = 0;
            if (self.lib.query_modifiers)(
                self.display,
                fourcc as i32,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut n,
            ) == 0
            {
                return vec![];
            }
            let mut mods = vec![0u64; n as usize];
            let mut ext = vec![0u32; n as usize];
            (self.lib.query_modifiers)(
                self.display,
                fourcc as i32,
                n,
                mods.as_mut_ptr(),
                ext.as_mut_ptr(),
                &mut n,
            );
            mods.into_iter()
                .zip(ext)
                .filter(|(_, e)| *e == 0)
                .map(|(m, _)| m)
                .collect()
        }
    }

    pub fn import(
        &self,
        w: u32,
        h: u32,
        fourcc: u32,
        modifier: u64,
        planes: &[Plane],
    ) -> Result<*mut c_void> {
        let mut a: Vec<EGLAttrib> = vec![
            EGL_WIDTH,
            w as _,
            EGL_HEIGHT,
            h as _,
            EGL_LINUX_DRM_FOURCC_EXT,
            fourcc as _,
        ];
        for (i, p) in planes.iter().enumerate().take(4) {
            a.extend([
                PLANE_FD[i],
                p.fd as _,
                PLANE_OFFSET[i],
                p.offset as _,
                PLANE_PITCH[i],
                p.stride as _,
            ]);
            if modifier != DRM_FORMAT_MOD_INVALID {
                a.extend([
                    PLANE_MOD_LO[i],
                    (modifier & 0xffff_ffff) as _,
                    PLANE_MOD_HI[i],
                    (modifier >> 32) as _,
                ]);
            }
        }
        a.push(EGL_NONE);
        let img = unsafe {
            (self.lib.create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                a.as_ptr(),
            )
        };
        if img.is_null() {
            let e = unsafe { (self.lib.get_error)() };
            return Err(anyhow!("eglCreateImage failed: 0x{e:x}")).context("DMA-BUF import");
        }
        Ok(img)
    }

    pub fn destroy(&self, img: *mut c_void) {
        unsafe { (self.lib.destroy_image)(self.display, img) };
    }

    /// A GL/EGL entry point by name.
    /// A sync file that signals when the GL work submitted so far is done
    /// (flushes it). `None` without `EGL_ANDROID_native_fence_sync`.
    pub fn native_fence(&self) -> Option<std::os::fd::OwnedFd> {
        type CreateSync = unsafe extern "C" fn(EGLDisplay, u32, *const EGLint) -> *mut c_void;
        type DupFence = unsafe extern "C" fn(EGLDisplay, *mut c_void) -> EGLint;
        type DestroySync = unsafe extern "C" fn(EGLDisplay, *mut c_void) -> EGLBoolean;
        type Flush = unsafe extern "C" fn();
        const EGL_SYNC_NATIVE_FENCE_ANDROID: u32 = 0x3144;
        const EGL_SYNC_NATIVE_FENCE_FD_ANDROID: EGLint = 0x3145;
        const EGL_NO_NATIVE_FENCE_FD_ANDROID: EGLint = -1;
        const EGL_NONE: EGLint = 0x3038;
        const EGL_EXTENSIONS: EGLint = 0x3055;
        let exts = unsafe { (self.lib.query_string)(self.display, EGL_EXTENSIONS) };
        if exts.is_null()
            || !unsafe { CStr::from_ptr(exts) }
                .to_string_lossy()
                .split(' ')
                .any(|e| e == "EGL_ANDROID_native_fence_sync")
        {
            return None;
        }
        let f = |n: &CStr| {
            let p = self.proc_address(n);
            (!p.is_null()).then_some(p)
        };
        let (create, dup, destroy, flush) = (
            f(c"eglCreateSyncKHR")?,
            f(c"eglDupNativeFenceFDANDROID")?,
            f(c"eglDestroySyncKHR")?,
            f(c"glFlush")?,
        );
        unsafe {
            let create: CreateSync = std::mem::transmute(create);
            let dup: DupFence = std::mem::transmute(dup);
            let destroy: DestroySync = std::mem::transmute(destroy);
            let flush: Flush = std::mem::transmute(flush);
            let attrs = [
                EGL_SYNC_NATIVE_FENCE_FD_ANDROID,
                EGL_NO_NATIVE_FENCE_FD_ANDROID,
                EGL_NONE,
            ];
            let sync = create(self.display, EGL_SYNC_NATIVE_FENCE_ANDROID, attrs.as_ptr());
            if sync.is_null() {
                return None;
            }
            // The fence fd exists once the work is flushed.
            flush();
            let fd = dup(self.display, sync);
            destroy(self.display, sync);
            (fd >= 0).then(|| std::os::fd::FromRawFd::from_raw_fd(fd))
        }
    }

    pub fn proc_address(&self, name: &CStr) -> *mut c_void {
        unsafe { (self.lib.get_proc)(name.as_ptr()) }
    }

    /// Make this device's surfaceless GLES 3 context current on the calling
    /// thread (created on first use).
    pub fn make_current(&self) -> Result<()> {
        let mut g = self.context.lock().expect("egl context");
        unsafe {
            if g.is_none() {
                if (self.lib.bind_api)(EGL_OPENGL_ES_API) == 0 {
                    bail!("eglBindAPI failed");
                }
                let attrs = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE as EGLint];
                let ctx = (self.lib.create_context)(
                    self.display,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    attrs.as_ptr(),
                );
                if ctx.is_null() {
                    bail!("eglCreateContext failed: 0x{:x}", (self.lib.get_error)());
                }
                *g = Some(ctx as usize);
            }
            let ctx = g.expect("context") as EGLContext;
            if (self.lib.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                ctx,
            ) == 0
            {
                bail!("eglMakeCurrent failed: 0x{:x}", (self.lib.get_error)());
            }
        }
        Ok(())
    }

    /// Release the context from the calling thread.
    pub fn release_current(&self) {
        unsafe {
            (self.lib.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }
}
