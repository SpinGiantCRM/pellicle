//! VA-API encoding through FFmpeg (AMD and Intel). The encoder's NV12
//! surfaces are exported as DMA-BUFs so the conversion stage can draw into
//! them directly; nothing passes through system memory.

use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_sys_next as ff;
use libloading::Library;

use crate::egl::Plane;
use crate::encoder::{StreamParams, TIME_BASE, check};
use crate::ring::Packet;

pub type VASurfaceID = u32;
type VADisplay = *mut c_void;
type VAStatus = i32;

const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
const VA_EXPORT_SURFACE_WRITE_ONLY: u32 = 0x0002;
const VA_EXPORT_SURFACE_SEPARATE_LAYERS: u32 = 0x0004;

#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeObject {
    fd: i32,
    size: u32,
    modifier: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeLayer {
    drm_format: u32,
    num_planes: u32,
    object_index: [u32; 4],
    offset: [u32; 4],
    pitch: [u32; 4],
}

#[repr(C)]
struct PrimeDescriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    num_objects: u32,
    objects: [PrimeObject; 4],
    num_layers: u32,
    layers: [PrimeLayer; 4],
}

struct Va {
    _lib: Library,
    export: unsafe extern "C" fn(VADisplay, VASurfaceID, u32, u32, *mut c_void) -> VAStatus,
    sync: unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus,
}

static VA: OnceLock<std::result::Result<Va, String>> = OnceLock::new();

fn va() -> Result<&'static Va> {
    VA.get_or_init(|| unsafe {
        let lib = Library::new("libva.so.2").map_err(|e| e.to_string())?;
        Ok(Va {
            export: *lib
                .get(b"vaExportSurfaceHandle\0")
                .map_err(|e| e.to_string())?,
            sync: *lib.get(b"vaSyncSurface\0").map_err(|e| e.to_string())?,
            _lib: lib,
        })
    })
    .as_ref()
    .map_err(|e| anyhow!("libva: {e}"))
}

/// One exported plane of an NV12 surface. The caller owns `plane.fd`.
pub struct ExportedPlane {
    pub fourcc: u32,
    pub modifier: u64,
    pub plane: Plane,
}

/// VA-API encoders to try for a codec, best match first.
pub fn encoder_names(codec: &str) -> Vec<&'static str> {
    let first = match codec {
        "hevc" | "h265" | "hevc_10bit" => "hevc_vaapi",
        "h264" => "h264_vaapi",
        _ => "av1_vaapi",
    };
    let mut v = vec![first];
    for n in ["av1_vaapi", "hevc_vaapi", "h264_vaapi"] {
        if n != first {
            v.push(n);
        }
    }
    v
}

/// Constant QP for an encoder profile (see [`crate::config::PROFILES`]),
/// on the encoder's own scale. VA-API has no presets or tools, so only the
/// level differs.
pub fn qp_for(encoder: &str, profile: &str) -> i32 {
    let qp = match profile {
        "quality" | "lossless" => 18,
        "small" => 26,
        _ => 22,
    };
    // AV1's quantiser index runs 0-255 rather than 0-51.
    if encoder.starts_with("av1") {
        qp * 5
    } else {
        qp
    }
}

pub struct VaapiEncoder {
    ctx: *mut ff::AVCodecContext,
    device: *mut ff::AVBufferRef,
    frames: *mut ff::AVBufferRef,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    display: VADisplay,
    pub name: &'static str,
    /// Pool surfaces handed out before (only those can still be in use).
    used: std::collections::HashSet<VASurfaceID>,
}

// SAFETY: used from the capture thread only; moved there whole.
unsafe impl Send for VaapiEncoder {}

