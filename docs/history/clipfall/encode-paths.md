# Research: encode and import paths across GPUs (21 Nov 2026)

Desk research by a research agent. **[P]** means primary source or code, **[S]** a secondary report, **[?]** unverified or reasoning.

## How others convert and encode

- **GSR and OBS:** both convert RGB to NV12/P010 in **their own GL shader**, writing straight into the encoder's surface [P].
  - VA-API: `av_hwframe_get_buffer`, then `vaExportSurfaceHandle(DRM_PRIME_2, SEPARATE_LAYERS)`, then one EGLImage per plane, then a shader pass.
  - GSR NVIDIA: GL textures, then `cuGraphicsGLRegisterImage`, then a copy into FFmpeg CUDA frames [S]. That's equivalent to Moment's current path.
  - Neither uses `av_hwframe_map` from DRM_PRIME.
- **AMD and Intel conversion options:**
  1. Our own shader into an exported VA surface. Proven, and the same on every vendor.
  2. VA-API VPP (fixed-function on Intel iHD, a shader on radeonsi).
  3. radeonsi EFC: RGB input on VCN 2.0+ [S], with a history of colour bugs.
- **VA-API traps:**
  - Negotiate PipeWire modifiers the driver accepts, or the stream falls back to SHM (OBS #13669).
  - Fedora and openSUSE Mesa disable H.264/HEVC VA-API, but AV1 is unaffected [?], which favours AV1 first.
- **NVIDIA:**
  - NVENC registers `CUdeviceptr`, `CUarray` and GL textures. It accepts ARGB, converting internally with CUDA [P].
  - A possible improvement: cache each buffer's mapped `CUarray` and feed the raw NVENC API, dropping the `cuMemcpy2D` copy [?]. Alternatively, own the NV12/P010 conversion for deterministic colour.
  - nv-codec-headers SDK 13.1 needs driver 610+, so pin older headers for older drivers [P].
- **Vulkan Video encode (2026):**
  - FFmpeg has `h264_vulkan`, `hevc_vulkan` and `av1_vulkan` (8.0+), with early failures reported.
  - ANV AV1 encode is in Mesa 26.3-devel; RADV H.264/HEVC encode since 24.1; RADV AV1 unknown; NVIDIA H.264/HEVC yes, AV1 probably.
  - Not yet a single cross-vendor path. Build it as an experimental backend.

## Fallbacks

- SVT-AV1 (BSD-3-Clear) for CPU encoding.
- x264 is GPL, so avoid it. OpenH264 is a possible H.264 software fallback.
- CPU readback is unavoidable for SHM streams, modifier mismatches, cross-GPU DMA-BUFs and missing encoders. Read back after NV12 conversion, which moves half the bytes.

## Licensing (source-available, non-OSI)

- Commercial-redistribution restrictions are "further restrictions" under the GPL, so it's the same as the proprietary case: no GPL code or linking in distributed builds.
- Licences: nv-codec-headers, libva and AMF are MIT; SVT-AV1 BSD-3-Clear; GSR GPLv3 (techniques only, no code).
- Arch FFmpeg 9.1 is `--enable-gpl`, and dlopen doesn't clearly escape that.
- An LGPL FFmpeg keeps nvenc, vaapi and vulkan.
- While the repo is GPLv3, GPL deps are legal, but each one makes the planned relicence harder.
- Options, ranked:
  1. Raw NVENC, libva and Vulkan via MIT headers plus a small permissive muxer.
  2. A bundled LGPL FFmpeg.
  3. The distro libavcodec. Avoid it.

## Experimental ideas that could beat GSR

- **NVENC quality features:** lookahead (recording tolerates latency), spatial and temporal AQ, multipass and UHQ tuning, and 10-bit AV1 on Ada (less banding at the same bitrate).
- **Split-frame encoding** across several NVENCs for 4K240.
- **Vulkan-layer game capture:** game-rate frames, HDR, no compositor cost. The portal is 8-bit sRGB on KWin.
- **Frame selection:** choose frames by PTS with damage metadata (VFR) instead of encoding at refresh and decimating.

## Sources

- https://git.dec05eba.com/gpu-screen-recorder/plain/src/encoder/video/vaapi.c
- https://github.com/obsproject/obs-studio/blob/master/plugins/obs-ffmpeg/obs-ffmpeg-vaapi.c
- https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html
- https://docs.nvidia.com/video-technologies/video-codec-sdk/13.1/read-me/index.html
- https://github.com/FFmpeg/nv-codec-headers
- https://github.com/intel/libva/blob/master/COPYING
- https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/master/LICENSE.txt
- https://www.phoronix.com/news/AMD-EFC-VCN-2.0-Mesa
- https://phoronix.com/news/Intel-DG2-Vulkan-Video-AV1
- https://Phoronix.com/news/RADV-Vulkan-VIdeo-H265-H264
- https://www.khronos.org/news/permalink/vulkan-releases-1.4.327-with-valves-vendor-extension-rgb-to-ycbcr-encoding-extension
- https://ffmpeg.org/doxygen/8.0/vulkan__encode__av1_8c.html
- https://gitlab.archlinux.org/archlinux/packaging/packages/ffmpeg/-/blob/main/PKGBUILD
- https://gitlab.com/AOMediaCodec/SVT-AV1/-/blob/master/LICENSE.md
- https://bugs.kde.org/show_bug.cgi?id=480561
