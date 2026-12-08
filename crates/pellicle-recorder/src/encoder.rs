//! NVENC through FFmpeg on CUDA hardware frames. Output packets carry
//! presentation times in microseconds (encoder time base 1/1_000_000).

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::Arc;

use anyhow::{Result, bail};
use ffmpeg_sys_next as ff;

use crate::cuda::CUcontext;
use crate::ring::Packet;

pub const TIME_BASE: ff::AVRational = ff::AVRational {
    num: 1,
    den: 1_000_000,
};

/// Encoder name for a Clipfall codec setting.
pub fn encoder_name(codec: &str) -> &'static str {
    match codec {
        "hevc" | "h265" | "hevc_10bit" | "hevc_hdr" => "hevc_nvenc",
        "h264" => "h264_nvenc",
        _ => "av1_nvenc",
    }
}

/// How NVENC encodes: its preset, tuning, quality level and the tools on top.
/// Names are FFmpeg's (`ffmpeg -h encoder=av1_nvenc`).
#[derive(Clone, Debug, PartialEq)]
pub struct Tuning {
    /// `p1` (fastest) to `p7` (best).
    pub preset: String,
    /// `hq`, `uhq`, `ll`, `ull` or `lossless`.
    pub tune: String,
    /// Constant-quality level (VBR with `cq`); ignored for lossless.
    pub cq: u32,
    pub spatial_aq: bool,
    pub temporal_aq: bool,
    /// Frames of rate-control lookahead (0: none). Delays packets.
    pub lookahead: u32,
    /// `disabled`, `qres` or `fullres`.
    pub multipass: String,
    /// Encode 8-bit input as 10-bit (`highbitdepth`; HEVC's `main10`
    /// profile alone only relabels 8-bit samples).
    pub high_bit_depth: bool,
}

impl Tuning {
    /// What a Clipfall quality setting has meant so far: p5, `hq`, VBR at
    /// the quality's CQ, no extra tools. `lossless` is for reference captures.
    pub fn for_quality(quality: &str) -> Self {
        let lossless = quality == "lossless";
        Self {
            preset: if lossless { "p7" } else { "p5" }.into(),
            tune: if lossless { "lossless" } else { "hq" }.into(),
            cq: cq_for(quality),
            spatial_aq: false,
            temporal_aq: false,
            lookahead: 0,
            multipass: "disabled".into(),
            high_bit_depth: false,
        }
    }

    /// FFmpeg encoder options for these settings.
    fn options(&self, codec: &str) -> Vec<(&'static str, String)> {
        let mut o = vec![
            ("preset", self.preset.clone()),
            ("tune", self.tune.clone()),
            ("forced-idr", "1".into()),
        ];
        if self.tune == "lossless" {
            return o;
        }
        o.extend([
            ("rc", "vbr".to_string()),
            ("cq", self.cq.to_string()),
            ("spatial-aq", (self.spatial_aq as u8).to_string()),
            ("temporal-aq", (self.temporal_aq as u8).to_string()),
            ("rc-lookahead", self.lookahead.to_string()),
            ("multipass", self.multipass.clone()),
        ]);
        if self.high_bit_depth && encoder_name(codec) != "h264_nvenc" {
            o.push(("highbitdepth", "1".into()));
        }
        o
    }
}

/// The encoder priority for a config: `quality`, `balanced`, `small` or
/// `low_gpu`, or (empty) what the old quality name meant.
pub fn priority_of(priority: &str, quality: &str) -> &'static str {
    match priority {
        "quality" => "quality",
        "small" => "small",
        "low_gpu" => "low_gpu",
        "balanced" => "balanced",
        _ => match quality {
            "ultra" => "quality",
            "high" | "medium" => "small",
            _ => "balanced",
        },
    }
}

/// Keyframe interval for a priority (the encoder study: a 2 s GOP is 9%
/// smaller than 1 s; saves cut on keyframes, so at most a GOP extra).
pub fn gop_us(priority: &str) -> i64 {
    match priority {
        "low_gpu" | "quality" | "balanced" | "small" => 2_000_000,
        _ => 1_000_000,
    }
}