impl VaapiEncoder {
    /// Open the first VA-API encoder for `codec` that the device supports.
    pub fn new(node: &str, codec: &str, profile: &str, w: u32, h: u32, fps: u32) -> Result<Self> {
        let mut errors = Vec::new();
        for name in encoder_names(codec) {
            match Self::open(node, name, profile, w, h, fps) {
                Ok(e) => return Ok(e),
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        bail!("no VA-API encoder on {node} ({})", errors.join("; "))
    }

    fn open(
        node: &str,
        name: &'static str,
        profile: &str,
        w: u32,
        h: u32,
        fps: u32,
    ) -> Result<Self> {
        va()?;
        unsafe {
            let cname = CString::new(name)?;
            let c = ff::avcodec_find_encoder_by_name(cname.as_ptr());
            if c.is_null() {
                bail!("not in this FFmpeg");
            }
            let mut device = ptr::null_mut();
            let dev = CString::new(node)?;
            check(
                ff::av_hwdevice_ctx_create(
                    &mut device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    dev.as_ptr(),
                    ptr::null_mut(),
                    0,
                ),
                "VA-API device",
            )?;
            let devctx = (*device).data as *mut ff::AVHWDeviceContext;
            // AVVAAPIDeviceContext starts with `VADisplay display`.
            let display = *((*devctx).hwctx as *mut VADisplay);

            let mut frames = ff::av_hwframe_ctx_alloc(device);
            let fc = (*frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*fc).width = w as i32;
            (*fc).height = h as i32;
            // A fixed pool keeps surface ids stable, so exports can be cached.
            (*fc).initial_pool_size = 16;
            if let Err(e) = check(ff::av_hwframe_ctx_init(frames), "VA-API frames") {
                ff::av_buffer_unref(&mut frames);
                ff::av_buffer_unref(&mut device);
                return Err(e);
            }

            let ctx = ff::avcodec_alloc_context3(c);
            let me = Self {
                ctx,
                device,
                frames,
                frame: ff::av_frame_alloc(),
                pkt: ff::av_packet_alloc(),
                display,
                name,
                used: Default::default(),
            };
            (*ctx).width = w as i32;
            (*ctx).height = h as i32;
            (*ctx).time_base = TIME_BASE;
            (*ctx).framerate = ff::AVRational {
                num: fps as i32,
                den: 1,
            };
            (*ctx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*ctx).hw_frames_ctx = ff::av_buffer_ref(frames);
            // Keyframes are forced by time; keep the encoder's own GOP long.
            (*ctx).gop_size = (fps * 10) as i32;
            (*ctx).max_b_frames = 0;
            (*ctx).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            (*ctx).global_quality = qp_for(name, profile);
            (*ctx).color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            (*ctx).colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            (*ctx).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            (*ctx).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            let mut o = ptr::null_mut();
            ff::av_dict_set(&mut o, c"rc_mode".as_ptr(), c"CQP".as_ptr(), 0);
            let r = ff::avcodec_open2(ctx, c, &mut o);
            ff::av_dict_free(&mut o);
            check(r, "open encoder")?;
            if (*ctx).extradata_size <= 0 {
                bail!("encoder gave no stream headers");
            }
            Ok(me)
        }
    }

    pub fn params(&self) -> Result<Arc<StreamParams>> {
        Ok(Arc::new(StreamParams::from_ctx(self.ctx)?))
    }

    /// The next pooled surface to draw into.
    pub fn next_surface(&mut self) -> Result<VASurfaceID> {
        unsafe {
            ff::av_frame_unref(self.frame);
            check(
                ff::av_hwframe_get_buffer(self.frames, self.frame, 0),
                "surface",
            )?;
            let id = (*self.frame).data[3] as usize as VASurfaceID;
            // A reused surface: the encoder may still be reading it from an
            // earlier frame. A new one has nothing to wait for.
            if !self.used.insert(id) {
                (va()?.sync)(self.display, id);
            }
            Ok(id)
        }
    }

    /// Export a surface's Y (R8) and UV (GR88) planes as DMA-BUFs.
    pub fn export(&self, surface: VASurfaceID) -> Result<[ExportedPlane; 2]> {
        let va = va()?;
        let mut d: PrimeDescriptor = unsafe { std::mem::zeroed() };
        let st = unsafe {
            (va.export)(
                self.display,
                surface,
                VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                VA_EXPORT_SURFACE_WRITE_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                &mut d as *mut _ as *mut c_void,
            )
        };
        if st != 0 {
            bail!("vaExportSurfaceHandle failed ({st})");
        }
        let n = d.num_objects.min(4) as usize;
        let close_all = |d: &PrimeDescriptor| {
            for o in &d.objects[..n] {
                unsafe { libc::close(o.fd) };
            }
        };
        if d.num_layers != 2 {
            close_all(&d);
            bail!("surface exported as {} layers, expected 2", d.num_layers);
        }
        let plane = |l: &PrimeLayer| -> Result<ExportedPlane> {
            let o = d.objects[l.object_index[0] as usize];
            // Each plane gets its own fd so the caller can close them independently.
            let fd = unsafe { libc::dup(o.fd) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("dup");
            }
            Ok(ExportedPlane {
                fourcc: l.drm_format,
                modifier: o.modifier,
                plane: Plane {
                    fd,
                    offset: l.offset[0],
                    stride: l.pitch[0],
                },
            })
        };
        let r = (|| Ok([plane(&d.layers[0])?, plane(&d.layers[1])?]))();
        close_all(&d);
        r
    }

    /// Encode the surface from `next_surface` at `pts_us`.
    pub fn submit(
        &mut self,
        pts_us: i64,
        keyframe: bool,
        out: &mut impl FnMut(Packet),
    ) -> Result<()> {
        unsafe {
            (*self.frame).pts = pts_us;
            (*self.frame).pict_type = if keyframe {
                ff::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                ff::AVPictureType::AV_PICTURE_TYPE_NONE
            };
            // Keep the picture (the next `next_surface` drops it) so it can be repeated.
            check(ff::avcodec_send_frame(self.ctx, self.frame), "encode")?;
        }
        self.drain(out)
    }

    /// Send the last submitted picture again at `pts_us`.
    pub fn repeat(
        &mut self,
        pts_us: i64,
        keyframe: bool,
        out: &mut impl FnMut(Packet),
    ) -> Result<()> {
        unsafe {
            if (*self.frame).buf[0].is_null() {
                return Ok(());
            }
            (*self.frame).pts = pts_us;
            (*self.frame).pict_type = if keyframe {
                ff::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                ff::AVPictureType::AV_PICTURE_TYPE_NONE
            };
            check(ff::avcodec_send_frame(self.ctx, self.frame), "encode")?;
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut impl FnMut(Packet)) -> Result<()> {
        unsafe {
            loop {
                let r = ff::avcodec_receive_packet(self.ctx, self.pkt);
                if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
                    return Ok(());
                }
                check(r, "encoded packet")?;
                let p = &*self.pkt;
                out(Packet {
                    stream: 0,
                    pts_us: p.pts,
                    key: p.flags & ff::AV_PKT_FLAG_KEY != 0,
                    data: Arc::from(std::slice::from_raw_parts(p.data, p.size as usize)),
                    disk: None,
                });
                ff::av_packet_unref(self.pkt);
            }
        }
    }

    pub fn finish(&mut self, out: &mut impl FnMut(Packet)) -> Result<()> {
        unsafe { ff::avcodec_send_frame(self.ctx, ptr::null()) };
        self.drain(out)
    }
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.frames);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

/// Whether libva can be loaded.
pub fn libva_present() -> bool {
    va().is_ok()
}

/// GPU render nodes, in order.
pub fn render_nodes() -> impl Iterator<Item = String> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path().to_string_lossy().into_owned())
                .filter(|p| p.contains("renderD"))
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes.into_iter()
}

