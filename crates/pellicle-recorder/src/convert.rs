//! Our own colour conversion: an RGB EGLImage (a captured screen buffer) is
//! drawn into the two planes of an NV12 surface (the encoder's input) with a
//! GLES 3 shader. BT.709, limited range, so colour is the same on every GPU.
//!
//! Needs the device's GLES context current on the calling thread.
#![allow(non_snake_case, clippy::missing_transmute_annotations)]

use std::ffi::{CStr, c_void};

use anyhow::{Result, bail};

use crate::egl::Egl;

type GLuint = u32;
type GLint = i32;
type GLenum = u32;
type GLsizei = i32;

const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_LINEAR: GLint = 0x2601;
const GL_NEAREST: GLint = 0x2600;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_FRAMEBUFFER: GLenum = 0x8D40;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_VERTEX_SHADER: GLenum = 0x8B31;
const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_TRIANGLES: GLenum = 0x0004;
const GL_BGRA_EXT: GLenum = 0x80E1;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;

const VS: &CStr = c"#version 300 es
out vec2 uv;
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    uv = p;
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}";

// BT.709 limited range: Y in [16, 235], Cb/Cr in [16, 240] (of 255).
const FS_Y: &CStr = c"#version 300 es
precision highp float;
uniform sampler2D src;
in vec2 uv;
out vec4 o;
void main() {
    vec3 c = texture(src, uv).rgb;
    o = vec4(dot(c, vec3(0.18259, 0.61423, 0.06201)) + 0.06275, 0.0, 0.0, 1.0);
}";

// Drawn at half size: linear filtering averages each 2x2 block.
const FS_UV: &CStr = c"#version 300 es
precision highp float;
uniform sampler2D src;
in vec2 uv;
out vec4 o;
void main() {
    vec3 c = texture(src, uv).rgb;
    float cb = dot(c, vec3(-0.10064, -0.33857, 0.43922)) + 0.50196;
    float cr = dot(c, vec3(0.43922, -0.39894, -0.04027)) + 0.50196;
    o = vec4(cb, cr, 0.0, 1.0);
}";

struct Gl {
    gen_textures: unsafe extern "C" fn(GLsizei, *mut GLuint),
    delete_textures: unsafe extern "C" fn(GLsizei, *const GLuint),
    bind_texture: unsafe extern "C" fn(GLenum, GLuint),
    active_texture: unsafe extern "C" fn(GLenum),
    tex_parameteri: unsafe extern "C" fn(GLenum, GLenum, GLint),
    image_target_texture: unsafe extern "C" fn(GLenum, *mut c_void),
    gen_framebuffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    delete_framebuffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    bind_framebuffer: unsafe extern "C" fn(GLenum, GLuint),
    framebuffer_texture: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    check_framebuffer: unsafe extern "C" fn(GLenum) -> GLenum,
    create_shader: unsafe extern "C" fn(GLenum) -> GLuint,
    shader_source: unsafe extern "C" fn(GLuint, GLsizei, *const *const i8, *const GLint),
    compile_shader: unsafe extern "C" fn(GLuint),
    get_shaderiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    get_shader_log: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut i8),
    create_program: unsafe extern "C" fn() -> GLuint,
    attach_shader: unsafe extern "C" fn(GLuint, GLuint),
    link_program: unsafe extern "C" fn(GLuint),
    get_programiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    use_program: unsafe extern "C" fn(GLuint),
    get_uniform: unsafe extern "C" fn(GLuint, *const i8) -> GLint,
    uniform1i: unsafe extern "C" fn(GLint, GLint),
    gen_vertex_arrays: unsafe extern "C" fn(GLsizei, *mut GLuint),
    bind_vertex_array: unsafe extern "C" fn(GLuint),
    viewport: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    draw_arrays: unsafe extern "C" fn(GLenum, GLint, GLsizei),
    finish: unsafe extern "C" fn(),
    tex_image: unsafe extern "C" fn(
        GLenum,
        GLint,
        GLint,
        GLsizei,
        GLsizei,
        GLint,
        GLenum,
        GLenum,
        *const c_void,
    ),
    tex_sub_image: unsafe extern "C" fn(
        GLenum,
        GLint,
        GLint,
        GLint,
        GLsizei,
        GLsizei,
        GLenum,
        GLenum,
        *const c_void,
    ),
    pixel_storei: unsafe extern "C" fn(GLenum, GLint),
    get_error: unsafe extern "C" fn() -> GLenum,
    delete_shader: unsafe extern "C" fn(GLuint),
    delete_program: unsafe extern "C" fn(GLuint),
    delete_vertex_arrays: unsafe extern "C" fn(GLsizei, *const GLuint),
}

