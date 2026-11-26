# ADR-002: Native recorder architecture across Linux

Status: **proposed** (21 Nov 2026). It builds on ADR-001's "native when proven" and the spike (`spikes/recorder-native.md`). The research behind it is in `research/capture-routes.md`, `research/encode-paths.md` and `research/audio-packaging-testing.md`.

## Goal

Beat GSR where it can't follow, and work across desktop Linux:

- **GPUs:** AMD, Intel and NVIDIA, on both proprietary and open drivers.
- **Desktops:** GNOME, KDE, wlroots compositors, Hyprland, COSMIC, Gamescope and X11.

GSR stays as the fallback backend until the native one is proven on each platform.

## Licensing constraint

Moment's intended licence is source-available: commercial redistribution needs permission. That model isn't GPL-compatible.

- **No GPL code or GPL-only libraries in distributed builds.** Release builds bundle an **LGPL-only FFmpeg** (nvenc, vaapi, vulkan and libopus kept; x264, x265 and nonfree parts dropped). Dev builds may link the system FFmpeg.
- **Prefer MIT/BSD interfaces:** nv-codec-headers, libva, Vulkan and SVT-AV1.
- **GSR (GPLv3) is a reference for techniques only.** Its code is never copied.

## Shape

```
Source  ──►  Convert (ours)  ──►  Encoder  ──►  Packet ring  ──►  Mux (MKV)
 portal / PipeWire        RGB→NV12/P010,          NVENC            per track        save on request
 gamescope node           explicit matrix/range   VA-API           replay           LGPL FFmpeg
 Vulkan layer (game)      GL/EGL now, Vulkan      SVT-AV1 (CPU)
 ext-image-copy-capture   later                   Vulkan Video*
 GL shim (game, opt-in)
 X11 (XComposite/XShm)
 KMS helper (opt-in)
Audio: PipeWire monitor, mic and per-app (link model), Opus, same CLOCK_MONOTONIC epoch
```

\* Vulkan Video is experimental.

