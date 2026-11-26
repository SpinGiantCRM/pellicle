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
                _lib: lib,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn struct_layouts_match_cuda_h() {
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
