//! Import + convert + encode, per GPU vendor, behind one interface. The
//! capture loop owns negotiation, pacing, keyframe timing and the ring.
//!
//! - NVENC: DMA-BUF -> EGLImage (NVIDIA) -> CUDA -> NVENC (takes BGRA).
//! - VA-API: DMA-BUF -> EGLImage (Mesa) -> our GLES shader -> exported NV12
//!   VA surface -> VA-API encoder.

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::fd::FromRawFd;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::convert::{Converter, Source, Target};
use crate::encoder::{Encoder, StreamParams};
use crate::ring::Packet;
use crate::vaapi::{VASurfaceID, VaapiEncoder};
use crate::{cuda, egl};

/// Which encoder family to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Nvenc,
    Vaapi(String),
}

/// Encoders to try, best first. An explicit setting gives one; `auto` gives
/// NVENC (when NVIDIA's EGL and CUDA work) and every GPU VA-API can encode on,
/// and the compositor's buffer layout then decides (see [`pick`]).
pub fn candidates(encoder: &str, device: Option<&str>) -> Result<Vec<Choice>> {
    let vaapi = || -> Vec<Choice> {
        match device {
            Some(d) => vec![Choice::Vaapi(d.to_string())],
            None => crate::vaapi::encode_nodes()
                .into_iter()
                .map(Choice::Vaapi)
                .collect(),
        }
    };
    let nvenc_ok = || cuda::Cuda::get().is_ok() && egl::Egl::nvidia().is_ok();
    let v = match encoder {
        "nvenc" => vec![Choice::Nvenc],
        "vaapi" => vaapi(),
        _ => {
            let mut v = Vec::new();
            if nvenc_ok() {
                v.push(Choice::Nvenc);
            }
            v.extend(vaapi());
            v
        }
    };
    if v.is_empty() {
        anyhow::bail!("no GPU with hardware encoding");
    }
    Ok(v)
}

/// Which candidate should encode, given each one's importable modifiers and
/// the modifier the compositor chose (`None` for shared memory). A tiled
/// layout belongs to the GPU that rendered it, so its owner wins; LINEAR,
/// implicit layouts and shared memory keep the preferred (first) candidate.
pub fn pick(mods: &[Vec<u64>], chosen: Option<u64>) -> usize {
    match chosen {
        Some(m) if m != 0 && m != egl::DRM_FORMAT_MOD_INVALID => {
            mods.iter().position(|l| l.contains(&m)).unwrap_or(0)
        }
        _ => 0,
    }
}

/// Every candidate's modifiers merged, first candidate's first, without repeats.
pub fn merged(mods: &[Vec<u64>]) -> Vec<u64> {
    let mut out = Vec::new();
    for m in mods.iter().flatten() {
        if !out.contains(m) {
            out.push(*m);
        }
    }
    out
}

/// A captured picture: a DMA-BUF (zero-copy) or BGRx bytes in shared memory.
pub enum Pixels<'a> {
    DmaBuf(&'a [egl::Plane]),
    Shm {
        data: &'a [u8],
        stride: u32,
    },
    /// Opaque Vulkan memory (an optimal-tiling BGRA image in a dedicated
    /// allocation of `size` bytes), for NVIDIA's CUDA external-memory interop.
    /// `key` identifies the image; `fd` is only read on first sight (dup'd).
    Opaque {
        key: u64,
        fd: i32,
        size: u64,
    },
}

pub struct Frame<'a> {
    pub size: (u32, u32),
    pub fourcc: u32,
    pub modifier: u64,
    pub pixels: Pixels<'a>,
}

/// An import cache entry to drop.
pub enum Key {
    /// A DMA-BUF imported by its first plane's fd.
    Fd(i32),
    /// An opaque image by its key.
    Opaque(u64),
}

pub trait Backend {
    /// The encoder GPU's render node, when known.
    fn node(&self) -> Option<String>;
    /// Whether game frames should come as opaque memory (NVENC) rather than DMA-BUF.
    fn takes_opaque(&self) -> bool {
        false
    }
    /// Drop one cached import (its fd is about to close).
    fn forget(&mut self, key: Key);
    /// DMA-BUF modifiers the importing GPU accepts for `fourcc`.
    fn modifiers(&self, fourcc: u32) -> Vec<u64>;
    /// Encode one picture. Returns the stream parameters when this call
    /// opened the encoder.
    fn encode(
        &mut self,
        f: &Frame,
        pts_us: i64,
        keyframe: bool,
        out: &mut dyn FnMut(Packet),
    ) -> Result<Option<Arc<StreamParams>>>;
    /// Encode the last picture again at `pts_us` (fills a missed slot of the
    /// constant frame rate), as a keyframe when asked. Does nothing before
    /// the first picture.
    fn repeat(&mut self, pts_us: i64, keyframe: bool, out: &mut dyn FnMut(Packet)) -> Result<()>;
    /// Make this backend current on the capture thread (after another was
    /// set up there).
    fn activate(&self) -> Result<()> {
        Ok(())
    }
    /// Drop cached imports and flush the encoder (format change or stop).
    fn reset(&mut self, out: &mut dyn FnMut(Packet));
    fn describe(&self) -> String;
    /// The encoder and the settings it runs with, for the stats.
    fn info(&self) -> EncoderInfo;
}