impl Gl {
    fn load(egl: &Egl) -> Result<Self> {
        let p = |n: &CStr| {
            let f = egl.proc_address(n);
            if f.is_null() {
                bail!("missing GL function {n:?}");
            }
            Ok(f)
        };
        macro_rules! f {
            ($n:literal) => {
                unsafe { std::mem::transmute::<*mut c_void, _>(p($n)?) }
            };
        }
        Ok(Self {
            gen_textures: f!(c"glGenTextures"),
            delete_textures: f!(c"glDeleteTextures"),
            bind_texture: f!(c"glBindTexture"),
            active_texture: f!(c"glActiveTexture"),
            tex_parameteri: f!(c"glTexParameteri"),
            image_target_texture: f!(c"glEGLImageTargetTexture2DOES"),
            gen_framebuffers: f!(c"glGenFramebuffers"),
            delete_framebuffers: f!(c"glDeleteFramebuffers"),
            bind_framebuffer: f!(c"glBindFramebuffer"),
            framebuffer_texture: f!(c"glFramebufferTexture2D"),
            check_framebuffer: f!(c"glCheckFramebufferStatus"),
            create_shader: f!(c"glCreateShader"),
            shader_source: f!(c"glShaderSource"),
            compile_shader: f!(c"glCompileShader"),
            get_shaderiv: f!(c"glGetShaderiv"),
            get_shader_log: f!(c"glGetShaderInfoLog"),
            create_program: f!(c"glCreateProgram"),
            attach_shader: f!(c"glAttachShader"),
            link_program: f!(c"glLinkProgram"),
            get_programiv: f!(c"glGetProgramiv"),
            use_program: f!(c"glUseProgram"),
            get_uniform: f!(c"glGetUniformLocation"),
            uniform1i: f!(c"glUniform1i"),
            gen_vertex_arrays: f!(c"glGenVertexArrays"),
            bind_vertex_array: f!(c"glBindVertexArray"),
            viewport: f!(c"glViewport"),
            draw_arrays: f!(c"glDrawArrays"),
            finish: f!(c"glFinish"),
            tex_image: f!(c"glTexImage2D"),
            tex_sub_image: f!(c"glTexSubImage2D"),
            pixel_storei: f!(c"glPixelStorei"),
            get_error: f!(c"glGetError"),
            delete_shader: f!(c"glDeleteShader"),
            delete_program: f!(c"glDeleteProgram"),
            delete_vertex_arrays: f!(c"glDeleteVertexArrays"),
        })
    }

    unsafe fn shader(&self, kind: GLenum, src: &CStr) -> Result<GLuint> {
        unsafe {
            let s = (self.create_shader)(kind);
            let ptr = src.as_ptr();
            (self.shader_source)(s, 1, &ptr, std::ptr::null());
            (self.compile_shader)(s);
            let mut ok = 0;
            (self.get_shaderiv)(s, GL_COMPILE_STATUS, &mut ok);
            if ok == 0 {
                let mut log = [0i8; 512];
                (self.get_shader_log)(s, 512, std::ptr::null_mut(), log.as_mut_ptr());
                (self.delete_shader)(s);
                bail!("shader: {}", CStr::from_ptr(log.as_ptr()).to_string_lossy());
            }
            Ok(s)
        }
    }

    unsafe fn program(&self, fs: &CStr) -> Result<GLuint> {
        unsafe {
            let vs = self.shader(GL_VERTEX_SHADER, VS)?;
            let fs = match self.shader(GL_FRAGMENT_SHADER, fs) {
                Ok(f) => f,
                Err(e) => {
                    (self.delete_shader)(vs);
                    return Err(e);
                }
            };
            let p = (self.create_program)();
            (self.attach_shader)(p, vs);
            (self.attach_shader)(p, fs);
            (self.link_program)(p);
            // The program keeps what it needs; the shaders go once it's linked.
            (self.delete_shader)(vs);
            (self.delete_shader)(fs);
            let mut ok = 0;
            (self.get_programiv)(p, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                (self.delete_program)(p);
                bail!("shader program failed to link");
            }
            (self.use_program)(p);
            (self.uniform1i)((self.get_uniform)(p, c"src".as_ptr()), 0);
            Ok(p)
        }
    }

