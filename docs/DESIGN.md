# pellicle design

pellicle is a Linux capture and recording engine. It captures a screen, a window or a
game once, and hands the frames to every app that wants them, as zero-copy GPU
buffers. It grew out of two apps by the same author: Clipfall (replay clips) and the
Nanoleaf screen mirror. Each had its own capture code, each solved the same
compositor and driver problems separately, and when both ran, the compositor drew
the screen twice.

Status (2026-11-26): extraction done for Clipfall's recorder and Nanoleaf's portal
and PipeWire capture; the quirk table and the broker exist and are tested without a
compositor, and the recorder's screen capture runs on `pellicle-capture`. Not yet
done: a live end-to-end run on a desktop, the recorder as a broker client,
`pellicle-gpu`, the game-frame fast path and the extension layers. See [Roadmap](#roadmap).

## Goals

1. **One engine, maintained once.** A compositor or driver fix lands here and
   reaches every app that uses pellicle.
2. **Capture once, share.** Apps asking for the same thing get the same frames. The
   compositor renders one copy, not one per app.
3. **Take only what you use.** Each consumer says how many frames it wants. Frames a
   consumer won't use are never handed to it, so it never spends GPU time on them.
4. **Friendly to extend.** App developers can add their own processing on their own
   copy without forking, and without rewriting it each time pellicle changes.
5. **No regressions for existing users.** Paths, environment variables and wire
   formats that installed Clipfall and Nanoleaf builds rely on keep working.

Non-goals for now: Windows/macOS, audio DSP, a plugin marketplace, running
third-party code inside the shared broker.

## Crates

| Crate | What it holds | Origin |
| --- | --- | --- |
| `pellicle-quirks` | Compositor/portal/driver detection and the quirk table (built-in data + user override file) | Nanoleaf `compositor.rs`, `hyprland.rs`; new table |
| `pellicle-capture` | Portal ScreenCast session, restore tokens, PipeWire stream, format/modifier negotiation, buffer validation, DMA-BUF frame handles with sync info, output matching | Nanoleaf `portal.rs`, `permission.rs`, PipeWire setup in `main.rs`, `screens.rs`; Clipfall `lib.rs::portal`, `capture.rs` negotiation |
| `pellicle-gpu` (planned) | Optional Vulkan (wgpu/ash) DMA-BUF import with an import cache | Nanoleaf `linux-gpu` (generic part). Sync (sync_file waits, DRM syncobj timelines) already lives in `pellicle-capture` |
| `pellicle-gamecap` | Game-capture wire protocol, socket transport, anti-cheat list and capture policy | Clipfall `crates/gamecap` |
| `pellicle-vklayer` | Implicit Vulkan layer (cdylib) | Clipfall `crates/vklayer` |
| `pellicle-glcap` | OpenGL LD_PRELOAD shim + launcher | Clipfall `crates/glcap` |
| `pellicle-recorder` | Encoders (NVENC via CUDA, VA-API), constant-rate frame grid, replay ring with disk spill, MKV mux, session writer, audio tracks, window capture, game ingest | Clipfall `crates/recorder` |
| `pellicle-broker` | Shared-stream broker daemon and its client | new |

Nanoleaf depends on `pellicle-capture` and `pellicle-broker` (later `pellicle-gpu`). Clipfall
depends on `pellicle-recorder`, which builds on the rest. The zone sampler, colour
policy and USB code stay in Nanoleaf; the daemon, HTTP API, library and policy UI
stay in Clipfall. KWin ScreenShot2 stays in Nanoleaf (it is not a stream).

## Compatibility contracts

These are relied on by installed builds and must not change by accident. The
library takes an app **namespace** from the caller (directory names, env prefix,
token paths); defaults reproduce today's values exactly.

Clipfall (game capture):
- Env: `CLIPFALL_CAPTURE=1`, `CLIPFALL_CAPTURE_DISABLE=1` (also the layer manifest's
  `disable_environment`, and written into Steam launch options for anti-cheat
  games), `CLIPFALL_LAYER_LOG`, `CLIPFALL_{RUNTIME,CONFIG,DATA}_DIR` and their
  `MOMENT_*` predecessors.
- Layer: `VK_LAYER_CLIPFALL_capture`, export
  `clipfall_vkNegotiateLoaderLayerInterfaceVersion`, manifest
  `io.github.spingiantcrm.Clipfall.capture{,-32}.json`, libraries
  `libclipfall_vklayer{,32}.so`, `libclipfall_glcap{,32}.so`, `clipfall-gl`.
- Sockets: `$XDG_RUNTIME_DIR/clipfall-app/game.sock`, the shared
  `~/.local/share/clipfall-app/game.sock` (Steam pressure-vessel), and
  `~/.var/app/<id>/data/clipfall-app/game.sock`. Test instances (`CLIPFALL_*_DIR`)
  never bind the shared socket.
- Policy file `game-capture` (`key value` lines). Protocol `VERSION = 3`.

Nanoleaf (screen capture):
- Restore tokens under `$XDG_CONFIG_HOME/nanoleaf-native-stream-probe/`
  (`portal-token`, `portal-token-hyprland`), stored per compositor, single use.
- Portal tokens are bound to the caller's app ID, so the token directory and app
  identity always come from the consuming app.

Both: restore tokens are single-use and rotate; never open the portal picker
without a person present.

## Engine invariants (carried over)

From Clipfall:
- Constant frame-rate grid; a cadence timer fills missed slots and leaves 3 slots
  for late frames (GStreamer's AV1 path plays by frame count). Saves declare the
  configured fps. Keyframes on shared whole seconds across monitors.
- Encode outside the ring lock. A new encoder's parameters are held until its first
  good picture.
- Audio on its own PipeWire thread, timed by `pw_stream` time with an arrival-time
  fallback; include-only per-track linking with WirePlumber restore disabled.
- Ring ages out a closed game's video so audio stays bounded; spill segments unlink
  themselves when their last packet goes; carry-over across restarts only for an
  identical stream.
- DMA-BUF modifier negotiation with fixation; the backend is chosen by the GPU that
  owns the modifier. NVIDIA zero-copy needs ARGB8888 (XR24 fails CUDA EGL
  registration).
- Screen offers carry `maxFramerate = fps`. Window capture is paced to fps with
  per-buffer damage.

From Nanoleaf:
- Modifier list comes from the importing device's one-plane BGRA modifiers; stride
  and offset are taken per dequeued buffer.
- Drain to the newest buffer; reject CORRUPTED/GAP frames; DISCONT invalidates
  consumer state; reject non-full-frame crops; check colour metadata.
- Never requeue a buffer while GPU work may still read it.
- Never decode PQ/HLG from Hyprland's SDR screencast bytes.

## Quirk table

Compositor and driver behaviour lives in data, not scattered `if`s. Entries are
keyed by compositor family + version range, portal implementation + version, and
GPU vendor/driver where relevant. Fields include explicit-sync support, rate
behaviour, colour-contract status, output-matching method, cursor modes, and
whether a stream blocks direct scanout.

Built-in defaults ship with the crate. A user or packager can override or extend
them in `$XDG_CONFIG_HOME/pellicle/quirks.toml`, so widening a verified version range
after a re-probe is a config change, not a rebuild of every app. Unknown versions
resolve to the safest behaviour (implicit sync, colour unverified). Resolved quirks
are attached to every stream as metadata; consumers decide whether to refuse.

Seed entries (from measurements on the author's machine and upstream source; each entry's `note` says which):
1. Detection: a live Hyprland IPC socket wins over an `org.kde.KWin` bus name (a
   nested KWin inside Hyprland owns that name).
2. Hyprland 0.57 + xdph 1.5: implicit sync only; requesting SyncTimeline fails
   buffer allocation. Hyprland's source signals ready after its EGL fence, so
   buffers should arrive finished; until that is measured (and NVIDIA's fence
   export checked) the implicit fence wait stays on.
3. xdph 1.5 negotiates `maxFramerate` (clamped by `screencopy:max_fps`, default
   120) but can deliver above it (51/s at max 30, 86/s at max 60, measured
   2026-11-26). Enforce per-consumer rates downstream.
4. Hyprland returns SDR sRGB bytes even on an HDR output.
5. xdph reports physical size and the connector name (`mapping_id`); KWin matches
   on logical position + size.
6. Any active monitor screencast blocks Hyprland direct scanout (per monitor, not
   per stream).
7. xdph cursor modes: HIDDEN and EMBEDDED only (no METADATA). KWin offers METADATA.
8. NVIDIA: block-linear modifiers; negotiate from the importer's modifiers.
9. Restore tokens: single-use, per compositor; xdph with `allow_token_by_default`
   restores without the picker.
10. Verified colour contracts: KWin 6.7.x/6.8.x (patch < 50), Hyprland 0.57.x.
11. KWin renders each stream separately (full scene re-render per stream), emits
    SyncTimeline when the DRM device supports timelines, and honours
    `maxFramerate`.

## Sharing one capture

### Library first, broker optional
Every app links the library and can open its own stream, exactly as today. The
broker is optional: on start the client looks for it and uses it if present,
otherwise it opens its own stream. A broker crash degrades to separate streams; it
never breaks an app.

### Broker
- The broker is the **only** consumer of the compositor's PipeWire node and owns
  the portal session (with its own grant and restore token).
- Clients connect over a private Unix socket in `$XDG_RUNTIME_DIR` (0700), checked
  with `SO_PEERCRED`/`SO_PEERPIDFD` (same UID). Frame buffers are passed once per
  pool as DMA-BUF fds (`SCM_RIGHTS`) with a stable buffer id; per frame only
  (id, sequence, timestamps, flags, sync point) travels. Releases are explicit
  messages. The flow mirrors the existing game-capture protocol.
- Why not re-export a PipeWire node: PipeWire's default tee recycles a buffer
  without waiting for every consumer (tearing), refcounted mode is unreleased
  (1.8), and SyncTimeline has one release point per buffer. The broker handles
  per-client releases itself.
- **Sharing key:** output, cursor mode, pixel format/colour handling, region. Equal
  keys share; anything that can't be reconciled gets its own stream. On Hyprland
  the cursor mode is part of the key because xdph has no metadata cursor.
- **Rate:** the broker requests the highest rate any client wants and thins frames
  per client.
- **Demand policy per client:** `Every`, `MaxRate(hz)`, or `LatestOnRequest` (the
  client pulls and gets the newest frame).
- **Never starve the producer.** At most one held buffer per pull client; older ones
  go back immediately. A slow client gets frames dropped, never delays others; a
  client holding past its timeout is cut off. Ask the compositor for enough
  buffers (xdph default 4, max 32).
- CORRUPTED/GAP/DISCONT flags and format renegotiation reach every client.
- Consent: the broker tells the user which apps are watching. Sandboxed (Flatpak)
  clients are refused unless the user approves them, so the broker can't be used
  to bypass the portal.

### What sharing saves
On Hyprland each stream costs one full-resolution render pass per frame; that is
what sharing removes. The direct-scanout block and the copy framebuffer are paid
once per monitor as soon as any stream exists, so sharing does not remove them.

### Game frames as a source (fast path)
While a game is hooked by the Vulkan layer or GL shim, the engine already receives
the game's own images. A consumer like Nanoleaf can subscribe to those instead of a
screencast; with no screencast open, Hyprland keeps direct scanout and renders no
copy. Strict gates (agreed with the Nanoleaf maintainers):
1. Colour: SDR swapchains are passed untouched with format and colour-space tags.
   HDR swapchains are passed raw with tags, or tone-mapped only once the tone map is
   certified against the compositor's SDR output. Untagged/unknown falls back.
2. A live parity check for ~0.5 s at switch-in compares zone samples from both
   sources; switch only if they agree.
3. Exact placement on the monitor (scale, letterbox, offset) from the compositor,
   or else only when swapchain size == monitor size and fullscreen.
4. Really close the screencast (pausing keeps the scanout block). Hysteresis on
   alt-tab/notifications, DISCONT on every switch.
5. Anti-cheat titles are never hooked; allowlist/opt-in only.
6. Consumers that need little get little: border strips or a small GPU downscale,
   never the full image, with the same demand policies.
7. The layer's export slots are never held by a second consumer. The engine
   imports the game frame once, makes the small copy for other consumers from that
   import, and releases the slot at once (agreed with the Clipfall maintainers).
8. The game socket must be able to run without encoding, so a mirror gets game
   frames while no recording is running.
9. Not covered, so the screencast stays the fallback: anti-cheat or switched-off
   games (no layer), window-captured games (Waydroid, windowed), alt-tab.
The layer has not yet been confirmed to capture a real Steam game on the author's
machine; that end-to-end check comes before any of this.
Pilot first: measure FPS in a real game with the screencast closed and the strip
fed from the layer, versus today, for one HDR and one SDR game.

## Extending pellicle

Everything a developer adds runs in their own process, on their own copy. The
broker never loads third-party code, and one app's processing never touches what
another app sees.

| Layer | What | For | When |
| --- | --- | --- | --- |
| L0 config | Quirk overrides, per-consumer settings, run-a-command on events | Users, packagers | First |
| L1 shader hooks | WGSL files attached at named, versioned hook points | "Do my colour change / LUT / crop / sampling fast, on the GPU" | After the broker |
| L2 Rust API | A small stable facade: consumer builder, opaque `Frame`, demand policy, frame/output sink traits | Rust apps | With the broker client |
| L3 protocol | Versioned broker socket + small C client | Other languages | Once L2 settles |

Rules that keep extensions working across upgrades:
- Three stable contracts only: the API crate, the hook API and the broker
  protocol. Everything else may change freely.
- No wgpu/ash/ffmpeg/pipewire types in stable signatures (wgpu has frequent
  breaking majors); optional interop features are explicitly unstable.
- Hook files declare `//! hookapi N`. Hook names are permanent once released;
  retired names stay as aliases with a deprecation warning. Bindings and uniform
  fields are append-only within a major. A hook that can't run in a configuration
  is reported, never silently skipped.
- CI: golden shader tests on a software Vulkan driver, `cargo-semver-checks` and a
  public-dependency check on the API crate, old-client/new-broker protocol tests.

Not planned: in-process native plugins (dlopen/C ABI), scripting on the frame path,
broker-side hooks.

## Roadmap

1. **Extract** (done) — Clipfall's recorder crates and Nanoleaf's capture code, without
   history (owner's choice); build, test and lint clean in one workspace. Clipfall
   now records with pellicle-recorder; Nanoleaf's capture moves to pellicle-broker.
2. **Decouple** — re-home Clipfall's config/event/audio types; make namespaces
   caller-supplied; turn Nanoleaf's helper into library calls (no
   `process::exit`, no app-crate dependency).
3. **Unify screen capture** — one `pellicle-capture` stream used by both the recorder
   and Nanoleaf (recorder done, awaiting its live tests); quirk table wired in.
4. **Share** — broker + client with demand policies (done, awaiting a live run),
   then the game-frame fast path pilot.
5. **Extend** — L0 overrides, then L1 hooks after a spike on GLES vs Vulkan, L2/L3.

The apps switch over when their maintainers choose; pellicle publishes integration
notes per release.
