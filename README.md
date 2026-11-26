# pellicle

**Capture once, share with every app.** pellicle is a Linux capture and recording
engine for Wayland. It captures a screen, a window or a game, and hands the frames
to the apps that want them as zero-copy GPU buffers. It also records: hardware
encoding, a replay buffer and clips.

A pellicle mirror is the thin beam splitter inside cameras: one beam of light,
shared by several paths, with almost nothing lost. That is the idea here. Today,
each app that captures your screen makes the compositor draw its own copy of every
frame; with pellicle, apps that want the same picture share one.

> Status: early. The code is being brought over from
> [Clipfall](https://github.com/SpinGiantCRM/Clipfall) (replay clips) and the
> Nanoleaf screen mirror, which will both run on pellicle. Shared streams are the
> first new feature. See [the design](docs/DESIGN.md) and
> [where the code came from](PROVENANCE.md).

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

The code it came from ran on Hyprland 0.57 with xdg-desktop-portal-hyprland 1.5
(Clipfall, Nanoleaf) and KDE Plasma 6.7/6.8 (Nanoleaf). pellicle's own builds have
not had a live desktop run yet.

## Building

```bash
cargo build --workspace
```

```bash
cargo test --workspace
```

GPU and live-desktop tests are `#[ignore]`d; each says how to run it. Live screen
tests never open the screen picker by themselves: give them a portal grant made with
a person present.

## Licence

MIT OR Apache-2.0, at your option. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
for adapted material and what bundles must ship.
