//! Minimal CUDA driver API, loaded at run time: just what EGL interop and a
//! block-linear -> pitch copy need.
#![allow(non_camel_case_types, non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;

use anyhow::{Result, bail};
use libloading::Library;

pub type CUresult = i32;
pub type CUcontext = *mut c_void;
pub type CUgraphicsResource = *mut c_void;
pub type CUdeviceptr = u64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUeglFrame {
    pub frame: [*mut c_void; 3],
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub pitch: u32,
    pub plane_count: u32,
    pub num_channels: u32,
    pub frame_type: i32, // 0 = array, 1 = pitch
    pub egl_color_format: i32,
    pub cu_format: i32,
}

#[repr(C)]
#[derive(Default)]
pub struct CUDA_MEMCPY2D {
    pub srcXInBytes: usize,
    pub srcY: usize,
    pub srcMemoryType: u32,
    pub srcHost: usize,
    pub srcDevice: CUdeviceptr,
    pub srcArray: usize,
    pub srcPitch: usize,
    pub dstXInBytes: usize,
    pub dstY: usize,
    pub dstMemoryType: u32,
    pub dstHost: usize,
    pub dstDevice: CUdeviceptr,
    pub dstArray: usize,
    pub dstPitch: usize,
    pub WidthInBytes: usize,
    pub Height: usize,
}

/// `CUDA_EXTERNAL_MEMORY_HANDLE_DESC` for an opaque fd.
#[repr(C)]
pub struct ExternalMemoryHandleDesc {
    pub kind: u32, // 1 = OPAQUE_FD
    pub _pad: u32,
    /// First member of the 16-byte, 8-aligned handle union.
    pub fd: i32,
    pub _union_rest: [u32; 3],
    pub size: u64,
    pub flags: u32, // 1 = dedicated allocation
    pub reserved: [u32; 16],
}

/// `CUDA_ARRAY3D_DESCRIPTOR`.
#[repr(C)]
pub struct Array3dDesc {
    pub width: usize,
    pub height: usize,
    pub depth: usize,
    pub format: u32, // 1 = unsigned int8
    pub channels: u32,
    pub flags: u32,
}

/// `CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC`.
#[repr(C)]
pub struct ExternalMemoryMipmappedArrayDesc {
    pub offset: u64,
    pub array: Array3dDesc,
    pub levels: u32,
    pub reserved: [u32; 16],
}

pub type CUexternalMemory = *mut c_void;
pub type CUmipmappedArray = *mut c_void;
pub type CUarray = *mut c_void;

/// `CUDA_RESOURCE_DESC` (144 bytes): an array or a pitched 2D buffer.
#[repr(C)]
pub struct ResourceDesc {
    pub res_type: u32, // 0 = array, 3 = pitch 2D
    pub _pad: u32,
    /// array: `[hArray]`; pitch 2D: `[devPtr, format | channels << 32, width, height, pitch]`.
    pub res: [u64; 16],
    pub flags: u32,
    pub _pad2: u32,
}

/// `CUDA_TEXTURE_DESC` (104 bytes).
#[repr(C)]
#[derive(Default)]
pub struct TextureDesc {
    pub address_mode: [u32; 3], // 1 = clamp
    pub filter_mode: u32,       // 0 = point
    pub flags: u32,             // 1 = read as integer
    pub max_anisotropy: u32,
    pub mipmap_filter_mode: u32,
    pub mipmap_level_bias: f32,
    pub min_mipmap_level_clamp: f32,
    pub max_mipmap_level_clamp: f32,
    pub border_color: [f32; 4],
    pub reserved: [i32; 12],
}

pub type CUtexObject = u64;
pub type CUmodule = *mut c_void;
pub type CUfunction = *mut c_void;

pub const MEM_HOST: u32 = 1;
pub const MEM_DEVICE: u32 = 2;
pub const MEM_ARRAY: u32 = 3;

