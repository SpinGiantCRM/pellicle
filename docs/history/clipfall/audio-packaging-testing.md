# Research: audio, packaging, FFmpeg and testing (21 Nov 2026)

Desk research by a research agent. *Proven* means a primary doc or source; *reported* means secondary or uncited.

## PipeWire audio

- **Per-app capture: explicit links, not target properties.** This is the model used by dimtpap's obs-pipewire-audio-capture, read in source (*proven*):
  1. Create a virtual `support.null-audio-sink`.
  2. Watch the registry for `Stream/Output/Audio` nodes.
  3. Match on `application.process.binary`, falling back to `application.name`, then the node name.
  4. Link their ports into the sink with `link-factory`.
  5. Capture the sink by `object.serial`.

  This handles games with several streams, games that restart, and an "everything except app X" mode. https://github.com/dimtpap/obs-pipewire-audio-capture
- **Output monitor and mic:** a capture stream with `target.object`. Add `stream.capture.sink=true` for the monitor and `node.passive=true` so devices can sleep. Match apps by binary, not PID.
- **Tracks:** one track per source: game, mic, and everything else.
- **PulseAudio-only systems:** no full fallback. Every major distro defaults to PipeWire. On a bare PulseAudio system, offer monitor and mic only, or a clear error (*reported*).
- **Flatpak:** there's no audio portal, so the app needs `--filesystem=xdg-run/pipewire-0`, as OBS does. Require a PipeWire patched for CVE-2026-5674.
- **A/V sync:**
  - Screencast `spa_meta_header.pts` is absolute CLOCK_MONOTONIC in ns (*proven*, KWin MR 3993).
  - Audio time is `pw_stream_get_time_n()`'s `now − delay`.
  - Use one session epoch for both.
  - Make audio samples the master clock and resample gently (about ±100 ppm) for drift. *Speculative*: validate on sessions over 60 minutes.
  - Detect `pts=-1` or non-monotonic pts and fall back to arrival time.
- **Codec:** Opus via libopus (BSD) in MKV. Use AAC only at MP4 export, with FFmpeg's native LGPL encoder. libfdk_aac is nonfree.

## Distribution

| Channel | GPU encoder | PipeWire and portal | Updates | Daemon autostart |
| --- | --- | --- | --- | --- |
| Flatpak | VAAPI and Vulkan via `--device=dri`. NVENC needs the GL.nvidia extension matching the host driver (top OBS Flatpak failure) | yes | automatic | Background portal autostart, no systemd unit |
| AppImage | host drivers | host libraries | self-update | XDG autostart or user unit |
| deb, rpm, AUR | best, but Fedora and openSUSE Mesa lack H.264/HEVC VAAPI, so bundle FFmpeg | native | own repos, AUR | systemd user unit |
| Snap | weakest | partial | automatic | limited |

**Recommendation:** Flatpak first, then deb and rpm from our own repo plus an AUR package. Skip Snap.

**Flathub and the licence:** Flathub requires that content "allow legal redistribution" and that source-available submissions are built from source with a sustained commit history (*proven*). Whether a licence requiring permission for commercial redistribution qualifies is **unconfirmed**, so ask the reviewers before relicensing. Flathub also requires disclosure of generative-AI use (October 2026).

## FFmpeg

- **LGPL-only build:**
  - No `--enable-gpl` or `--enable-nonfree`, so no x264, x265, fdk-aac or OpenSSL.
  - Keep nvenc (ffnvcodec headers are MIT), vaapi, vulkan, libopus, libvpx and SVT-AV1/openh264.
  - Avoid `--enable-cuda-nvcc` and libnpp (both nonfree).
  - Check that configure reports LGPL 2.1+.
- **Obligations:**
  - Link dynamically.
  - Ship or offer the exact source and configure flags.
  - Credit FFmpeg in the app.
  - Allow reverse engineering for debugging the library modifications.
- **For Moment:**
  - GPL FFmpeg is fine under today's GPLv3 repo but not under a source-available licence, so commit to an LGPL-only bundled build now.
  - Arch's system FFmpeg is a GPL build. Dev builds link it today; release builds must use our own LGPL build.
  - Allow system libraries only as an opt-in.

## Testing across Linux

- GitHub GPU runners are T4 only (NVIDIA), on Team and Enterprise plans, and CI is blocked anyway.
- Self-hosted boxes on AMD, Intel and NVIDIA, with headless gamescope or nested sway for end-to-end capture.
- VFIO VMs for a distro matrix.
- A Flathub beta branch and a tester group.
- An opt-in `moment diagnose` report: GPU, driver, compositor, portal backend, PipeWire and encoder probes. The user reviews it locally before sending, and it has no PII.
- What others do: OBS relies on user-submitted logs; Steam on its opt-in hardware survey.