    /// A texture backed by an EGLImage.
    unsafe fn texture(&self, image: *mut c_void, filter: GLint) -> GLuint {
        unsafe {
            let mut t = 0;
            (self.gen_textures)(1, &mut t);
            (self.bind_texture)(GL_TEXTURE_2D, t);
            for (k, v) in [
                (GL_TEXTURE_MIN_FILTER, filter),
                (GL_TEXTURE_MAG_FILTER, filter),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                (self.tex_parameteri)(GL_TEXTURE_2D, k, v);
            }
            (self.image_target_texture)(GL_TEXTURE_2D, image);
            t
        }
    }
}

/// A source picture, imported once per capture buffer.
pub struct Source {
    pub(crate) tex: GLuint,
}

/// A destination NV12 surface's two planes, imported once per surface.
pub struct Target {
    textures: [GLuint; 2],
    fbos: [GLuint; 2],
    size: (u32, u32),
}

pub struct Converter {
    gl: Gl,
    prog_y: GLuint,
    prog_uv: GLuint,
    vao: GLuint,
    /// Texture for shared-memory frames, with its size.
    upload: Option<(Source, (u32, u32))>,
}

impl Converter {
    pub fn new(egl: &Egl) -> Result<Self> {
        let gl = Gl::load(egl)?;
        unsafe {
            let prog_y = gl.program(FS_Y)?;
            let prog_uv = match gl.program(FS_UV) {
                Ok(p) => p,
                Err(e) => {
                    (gl.delete_program)(prog_y);
                    return Err(e);
                }
            };
            let mut vao = 0;
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.bind_vertex_array)(vao);
            Ok(Self {
                gl,
                prog_y,
                prog_uv,
                vao,
                upload: None,
            })
        }
    }

    pub fn source(&self, image: *mut c_void) -> Result<Source> {
        let tex = unsafe { self.gl.texture(image, GL_LINEAR) };
        self.error("import screen buffer")?;
        Ok(Source { tex })
    }

    /// `y` is an R8 image of the full size, `uv` a GR88 image of half size.
    pub fn target(&self, y: *mut c_void, uv: *mut c_void, w: u32, h: u32) -> Result<Target> {
        let gl = &self.gl;
        unsafe {
            let textures = [gl.texture(y, GL_NEAREST), gl.texture(uv, GL_NEAREST)];
            let mut fbos = [0; 2];
            (gl.gen_framebuffers)(2, fbos.as_mut_ptr());
            for (f, t) in fbos.iter().zip(textures) {
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, *f);
                (gl.framebuffer_texture)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, t, 0);
                let st = (gl.check_framebuffer)(GL_FRAMEBUFFER);
                if st != GL_FRAMEBUFFER_COMPLETE {
                    (gl.delete_framebuffers)(2, fbos.as_ptr());
                    (gl.delete_textures)(2, textures.as_ptr());
                    bail!("encoder surface isn't renderable (0x{st:x})");
                }
            }
            Ok(Target {
                textures,
                fbos,
                size: (w, h),
            })
        }
    }

    /// Convert `src` into `dst` (queued; see `finish`).
    pub fn convert(&self, src: &Source, dst: &Target) -> Result<()> {
        let gl = &self.gl;
        let (w, h) = (dst.size.0 as i32, dst.size.1 as i32);
        unsafe {
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, src.tex);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, dst.fbos[0]);
            (gl.viewport)(0, 0, w, h);
            (gl.use_program)(self.prog_y);
            (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, dst.fbos[1]);
            (gl.viewport)(0, 0, (w + 1) / 2, (h + 1) / 2);
            (gl.use_program)(self.prog_uv);
            (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
        }
        self.error("convert")
    }

    /// Wait for the GPU to finish the conversions queued so far.
    pub fn finish(&self) {
        unsafe { (self.gl.finish)() };
    }

    /// Upload a BGRx frame from memory into the upload texture.
    pub fn upload(&mut self, w: u32, h: u32, stride: u32, data: &[u8]) -> Result<()> {
        let gl = &self.gl;
        unsafe {
            if self.upload.as_ref().is_none_or(|(_, sz)| *sz != (w, h)) {
                if let Some((s, _)) = self.upload.take() {
                    (gl.delete_textures)(1, &s.tex);
                }
                let mut t = 0;
                (gl.gen_textures)(1, &mut t);
                (gl.bind_texture)(GL_TEXTURE_2D, t);
                for (k, v) in [
                    (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
                    (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                    (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                    (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
                ] {
                    (gl.tex_parameteri)(GL_TEXTURE_2D, k, v);
                }
                (gl.tex_image)(
                    GL_TEXTURE_2D,
                    0,
                    GL_BGRA_EXT as GLint,
                    w as i32,
                    h as i32,
                    0,
                    GL_BGRA_EXT,
                    GL_UNSIGNED_BYTE,
                    std::ptr::null(),
                );
                self.upload = Some((Source { tex: t }, (w, h)));
            }
            let tex = self.upload.as_ref().expect("upload").0.tex;
            (gl.bind_texture)(GL_TEXTURE_2D, tex);
            (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, (stride / 4) as i32);
            (gl.tex_sub_image)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                w as i32,
                h as i32,
                GL_BGRA_EXT,
                GL_UNSIGNED_BYTE,
                data.as_ptr() as *const c_void,
            );
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
        }
        self.error("upload frame")
    }

    pub fn uploaded(&self) -> Option<&Source> {
        self.upload.as_ref().map(|(s, _)| s)
    }

    /// Copy `src` into an RGB EGLImage (tests: fills a GBM buffer with a pattern).
    #[cfg(test)]
    pub fn copy_to_image(
        &self,
        egl: &Egl,
        src: &Source,
        image: *mut c_void,
        w: u32,
        h: u32,
    ) -> Result<()> {
        const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
        const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
        type Blit = unsafe extern "C" fn(
            GLint,
            GLint,
            GLint,
            GLint,
            GLint,
            GLint,
            GLint,
            GLint,
            u32,
            GLenum,
        );
        let blit = egl.proc_address(c"glBlitFramebuffer");
        if blit.is_null() {
            bail!("no glBlitFramebuffer");
        }
        let blit: Blit = unsafe { std::mem::transmute(blit) };
        let gl = &self.gl;
        unsafe {
            let dst = gl.texture(image, GL_NEAREST);
            let mut f = [0; 2];
            (gl.gen_framebuffers)(2, f.as_mut_ptr());
            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, f[0]);
            (gl.framebuffer_texture)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                src.tex,
                0,
            );
            (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, f[1]);
            (gl.framebuffer_texture)(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                dst,
                0,
            );
            let (w, h) = (w as i32, h as i32);
            blit(0, 0, w, h, 0, 0, w, h, 0x4000, GL_NEAREST as GLenum);
            (gl.finish)();
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (gl.delete_framebuffers)(2, f.as_ptr());
            (gl.delete_textures)(1, &dst);
        }
        self.error("copy to image")
    }

    pub fn drop_source(&self, s: Source) {
        unsafe { (self.gl.delete_textures)(1, &s.tex) };
    }

    pub fn drop_target(&self, t: Target) {
        unsafe {
            (self.gl.delete_framebuffers)(2, t.fbos.as_ptr());
            (self.gl.delete_textures)(2, t.textures.as_ptr());
        }
    }

    /// Free the GL objects (programs, vertex array, upload texture). Call
    /// with the context current, before it's released; safe to call twice.
    pub fn release(&mut self) {
        let gl = &self.gl;
        unsafe {
            if let Some((s, _)) = self.upload.take() {
                (gl.delete_textures)(1, &s.tex);
            }
            for p in [&mut self.prog_y, &mut self.prog_uv] {
                if *p != 0 {
                    (gl.delete_program)(*p);
                    *p = 0;
                }
            }
            if self.vao != 0 {
                (gl.delete_vertex_arrays)(1, &self.vao);
                self.vao = 0;
            }
        }
    }

    fn error(&self, what: &str) -> Result<()> {
        let e = unsafe { (self.gl.get_error)() };
        if e != 0 {
            bail!("{what}: GL error 0x{e:x}");
        }
        Ok(())
    }
}