pub struct Cuda {
    _lib: Library,
    pub ctx_push: unsafe extern "C" fn(CUcontext) -> CUresult,
    pub ctx_pop: unsafe extern "C" fn(*mut CUcontext) -> CUresult,
    pub egl_register: unsafe extern "C" fn(*mut CUgraphicsResource, *mut c_void, u32) -> CUresult,
    pub egl_frame: unsafe extern "C" fn(*mut CUeglFrame, CUgraphicsResource, u32, u32) -> CUresult,
    pub unregister: unsafe extern "C" fn(CUgraphicsResource) -> CUresult,
    pub memcpy2d: unsafe extern "C" fn(*const CUDA_MEMCPY2D) -> CUresult,
    pub import_external_memory:
        unsafe extern "C" fn(*mut CUexternalMemory, *const ExternalMemoryHandleDesc) -> CUresult,
    pub external_memory_mipmapped_array: unsafe extern "C" fn(
        *mut CUmipmappedArray,
        CUexternalMemory,
        *const ExternalMemoryMipmappedArrayDesc,
    ) -> CUresult,
    pub mipmapped_array_level:
        unsafe extern "C" fn(*mut CUarray, CUmipmappedArray, u32) -> CUresult,
    pub mipmapped_array_destroy: unsafe extern "C" fn(CUmipmappedArray) -> CUresult,
    pub destroy_external_memory: unsafe extern "C" fn(CUexternalMemory) -> CUresult,
    pub module_load_data: unsafe extern "C" fn(*mut CUmodule, *const c_void) -> CUresult,
    pub module_unload: unsafe extern "C" fn(CUmodule) -> CUresult,
    pub module_get_function:
        unsafe extern "C" fn(*mut CUfunction, CUmodule, *const std::ffi::c_char) -> CUresult,
    #[allow(clippy::type_complexity)]
    pub launch_kernel: unsafe extern "C" fn(
        CUfunction,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        *mut c_void,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> CUresult,
    pub tex_create: unsafe extern "C" fn(
        *mut CUtexObject,
        *const ResourceDesc,
        *const TextureDesc,
        *const c_void,
    ) -> CUresult,
    pub tex_destroy: unsafe extern "C" fn(CUtexObject) -> CUresult,
    pub mem_alloc_pitch:
        unsafe extern "C" fn(*mut CUdeviceptr, *mut usize, usize, usize, u32) -> CUresult,
    pub mem_free: unsafe extern "C" fn(CUdeviceptr) -> CUresult,
}

pub fn check(r: CUresult, what: &str) -> Result<()> {
    if r != 0 {
        bail!("{what}: CUDA error {r}");
    }
    Ok(())
}

// SAFETY: plain function pointers into the CUDA driver, loaded once.
unsafe impl Send for Cuda {}
unsafe impl Sync for Cuda {}

static CUDA: std::sync::OnceLock<std::result::Result<Cuda, String>> = std::sync::OnceLock::new();

impl Cuda {
    /// The process-wide CUDA driver handle, loaded once and kept.
    pub fn get() -> Result<&'static Cuda> {
        CUDA.get_or_init(|| Cuda::load().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn load() -> Result<Self> {
        unsafe {
            let lib = Library::new("libcuda.so.1")?;
            macro_rules! sym {
                ($n:literal) => {
                    *lib.get(concat!($n, "\0").as_bytes())?
                };
            }
            Ok(Self {
                ctx_push: sym!("cuCtxPushCurrent_v2"),
                ctx_pop: sym!("cuCtxPopCurrent_v2"),
                egl_register: sym!("cuGraphicsEGLRegisterImage"),
                egl_frame: sym!("cuGraphicsResourceGetMappedEglFrame"),
                unregister: sym!("cuGraphicsUnregisterResource"),
                memcpy2d: sym!("cuMemcpy2D_v2"),
                import_external_memory: sym!("cuImportExternalMemory"),
                external_memory_mipmapped_array: sym!("cuExternalMemoryGetMappedMipmappedArray"),
                mipmapped_array_level: sym!("cuMipmappedArrayGetLevel"),
                mipmapped_array_destroy: sym!("cuMipmappedArrayDestroy"),
                destroy_external_memory: sym!("cuDestroyExternalMemory"),
                module_load_data: sym!("cuModuleLoadData"),
                module_unload: sym!("cuModuleUnload"),
                module_get_function: sym!("cuModuleGetFunction"),
                launch_kernel: sym!("cuLaunchKernel"),
                tex_create: sym!("cuTexObjectCreate"),
                tex_destroy: sym!("cuTexObjectDestroy"),
                mem_alloc_pitch: sym!("cuMemAllocPitch_v2"),
                mem_free: sym!("cuMemFree_v2"),
                _lib: lib,
            })
        }
    }
}

/// A texture reading 8-bit BGRA texels as integers (point sampling, clamped).
fn texture(cu: &Cuda, res: &ResourceDesc) -> Result<CUtexObject> {
    let td = TextureDesc {
        address_mode: [1; 3],
        flags: 1,
        ..Default::default()
    };
    let mut t = 0;
    check(
        unsafe { (cu.tex_create)(&mut t, res, &td, std::ptr::null()) },
        "texture",
    )?;
    Ok(t)
}

/// A texture over a CUDA array (context current).
pub fn array_texture(cu: &Cuda, array: CUarray) -> Result<CUtexObject> {
    let mut res = [0u64; 16];
    res[0] = array as u64;
    texture(
        cu,
        &ResourceDesc {
            res_type: 0,
            _pad: 0,
            res,
            flags: 0,
            _pad2: 0,
        },
    )
}

/// A texture over pitched BGRA device memory (context current).
pub fn pitch_texture(
    cu: &Cuda,
    ptr: CUdeviceptr,
    w: u32,
    h: u32,
    pitch: usize,
) -> Result<CUtexObject> {
    let mut res = [0u64; 16];
    res[0] = ptr;
    res[1] = 1 | (4 << 32); // unsigned int8, four channels
    res[2] = w as u64;
    res[3] = h as u64;
    res[4] = pitch as u64;
    texture(
        cu,
        &ResourceDesc {
            res_type: 3,
            _pad: 0,
            res,
            flags: 0,
            _pad2: 0,
        },
    )
}

/// BGRA -> NV12 in CUDA (`cuda/nv12.cu`): NVENC then takes 12-bit pictures
/// instead of 32-bit ones, which shrinks every surface it keeps for
/// lookahead (4K: 12 MB instead of 33 MB each).
pub struct Nv12 {
    module: CUmodule,
    func: CUfunction,
}

const NV12_PTX: &[u8] = concat!(include_str!("../cuda/nv12.ptx"), "\0").as_bytes();

impl Nv12 {
    /// Load the kernel into the current context.
    pub fn load(cu: &Cuda) -> Result<Self> {
        let mut module = std::ptr::null_mut();
        check(
            unsafe { (cu.module_load_data)(&mut module, NV12_PTX.as_ptr().cast()) },
            "load NV12 kernel",
        )?;
        let mut func = std::ptr::null_mut();
        let r = unsafe { (cu.module_get_function)(&mut func, module, c"bgra_to_nv12".as_ptr()) };
        if r != 0 {
            unsafe { (cu.module_unload)(module) };
            check(r, "NV12 kernel")?;
        }
        Ok(Self { module, func })
    }