/// What the stats report about the encoder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EncoderInfo {
    pub name: String,
    pub preset: String,
    pub tune: String,
    /// Constant-quality level (CQ for NVENC, QP for VA-API).
    pub cq: u32,
}

#[cfg(test)]
pub fn open(choice: &Choice, codec: &str, profile: &str, fps: u32) -> Result<Box<dyn Backend>> {
    open_tuned(choice, codec, profile, None, fps)
}

/// An encoder for a profile (see [`crate::config::PROFILES`]), with the
/// NVENC settings to try given (`None`: the profile's own).
pub fn open_tuned(
    choice: &Choice,
    codec: &str,
    profile: &str,
    tunings: Option<&[(String, crate::encoder::Tuning)]>,
    fps: u32,
) -> Result<Box<dyn Backend>> {
    Ok(match choice {
        Choice::Nvenc => Box::new(Nvenc {
            fresh: None,
            egl: egl::Egl::nvidia().context("EGL")?,
            cu: cuda::Cuda::get().context("CUDA driver")?,
            enc: None,
            cache: HashMap::new(),
            opaque: HashMap::new(),
            scratch: None,
            codec: codec.into(),
            tunings: tunings.map(|t| t.to_vec()).unwrap_or_else(|| {
                crate::encoder::tunings_for(profile, codec)
                    .into_iter()
                    .map(|t| (codec.to_string(), t))
                    .collect()
            }),
            used: None,
            fps,
        }),
        Choice::Vaapi(node) => Box::new(Vaapi::new(node, codec, profile, fps)?),
    })
}

fn encoder_name_of(codec: &str) -> &'static str {
    crate::encoder::encoder_name(codec)
}

// ---------------------------------------------------------------- NVENC

struct CudaCached {
    image: *mut c_void,
    res: cuda::CUgraphicsResource,
    /// NV12 path: a texture over the mapped frame, with the frame pointer
    /// it was made for (0: none yet).
    tex: (u64, cuda::CUtexObject),
}

struct Opaque {
    mem: cuda::CUexternalMemory,
    mip: cuda::CUmipmappedArray,
    array: cuda::CUarray,
    /// NV12 path: a texture over `array` (0: none yet).
    tex: cuda::CUtexObject,
}

/// NV12 path: pitched BGRA device memory for pictures that arrive in host
/// memory (or in a layout a texture can't read directly), with its texture.
struct Scratch {
    ptr: cuda::CUdeviceptr,
    pitch: usize,
    size: (u32, u32),
    tex: cuda::CUtexObject,
}

struct Nvenc {
    /// A new encoder's parameters, held until a picture goes through it
    /// (a failed first import must not lose them).
    fresh: Option<Arc<StreamParams>>,
    egl: &'static egl::Egl,
    cu: &'static cuda::Cuda,
    enc: Option<Encoder>,
    cache: HashMap<i32, CudaCached>,
    opaque: HashMap<u64, Opaque>,
    scratch: Option<Scratch>,
    codec: String,
    /// (codec, settings) to try in order when opening the encoder.
    tunings: Vec<(String, crate::encoder::Tuning)>,
    /// The entry that opened.
    used: Option<(String, crate::encoder::Tuning)>,
    fps: u32,
}