/// A priority's NVENC settings, best first: each later entry drops a tool
/// an older GPU or driver may lack (multipass, lookahead, AQ), so opening
/// falls down the list until one works. Tools from the encoder study
/// (`docs/perf/encoder-study.md`). Quality levels stay the old qualities'
/// CQs (ultra 19, very high 23, high 27) until the game references are
/// measured; 10-bit stays opt-in until exports take 10-bit input.
pub fn tunings_for(priority: &str, codec: &str) -> Vec<Tuning> {
    let cq = |c: u32| c;
    let t = |preset: &str, tune: &str, cq: u32, la: u32, mp: &str, hbd: bool, taq: bool| Tuning {
        preset: preset.into(),
        tune: tune.into(),
        cq,
        spatial_aq: false,
        temporal_aq: taq,
        lookahead: la,
        multipass: mp.into(),
        high_bit_depth: hbd && encoder_name(codec) != "h264_nvenc",
        // (`hbd` is false in every list for now: see above.)
    };
    let mut v = match priority {
        "quality" => vec![
            t("p6", "hq", cq(19), 8, "qres", false, true),
            t("p6", "hq", cq(19), 8, "disabled", false, false),
            t("p5", "hq", cq(19), 0, "disabled", false, false),
        ],
        "small" => vec![
            t("p5", "hq", cq(27), 8, "qres", false, false),
            t("p5", "hq", cq(27), 8, "disabled", false, false),
            t("p5", "hq", cq(27), 0, "disabled", false, false),
        ],
        "low_gpu" => vec![
            t("p1", "ll", cq(23), 0, "disabled", false, false),
            t("p1", "hq", cq(23), 0, "disabled", false, false),
        ],
        _ => vec![
            t("p5", "hq", cq(23), 8, "disabled", false, false),
            t("p5", "hq", cq(23), 0, "disabled", false, false),
        ],
    };
    v.dedup();
    v
}

/// Constant-quality level for a Clipfall quality setting (lower is better).
pub fn cq_for(quality: &str) -> u32 {
    match quality {
        "ultra" => 19,
        "very_high" => 23,
        "high" => 27,
        _ => 31,
    }
}

pub(crate) fn check(r: i32, what: &str) -> Result<()> {
    if r < 0 {
        let mut buf = [0 as libc::c_char; 128];
        unsafe { ff::av_strerror(r, buf.as_mut_ptr(), buf.len()) };
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        bail!("{what}: {msg}");
    }
    Ok(())
}

/// Codec parameters for muxing, owned and safe to hand to another thread.
pub struct StreamParams {
    par: *mut ff::AVCodecParameters,
}

// SAFETY: the parameters are an owned copy, only read after construction.
unsafe impl Send for StreamParams {}
unsafe impl Sync for StreamParams {}

impl StreamParams {
    /// Copy the parameters of an opened codec context.
    pub(crate) fn from_ctx(ctx: *const ff::AVCodecContext) -> Result<Self> {
        unsafe {
            let par = ff::avcodec_parameters_alloc();
            let me = Self { par };
            check(
                ff::avcodec_parameters_from_context(par, ctx),
                "codec parameters",
            )?;
            Ok(me)
        }
    }

    /// Copy existing parameters (tests: a demuxed stream's).
    #[cfg(test)]
    pub(crate) fn from_par(src: *const ff::AVCodecParameters) -> Result<Self> {
        unsafe {
            let par = ff::avcodec_parameters_alloc();
            let me = Self { par };
            check(ff::avcodec_parameters_copy(par, src), "codec parameters")?;
            Ok(me)
        }
    }

    pub fn as_ptr(&self) -> *const ff::AVCodecParameters {
        self.par
    }

    /// Whether packets made with `other` can follow packets made with these
    /// in one file: same codec, picture size, pixel format and headers.
    pub fn same_stream(&self, other: &StreamParams) -> bool {
        unsafe {
            let (a, b) = (&*self.par, &*other.par);
            let extra = |p: &ff::AVCodecParameters| {
                if p.extradata.is_null() || p.extradata_size <= 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(p.extradata, p.extradata_size as usize)
                }
            };
            a.codec_id == b.codec_id
                && a.width == b.width
                && a.height == b.height
                && a.format == b.format
                && extra(a) == extra(b)
        }
    }
}