/// Render nodes whose VA-API driver can encode (by opening an encoder),
/// probed once per process: GPUs don't come and go, and each probe opens and
/// closes an encoder on every node (a restart used to repeat it).
pub fn encode_nodes() -> Vec<String> {
    static NODES: OnceLock<Vec<String>> = OnceLock::new();
    NODES
        .get_or_init(|| {
            render_nodes()
                .filter(|n| VaapiEncoder::new(n, "h264", "high", 256, 144, 30).is_ok())
                .collect()
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_fallbacks_and_qp() {
        assert_eq!(
            encoder_names("av1"),
            ["av1_vaapi", "hevc_vaapi", "h264_vaapi"]
        );
        assert_eq!(encoder_names("hevc")[0], "hevc_vaapi");
        assert_eq!(
            encoder_names("h264"),
            ["h264_vaapi", "av1_vaapi", "hevc_vaapi"]
        );
        assert_eq!(qp_for("hevc_vaapi", "small"), 26);
        assert_eq!(qp_for("hevc_vaapi", "balanced"), 22);
        assert!(qp_for("av1_vaapi", "small") > 51);
    }

    #[test]
    fn prime_descriptor_layout_matches_libva() {
        // sizeof(VADRMPRIMESurfaceDescriptor) on x86_64.
        assert_eq!(std::mem::size_of::<PrimeDescriptor>(), 312);
    }
}
