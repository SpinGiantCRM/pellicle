//! Test app for the OpenGL shim: an X11 window cleared to four colours (top
//! left red, top right green, bottom left blue, bottom right white), so a
//! capture shows whether red and blue or top and bottom got swapped.
//!
//! Like GLFW, SDL and LWJGL it `dlopen`s libGL/libEGL and finds the swap with
//! `dlsym(handle, ..)` (or with `glXGetProcAddressARB` for `glx-gpa`); the
//! scissor test is left on at swap time, so a capture that doesn't restore GL
//! state shows it.
//!
//! ```text
//! gl_quadrants [glx|glx-gpa|glx-core|egl] [seconds]
//! ```
//! Needs an X server (run it under headless gamescope or Xvfb).

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::time::{Duration, Instant};

const W: c_uint = 640;
const H: c_uint = 360;

fn open(name: &CStr) -> *mut c_void {
    let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    assert!(!h.is_null(), "dlopen {name:?}");
    h
}

macro_rules! sym {
    ($h:expr, $name:literal, $t:ty) => {{
        let p = unsafe { libc::dlsym($h, $name.as_ptr()) };
        assert!(!p.is_null(), "dlsym {:?}", $name);
        unsafe { std::mem::transmute::<*mut c_void, $t>(p) }
    }};
}

#[repr(C)]
struct XVisualInfo {
    visual: *mut c_void,
    visualid: c_ulong,
    screen: c_int,
    depth: c_int,
    class: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    colormap_size: c_int,
    bits_per_rgb: c_int,
}

#[repr(C)]
#[derive(Default)]
struct XSetWindowAttributes {
    background_pixmap: c_ulong,
    background_pixel: c_ulong,
    border_pixmap: c_ulong,
    border_pixel: c_ulong,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    backing_planes: c_ulong,
    backing_pixel: c_ulong,
    save_under: c_int,
    event_mask: c_long,
    do_not_propagate_mask: c_long,
    override_redirect: c_int,
    colormap: c_ulong,
    cursor: c_ulong,
}

macro_rules! gl_fns {
    ($( $field:ident : $name:literal fn($($arg:ty),*) $(-> $ret:ty)? ;)*) => {
        struct Gl {
            $( $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?, )*
        }

        impl Gl {
            fn load(gpa: impl Fn(&CStr) -> *mut c_void) -> Self {
                Self {
                    $( $field: {
                        let p = gpa($name);
                        assert!(!p.is_null(), "GL {:?}", $name);
                        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                    }, )*
                }
            }
        }
    };
}

gl_fns! {
    enable: c"glEnable" fn(c_uint);
    disable: c"glDisable" fn(c_uint);
    is_enabled: c"glIsEnabled" fn(c_uint) -> u8;
    scissor: c"glScissor" fn(c_int, c_int, c_int, c_int);
    clear_color: c"glClearColor" fn(f32, f32, f32, f32);
    clear: c"glClear" fn(c_uint);
    viewport: c"glViewport" fn(c_int, c_int, c_int, c_int);
    get_string: c"glGetString" fn(c_uint) -> *const c_char;
    get_integerv: c"glGetIntegerv" fn(c_uint, *mut c_int);
    get_error: c"glGetError" fn() -> c_uint;
    gen_framebuffers: c"glGenFramebuffers" fn(c_int, *mut c_uint);
    bind_framebuffer: c"glBindFramebuffer" fn(c_uint, c_uint);
    gen_textures: c"glGenTextures" fn(c_int, *mut c_uint);
    bind_texture: c"glBindTexture" fn(c_uint, c_uint);
    read_buffer: c"glReadBuffer" fn(c_uint);
}

const GL_SCISSOR_TEST: c_uint = 0x0C11;
const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
const GL_FRAMEBUFFER_SRGB: c_uint = 0x8DB9;
const GL_READ_FRAMEBUFFER: c_uint = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: c_uint = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: c_uint = 0x8CAA;
const GL_DRAW_FRAMEBUFFER_BINDING: c_uint = 0x8CA6;
const GL_SCISSOR_BOX: c_uint = 0x0C10;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE_BINDING_2D: c_uint = 0x8069;
const GL_READ_BUFFER: c_uint = 0x0C02;
const GL_FRONT: c_uint = 0x0404;

