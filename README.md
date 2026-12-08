# pellicle

**Capture once, share with every app.** pellicle is a Linux capture and recording
engine for Wayland. It captures a screen, a window or a game, and hands the frames
to the apps that want them as zero-copy GPU buffers. It also records: hardware
encoding, a replay buffer and clips.

A pellicle mirror is the thin beam splitter inside cameras: one beam of light,
shared by several paths, with almost nothing lost. That is the idea here. Today,
each app that captures your screen makes the compositor draw its own copy of every
frame; with pellicle, apps that want the same picture share one.

> Status: 0.2, early. In use by [Clipfall](https://github.com/SpinGiantCRM/Clipfall)
> (replay clips) and the
> [Nanoleaf screen mirror](https://github.com/SpinGiantCRM/Nanoleaf-Screen-Mirror-for-KDE). APIs can still change between minor versions.
> See [the design](docs/DESIGN.md) and [where the code came from](PROVENANCE.md).

## Crates

| Crate | What it does |
| --- | --- |
| `pellicle-capture` | Screen capture through the portal and PipeWire: sessions, restore tokens, monitor matching, DMA-BUF frames with sync handled. No GPU stack; import frames however you like |
| `pellicle-broker` | One capture shared by several apps: a broker daemon (`pellicle-broker`) and a client that falls back to the app's own stream |
| `pellicle-quirks` | Compositor and driver behaviour as data, with user overrides ([docs](docs/QUIRKS.md)) |
| `pellicle-recorder` | Screen, window and game recording: NVENC and VA-API encoding, replay ring with disk spill, MKV clips and sessions, audio tracks |
| `pellicle-gamecap` | Game-capture protocol and socket, anti-cheat list and capture policy |
| `pellicle-vklayer` | Vulkan layer that hands a game's frames to the recorder |
| `pellicle-glcap` | The same for OpenGL games (`LD_PRELOAD` shim and launcher) |

Using it from an app: [docs/INTEGRATION.md](docs/INTEGRATION.md).

## Requirements

Linux with a Wayland compositor and xdg-desktop-portal, PipeWire 0.3.65+, the FFmpeg
libraries (libavcodec/libavformat) for recording, and an NVIDIA (NVENC) or AMD/Intel
(VA-API) GPU. Rust 1.95 or newer.

Tested live on Hyprland 0.57 with xdg-desktop-portal-hyprland 1.5 and on KDE
Plasma 6.7/6.8 (screen capture). Other compositors work where their portal does;
what pellicle knows about each one is in [the quirk table](docs/QUIRKS.md).

No CUDA toolkit is needed: the NVENC path loads the driver's `libcuda.so.1` at run
time, and its one kernel ships as PTX (`crates/pellicle-recorder/cuda/`).

## Building

```bash
cargo build --workspace
```

```bash
cargo test --workspace
```

GPU and live-desktop tests are `#[ignore]`d; each says how to run it. Live screen
tests never open the screen picker by themselves: give them a portal grant made with
a person present. Tests that start gamescope must run without a terminal attached
(`< /dev/null`, in the background), or job control stops them.

pellicle ships no configuration: no quirk overrides, no pre-approved apps, no
saved screen-sharing grants and no app settings. Apps supply their own identity,
token folder and every recorder setting, and brand the game-capture libraries
with their own names at build time ([integration guide](docs/INTEGRATION.md)).
Users add overrides in `~/.config/pellicle/` if they want them.

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md). Report security problems privately, as
described in [SECURITY.md](SECURITY.md).

## Licence

MIT OR Apache-2.0, at your option. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
for adapted material and what bundles must ship.