impl Nvenc {
    /// Put the picture into the encoder's next surface and encode it (CUDA
    /// context current). NV12 surfaces: the NV12 kernel reads the source
    /// through a texture. BGRA surfaces: a straight copy.
    fn copy_and_submit(
        &mut self,
        f: &Frame,
        pts_us: i64,
        keyframe: bool,
        out: &mut dyn FnMut(Packet),
    ) -> Result<()> {
        let nv12 = self.enc.as_ref().expect("encoder").takes_nv12();
        let cu = self.cu;
        // The source, as a CUDA array or pitched device memory.
        let src = match f.pixels {
            Pixels::Opaque { key, fd, size } => {
                if !self.opaque.contains_key(&key) {
                    let o = self.import_opaque(fd, size, f.size)?;
                    self.opaque.insert(key, o);
                }
                let o = self.opaque.get_mut(&key).expect("imported");
                if nv12 {
                    if o.tex == 0 {
                        o.tex = cuda::array_texture(cu, o.array)?;
                    }
                    let tex = o.tex;
                    let enc = self.enc.as_mut().expect("encoder");
                    enc.convert_next(tex, f.size)?;
                    return enc.submit(pts_us, keyframe, &mut |p| out(p));
                }
                Src::Array(o.array)
            }
            Pixels::Shm { data, stride } => {
                if nv12 {
                    let s = self.scratch(f.size)?;
                    let (ptr, pitch, tex) = (s.ptr, s.pitch, s.tex);
                    let c = cuda::CUDA_MEMCPY2D {
                        srcMemoryType: cuda::MEM_HOST,
                        srcHost: data.as_ptr() as usize,
                        srcPitch: stride as usize,
                        dstMemoryType: cuda::MEM_DEVICE,
                        dstDevice: ptr,
                        dstPitch: pitch,
                        WidthInBytes: f.size.0 as usize * 4,
                        Height: f.size.1 as usize,
                        ..Default::default()
                    };
                    unsafe { cuda::check((cu.memcpy2d)(&c), "upload")? };
                    let enc = self.enc.as_mut().expect("encoder");
                    enc.convert_next(tex, f.size)?;
                    return enc.submit(pts_us, keyframe, &mut |p| out(p));
                }
                Src::Host(data.as_ptr() as usize, stride as usize)
            }
            Pixels::DmaBuf(planes) => {
                let key = planes[0].fd;
                if !self.cache.contains_key(&key) {
                    let image = self
                        .egl
                        .import(f.size.0, f.size.1, f.fourcc, f.modifier, planes)?;
                    let mut res = std::ptr::null_mut();
                    let r = unsafe { (cu.egl_register)(&mut res, image, 1) };
                    if r != 0 {
                        self.egl.destroy(image);
                        cuda::check(r, "register EGL image")?;
                    }
                    self.cache.insert(
                        key,
                        CudaCached {
                            image,
                            res,
                            tex: (0, 0),
                        },
                    );
                }
                crate::capture::wait_for_writers(key);
                let res = self.cache[&key].res;
                let mut cf: cuda::CUeglFrame = unsafe { std::mem::zeroed() };
                unsafe { cuda::check((cu.egl_frame)(&mut cf, res, 0, 0), "EGL frame")? };
                let src = if cf.frame_type == 0 {
                    Src::Array(cf.frame[0])
                } else {
                    Src::Device(cf.frame[0] as u64, cf.pitch as usize)
                };
                if nv12 {
                    let at = cf.frame[0] as u64;
                    let c = self.cache.get_mut(&key).expect("cached");
                    if c.tex.0 != at {
                        if c.tex.1 != 0 {
                            unsafe { (cu.tex_destroy)(c.tex.1) };
                        }
                        c.tex = (0, 0);
                        let t = match src {
                            Src::Array(a) => Some(cuda::array_texture(cu, a)?),
                            // A pitched texture needs an aligned base and pitch;
                            // otherwise the picture goes through the scratch copy.
                            Src::Device(p, pitch) => {
                                cuda::pitch_texture(cu, p, f.size.0, f.size.1, pitch).ok()
                            }
                            Src::Host(..) => None,
                        };
                        if let Some(t) = t {
                            c.tex = (at, t);
                        }
                    }
                    let tex = c.tex.1;
                    let tex = if tex != 0 {
                        tex
                    } else {
                        let s = self.scratch(f.size)?;
                        let (ptr, pitch, tex) = (s.ptr, s.pitch, s.tex);
                        copy(cu, &src, ptr, pitch, f.size)?;
                        tex
                    };
                    let enc = self.enc.as_mut().expect("encoder");
                    enc.convert_next(tex, f.size)?;
                    return enc.submit(pts_us, keyframe, &mut |p| out(p));
                }
                src
            }
        };
        let enc = self.enc.as_mut().expect("encoder");
        let (dst, pitch) = enc.next_surface()?;
        copy(cu, &src, dst, pitch, f.size)?;
        enc.submit(pts_us, keyframe, &mut |p| out(p))
    }

    /// The scratch buffer for `size`, (re)allocated as needed (context current).
    fn scratch(&mut self, size: (u32, u32)) -> Result<&Scratch> {
        if self.scratch.as_ref().is_some_and(|s| s.size != size) {
            self.free_scratch();
        }
        if self.scratch.is_none() {
            let cu = self.cu;
            let (mut ptr, mut pitch) = (0, 0);
            cuda::check(
                unsafe {
                    (cu.mem_alloc_pitch)(
                        &mut ptr,
                        &mut pitch,
                        size.0 as usize * 4,
                        size.1 as usize,
                        16,
                    )
                },
                "scratch buffer",
            )?;
            let tex = match cuda::pitch_texture(cu, ptr, size.0, size.1, pitch) {
                Ok(t) => t,
                Err(e) => {
                    unsafe { (cu.mem_free)(ptr) };
                    return Err(e);
                }
            };
            self.scratch = Some(Scratch {
                ptr,
                pitch,
                size,
                tex,
            });
        }
        Ok(self.scratch.as_ref().expect("allocated"))
    }

    /// Free the scratch buffer (context current).
    fn free_scratch(&mut self) {
        if let Some(s) = self.scratch.take() {
            unsafe {
                (self.cu.tex_destroy)(s.tex);
                (self.cu.mem_free)(s.ptr);
            }
        }
    }
}

/// Where a picture's BGRA pixels are.
enum Src {
    Array(*mut c_void),
    Device(u64, usize),
    Host(usize, usize),
}

/// Copy a BGRA picture into pitched device memory.
fn copy(cu: &cuda::Cuda, src: &Src, dst: u64, dst_pitch: usize, (w, h): (u32, u32)) -> Result<()> {
    let mut c = cuda::CUDA_MEMCPY2D {
        dstMemoryType: cuda::MEM_DEVICE,
        dstDevice: dst,
        dstPitch: dst_pitch,
        WidthInBytes: w as usize * 4,
        Height: h as usize,
        ..Default::default()
    };
    match *src {
        Src::Array(a) => {
            c.srcMemoryType = cuda::MEM_ARRAY;
            c.srcArray = a as usize;
        }
        Src::Device(p, pitch) => {
            c.srcMemoryType = cuda::MEM_DEVICE;
            c.srcDevice = p;
            c.srcPitch = pitch;
        }
        Src::Host(p, pitch) => {
            c.srcMemoryType = cuda::MEM_HOST;
            c.srcHost = p;
            c.srcPitch = pitch;
        }
    }
    unsafe { cuda::check((cu.memcpy2d)(&c), "copy") }
}

