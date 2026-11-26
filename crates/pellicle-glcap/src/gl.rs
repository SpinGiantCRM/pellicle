//! The OpenGL half of capture, run in the game's context during its swap:
//! import a Vulkan-allocated image (`GL_EXT_memory_object_fd`), blit the back
//! buffer into it upside down (GL's origin is bottom-left), and hand it to
//! Vulkan with a semaphore (`GL_EXT_semaphore_fd`).
//!
//! Every piece of GL state touched is saved and restored, and nothing here
//! calls `glGetError` (it would eat the game's own errors): setup is checked
//! through framebuffer completeness instead.

use std::ffi::{CStr, c_char, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};

use crate::{Lib, gl_proc};

type E = u32; // GLenum
type U = u32; // GLuint
type I = i32; // GLint / GLsizei

const GL_TEXTURE_2D: E = 0x0DE1;
const GL_RGBA8: E = 0x8058;
const GL_READ_FRAMEBUFFER: E = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: E = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: E = 0x8CAA;
const GL_DRAW_FRAMEBUFFER_BINDING: E = 0x8CA6;
const GL_COLOR_ATTACHMENT0: E = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: E = 0x8CD5;
const GL_COLOR_BUFFER_BIT: E = 0x4000;
const GL_NEAREST: E = 0x2600;
const GL_SCISSOR_TEST: E = 0x0C11;
const GL_FRAMEBUFFER_SRGB: E = 0x8DB9;
const GL_READ_BUFFER: E = 0x0C02;
const GL_BACK: E = 0x0405;
const GL_TEXTURE_BINDING_2D: E = 0x8069;
const GL_SAMPLE_BUFFERS: E = 0x80A8;
const GL_VERSION: E = 0x1F02;
const GL_RENDERER: E = 0x1F01;
const GL_EXTENSIONS: E = 0x1F03;
const GL_NUM_EXTENSIONS: E = 0x821D;

const GL_TEXTURE_TILING_EXT: E = 0x9580;
const GL_DEDICATED_MEMORY_OBJECT_EXT: E = 0x9581;
const GL_OPTIMAL_TILING_EXT: I = 0x9584;
const GL_HANDLE_TYPE_OPAQUE_FD_EXT: E = 0x9586;
const GL_LAYOUT_TRANSFER_SRC_EXT: E = 0x9592;
const GL_NUM_DEVICE_UUIDS_EXT: E = 0x9596;
const GL_DEVICE_UUID_EXT: E = 0x9597;
const GL_DRIVER_UUID_EXT: E = 0x9598;

macro_rules! gl_fns {
    ($( $field:ident : $name:literal fn($($arg:ty),*) $(-> $ret:ty)? ;)*) => {
        /// GL entry points (context-independent dispatch stubs).
        #[allow(non_snake_case)]
        pub struct Fns {
            $( $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?, )*
        }

        impl Fns {
            /// Load from the real `GetProcAddress` of `lib`; `None` when
            /// any entry point is missing.
            pub fn load(lib: Lib) -> Option<Self> {
                Some(Self {
                    $( $field: {
                        let p = gl_proc(lib, $name);
                        if p.is_null() {
                            crate::log(&format!("GL lacks {}", $name.to_string_lossy()));
                            return None;
                        }
                        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                    }, )*
                })
            }
        }
    };
}

gl_fns! {
    get_integerv: c"glGetIntegerv" fn(E, *mut I);
    get_string: c"glGetString" fn(E) -> *const c_char;
    get_stringi: c"glGetStringi" fn(E, U) -> *const c_char;
    is_enabled: c"glIsEnabled" fn(E) -> u8;
    enable: c"glEnable" fn(E);
    disable: c"glDisable" fn(E);
    read_buffer: c"glReadBuffer" fn(E);
    flush: c"glFlush" fn();
    bind_texture: c"glBindTexture" fn(E, U);
    gen_textures: c"glGenTextures" fn(I, *mut U);
    delete_textures: c"glDeleteTextures" fn(I, *const U);
    tex_parameteri: c"glTexParameteri" fn(E, E, I);
    gen_framebuffers: c"glGenFramebuffers" fn(I, *mut U);
    delete_framebuffers: c"glDeleteFramebuffers" fn(I, *const U);
    bind_framebuffer: c"glBindFramebuffer" fn(E, U);
    framebuffer_texture_2d: c"glFramebufferTexture2D" fn(E, E, E, U, I);
    check_framebuffer_status: c"glCheckFramebufferStatus" fn(E) -> E;
    blit_framebuffer: c"glBlitFramebuffer" fn(I, I, I, I, I, I, I, I, E, E);
    get_unsigned_bytev: c"glGetUnsignedBytevEXT" fn(E, *mut u8);
    get_unsigned_bytei_v: c"glGetUnsignedBytei_vEXT" fn(E, U, *mut u8);
    create_memory_objects: c"glCreateMemoryObjectsEXT" fn(I, *mut U);
    delete_memory_objects: c"glDeleteMemoryObjectsEXT" fn(I, *const U);
    memory_object_parameteriv: c"glMemoryObjectParameterivEXT" fn(U, E, *const I);
    import_memory_fd: c"glImportMemoryFdEXT" fn(U, u64, E, I);
    tex_storage_mem_2d: c"glTexStorageMem2DEXT" fn(E, I, E, I, I, U, u64);
    gen_semaphores: c"glGenSemaphoresEXT" fn(I, *mut U);
    delete_semaphores: c"glDeleteSemaphoresEXT" fn(I, *const U);
    is_semaphore: c"glIsSemaphoreEXT" fn(U) -> u8;
    import_semaphore_fd: c"glImportSemaphoreFdEXT" fn(U, E, I);
    signal_semaphore: c"glSignalSemaphoreEXT" fn(U, U, *const U, U, *const U, *const E);
    wait_semaphore: c"glWaitSemaphoreEXT" fn(U, U, *const U, U, *const U, *const E);
}