impl Drop for StreamParams {
    fn drop(&mut self) {
        unsafe { ff::avcodec_parameters_free(&mut self.par) };
    }
}

pub struct Encoder {
    ctx: *mut ff::AVCodecContext,
    device: *mut ff::AVBufferRef,
    frames: *mut ff::AVBufferRef,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    pub cuda_ctx: CUcontext,
    /// The NV12 kernel when surfaces are NV12; `None`: BGRA surfaces
    /// (NVENC converts), when the kernel can't load on this driver.
    nv12: Option<crate::cuda::Nv12>,
}

impl Encoder {
    pub fn new(codec: &str, tuning: &Tuning, w: u32, h: u32, fps: u32) -> Result<Self> {
        unsafe {
            let mut device = ptr::null_mut();
            let mut opts = ptr::null_mut();
            ff::av_dict_set(&mut opts, c"primary_ctx".as_ptr(), c"1".as_ptr(), 0);
            let r = ff::av_hwdevice_ctx_create(
                &mut device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                c"0".as_ptr(),
                opts,
                0,
            );
            ff::av_dict_free(&mut opts);
            check(r, "CUDA device")?;
            let devctx = (*device).data as *mut ff::AVHWDeviceContext;
            // AVCUDADeviceContext starts with `CUcontext cuda_ctx`.
            let cuda_ctx = *((*devctx).hwctx as *mut CUcontext);

            // NV12 surfaces: lookahead keeps up to ~14 of them, and at 4K
            // NV12 is 12 MB against BGRA's 33 MB (811 -> 577 MiB in all).
            let nv12 = crate::cuda::Cuda::get().ok().and_then(|cu| {
                (cu.ctx_push)(cuda_ctx);
                let k = crate::cuda::Nv12::load(cu);
                let mut o = ptr::null_mut();
                (cu.ctx_pop)(&mut o);
                k.map_err(|e| tracing::info!("native recorder: BGRA input to NVENC ({e:#})"))
                    .ok()
            });

            let mut frames = ff::av_hwframe_ctx_alloc(device);
            let fc = (*frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            (*fc).sw_format = if nv12.is_some() {
                ff::AVPixelFormat::AV_PIX_FMT_NV12
            } else {
                ff::AVPixelFormat::AV_PIX_FMT_BGR0
            };
            (*fc).width = w as i32;
            (*fc).height = h as i32;
            if let Err(e) = check(ff::av_hwframe_ctx_init(frames), "CUDA frames") {
                ff::av_buffer_unref(&mut frames);
                unload_nv12(nv12, cuda_ctx);
                ff::av_buffer_unref(&mut device);
                return Err(e);
            }

            let name = CString::new(encoder_name(codec))?;
            let c = ff::avcodec_find_encoder_by_name(name.as_ptr());
            if c.is_null() {
                ff::av_buffer_unref(&mut frames);
                unload_nv12(nv12, cuda_ctx);
                ff::av_buffer_unref(&mut device);
                bail!("FFmpeg has no {}", encoder_name(codec));
            }
            let ctx = ff::avcodec_alloc_context3(c);
            (*ctx).width = w as i32;
            (*ctx).height = h as i32;
            (*ctx).time_base = TIME_BASE;
            (*ctx).framerate = ff::AVRational {
                num: fps as i32,
                den: 1,
            };
            (*ctx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            (*ctx).hw_frames_ctx = ff::av_buffer_ref(frames);
            // Keyframes are forced by time; keep the encoder's own GOP long.
            (*ctx).gop_size = (fps * 10) as i32;
            (*ctx).max_b_frames = 0;
            (*ctx).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            // Explicit rate control: constant quality without a bitrate
            // target or cap (FFmpeg's default `b` would otherwise apply).
            (*ctx).bit_rate = 0;
            (*ctx).rc_max_rate = 0;
            // BT.709 limited range. NVENC's own RGB -> YUV conversion follows
            // the matrix tagged here (untagged it uses BT.601, which players
            // that assume BT.709 for HD showed with shifted colours).
            (*ctx).colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            (*ctx).color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            (*ctx).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            (*ctx).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            let mut o = ptr::null_mut();
            for (k, v) in tuning.options(codec) {
                let (k, v) = (CString::new(k)?, CString::new(v)?);
                ff::av_dict_set(&mut o, k.as_ptr(), v.as_ptr(), 0);
            }
            let r = ff::avcodec_open2(ctx, c, &mut o);
            ff::av_dict_free(&mut o);
            let mut enc = Self {
                ctx,
                device,
                frames,
                frame: ff::av_frame_alloc(),
                pkt: ff::av_packet_alloc(),
                cuda_ctx,
                nv12,
            };
            check(r, "open encoder")?;
            let _ = &mut enc;
            Ok(enc)
        }
    }

    pub fn params(&self) -> Result<StreamParams> {
        unsafe {
            let par = ff::avcodec_parameters_alloc();
            check(
                ff::avcodec_parameters_from_context(par, self.ctx),
                "codec parameters",
            )?;
            Ok(StreamParams { par })
        }
    }

    /// Whether pictures go in through [`Self::convert_next`] (NV12 surfaces)
    /// rather than a copy into [`Self::next_surface`] (BGRA surfaces).
    pub fn takes_nv12(&self) -> bool {
        self.nv12.is_some()
    }

    /// Convert a BGRA texture (w x h) into the next pooled NV12 frame
    /// (CUDA context current); then [`Self::submit`].
    pub fn convert_next(&mut self, src: crate::cuda::CUtexObject, size: (u32, u32)) -> Result<()> {
        let cu = crate::cuda::Cuda::get()?;
        unsafe {
            ff::av_frame_unref(self.frame);
            check(
                ff::av_hwframe_get_buffer(self.frames, self.frame, 0),
                "frame buffer",
            )?;
            let f = &*self.frame;
            self.nv12.as_ref().expect("NV12 surfaces").convert(
                cu,
                src,
                size,
                f.data[0] as u64,
                f.linesize[0] as usize,
                f.data[1] as u64,
                f.linesize[1] as usize,
            )
        }
    }

    /// A pooled BGRA CUDA frame to copy the next picture into: (device pointer, pitch).
    pub fn next_surface(&mut self) -> Result<(u64, usize)> {
        unsafe {
            ff::av_frame_unref(self.frame);
            check(
                ff::av_hwframe_get_buffer(self.frames, self.frame, 0),
                "frame buffer",
            )?;
            Ok((
                (*self.frame).data[0] as u64,
                (*self.frame).linesize[0] as usize,
            ))
        }
    }

    /// Encode the surface from `next_surface` at `pts_us`; finished packets go to `out`.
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

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.frames);
            unload_nv12(self.nv12.take(), self.cuda_ctx);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

/// Unload the NV12 kernel while its context (held by the device) lives.
fn unload_nv12(k: Option<crate::cuda::Nv12>, ctx: CUcontext) {
    let (Some(k), Ok(cu)) = (k, crate::cuda::Cuda::get()) else {
        return;
    };
    unsafe {
        (cu.ctx_push)(ctx);
        k.unload(cu);
        let mut o = ptr::null_mut();
        (cu.ctx_pop)(&mut o);
    }
}

pub const AUDIO_RATE: i32 = 48_000;
pub const AUDIO_CHANNELS: i32 = 2;
const OPUS_FRAME: usize = 960; // 20 ms at 48 kHz

/// Opus encoder for one audio track. Takes interleaved stereo f32 at 48 kHz
/// with the capture time of the first sample, keeps the track continuous
/// (silence fills gaps) and emits packets on the shared microsecond clock.
pub struct AudioEncoder {
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    stream: u8,
    fifo: Vec<f32>,
    /// Time of the first sample in `fifo`, once anything has arrived.
    fifo_pts: Option<i64>,
}

// SAFETY: used only on the capture thread that created it.
unsafe impl Send for AudioEncoder {}

/// Below this gap, incoming audio is treated as contiguous (capture jitter).
const GAP_TOLERANCE_US: i64 = 40_000;

impl AudioEncoder {
    pub fn new(stream: u8) -> Result<Self> {
        unsafe {
            let mut c = ff::avcodec_find_encoder_by_name(c"libopus".as_ptr());
            if c.is_null() {
                c = ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_OPUS);
            }
            if c.is_null() {
                bail!("FFmpeg has no Opus encoder");
            }
            let ctx = ff::avcodec_alloc_context3(c);
            (*ctx).sample_rate = AUDIO_RATE;
            (*ctx).sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLT;
            ff::av_channel_layout_default(&mut (*ctx).ch_layout, AUDIO_CHANNELS);
            (*ctx).bit_rate = 160_000;
            (*ctx).time_base = TIME_BASE;
            (*ctx).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            let r = ff::avcodec_open2(ctx, c, ptr::null_mut());
            let mut me = Self {
                ctx,
                frame: ff::av_frame_alloc(),
                pkt: ff::av_packet_alloc(),
                stream,
                fifo: Vec::with_capacity(OPUS_FRAME * 4),
                fifo_pts: None,
            };
            check(r, "open Opus encoder")?;
            let _ = &mut me;
            Ok(me)
        }
    }

    pub fn params(&self) -> Result<StreamParams> {
        unsafe {
            let par = ff::avcodec_parameters_alloc();
            check(
                ff::avcodec_parameters_from_context(par, self.ctx),
                "audio parameters",
            )?;
            Ok(StreamParams { par })
        }
    }

    fn samples_to_us(n_frames: usize) -> i64 {
        n_frames as i64 * 1_000_000 / AUDIO_RATE as i64
    }

    /// Add captured samples whose first sample was heard at `pts_us`.
    pub fn push(
        &mut self,
        samples: &[f32],
        pts_us: i64,
        out: &mut impl FnMut(Packet),
    ) -> Result<()> {
        let ch = AUDIO_CHANNELS as usize;
        match self.fifo_pts {
            None => self.fifo_pts = Some(pts_us),
            Some(start) => {
                let expected = start + Self::samples_to_us(self.fifo.len() / ch);
                let gap = pts_us - expected;
                if gap > GAP_TOLERANCE_US {
                    // The source was silent (or paused): fill with silence.
                    let frames = (gap * AUDIO_RATE as i64 / 1_000_000) as usize;
                    self.fifo.resize(self.fifo.len() + frames * ch, 0.0);
                } else if gap < -4 * GAP_TOLERANCE_US {
                    // Clock jumped backwards relative to our count: re-anchor.
                    self.flush_frames(out)?;
                    self.fifo.clear();
                    self.fifo_pts = Some(pts_us);
                }
            }
        }
        self.fifo.extend_from_slice(samples);
        self.flush_frames(out)
    }

    /// Fill silence up to `now_us` when nothing has arrived for a while, so a
    /// silent track still covers the video.
    pub fn pad_to(&mut self, now_us: i64, out: &mut impl FnMut(Packet)) -> Result<()> {
        let ch = AUDIO_CHANNELS as usize;
        let Some(start) = self.fifo_pts else {
            self.fifo_pts = Some(now_us);
            return Ok(());
        };
        let end = start + Self::samples_to_us(self.fifo.len() / ch);
        if now_us - end > 4 * GAP_TOLERANCE_US {
            let frames = ((now_us - end) * AUDIO_RATE as i64 / 1_000_000) as usize;
            self.fifo.resize(self.fifo.len() + frames * ch, 0.0);
            self.flush_frames(out)?;
        }
        Ok(())
    }

    fn flush_frames(&mut self, out: &mut impl FnMut(Packet)) -> Result<()> {
        let ch = AUDIO_CHANNELS as usize;
        while self.fifo.len() >= OPUS_FRAME * ch {
            let pts = self.fifo_pts.expect("anchored");
            unsafe {
                if (*self.frame).buf[0].is_null() {
                    (*self.frame).nb_samples = OPUS_FRAME as i32;
                    (*self.frame).format = ff::AVSampleFormat::AV_SAMPLE_FMT_FLT as i32;
                    (*self.frame).sample_rate = AUDIO_RATE;
                    ff::av_channel_layout_default(&mut (*self.frame).ch_layout, AUDIO_CHANNELS);
                    check(ff::av_frame_get_buffer(self.frame, 0), "audio frame")?;
                } else {
                    // Reuse the buffer (a new one only if the encoder still
                    // holds the last).
                    check(ff::av_frame_make_writable(self.frame), "audio frame")?;
                }
                std::ptr::copy_nonoverlapping(
                    self.fifo.as_ptr(),
                    (*self.frame).data[0] as *mut f32,
                    OPUS_FRAME * ch,
                );
                (*self.frame).pts = pts;
                check(ff::avcodec_send_frame(self.ctx, self.frame), "encode audio")?;
            }
            self.fifo.drain(..OPUS_FRAME * ch);
            self.fifo_pts = Some(pts + Self::samples_to_us(OPUS_FRAME));
            self.drain(out)?;
        }
        Ok(())
    }

    fn drain(&mut self, out: &mut impl FnMut(Packet)) -> Result<()> {
        unsafe {
            loop {
                let r = ff::avcodec_receive_packet(self.ctx, self.pkt);
                if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
                    return Ok(());
                }
                check(r, "encoded audio packet")?;
                let p = &*self.pkt;
                out(Packet {
                    stream: self.stream,
                    pts_us: p.pts,
                    key: true,
                    data: Arc::from(std::slice::from_raw_parts(p.data, p.size as usize)),
                    disk: None,
                });
                ff::av_packet_unref(self.pkt);
            }
        }
    }
}