impl Nvenc {
    /// Open the first of `tunings` this GPU and driver accept (newer tools,
    /// then AV1 itself, may be missing on older cards).
    fn open_encoder(&mut self, (w, h): (u32, u32)) -> Result<Encoder> {
        let mut errors = Vec::new();
        for (codec, t) in &self.tunings {
            match Encoder::new(codec, t, w, h, self.fps) {
                Ok(e) => {
                    if !errors.is_empty() {
                        tracing::info!(
                            "native recorder: {} with {t:?} (not available: {})",
                            encoder_name_of(codec),
                            errors.join("; ")
                        );
                    }
                    self.used = Some((codec.clone(), t.clone()));
                    return Ok(e);
                }
                Err(e) => errors.push(format!(
                    "{} {} {}: {e:#}",
                    encoder_name_of(codec),
                    t.preset,
                    t.tune
                )),
            }
        }
        anyhow::bail!("no encoder settings work here ({})", errors.join("; "))
    }

    /// Import a Vulkan image's opaque memory as a CUDA array (context pushed).
    fn import_opaque(&self, fd: i32, size: u64, (w, h): (u32, u32)) -> Result<Opaque> {
        let dup = unsafe { libc::dup(fd) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error()).context("dup");
        }
        let desc = cuda::ExternalMemoryHandleDesc {
            kind: 1,
            _pad: 0,
            fd: dup,
            _union_rest: [0; 3],
            size,
            flags: 1,
            reserved: [0; 16],
        };
        let mut mem = std::ptr::null_mut();
        let r = unsafe { (self.cu.import_external_memory)(&mut mem, &desc) };
        if r != 0 {
            unsafe { libc::close(dup) };
            cuda::check(r, "import external memory")?;
        }
        let md = cuda::ExternalMemoryMipmappedArrayDesc {
            offset: 0,
            array: cuda::Array3dDesc {
                width: w as usize,
                height: h as usize,
                depth: 0,
                format: 1,
                channels: 4,
                flags: 0,
            },
            levels: 1,
            reserved: [0; 16],
        };
        let mut mip = std::ptr::null_mut();
        let r = unsafe { (self.cu.external_memory_mipmapped_array)(&mut mip, mem, &md) };
        if r != 0 {
            unsafe { (self.cu.destroy_external_memory)(mem) };
            cuda::check(r, "map external memory")?;
        }
        let mut array = std::ptr::null_mut();
        let r = unsafe { (self.cu.mipmapped_array_level)(&mut array, mip, 0) };
        if r != 0 {
            unsafe {
                (self.cu.mipmapped_array_destroy)(mip);
                (self.cu.destroy_external_memory)(mem);
            }
            cuda::check(r, "array level")?;
        }
        Ok(Opaque {
            mem,
            mip,
            array,
            tex: 0,
        })
    }
}

impl Backend for Nvenc {
    fn node(&self) -> Option<String> {
        self.egl.node.clone()
    }

    fn takes_opaque(&self) -> bool {
        true
    }

    fn forget(&mut self, key: Key) {
        let ctx = self.enc.as_ref().map(|e| e.cuda_ctx);
        let push = |cu: &cuda::Cuda| {
            if let Some(ctx) = ctx {
                unsafe { (cu.ctx_push)(ctx) };
            }
        };
        let pop = |cu: &cuda::Cuda| {
            if ctx.is_some() {
                let mut c = std::ptr::null_mut();
                unsafe { (cu.ctx_pop)(&mut c) };
            }
        };
        match key {
            Key::Fd(fd) => {
                if let Some(c) = self.cache.remove(&fd) {
                    push(self.cu);
                    unsafe {
                        if c.tex.1 != 0 {
                            (self.cu.tex_destroy)(c.tex.1);
                        }
                        (self.cu.unregister)(c.res)
                    };
                    pop(self.cu);
                    self.egl.destroy(c.image);
                }
            }
            Key::Opaque(k) => {
                if let Some(o) = self.opaque.remove(&k) {
                    push(self.cu);
                    unsafe {
                        if o.tex != 0 {
                            (self.cu.tex_destroy)(o.tex);
                        }
                        (self.cu.mipmapped_array_destroy)(o.mip);
                        (self.cu.destroy_external_memory)(o.mem);
                    }
                    pop(self.cu);
                }
            }
        }
    }

    fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        self.egl.modifiers(fourcc)
    }

    fn encode(
        &mut self,
        f: &Frame,
        pts_us: i64,
        keyframe: bool,
        out: &mut dyn FnMut(Packet),
    ) -> Result<Option<Arc<StreamParams>>> {
        if self.enc.is_none() {
            let enc = self.open_encoder(f.size)?;
            self.fresh = Some(Arc::new(enc.params()?));
            self.enc = Some(enc);
        }
        let ctx = self.enc.as_ref().expect("encoder").cuda_ctx;
        unsafe { cuda::check((self.cu.ctx_push)(ctx), "CUDA context")? };
        let r = self.copy_and_submit(f, pts_us, keyframe, out);
        unsafe {
            let mut o = std::ptr::null_mut();
            (self.cu.ctx_pop)(&mut o);
        }
        r.map(|()| self.fresh.take())
    }

    fn repeat(&mut self, pts_us: i64, keyframe: bool, out: &mut dyn FnMut(Packet)) -> Result<()> {
        let Some(enc) = self.enc.as_mut() else {
            return Ok(());
        };
        unsafe { cuda::check((self.cu.ctx_push)(enc.cuda_ctx), "CUDA context")? };
        let r = enc.repeat(pts_us, keyframe, &mut |p| out(p));
        unsafe {
            let mut o = std::ptr::null_mut();
            (self.cu.ctx_pop)(&mut o);
        }
        r
    }

    fn reset(&mut self, out: &mut dyn FnMut(Packet)) {
        let ctx = self.enc.as_ref().map(|e| e.cuda_ctx);
        for (_, o) in self.opaque.drain() {
            if let Some(ctx) = ctx {
                unsafe {
                    (self.cu.ctx_push)(ctx);
                    if o.tex != 0 {
                        (self.cu.tex_destroy)(o.tex);
                    }
                    (self.cu.mipmapped_array_destroy)(o.mip);
                    (self.cu.destroy_external_memory)(o.mem);
                    let mut c = std::ptr::null_mut();
                    (self.cu.ctx_pop)(&mut c);
                }
            }
        }
        for (_, c) in self.cache.drain() {
            if let Some(ctx) = ctx {
                unsafe {
                    (self.cu.ctx_push)(ctx);
                    if c.tex.1 != 0 {
                        (self.cu.tex_destroy)(c.tex.1);
                    }
                    (self.cu.unregister)(c.res);
                    let mut o = std::ptr::null_mut();
                    (self.cu.ctx_pop)(&mut o);
                }
            }
            self.egl.destroy(c.image);
        }
        if let Some(ctx) = ctx
            && self.scratch.is_some()
        {
            unsafe { (self.cu.ctx_push)(ctx) };
            self.free_scratch();
            let mut o = std::ptr::null_mut();
            unsafe { (self.cu.ctx_pop)(&mut o) };
        }
        if let Some(mut enc) = self.enc.take() {
            let _ = enc.finish(&mut |p| out(p));
        }
    }

    fn describe(&self) -> String {
        format!("NVENC ({})", crate::encoder::encoder_name(&self.codec))
    }

    fn info(&self) -> EncoderInfo {
        let (codec, t) = self.used.as_ref().unwrap_or(&self.tunings[0]);
        EncoderInfo {
            name: crate::encoder::encoder_name(codec).into(),
            preset: t.preset.clone(),
            tune: t.tune.clone(),
            cq: if t.tune == "lossless" { 0 } else { t.cq },
        }
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        // CUDA objects go while the encoder (which holds the context) lives.
        self.reset(&mut |_| {});
    }
}

// ---------------------------------------------------------------- VA-API

struct Vaapi {
    /// Each target surface's exported planes (kept to attach fences to).
    target_fds: HashMap<VASurfaceID, [std::os::fd::OwnedFd; 2]>,
    /// Whether the GPU's fence can be handed to the encoder (EGL native
    /// fences and DMA-BUF sync files work here); else `glFinish` waits.
    fences: bool,
    /// See `Nvenc::fresh`.
    fresh: Option<Arc<StreamParams>>,
    egl: &'static egl::Egl,
    node: String,
    conv: Converter,
    enc: Option<VaapiEncoder>,
    sources: HashMap<i32, (*mut c_void, Source)>,
    targets: HashMap<VASurfaceID, ([*mut c_void; 2], Target)>,
    codec: String,
    profile: String,
    fps: u32,
}

impl Vaapi {
    fn new(node: &str, codec: &str, profile: &str, fps: u32) -> Result<Self> {
        let egl = egl::Egl::for_node(node)?;
        egl.make_current()?;
        let conv = Converter::new(egl).context("GL conversion")?;
        Ok(Self {
            fresh: None,
            target_fds: HashMap::new(),
            fences: true,
            egl,
            node: node.into(),
            conv,
            enc: None,
            sources: HashMap::new(),
            targets: HashMap::new(),
            codec: codec.into(),
            profile: profile.into(),
            fps,
        })
    }

    /// Attach the GPU's fence for the work so far to `surface`'s planes, so
    /// the encoder's read waits for it. False (and fences off from now on)
    /// when this driver or kernel can't.
    fn fence_into(&mut self, surface: VASurfaceID) -> bool {
        use std::os::fd::AsRawFd;
        let ok = match (self.egl.native_fence(), self.target_fds.get(&surface)) {
            (Some(fence), Some(fds)) => fds
                .iter()
                .all(|p| crate::capture::import_sync_file(p.as_raw_fd(), fence.as_raw_fd())),
            _ => false,
        };
        if !ok {
            tracing::info!("native recorder: no GPU fences for VA-API here; waiting with glFinish");
            self.fences = false;
        }
        ok
    }