const NEEDED: [&str; 4] = [
    "GL_EXT_memory_object",
    "GL_EXT_memory_object_fd",
    "GL_EXT_semaphore",
    "GL_EXT_semaphore_fd",
];

/// What the current context can do for capture.
pub struct Info {
    pub gles: bool,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

impl Fns {
    fn int(&self, e: E) -> I {
        let mut v = 0;
        unsafe { (self.get_integerv)(e, &mut v) };
        v
    }

    /// Check the current context (version 3.0+, the interop extensions) and
    /// read its GPU's UUIDs. `Err` says why capture can't run in it.
    pub fn probe(&self) -> Result<Info, String> {
        let version = unsafe { (self.get_string)(GL_VERSION) };
        if version.is_null() {
            return Err("no current GL context".into());
        }
        let version = unsafe { CStr::from_ptr(version) }.to_string_lossy();
        let (gles, rest) = match version.strip_prefix("OpenGL ES ") {
            Some(r) => (true, r.to_string()),
            None => (false, version.to_string()),
        };
        let major: u32 = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|m| m.parse().ok())
            .unwrap_or(0);
        if major < 3 {
            return Err(format!("GL {version} is older than 3.0"));
        }
        let n = self.int(GL_NUM_EXTENSIONS).max(0) as u32;
        let exts: Vec<String> = (0..n)
            .filter_map(|i| {
                let p = unsafe { (self.get_stringi)(GL_EXTENSIONS, i) };
                (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
            })
            .collect();
        if let Some(missing) = NEEDED.iter().find(|e| !exts.iter().any(|x| x == *e)) {
            let renderer = unsafe { (self.get_string)(GL_RENDERER) };
            let renderer = if renderer.is_null() {
                "GL".into()
            } else {
                unsafe { CStr::from_ptr(renderer) }.to_string_lossy()
            };
            return Err(format!("{renderer} ({version}) lacks {missing}"));
        }
        if self.int(GL_NUM_DEVICE_UUIDS_EXT) < 1 {
            return Err("GL reports no device UUID".into());
        }
        let mut device_uuid = [0u8; 16];
        let mut driver_uuid = [0u8; 16];
        unsafe {
            (self.get_unsigned_bytei_v)(GL_DEVICE_UUID_EXT, 0, device_uuid.as_mut_ptr());
            (self.get_unsigned_bytev)(GL_DRIVER_UUID_EXT, driver_uuid.as_mut_ptr());
        }
        Ok(Info {
            gles,
            device_uuid,
            driver_uuid,
        })
    }

    /// Whether the default framebuffer is multisampled (blits from it can't
    /// flip, so capture skips those windows for now).
    pub fn default_multisampled(&self) -> bool {
        let draw = self.int(GL_DRAW_FRAMEBUFFER_BINDING) as U;
        unsafe { (self.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0) };
        let ms = self.int(GL_SAMPLE_BUFFERS) > 0;
        unsafe { (self.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, draw) };
        ms
    }
}

/// The GL objects for one captured window.
pub struct Target {
    memory: U,
    texture: U,
    fbo: U,
    /// Signalled by GL after the blit; Vulkan waits on it.
    to_vk: U,
    /// Signalled by Vulkan after its copy; GL waits on it before writing again.
    from_vk: U,
    /// `from_vk` has a signal GL hasn't waited for yet.
    pub from_vk_pending: bool,
    width: I,
    height: I,
    gles: bool,
}

/// Fds for [`Target::import`], each consumed by GL.
pub struct Handles {
    pub memory: OwnedFd,
    pub memory_size: u64,
    pub to_vk: OwnedFd,
    pub from_vk: OwnedFd,
}

impl Target {
    /// Import the staging image and semaphores into the current context.
    pub fn import(
        f: &Fns,
        h: Handles,
        width: u32,
        height: u32,
        gles: bool,
    ) -> Result<Self, String> {
        let mut t = Self {
            memory: 0,
            texture: 0,
            fbo: 0,
            to_vk: 0,
            from_vk: 0,
            from_vk_pending: false,
            width: width as I,
            height: height as I,
            gles,
        };
        unsafe {
            (f.create_memory_objects)(1, &mut t.memory);
            let dedicated: I = 1;
            (f.memory_object_parameteriv)(t.memory, GL_DEDICATED_MEMORY_OBJECT_EXT, &dedicated);
            (f.import_memory_fd)(
                t.memory,
                h.memory_size,
                GL_HANDLE_TYPE_OPAQUE_FD_EXT,
                h.memory.into_raw_fd(),
            );
            let old_tex = f.int(GL_TEXTURE_BINDING_2D) as U;
            (f.gen_textures)(1, &mut t.texture);
            (f.bind_texture)(GL_TEXTURE_2D, t.texture);
            (f.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_TILING_EXT, GL_OPTIMAL_TILING_EXT);
            (f.tex_storage_mem_2d)(GL_TEXTURE_2D, 1, GL_RGBA8, t.width, t.height, t.memory, 0);
            (f.bind_texture)(GL_TEXTURE_2D, old_tex);

            let old_draw = f.int(GL_DRAW_FRAMEBUFFER_BINDING) as U;
            (f.gen_framebuffers)(1, &mut t.fbo);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, t.fbo);
            (f.framebuffer_texture_2d)(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                t.texture,
                0,
            );
            let status = (f.check_framebuffer_status)(GL_DRAW_FRAMEBUFFER);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, old_draw);