    /// Convert `src` (w x h) into the NV12 planes, on the legacy default
    /// stream (the one FFmpeg's NVENC encodes on, so the encode follows).
    #[allow(clippy::too_many_arguments)]
    pub fn convert(
        &self,
        cu: &Cuda,
        src: CUtexObject,
        (w, h): (u32, u32),
        y: CUdeviceptr,
        y_pitch: usize,
        uv: CUdeviceptr,
        uv_pitch: usize,
    ) -> Result<()> {
        let (mut src, mut wi, mut hi) = (src, w as i32, h as i32);
        let (mut y, mut yp, mut uv, mut uvp) = (y, y_pitch as u64, uv, uv_pitch as u64);
        let mut args: [*mut c_void; 7] = [
            (&raw mut src).cast(),
            (&raw mut wi).cast(),
            (&raw mut hi).cast(),
            (&raw mut y).cast(),
            (&raw mut yp).cast(),
            (&raw mut uv).cast(),
            (&raw mut uvp).cast(),
        ];
        let (bw, bh) = (32u32, 8u32);
        let (gx, gy) = (w.div_ceil(2).div_ceil(bw), h.div_ceil(2).div_ceil(bh));
        check(
            unsafe {
                (cu.launch_kernel)(
                    self.func,
                    gx,
                    gy,
                    1,
                    bw,
                    bh,
                    1,
                    0,
                    std::ptr::null_mut(),
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            },
            "NV12 kernel launch",
        )
    }

    /// Unload (context current).
    pub fn unload(self, cu: &Cuda) {
        unsafe { (cu.module_unload)(self.module) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn struct_layouts_match_cuda_h() {
        assert_eq!(std::mem::size_of::<super::ResourceDesc>(), 144);
        assert_eq!(std::mem::offset_of!(super::ResourceDesc, res), 8);
        assert_eq!(std::mem::offset_of!(super::ResourceDesc, flags), 136);
        assert_eq!(std::mem::size_of::<super::TextureDesc>(), 104);
        assert_eq!(std::mem::offset_of!(super::TextureDesc, filter_mode), 12);
        assert_eq!(std::mem::offset_of!(super::TextureDesc, flags), 16);
        assert_eq!(std::mem::size_of::<super::ExternalMemoryHandleDesc>(), 104);
        assert_eq!(std::mem::offset_of!(super::ExternalMemoryHandleDesc, fd), 8);
        assert_eq!(
            std::mem::offset_of!(super::ExternalMemoryHandleDesc, size),
            24
        );
        assert_eq!(
            std::mem::offset_of!(super::ExternalMemoryHandleDesc, flags),
            32
        );
        assert_eq!(
            std::mem::offset_of!(super::ExternalMemoryMipmappedArrayDesc, levels),
            48
        );
        assert_eq!(std::mem::size_of::<super::Array3dDesc>(), 40);
        assert_eq!(
            std::mem::size_of::<super::ExternalMemoryMipmappedArrayDesc>(),
            120
        );
    }
}