    fn target(&mut self, surface: VASurfaceID, size: (u32, u32)) -> Result<()> {
        if self.targets.contains_key(&surface) {
            return Ok(());
        }
        let planes = self.enc.as_ref().expect("encoder").export(surface)?;
        let close = |planes: &[crate::vaapi::ExportedPlane; 2]| {
            for p in planes {
                unsafe { libc::close(p.plane.fd) };
            }
        };
        let (w, h) = size;
        let sizes = [(w, h), (w.div_ceil(2), h.div_ceil(2))];
        let mut images = [std::ptr::null_mut(); 2];
        for (i, p) in planes.iter().enumerate() {
            match self.egl.import(
                sizes[i].0,
                sizes[i].1,
                p.fourcc,
                p.modifier,
                std::slice::from_ref(&p.plane),
            ) {
                Ok(img) => images[i] = img,
                Err(e) => {
                    images[..i].iter().for_each(|im| self.egl.destroy(*im));
                    close(&planes);
                    return Err(e).context("import encoder surface");
                }
            }
        }
        match self.conv.target(images[0], images[1], w, h) {
            Ok(t) => {
                self.targets.insert(surface, (images, t));
                // SAFETY: the export gave us these fds; nothing else owns them.
                let own = |fd| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                self.target_fds
                    .insert(surface, [own(planes[0].plane.fd), own(planes[1].plane.fd)]);
                Ok(())
            }
            Err(e) => {
                close(&planes);
                images.iter().for_each(|im| self.egl.destroy(*im));
                Err(e)
            }
        }
    }
}

impl Backend for Vaapi {
    fn node(&self) -> Option<String> {
        Some(self.node.clone())
    }

    fn forget(&mut self, key: Key) {
        if let Key::Fd(fd) = key
            && let Some((img, s)) = self.sources.remove(&fd)
        {
            self.conv.drop_source(s);
            self.egl.destroy(img);
        }
    }

    fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        self.egl.modifiers(fourcc)
    }

    fn activate(&self) -> Result<()> {
        self.egl.make_current()
    }

    fn encode(
        &mut self,
        f: &Frame,
        pts_us: i64,
        keyframe: bool,
        out: &mut dyn FnMut(Packet),
    ) -> Result<Option<Arc<StreamParams>>> {
        if self.enc.is_none() {
            let enc = VaapiEncoder::new(
                &self.node,
                &self.codec,
                &self.profile,
                f.size.0,
                f.size.1,
                self.fps,
            )?;
            tracing::info!("native recorder: {} on {}", enc.name, self.node);
            self.fresh = Some(enc.params()?);
            self.enc = Some(enc);
        }
        let key = match f.pixels {
            Pixels::DmaBuf(planes) => {
                let key = planes[0].fd;
                if !self.sources.contains_key(&key) {
                    let image = self
                        .egl
                        .import(f.size.0, f.size.1, f.fourcc, f.modifier, planes)?;
                    match self.conv.source(image) {
                        Ok(s) => {
                            self.sources.insert(key, (image, s));
                        }
                        Err(e) => {
                            self.egl.destroy(image);
                            return Err(e);
                        }
                    }
                }
                crate::capture::wait_for_writers(key);
                Some(key)
            }
            Pixels::Shm { data, stride } => {
                self.conv.upload(f.size.0, f.size.1, stride, data)?;
                None
            }
            Pixels::Opaque { .. } => anyhow::bail!("opaque memory needs the NVENC backend"),
        };
        let surface = self.enc.as_mut().expect("encoder").next_surface()?;
        self.target(surface, f.size)?;
        let src = match key {
            Some(k) => &self.sources[&k].1,
            None => self.conv.uploaded().context("upload")?,
        };
        self.conv.convert(src, &self.targets[&surface].1)?;
        // Hand the conversion's fence to the encoder through the surface's
        // DMA-BUFs instead of waiting for it here (glFinish).
        if !(self.fences && self.fence_into(surface)) {
            self.conv.finish();
        }
        self.enc
            .as_mut()
            .expect("encoder")
            .submit(pts_us, keyframe, &mut |p| out(p))?;
        Ok(self.fresh.take())
    }

    fn repeat(&mut self, pts_us: i64, keyframe: bool, out: &mut dyn FnMut(Packet)) -> Result<()> {
        match self.enc.as_mut() {
            Some(enc) => enc.repeat(pts_us, keyframe, &mut |p| out(p)),
            None => Ok(()),
        }
    }

    fn reset(&mut self, out: &mut dyn FnMut(Packet)) {
        for (_, (img, s)) in self.sources.drain() {
            self.conv.drop_source(s);
            self.egl.destroy(img);
        }
        self.target_fds.clear();
        for (_, (imgs, t)) in self.targets.drain() {
            self.conv.drop_target(t);
            imgs.iter().for_each(|i| self.egl.destroy(*i));
        }
        if let Some(mut enc) = self.enc.take() {
            let _ = enc.finish(&mut |p| out(p));
        }
    }

    fn describe(&self) -> String {
        match &self.enc {
            Some(e) => format!("VA-API ({} on {})", e.name, self.node),
            None => format!("VA-API on {}", self.node),
        }
    }

    fn info(&self) -> EncoderInfo {
        let name = self.enc.as_ref().map_or("", |e| e.name);
        EncoderInfo {
            name: name.into(),
            preset: String::new(),
            tune: String::new(),
            cq: crate::vaapi::qp_for(name, &self.profile).max(0) as u32,
        }
    }
}

