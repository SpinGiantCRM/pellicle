# Where the code came from

pellicle started as a fresh repository (no imported history, by the owner's
choice). The code was copied from two apps by the same author, who relicensed it
under MIT OR Apache-2.0 for this project. All copied commits were authored by the
owner.

## Clipfall

Source: Clipfall's development repository (published as
[SpinGiantCRM/Clipfall](https://github.com/SpinGiantCRM/Clipfall)), branch `master`, commit
`a22e32ee466b7f98ad8b267ee92860243f57c0b2` ("Recorder: configurable NVENC settings,
explicit rate control, lossless (#99)").

| Clipfall path | pellicle path |
| --- | --- |
| `crates/recorder` | `crates/pellicle-recorder` |
| `crates/gamecap` | `crates/pellicle-gamecap` |
| `crates/vklayer` | `crates/pellicle-vklayer` |
| `crates/glcap` | `crates/pellicle-glcap` |
| `packaging/linux/clipfall_capture.json.in` | `packaging/pellicle_capture.json.in` (now a template) |
| `packaging/ffmpeg/`, `packaging/notices/` | same |
| `scripts/update_anticheat_list.py` | rewritten in Rust: `crates/pellicle-gamecap/examples/update-anticheat.rs` |

Changes made while copying:
- `clipfall_core::CaptureConfig`, `AudioSource`, `VOICE_APPS` and
  `clipfall_capture::CaptureEvent` were replaced by recorder-owned types in
  `pellicle_recorder::config` (`RecorderConfig`, `AudioSource`, `VOICE_APPS`,
  `RecorderEvent`). Field names are unchanged, so Clipfall maps its settings one to
  one. `RecorderConfig::audio_sources` holds the resolved tracks (what Clipfall's
  `CaptureConfig::sources()` returns).
- `clipfall_gamecap` was renamed `pellicle_gamecap`.
- In 0.2 every Clipfall name and setting left pellicle: the layer, shim and
  launcher are `pellicle_*`/`pellicle-gl`, their environment variables and folders
  come from build-time branding (`pellicle_gamecap::brand`), the recorder's
  PipeWire names from `RecorderConfig::app`, and Clipfall's quality names map to
  pellicle's encoder profiles in Clipfall. Clipfall builds with its own branding,
  so its installed names, variables and paths are unchanged.

Clipfall's recorder changes were brought across until Clipfall master 038b5ad.
Since then (December 2026) Clipfall depends on pellicle, its own copies of these
crates are gone, and recorder work happens here.

## Nanoleaf Screen Mirror

Source: [SpinGiantCRM/Nanoleaf-Screen-Mirror-for-KDE](https://github.com/SpinGiantCRM/Nanoleaf-Screen-Mirror-for-KDE), development branch
`perf/game-capture-cost`, commit `0ae29f2862be8aac749c1702e24afa7eaff05d66`
("Prefer a live Hyprland session over a KWin bus name").

| Nanoleaf path | pellicle path |
| --- | --- |
| `native/stream-probe/src/portal.rs` | `crates/pellicle-capture/src/portal.rs` (cursor, token and handle prefix now from the app) |
| `native/stream-probe/src/permission.rs` | `crates/pellicle-capture/src/tokens.rs` (directory from the app; same file names) |
| `native/stream-probe/src/frame.rs` | `crates/pellicle-capture/src/cpu.rs` |
| `native/app/src/screens.rs` | `crates/pellicle-capture/src/outputs.rs` |
| PipeWire stream setup and buffer checks from `native/stream-probe/src/main.rs` | `crates/pellicle-capture/src/stream.rs`, merged with Clipfall's modifier fixation from `crates/recorder/src/capture.rs` |
| `native/linux-gpu/src/timeline.rs`, `wait_producer` from `lib.rs` | `crates/pellicle-capture/src/sync.rs` (render node from the app; no `process::exit`) |
| `native/stream-probe/src/compositor.rs`, `native/app/src/hyprland.rs` | `crates/pellicle-quirks/src/detect.rs`; the version gates became entries in `builtin.toml` |

Nanoleaf's zone sampler (`gpu-probe`, `core::sampling`), the Vulkan DMA-BUF import
and import cache in `linux-gpu` (a later `pellicle-gpu` crate may take the generic
part), the colour pipeline, USB code and the KWin ScreenShot2 backend stay in
Nanoleaf.

`stream-probe`'s format and consumer code adapts pipewire-rs
`examples/streams.rs` (MIT); see `THIRD_PARTY_NOTICES.md`.