/// GL state a game might have at swap time; the capture must leave it as is.
#[derive(Debug, PartialEq)]
struct State {
    read_fb: c_int,
    draw_fb: c_int,
    scissor: bool,
    scissor_box: [c_int; 4],
    srgb: bool,
    texture: c_int,
    default_read_buffer: c_int,
}

impl Gl {
    fn int(&self, e: c_uint) -> c_int {
        let mut v = 0;
        unsafe { (self.get_integerv)(e, &mut v) };
        v
    }

    /// Four quadrants, as the viewer sees them.
    fn draw(&self, w: c_int, h: c_int) {
        let (hw, hh) = (w / 2, h / 2);
        // GL's y runs bottom-up.
        let quads = [
            (0, hh, [1.0, 0.0, 0.0]),  // top left: red
            (hw, hh, [0.0, 1.0, 0.0]), // top right: green
            (0, 0, [0.0, 0.0, 1.0]),   // bottom left: blue
            (hw, 0, [1.0, 1.0, 1.0]),  // bottom right: white
        ];
        unsafe {
            (self.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            (self.disable)(GL_FRAMEBUFFER_SRGB);
            (self.viewport)(0, 0, w, h);
            (self.enable)(GL_SCISSOR_TEST);
            for (x, y, c) in quads {
                (self.scissor)(x, y, w - hw, h - hh);
                (self.clear_color)(c[0], c[1], c[2], 1.0);
                (self.clear)(GL_COLOR_BUFFER_BIT);
            }
        }
    }

    /// Leave unusual state behind for the swap: a small scissor box, sRGB
    /// writes on, the front buffer as the default framebuffer's read buffer,
    /// another framebuffer bound for reading, a texture bound.
    fn dirty(&self, fbo: c_uint, tex: c_uint) -> State {
        unsafe {
            (self.scissor)(0, 0, 8, 8);
            (self.enable)(GL_FRAMEBUFFER_SRGB);
            (self.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            (self.read_buffer)(GL_FRONT);
            (self.bind_framebuffer)(GL_READ_FRAMEBUFFER, fbo);
            (self.bind_texture)(GL_TEXTURE_2D, tex);
        }
        self.state()
    }

    fn state(&self) -> State {
        let mut scissor_box = [0; 4];
        unsafe { (self.get_integerv)(GL_SCISSOR_BOX, scissor_box.as_mut_ptr()) };
        let read_fb = self.int(GL_READ_FRAMEBUFFER_BINDING);
        unsafe { (self.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0) };
        let default_read_buffer = self.int(GL_READ_BUFFER);
        unsafe { (self.bind_framebuffer)(GL_READ_FRAMEBUFFER, read_fb as c_uint) };
        State {
            read_fb,
            draw_fb: self.int(GL_DRAW_FRAMEBUFFER_BINDING),
            scissor: unsafe { (self.is_enabled)(GL_SCISSOR_TEST) } != 0,
            scissor_box,
            srgb: unsafe { (self.is_enabled)(GL_FRAMEBUFFER_SRGB) } != 0,
            texture: self.int(GL_TEXTURE_BINDING_2D),
            default_read_buffer,
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "glx".into());
    let secs: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10.0);

    let x11 = open(c"libX11.so.6");
    let x_open = sym!(
        x11,
        c"XOpenDisplay",
        unsafe extern "C" fn(*const c_char) -> *mut c_void
    );
    let x_default_screen = sym!(
        x11,
        c"XDefaultScreen",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let x_root = sym!(
        x11,
        c"XRootWindow",
        unsafe extern "C" fn(*mut c_void, c_int) -> c_ulong
    );
    let x_default_visual = sym!(
        x11,
        c"XDefaultVisual",
        unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void
    );
    let x_visual_id = sym!(
        x11,
        c"XVisualIDFromVisual",
        unsafe extern "C" fn(*mut c_void) -> c_ulong
    );
    let x_create_colormap = sym!(
        x11,
        c"XCreateColormap",
        unsafe extern "C" fn(*mut c_void, c_ulong, *mut c_void, c_int) -> c_ulong
    );
    let x_create_window = sym!(
        x11,
        c"XCreateWindow",
        unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_int,
            c_uint,
            *mut c_void,
            c_ulong,
            *mut XSetWindowAttributes,
        ) -> c_ulong
    );
    let x_create_simple_window = sym!(
        x11,
        c"XCreateSimpleWindow",
        unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_ulong,
            c_ulong,
        ) -> c_ulong
    );
    let x_map = sym!(
        x11,
        c"XMapWindow",
        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
    );
    let x_sync = sym!(
        x11,
        c"XSync",
        unsafe extern "C" fn(*mut c_void, c_int) -> c_int
    );
    let x_geometry = sym!(
        x11,
        c"XGetGeometry",
        unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_int,
            *mut c_uint,
            *mut c_uint,
            *mut c_uint,
            *mut c_uint,
        ) -> c_int
    );