impl Drop for AudioEncoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::*;

    fn get<'a>(o: &'a [(&'static str, String)], k: &str) -> Option<&'a str> {
        o.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn quality_settings_keep_their_meaning() {
        let o = Tuning::for_quality("very_high").options("av1");
        assert_eq!(get(&o, "preset"), Some("p5"));
        assert_eq!(get(&o, "tune"), Some("hq"));
        assert_eq!(get(&o, "rc"), Some("vbr"));
        assert_eq!(get(&o, "cq"), Some("23"));
        assert_eq!(get(&o, "multipass"), Some("disabled"));
        assert_eq!(get(&o, "highbitdepth"), None);
    }

    #[test]
    fn priorities_and_their_fallbacks() {
        assert_eq!(priority_of("", "ultra"), "quality");
        assert_eq!(priority_of("", "very_high"), "balanced");
        assert_eq!(priority_of("", "medium"), "small");
        assert_eq!(priority_of("low_gpu", "ultra"), "low_gpu");
        for p in ["quality", "balanced", "small", "low_gpu"] {
            let av1 = tunings_for(p, "av1");
            assert!(av1.len() >= 2, "{p}: a fallback");
            // The last entry uses nothing an older GPU may lack.
            let last = av1.last().unwrap();
            assert!(!last.high_bit_depth && last.multipass == "disabled" && last.lookahead == 0);
            assert!(!last.spatial_aq && !last.temporal_aq);
            // The old qualities' levels, the same for every codec; 10-bit opt-in.
            let hevc = tunings_for(p, "hevc");
            assert_eq!(hevc[0].cq, av1[0].cq);
            assert!(av1.iter().chain(&hevc).all(|t| !t.high_bit_depth));
        }
        assert!(tunings_for("small", "av1")[0].cq > tunings_for("quality", "av1")[0].cq);
        assert_eq!(tunings_for("balanced", "av1")[0].cq, cq_for("very_high"));
        assert_eq!(gop_us("balanced"), 2_000_000);
    }

    #[test]
    fn lossless_and_high_bit_depth() {
        let o = Tuning::for_quality("lossless").options("hevc");
        assert_eq!(get(&o, "tune"), Some("lossless"));
        assert_eq!(get(&o, "cq"), None, "no rate control for lossless");
        let mut t = Tuning::for_quality("high");
        t.high_bit_depth = true;
        assert_eq!(get(&t.options("av1"), "highbitdepth"), Some("1"));
        assert_eq!(get(&t.options("hevc"), "highbitdepth"), Some("1"));
        assert_eq!(get(&t.options("h264"), "highbitdepth"), None);
    }
}