            (f.gen_semaphores)(1, &mut t.to_vk);
            (f.import_semaphore_fd)(t.to_vk, GL_HANDLE_TYPE_OPAQUE_FD_EXT, h.to_vk.into_raw_fd());
            (f.gen_semaphores)(1, &mut t.from_vk);
            (f.import_semaphore_fd)(
                t.from_vk,
                GL_HANDLE_TYPE_OPAQUE_FD_EXT,
                h.from_vk.into_raw_fd(),
            );
            if status != GL_FRAMEBUFFER_COMPLETE {
                t.delete(f);
                return Err(format!("imported image unusable (status {status:#x})"));
            }
            if (f.is_semaphore)(t.to_vk) == 0 || (f.is_semaphore)(t.from_vk) == 0 {
                t.delete(f);
                return Err("semaphore import failed".into());
            }
        }
        Ok(t)
    }

    /// Delete the GL objects (the context must be current).
    pub fn delete(&mut self, f: &Fns) {
        unsafe {
            if self.fbo != 0 {
                (f.delete_framebuffers)(1, &self.fbo);
            }
            if self.texture != 0 {
                (f.delete_textures)(1, &self.texture);
            }
            if self.memory != 0 {
                (f.delete_memory_objects)(1, &self.memory);
            }
            for s in [self.to_vk, self.from_vk] {
                if s != 0 {
                    (f.delete_semaphores)(1, &s);
                }
            }
        }
        *self = Self {
            memory: 0,
            texture: 0,
            fbo: 0,
            to_vk: 0,
            from_vk: 0,
            from_vk_pending: false,
            ..*self
        };
    }

    /// Copy the back buffer into the image, flipped, and signal Vulkan. The
    /// GL state touched is restored; the work is flushed so Vulkan's wait
    /// finds the signal submitted.
    pub fn capture(&mut self, f: &Fns) {
        let layout = [GL_LAYOUT_TRANSFER_SRC_EXT];
        unsafe {
            let read_fb = f.int(GL_READ_FRAMEBUFFER_BINDING) as U;
            let draw_fb = f.int(GL_DRAW_FRAMEBUFFER_BINDING) as U;
            let scissor = (f.is_enabled)(GL_SCISSOR_TEST) != 0;
            // GL_FRAMEBUFFER_SRGB would linearise an sRGB back buffer on the
            // way into our UNORM image. (Desktop GL only.)
            let srgb = !self.gles && (f.is_enabled)(GL_FRAMEBUFFER_SRGB) != 0;
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            let read_buf = f.int(GL_READ_BUFFER) as E;

            if self.from_vk_pending {
                (f.wait_semaphore)(
                    self.from_vk,
                    0,
                    std::ptr::null(),
                    1,
                    &self.texture,
                    layout.as_ptr(),
                );
                self.from_vk_pending = false;
            }
            if read_buf != GL_BACK {
                (f.read_buffer)(GL_BACK);
            }
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, self.fbo);
            if scissor {
                (f.disable)(GL_SCISSOR_TEST);
            }
            if srgb {
                (f.disable)(GL_FRAMEBUFFER_SRGB);
            }
            let (w, h) = (self.width, self.height);
            (f.blit_framebuffer)(0, 0, w, h, 0, h, w, 0, GL_COLOR_BUFFER_BIT, GL_NEAREST);
            (f.signal_semaphore)(
                self.to_vk,
                0,
                std::ptr::null(),
                1,
                &self.texture,
                layout.as_ptr(),
            );
            if srgb {
                (f.enable)(GL_FRAMEBUFFER_SRGB);
            }
            if scissor {
                (f.enable)(GL_SCISSOR_TEST);
            }
            if read_buf != GL_BACK {
                (f.read_buffer)(read_buf);
            }
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, read_fb);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, draw_fb);
            (f.flush)();
        }
    }
}