    let dpy = unsafe { x_open(std::ptr::null()) };
    assert!(!dpy.is_null(), "no X display");
    let screen = unsafe { x_default_screen(dpy) };
    let root = unsafe { x_root(dpy, screen) };
    let size = |win: c_ulong| {
        let (mut r, mut x, mut y, mut w, mut h, mut b, mut d) = (0, 0, 0, 0, 0, 0, 0);
        unsafe {
            x_geometry(
                dpy, win, &mut r, &mut x, &mut y, &mut w, &mut h, &mut b, &mut d,
            )
        };
        (w as c_int, h as c_int)
    };

    let (win, gl, swap): (c_ulong, Gl, Box<dyn Fn()>) = if mode.starts_with("glx") {
        let libgl = open(c"libGL.so.1");
        let choose = sym!(
            libgl,
            c"glXChooseVisual",
            unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> *mut XVisualInfo
        );
        let create = sym!(
            libgl,
            c"glXCreateContext",
            unsafe extern "C" fn(*mut c_void, *mut XVisualInfo, *mut c_void, c_int) -> *mut c_void
        );
        let make_current = sym!(
            libgl,
            c"glXMakeCurrent",
            unsafe extern "C" fn(*mut c_void, c_ulong, *mut c_void) -> c_int
        );
        let gpa = sym!(
            libgl,
            c"glXGetProcAddressARB",
            unsafe extern "C" fn(*const c_char) -> *mut c_void
        );
        // glx-core: a 3.3 core context from an FBConfig, as GLFW makes for
        // modern games; otherwise a legacy (compatibility) context.
        let core = mode == "glx-core";
        let mut fbconfig = std::ptr::null_mut();
        let vi = if core {
            let choose_fb = sym!(
                libgl,
                c"glXChooseFBConfig",
                unsafe extern "C" fn(
                    *mut c_void,
                    c_int,
                    *const c_int,
                    *mut c_int,
                ) -> *mut *mut c_void
            );
            let visual_of = sym!(
                libgl,
                c"glXGetVisualFromFBConfig",
                unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut XVisualInfo
            );
            let attrs = [
                0x8012, 1, // X_RENDERABLE
                0x8010, 1, // DRAWABLE_TYPE: WINDOW
                0x8011, 1, // RENDER_TYPE: RGBA
                5, 1, // DOUBLEBUFFER
                8, 8, 9, 8, 10, 8, // R, G, B
                0,
            ];
            let mut n = 0;
            let configs = unsafe { choose_fb(dpy, screen, attrs.as_ptr(), &mut n) };
            assert!(!configs.is_null() && n > 0, "no GLX FBConfig");
            fbconfig = unsafe { *configs };
            unsafe { visual_of(dpy, fbconfig) }
        } else {
            let mut attrs = [4, 5, 8, 8, 9, 8, 10, 8, 0]; // RGBA, DOUBLEBUFFER, R/G/B 8
            unsafe { choose(dpy, screen, attrs.as_mut_ptr()) }
        };
        assert!(!vi.is_null(), "no GLX visual");
        let vi_ref = unsafe { &*vi };
        let mut swa = XSetWindowAttributes {
            colormap: unsafe { x_create_colormap(dpy, root, vi_ref.visual, 0) },
            ..Default::default()
        };
        const CW_BORDER_PIXEL: c_ulong = 1 << 3;
        const CW_COLORMAP: c_ulong = 1 << 13;
        let win = unsafe {
            x_create_window(
                dpy,
                root,
                0,
                0,
                W,
                H,
                0,
                vi_ref.depth,
                1, // InputOutput
                vi_ref.visual,
                CW_BORDER_PIXEL | CW_COLORMAP,
                &mut swa,
            )
        };
        unsafe { x_map(dpy, win) };
        let ctx = if core {
            let p = unsafe { gpa(c"glXCreateContextAttribsARB".as_ptr()) };
            assert!(!p.is_null(), "no glXCreateContextAttribsARB");
            type Create = unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                c_int,
                *const c_int,
            ) -> *mut c_void;
            let create_attribs = unsafe { std::mem::transmute::<*mut c_void, Create>(p) };
            let attrs = [
                0x2091, 3, // CONTEXT_MAJOR_VERSION
                0x2092, 3, // CONTEXT_MINOR_VERSION
                0x9126, 1, // CONTEXT_PROFILE_MASK: CORE
                0,
            ];
            unsafe { create_attribs(dpy, fbconfig, std::ptr::null_mut(), 1, attrs.as_ptr()) }
        } else {
            unsafe { create(dpy, vi, std::ptr::null_mut(), 1) }
        };
        assert!(!ctx.is_null(), "no GLX context");
        assert!(
            unsafe { make_current(dpy, win, ctx) } != 0,
            "glXMakeCurrent"
        );
        let gl = Gl::load(|n| unsafe { gpa(n.as_ptr()) });
        type Swap = unsafe extern "C" fn(*mut c_void, c_ulong);
        let swap_fn: Swap = if mode == "glx-gpa" {
            let p = unsafe { gpa(c"glXSwapBuffers".as_ptr()) };
            assert!(!p.is_null());
            unsafe { std::mem::transmute::<*mut c_void, Swap>(p) }
        } else {
            sym!(libgl, c"glXSwapBuffers", Swap)
        };
        (win, gl, Box::new(move || unsafe { swap_fn(dpy, win) }))
    } else {
        let libegl = open(c"libEGL.so.1");
        let get_display = sym!(
            libegl,
            c"eglGetPlatformDisplay",
            unsafe extern "C" fn(c_uint, *mut c_void, *const isize) -> *mut c_void
        );
        let initialize = sym!(
            libegl,
            c"eglInitialize",
            unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint
        );
        let bind_api = sym!(
            libegl,
            c"eglBindAPI",
            unsafe extern "C" fn(c_uint) -> c_uint
        );
        let choose = sym!(
            libegl,
            c"eglChooseConfig",
            unsafe extern "C" fn(
                *mut c_void,
                *const c_int,
                *mut *mut c_void,
                c_int,
                *mut c_int,
            ) -> c_uint
        );
        let config_attrib = sym!(
            libegl,
            c"eglGetConfigAttrib",
            unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_int) -> c_uint
        );
        let create_surface = sym!(
            libegl,
            c"eglCreateWindowSurface",
            unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong, *const c_int) -> *mut c_void
        );
        let create_context = sym!(
            libegl,
            c"eglCreateContext",
            unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *const c_int,
            ) -> *mut c_void
        );
        let make_current = sym!(
            libegl,
            c"eglMakeCurrent",
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint
        );
        let gpa = sym!(
            libegl,
            c"eglGetProcAddress",
            unsafe extern "C" fn(*const c_char) -> *mut c_void
        );
        const EGL_PLATFORM_X11_KHR: c_uint = 0x31D5;
        let edpy = unsafe { get_display(EGL_PLATFORM_X11_KHR, dpy, std::ptr::null()) };
        assert!(!edpy.is_null(), "no EGL display");
        assert!(unsafe { initialize(edpy, std::ptr::null_mut(), std::ptr::null_mut()) } != 0);
        assert!(unsafe { bind_api(0x30A2) } != 0, "eglBindAPI(OpenGL)");
        let attrs = [
            0x3033, 0x4, // SURFACE_TYPE: WINDOW
            0x3040, 0x8, // RENDERABLE_TYPE: OPENGL
            0x3024, 8, 0x3023, 8, 0x3022, 8, // R, G, B
            0x3038,
        ];
        let mut configs = [std::ptr::null_mut(); 64];
        let mut n = 0;
        assert!(unsafe { choose(edpy, attrs.as_ptr(), configs.as_mut_ptr(), 64, &mut n) } != 0);
        assert!(n > 0, "no EGL config");
        // A config for the default visual, so a simple window fits it.
        let visual = unsafe { x_visual_id(x_default_visual(dpy, screen)) } as c_int;
        let config = configs[..n as usize]
            .iter()
            .copied()
            .find(|c| {
                let mut v = 0;
                unsafe { config_attrib(edpy, *c, 0x302E, &mut v) };
                v == visual
            })
            .unwrap_or(configs[0]);
        let win = unsafe { x_create_simple_window(dpy, root, 0, 0, W, H, 0, 0, 0) };
        unsafe { x_map(dpy, win) };
        let surface = unsafe { create_surface(edpy, config, win, std::ptr::null()) };
        assert!(!surface.is_null(), "no EGL surface");
        let ctx = unsafe { create_context(edpy, config, std::ptr::null_mut(), std::ptr::null()) };
        assert!(!ctx.is_null(), "no EGL context");
        assert!(unsafe { make_current(edpy, surface, surface, ctx) } != 0);
        let gl = Gl::load(|n| unsafe { gpa(n.as_ptr()) });
        let swap_fn = sym!(
            libegl,
            c"eglSwapBuffers",
            unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint
        );
        (
            win,
            gl,
            Box::new(move || unsafe {
                swap_fn(edpy, surface);
            }),
        )
    };
    unsafe { x_sync(dpy, 0) };
    let renderer = unsafe { CStr::from_ptr((gl.get_string)(0x1F01)) };
    eprintln!("gl_quadrants: {mode} on {}", renderer.to_string_lossy());

    // After every swap the GL state must be as the app left it, with no
    // GL error raised. `GL_QUADRANTS_STATUS` names a file for the verdict.
    let (mut fbo, mut tex) = (0, 0);
    unsafe {
        (gl.gen_framebuffers)(1, &mut fbo);
        (gl.gen_textures)(1, &mut tex);
        (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, fbo);
        (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
        while (gl.get_error)() != 0 {}
    }
    let status = std::env::var_os("GL_QUADRANTS_STATUS");
    let report = |msg: &str| {
        eprintln!("gl_quadrants: {msg}");
        if let Some(p) = &status {
            let _ = std::fs::write(p, msg);
        }
    };
    let start = Instant::now();
    let mut frames = 0u64;
    while start.elapsed().as_secs_f64() < secs {
        let (w, h) = size(win);
        gl.draw(w, h);
        let before = gl.dirty(fbo, tex);
        swap();
        let err = unsafe { (gl.get_error)() };
        let after = gl.state();
        if err != 0 || after != before {
            report(&format!(
                "state changed by the swap: error {err:#x}, before {before:?}, after {after:?}"
            ));
            std::process::exit(1);
        }
        frames += 1;
        // Kept current, as the app may be stopped at any time.
        if frames.is_multiple_of(30) {
            report(&format!("ok: {mode}, {frames} frames, GL state intact"));
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    report(&format!("ok: {mode}, {frames} frames, GL state intact"));
}