- **Sources** yield DMA-BUF frames with CLOCK_MONOTONIC timestamps (`spa_meta_header.pts`, falling back to arrival time) plus damage.
- **Window capture** (`crates/recorder/src/window.rs`) for games the layer stays out of (anti-cheat, Waydroid): the game's window only, so bars, notifications and other windows aren't recorded. It finds the window with `ext-foreign-toplevel-list` (app id `steam_app_<id>`, `Waydroid`, the program name, else the title) and copies it with `ext-image-copy-capture` into GBM-allocated DMA-BUFs on the compositor's GPU (ARGB8888 first: NVIDIA's CUDA-EGL interop registers AR24 but not XR24), or shared memory when the encoder can't import them. Ten failed pictures switch to shared memory; failing that, the daemon records the monitor. Verified on Hyprland 0.57 with a 4K Waydroid window: NVENC zero-copy and VA-API (shared memory) at 60 fps, no bar in the picture.
- **Constant frame rate.** Frames go out on a fixed 1/fps grid: a frame for a slot that already has one is dropped, and missed slots repeat the last picture (up to 2 s; a longer stall starts a new grid). Every packet carries its duration and the video track its frame rate. Variable timestamps aren't enough: GStreamer 1.28's AV1 parser (WebKitGTK's player) keeps only the first timestamp when it splits temporal units into frames, so every hardware AV1 decoder there plays by frame count. H.264 and HEVC keep variable timestamps, but the grid applies to every codec.
- **The colour conversion stage is ours.** It renders into the encoder's own surface (an exported VA surface, or a CUDA/GL-registered NVENC input), so colour is deterministic and identical on every vendor. Today's NVIDIA path skips this stage: NVENC takes BGRA directly.
- **Encoders** sit behind one trait: `probe`, `import` (cached per PipeWire buffer), `convert`, `encode` and `flush`.
- **Method selection** at runtime uses:
  - signals: sandbox, session type, desktop, Wayland globals, portal version and properties, GPU vendor and driver
  - a quirks table pinned to backend versions
  - detection of degraded paths: an SHM negotiation, a stalled stream
  - fallback to GSR
  - a manual override in settings

## Build order

1. **NVIDIA portal backend in the daemon, opt-in.** Built and smoke-tested (`moment-recorder`). This step wires it into the daemon as `capture.backend = "native"` next to GSR, with token rotation and SHM detection.
2. **Own conversion stage plus VA-API encoder.** This covers AMD and Intel. The dev machine has an AMD Radeon 610M iGPU for testing.
   - **Done 22 Nov** (`backend.rs`, `convert.rs`, `vaapi.rs`). Each frame goes: DMA-BUF, then an EGLImage on the encoding GPU, then our GLES shader (BT.709, limited range), then the Y (R8) and UV (GR88) planes of an exported VA surface, then `h264/hevc/av1_vaapi` with CQP. Exports are cached per surface and imports per PipeWire buffer.
   - **Encoder choice:** `capture.native_encoder` is `auto`, `nvenc` or `vaapi`; `capture.native_device` picks a render node. `auto` uses NVENC when NVIDIA's EGL and CUDA work, otherwise the first render node that can encode. The codec falls back AV1, then HEVC, then H.264 by opening each.
   - **Shared-memory fallback:** offered after the DMA-BUF formats, it's used when the compositor and the encoding GPU share no buffer layout, or the compositor has no DMA-BUF screencast. NVENC copies from host memory; VA-API uploads to a texture, then runs the same shader.
   - **Verified on the dev machine:**
     - Live capture on the Radeon 610M through shared memory: 4K60 HEVC with BT.709 tags, one keyframe a second, audio, about 10% of a core on our side.
     - The zero-copy path with every modifier radeonsi imports, two-plane DCC included: GBM-allocated colour bars come back within ±6 per channel. Run it with `CLIPFALL_TEST_VAAPI=/dev/dri/renderD129 cargo test -p clipfall-recorder -- --ignored --test-threads=1`.
     - NVENC unchanged after the refactor: zero-copy, about 2% of a core at 4K.
   - **Not verified:**
     - Live zero-copy capture from an AMD-rendered desktop. Hyprland here renders on NVIDIA and offers only NVIDIA layouts, LINEAR included.
     - Intel entirely.
     - Hybrid laptops on real hardware (see below).
   - **Hybrid GPUs (22 Nov):** `auto` opens every usable encoder and offers the compositor all their modifiers merged, preferred encoder first. A tiled modifier belongs to the GPU that rendered it, so the compositor's choice selects the encoder on that GPU; the others are dropped. LINEAR, implicit and shared-memory layouts keep the preferred encoder.
     - Verified here: with the AMD encoder put first, Hyprland's NVIDIA layout still selected NVENC.
     - Not verified on a real iGPU-rendered laptop, where the expected result is the iGPU's VA-API encoder.
3. **Audio:** PipeWire monitor, mic and per-app capture into separate Opus tracks on one clock. After this step the native backend can replace GSR for everyday use.
   - **Done 21 Nov.** Track 1 is app audio except voice-chat apps. Moment links app output ports into its own capture input, so no virtual device is created. With voice chat on, track 1 is the default output's monitor. Track 2 is the microphone, opt-in.
   - Audio is Opus at 48 kHz, silence-filled so each track stays continuous, and timestamped on the video clock (arrival time minus buffer length).
   - Verified live: links (games and apps in, Discord out), channel mapping, continuous coverage (258 packets per 5.15 s), and daemon import with track extraction.
   - **Not yet verified:** exact A/V offset, which needs a known audio-visual event; drift over long sessions; and the mic path live.
4. **Vulkan-layer game capture (clean-room),** the main differentiator:
   - exact game frames with VRR-correct timing
   - HDR swapchains
   - no compositor cost
   - covers Proton through DXVK and VKD3D
   - overhead measured with the MangoHud harness
   - per-game off switch for anti-cheat
   - **First version done 22 Nov** (`crates/vklayer`, `crates/gamecap`, recorder `game.rs`). Written from the Vulkan spec and Khronos's loader header; no GPL capture code was read.
     - **The layer** hooks instance and device creation (to add the extensions), swapchain creation (adds TRANSFER_SRC) and present. On present, no faster than the recorder's fps, it copies the swapchain image on the present queue into one of three exportable images. 8-bit BGRA is copied as is; other formats, 10-bit included, go through a blit to BGRA. It then sends a sync file that signals when the copy is done, and gives the present a semaphore that follows the copy.
     - **Image sharing:** NVENC takes opaque Vulkan memory through CUDA external memory, because CUDA rejects Vulkan-exported DMA-BUFs through EGL. VA-API takes DRM-modifier DMA-BUFs through EGL.
     - **Safety:** the layer never waits on the GPU or the socket during present; a busy image drops the frame. When anything is missing it leaves the app's calls untouched, and panics are caught at every entry point. It only runs for Vulkan 1.1+ apps, which covers DXVK, VKD3D-Proton and modern native games.
     - **Recorder:** a `SOCK_SEQPACKET` socket at `$runtime/game.sock` answers Hello with what the settled encoder needs, and refuses a game on another GPU. Game frames take over from desktop frames while they arrive, stamped with their present time. A picture-size change restarts the encoder and the ring's video.
     - **Verified:**
       - Vulkan export into each encoder on both GPUs (colour bars).
       - A fake game over the real socket, including desktop-to-game switches at the same and a different size, decoding with no errors.
       - vkgears in headless gamescope through the real layer on NVIDIA and RADV.
       - **Warframe through Proton** (4K, 10-bit swapchain, NVIDIA): a 21 s 4K AV1 clip at about 58 fps with no decode errors.
     - **Overhead in Warframe** (4K, standing still, MangoHud):

       | Phase | Avg fps | 1% low | Median frame | p99 |
       | --- | --- | --- | --- | --- |
       | Nothing | 236.6 | 158.2 | 4.15 ms | 5.29 ms |
       | Desktop capture (portal) | 229.6 | 171.9 | 4.25 ms | 5.67 ms |
       | Desktop + game layer | 228.8 | 167.5 | 4.31 ms | 5.61 ms |

       The layer itself costs about 0.3%, within the variance between launches. The portal desktop capture running alongside it costs about 3%, so a game-only mode without the portal would recover that.
     - **Modes, not a fallback (Chase, 22 Nov):** `capture.native_source` is `game` or `screen`.
       - **Game:** frames come only from the layer. There's no portal and no picker, and nothing is recorded between games. The buffer keeps the last game's footage when you tab out or quit. Each game gets the encoder on its own GPU.
       - **Screen:** the portal capture of a monitor, as before, with no game socket.
       - **Several monitors (23 Nov):** `capture.native_monitors` is `one` (default) or `all`. With `all`, screen mode asks the portal for any number of monitors (`multiple`), keeping that grant in its own token file (`screen-grant.all`) so neither mode restores the other's selection. Game and window mode, and the screen fallback for games the layer stays out of, always record one monitor.
         - Each monitor gets its own PipeWire stream and its own encoder (picked per GPU as before), all on the capture thread and one clock. With several, each encoder is made current before use, keyframes fall on the same whole seconds of the shared clock, and a timer repeats the last picture into slots an idle monitor left empty, so every track is continuous and has its keyframes.
         - **Stream ids:** the first video track is 0 and audio 1 upwards, as before; further monitors are `0x80` upwards (`ring::EXTRA_VIDEO`). The ring keeps a queue per video track; the first decides trimming, and the others keep their GOPs back to its oldest picture. A save starts every track on its keyframe at the first track's start (another track's keyframe up to 100 ms later counts; a stale one is skipped). A picture-size change on any track clears all video.
         - **Files:** one video track per monitor, then the audio tracks. Each video track is titled with the monitor's connector name and size (`DP-1 · 2560×1440`), matched from `wl_output`/`xdg-output` by the portal's position and size, else `Monitor N`. Single-monitor files are unchanged (one untitled video track).
         - **Library:** the probe lists the video tracks (cover art excluded); the player offers a monitor choice. The first monitor plays from the file; each other monitor gets a stream-copied file of its own when the clip is prepared, served at `/media/clips/{id}/video?track=N`. The edit's `video_track` picks what exports and publishing use; sharing asks which monitor every time, with nothing preselected, and the published poster is that monitor's.
         - **Verified:** ring and mux unit tests with synthetic packets; FFmpeg-encoded two-monitor streams through the ring, `write_mkv` and the session writer (titled tracks, starting together, decoding cleanly); two real encoders on one thread (NVENC and VA-API on the 610M) with one monitor idle (`two_monitors_live`); screen mode's capture loop on one and two synthetic PipeWire nodes (`screen_streams_live`); import, per-monitor copies and serving, and exporting the second monitor, on an isolated daemon; single-monitor game capture unchanged (`vk_layer_e2e`, `vk_fake_game_over_the_socket`).
         - **Not verified:** a real multi-monitor portal session (the dev machine has one monitor), including whether each portal backend honours `multiple` and what positions it reports; zero-copy per monitor on two GPUs; the player and share dialog in the running app.
         - **Not yet:** combining monitors at capture time or in an export (side by side, pseudo-ultrawide); recaps use each clip's first monitor.
       - Verified headless: game mode with vkgears on NVIDIA (NVENC) and RADV (VA-API), saving after the game quit.
     - **Installed and kept out of anti-cheat games (22 Nov):**
       - The installers add an implicit layer manifest. The recorder and the layer share one policy (`clipfall_gamecap::policy`): Steam games record by default; games on the built-in anti-cheat list (677 Steam games from Are We Anti-Cheat Yet, MIT) don't, unless turned on per game; anything not identifiable doesn't either. Flatpak games record only when enabled.
       - The layer declines to load when the policy says no, so the loader skips it. clipfalld also adds `CLIPFALL_CAPTURE_DISABLE=1` to those games' Steam launch options, so the loader never loads it. It only edits while Steam is closed, edits just the values it changes, keeps a backup, and restores exactly what it changed.
       - **Flatpak (Sober):** a copy of the layer, its manifest, the player's choices and a socket go inside the app's own data folder, so no sandbox permissions change.
       - **Verified:**
         - anti-cheat and unknown apps aren't loaded (the loader reports no insert), and both overrides work;
         - the launch-option editor round-trips a copy of a real localconfig.vdf with 185 apps;
         - inside Sober's real sandbox, the layer declines Roblox by default, and when forced it loads and the recorder answers through the in-folder socket.
       - **Not verified:** recording Roblox frames.
     - **32-bit games:** an i686 build of the layer, with manifests carrying `library_arch`. Verified: a 32-bit Vulkan app on RADV captured end to end.
     - **Swapchain recreation:** verified headless with seven recreations at different sizes; each is recaptured. A size change restarts the buffer, so a mid-game resize loses what was buffered before it.
     - **HDR:** HDR10 (PQ, BT.2020) and scRGB swapchains are tone-mapped to SDR by a compute shader in the layer (`shaders/tonemap.comp`): BT.2020 to BT.709, highlights rolled off above 203-nit reference white, sRGB-encoded. Verified with known PQ codes for 100, 203 and 1000 nits, landing within one step of the expected output. Not verified on a real HDR game.
     - **OpenGL games (22 Nov, clean-room):** `crates/glcap`, written from the GLX, EGL, `GL_EXT_memory_object(_fd)`, `GL_EXT_semaphore(_fd)` and Vulkan specs. obs-vkcapture's GL hook (GPL) wasn't read.
       - **Loading, opt-in per game:** `clipfall-gl %command%` in Steam's launch options, or `clipfall-gl` as a launcher's wrapper command (Prism Launcher for Minecraft Java). The launcher runs the shared policy before `exec`, so the shim is never mapped into an anti-cheat game, an unlisted program, or one launched with `CLIPFALL_CAPTURE_DISABLE=1`. It appends the 64- and 32-bit shims to `LD_PRELOAD`; the loader skips the wrong one with a warning, as with Steam's overlay. Inside the process the shim repeats the decision for itself (children inherit `LD_PRELOAD`), and the recorder's `admit` is the third check. Nothing runs at load; work starts at the first swap.
       - **Hooks:** `glXSwapBuffers`, `eglSwapBuffers(WithDamageKHR/EXT)`, the `GetProcAddress` functions and `dlsym`, because GLFW, SDL and LWJGL find the swap with `dlsym(handle, ..)` rather than linking it.
         - `dlsym` lookups with `RTLD_DEFAULT` or `RTLD_NEXT` jump straight to glibc's `dlsym` with the caller's frame intact (a naked function), because glibc resolves those from the caller's return address. Routing them through the shim broke NVIDIA's EGL, whose libraries look up their own `RTLD_LOCAL` dependencies that way.
         - A hook is only handed out for symbols that resolve into the front-end libraries (libGL, libGLX, libEGL). glvnd looks up the same names inside vendor drivers and must get the driver's own.
       - **One path for both vendors:** `EGL_MESA_image_dma_buf_export` needs an EGL context, so it can't serve GLX games (GLFW, and so LWJGL and Minecraft, use GLX on X11). Instead the shim opens a small Vulkan device of its own on the GL context's GPU, matched by `GL_DEVICE_UUID_EXT` and the driver UUID, after the recorder's socket answers. Per window:
         - GL imports a Vulkan-allocated RGBA8 staging image (opaque fd) and, during the swap, blits the back buffer into it flipped (GL's origin is bottom-left). It then signals an imported semaphore. The scissor test, `GL_FRAMEBUFFER_SRGB`, framebuffer bindings and read buffer are saved and restored, and `glGetError` is never called, so the game's own errors aren't consumed.
         - Vulkan waits on that semaphore and blits staging into one of three export images, made as the layer makes them (opaque memory for NVENC, DRM-modifier DMA-BUFs for VA-API). The blit also turns RGBA into the BGRA the recorder expects. It then signals the frame's sync file and a semaphore GL waits on before writing the staging image again.
         - The recorder is unchanged: same protocol, Hello (with the GPU's render node) and policy. Nothing waits on the CPU; a busy image drops the frame.
       - **Verified headless** (gamescope's Xwayland on each GPU, `gl_shim_e2e`, debug and release builds):
         - A test app clears four known colours, then leaves unusual state for the swap: another read framebuffer bound, a small scissor box, `GL_FRAMEBUFFER_SRGB` on, the front buffer as the read buffer, a texture bound. After every swap it checks all of it is unchanged and `glGetError` is clean.
         - The clip's corners come back within 3 of the expected colours, the right way up, with no decode errors.
         - Each GPU passes five cells: GLX via `dlsym`, GLX via `glXGetProcAddressARB`, a GLX 3.3 core context (as GLFW makes for modern games), EGL, and an i686 build of the app. NVIDIA goes through NVENC with opaque memory; the Radeon 610M through radeonsi and RADV into VA-API with DMA-BUF. glxgears (linked directly) records on both too.
         - `gl_shim_policy_e2e`: preloaded without the launcher into an unlisted app, or into an allowed one with `CLIPFALL_CAPTURE_DISABLE=1`, the shim never connects to a listening recorder.
         - Overhead: uncapped glxgears on NVIDIA runs at about 15,000 fps with or without the shim, idle or capturing at 30 fps. The difference is inside the run-to-run noise (about ±10%).
       - **Per-swap cost** before the recorder answers: two cached client-side calls (current context and drawable) and a clock read. The window size, an X round trip under GLX, is only asked for once a frame is due.
       - **Not yet:**
         - Real games, Minecraft included. Multisampled default framebuffers are skipped with a log line (games rarely use them). GLES contexts are handled in the code but untested. Wayland-native EGL games, Steam's overlay loaded alongside, and the Steam Runtime container (pressure-vessel) with a host `LD_PRELOAD` are untested too.
         - A non-Steam game needs its program name on the allow list (`java` for Minecraft). Game mode's screen fallback (`excluded()`) judges a detected non-Steam game by its running process, as the layer does: program name, `SteamAppId`/`SteamGameId`, `FLATPAK_ID`, `CLIPFALL_CAPTURE` and `CLIPFALL_CAPTURE_DISABLE`. It can't tell whether a game uses OpenGL, though, so an allowed GL game started without `clipfall-gl` gets neither capture nor the fallback.
         - A drag-resize rebuilds the window's images on each new size, with a short fence wait inside the swap.
         - A window destroyed while its context lives isn't retired until the context goes.
         - Two allowed processes in one game (a launcher and the game) both connect; the newest takes the recorder's single game slot.
     - **Not yet:**
       - Recording HDR as HDR (10-bit HEVC with PQ); today it's tone-mapped to SDR.
       - AMD and Intel in a real game.
5. **Gamescope node source** for the Steam Deck.
6. **Direct ext-image-copy-capture** for wlroots, COSMIC and Mir: no picker.
7. **X11** (XComposite and XShm).
8. **SVT-AV1 CPU fallback.**
9. **Vulkan Video** encoders, experimental.
10. **Optional KMS helper** for native packages: off by default, pending security review.

## Encoder quality beyond GSR (tested per vendor)

- NVENC lookahead
- spatial and temporal AQ
- 10-bit AV1 on SDR content to reduce banding
- split-frame encoding for 4K at high refresh
- VFR frame selection by PTS and damage

## Test matrix

| | GNOME | KDE | sway/wlroots | Hyprland | COSMIC | Gamescope | X11 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| NVIDIA (proprietary) | VM/beta | VM/beta | VM/beta | **dev machine** | beta | beta | beta |
| AMD (radeonsi/RADV) | VM | VM | VM | **dev iGPU** | beta | Deck/beta | beta |
| Intel (iHD/ANV) | beta | beta | beta | beta | beta | — | beta |

- **VFIO VMs** cover the desktop columns on one GPU.
- **A beta channel plus an opt-in `moment diagnose` report** covers what we don't own. The report collects GPU, driver, compositor, portal backend, PipeWire version and encoder probes. The user reviews it before sending.
- **Each cell needs:** a replay buffer for 10 minutes, a save that imports and plays back, A/V sync within one frame after 60 minutes, and no SHM fallback.

## Distribution

- **Flatpak first.** Flathub acceptance of the source-available licence must be confirmed with reviewers before relicensing.
- **Then deb, rpm and AUR.**
- **Autostart:** a systemd user unit for native packages; the Background portal for Flatpak.