impl Drop for Vaapi {
    fn drop(&mut self) {
        // GL objects belong to this device's context: make it current (another
        // backend's may be) so they're freed there, then release it.
        let _ = self.egl.make_current();
        self.reset(&mut |_| {});
        self.conv.release();
        self.egl.release_current();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use libloading::Library;

    #[test]
    fn picks_the_gpu_that_owns_the_layout() {
        let nvidia = vec![0x0300_0000_0060_6010, 0];
        let amd = vec![0x0200_0000_0056_bb03, 0x0200_0000_0000_0901, 0];
        let lists = [nvidia.clone(), amd.clone()];
        assert_eq!(pick(&lists, Some(0x0300_0000_0060_6010)), 0);
        assert_eq!(pick(&lists, Some(0x0200_0000_0000_0901)), 1);
        // Shared, implicit and shared-memory layouts keep the preferred one.
        assert_eq!(pick(&lists, Some(0)), 0);
        assert_eq!(pick(&lists, Some(egl::DRM_FORMAT_MOD_INVALID)), 0);
        assert_eq!(pick(&lists, None), 0);
        // An unknown layout falls back to the first.
        assert_eq!(pick(&lists, Some(0x0100_0000_0000_0002)), 0);
        assert_eq!(
            merged(&lists),
            vec![
                0x0300_0000_0060_6010,
                0,
                0x0200_0000_0056_bb03,
                0x0200_0000_0000_0901
            ]
        );
    }

    pub(crate) const W: u32 = 640;
    pub(crate) const H: u32 = 360;
    pub(crate) const BARS: [[u8; 3]; 8] = [
        [255, 255, 255],
        [255, 255, 0],
        [0, 255, 255],
        [0, 255, 0],
        [255, 0, 255],
        [255, 0, 0],
        [0, 0, 255],
        [0, 0, 0],
    ];

    fn test_node() -> String {
        std::env::var("PELLICLE_TEST_VAAPI")
            .ok()
            .or_else(|| crate::vaapi::encode_nodes().into_iter().next())
            .expect("a VA-API encode node")
    }

    /// Eight vertical bars, BGRx bytes.
    pub(crate) fn bars_bgrx() -> Vec<u8> {
        let mut px = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let [r, g, b] = BARS[(x * 8 / W) as usize];
                let i = ((y * W + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        px
    }

    /// Encode 30 frames, mux, decode frame 15 and check each bar's colour.
    pub(crate) fn encode_and_check(
        be: &mut dyn Backend,
        pixels: impl Fn() -> Pixels<'static>,
        fourcc: u32,
        modifier: u64,
        label: &str,
    ) {
        let mut packets = Vec::new();
        let mut params = None;
        for i in 0..30 {
            let f = Frame {
                size: (W, H),
                fourcc,
                modifier,
                pixels: pixels(),
            };
            let p = be
                .encode(&f, i * 33_333, i % 30 == 0, &mut |p| packets.push(p))
                .unwrap_or_else(|e| panic!("{label}: {e:#}"));
            params = params.or(p);
        }
        be.reset(&mut |p| packets.push(p));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bars.mkv");
        crate::mux::write_mkv(
            &out,
            &crate::mux::VideoTrack::only(params.unwrap()),
            &[],
            &packets,
        )
        .unwrap();
        let raw = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args([
                "-vf",
                // Decode by the stream's own colour tags (BT.709 on both backends).
                "select=eq(n\\,15),scale=out_range=full",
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
        assert_eq!(
            raw.len(),
            (W * H * 3) as usize,
            "{label}: decoded frame size"
        );
        for (i, want) in BARS.iter().enumerate() {
            let x = (i as u32 * W / 8) + W / 16;
            let o = (((H / 2) * W + x) * 3) as usize;
            let got = &raw[o..o + 3];
            for c in 0..3 {
                assert!(
                    (got[c] as i32 - want[c] as i32).abs() <= 6,
                    "{label}: bar {i} got {got:?}, want {want:?}"
                );
            }
        }
    }

    /// NVENC from shared memory, decoded by the stream's own colour tags:
    /// the tags must match NVENC's conversion. The first settings are
    /// invalid, so this also checks the fallback to the next ones.
    ///   cargo test -p pellicle-recorder nvenc_colour_bars -- --ignored --nocapture
    #[test]
    #[ignore]
    fn nvenc_colour_bars() {
        let px: &'static [u8] = Box::leak(bars_bgrx().into_boxed_slice());
        let mut bad = crate::encoder::Tuning::plain(19);
        bad.tune = "no-such-tune".into();
        let good = crate::encoder::Tuning::plain(19);
        let tunings = [("hevc".to_string(), bad), ("hevc".to_string(), good)];
        let mut be = open_tuned(&Choice::Nvenc, "hevc", "quality", Some(&tunings), 30).unwrap();
        encode_and_check(
            &mut *be,
            || Pixels::Shm {
                data: px,
                stride: W * 4,
            },
            egl::DRM_FORMAT_XRGB8888,
            egl::DRM_FORMAT_MOD_INVALID,
            "nvenc shm",
        );
        assert_eq!(be.info().tune, "hq", "fell back to the valid settings");
    }

    /// Shared-memory path: BGRx bytes uploaded, converted, encoded.
    ///   PELLICLE_TEST_VAAPI=/dev/dri/renderD129 cargo test -p pellicle-recorder -- --ignored
    #[test]
    #[ignore]
    fn vaapi_shm_colour_bars() {
        let px: &'static [u8] = Box::leak(bars_bgrx().into_boxed_slice());
        let mut be = Vaapi::new(&test_node(), "hevc", "quality", 30).unwrap();
        encode_and_check(
            &mut be,
            || Pixels::Shm {
                data: px,
                stride: W * 4,
            },
            egl::DRM_FORMAT_XRGB8888,
            egl::DRM_FORMAT_MOD_INVALID,
            "shm",
        );
    }

    /// Zero-copy path with every modifier the GPU imports: a GBM buffer is
    /// allocated with that modifier (as a compositor would), filled with the
    /// bars, and encoded straight from its DMA-BUF.
    #[test]
    #[ignore]
    fn vaapi_zero_copy_every_modifier() {
        type Dev = *mut c_void;
        type Bo = *mut c_void;
        let node = test_node();
        let gbm = unsafe { Library::new("libgbm.so.1") }.unwrap();
        unsafe {
            let create_device: libloading::Symbol<unsafe extern "C" fn(i32) -> Dev> =
                gbm.get(b"gbm_create_device\0").unwrap();
            let create_bo: libloading::Symbol<
                unsafe extern "C" fn(Dev, u32, u32, u32, *const u64, u32) -> Bo,
            > = gbm.get(b"gbm_bo_create_with_modifiers\0").unwrap();
            let plane_count: libloading::Symbol<unsafe extern "C" fn(Bo) -> i32> =
                gbm.get(b"gbm_bo_get_plane_count\0").unwrap();
            let fd_for_plane: libloading::Symbol<unsafe extern "C" fn(Bo, i32) -> i32> =
                gbm.get(b"gbm_bo_get_fd_for_plane\0").unwrap();
            let stride_for_plane: libloading::Symbol<unsafe extern "C" fn(Bo, i32) -> u32> =
                gbm.get(b"gbm_bo_get_stride_for_plane\0").unwrap();
            let offset: libloading::Symbol<unsafe extern "C" fn(Bo, i32) -> u32> =
                gbm.get(b"gbm_bo_get_offset\0").unwrap();
            let get_modifier: libloading::Symbol<unsafe extern "C" fn(Bo) -> u64> =
                gbm.get(b"gbm_bo_get_modifier\0").unwrap();
            let destroy_bo: libloading::Symbol<unsafe extern "C" fn(Bo)> =
                gbm.get(b"gbm_bo_destroy\0").unwrap();

            let path = std::ffi::CString::new(node.as_str()).unwrap();
            let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
            assert!(fd >= 0);
            let dev = create_device(fd);
            assert!(!dev.is_null());

            let px = bars_bgrx();
            let mut be = Vaapi::new(&node, "hevc", "quality", 30).unwrap();
            be.conv.upload(W, H, W * 4, &px).unwrap();
            let mods = be.modifiers(egl::DRM_FORMAT_XRGB8888);
            assert!(!mods.is_empty());
            let mut tested = 0;
            for m in mods {
                let bo = create_bo(dev, W, H, egl::DRM_FORMAT_XRGB8888, &m, 1);
                if bo.is_null() {
                    eprintln!("modifier {m:#x}: GBM can't allocate, skipped");
                    continue;
                }
                let got = get_modifier(bo);
                let planes: Vec<egl::Plane> = (0..plane_count(bo))
                    .map(|i| egl::Plane {
                        fd: fd_for_plane(bo, i),
                        offset: offset(bo, i),
                        stride: stride_for_plane(bo, i),
                    })
                    .collect();
                // Fill it: import, then blit the bars in.
                let img = be
                    .egl
                    .import(W, H, egl::DRM_FORMAT_XRGB8888, got, &planes)
                    .unwrap();
                let src = be.conv.uploaded().unwrap();
                be.conv.copy_to_image(be.egl, src, img, W, H).unwrap();
                be.egl.destroy(img);
                let planes: &'static [egl::Plane] = Box::leak(planes.into_boxed_slice());
                eprintln!("modifier {got:#x}: {} plane(s)", planes.len());
                encode_and_check(
                    &mut be,
                    || Pixels::DmaBuf(planes),
                    egl::DRM_FORMAT_XRGB8888,
                    got,
                    &format!("modifier {got:#x}"),
                );
                planes.iter().for_each(|p| {
                    libc::close(p.fd);
                });
                destroy_bo(bo);
                tested += 1;
            }
            assert!(tested > 0, "no modifier could be allocated");
        }
    }
}
