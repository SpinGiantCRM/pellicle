# Using pellicle from an app

pellicle is consumed as a git dependency pinned to a release tag or commit (it is
not on crates.io yet). Builds work with `--locked --offline` once `cargo fetch --locked`
has run, and need Rust 1.95 or newer.

```toml
[dependencies]
pellicle-capture = { git = "https://github.com/SpinGiantCRM/pellicle", tag = "v0.2.0" }
pellicle-broker  = { git = "https://github.com/SpinGiantCRM/pellicle", tag = "v0.2.0" }
```

## Screen capture without sharing (`pellicle-capture`)

1. Detect the system and resolve quirks:
   `pellicle_quirks::Table::load().resolve(&pellicle_quirks::System::detect())`.
2. Open the portal: `portal::Session::open(&portal::Options { token, cursor, handle_prefix })`.
   Tokens live in your app's directory: `TokenStore::new(dir)` names them
   `portal-token-<compositor>`; `TokenStore::named(dir, f)` keeps names of your own
   (those your earlier versions used, so existing grants keep working). Pass
   `tokens.file(&quirks.token_name)`.
3. Match the monitor: `outputs::match_stream(quirks.output_match, &outputs::outputs()?, &session, target)`.
4. Run the stream with your own `stream::Sink`:
   `stream::run(remote, session.target(), config, sink, |sink, stats| keep_going)`.

The sink receives `Frame`s with DMA-BUF planes (fd, offset, stride, size), the
modifier and format, presentation time, sequence number, a `BufferId` for import
caches, and how sync was handled. `Sink::invalidate` reports format changes,
discontinuities, corrupt buffers and pauses. **When `Sink::frame` returns, the
buffer goes back to the compositor**: finish or wait for GPU work on it first.

Config notes:
- `dmabuf`: your importer's modifiers per format (e.g. one-plane BGRA
  modifiers from your Vulkan device). Leave `shm` empty for DMA-BUF only.
- `explicit_sync: Some(render node)` only where `quirks.explicit_sync` (KWin).
  Hyprland/xdph must stay implicit; requesting SyncTimeline there fails.
- `wait_implicit: quirks.acquire_wait_needed`.
- `delivery: Newest` drains to the newest buffer; `Every` hands over each one.
- `colour`: `FormatInfo::srgb_or_unspecified()` and
  `quirks.colour_contract_verified` give you what you need to enforce your own
  colour contract; pellicle never transforms pixels.

## Sharing one capture (`pellicle-broker`)

Run the broker once per session (a user service is the intended shape):

```bash
pellicle-broker
```

In the app, describe what you need and let `pellicle_broker::open` choose:

```rust
let request = pellicle_broker::Request {
    app: "My App".into(),
    demand: pellicle_broker::Demand::LatestOnRequest, // or Every / MaxRate(hz)
    cursor: pellicle_broker::Cursor::Hidden,
    output: "DP-1".into(),          // empty: any monitor
    max_fps: 60,
    allow_picker: false,            // true only with a person present
    formats: vec![(stream::PixelFormat::Bgra, modifiers)],
};
let own = pellicle_broker::Own { tokens, handle_prefix: "myapp".into() };
pellicle_broker::open(&request, &own, sink, |route| log(route), |sink, control| {
    if ready_for_a_frame() { control.pull(); }
    keep_running
})?;
```

- With a broker running and the app approved, frames come from the shared
  stream; otherwise (no broker, declined, different monitor or cursor, can't
  import the modifier) the app opens its own stream, as today. `on_route` says
  which and why.
- The own stream must show one whole monitor (`output` when it names one,
  matched the way the quirks say); otherwise `open` fails and forgets the saved
  permission so the next start asks again.
- The same `Sink` serves both routes. Shared frames are released as soon as
  `Sink::frame` returns.
- Demand: `Every` gets each frame (it misses frames while it still holds two);
  `MaxRate(hz)` at most that many a second; `LatestOnRequest` one frame per
  `control.pull()`, the newest available, delivered at once if the broker already
  holds one.
- Approval: the first time an app connects, the user gets a desktop notification
  (Allow/Deny), remembered in `~/.config/pellicle/broker-allowed`. Packagers and
  users can pre-approve: `pellicle-broker allow /usr/bin/app`. Check with
  `pellicle-broker status`.
- Sharing key: apps share only with the same cursor mode (xdph has no metadata
  cursor, so a hidden-cursor app and an embedded-cursor app don't share on
  Hyprland) and the same monitor.

## Recording (`pellicle-recorder`)

`NativeReplay::start(&config, token_file, output_dir, events)` runs a recorder;
`RecorderEvent`s report what it does. Fill every field of `RecorderConfig` from your
own settings: there is no `Default`.

```rust
let config = RecorderConfig {
    app: AppIdentity {
        id: "myapp".into(),             // PipeWire nodes `myapp-game`, ...
        name: "My App".into(),          // described as `My App (Game)`
        ignore_audio_apps: vec!["myapp-player".into()],
    },
    native_source: "screen".into(),     // or "game", "window"
    codec: "av1".into(),                // "hevc", "hevc_10bit", "h264"
    profile: "balanced".into(),         // "quality", "small", "low_gpu", "lossless"
    fps: 60,
    buffer_secs: 300,
    // ...and the rest: monitors, window target, game choices, encoder,
    // buffer memory and spill folder, hand-picked NVENC settings, audio tracks.
};
```

Unknown profiles and an empty identity are refused at start.

### Game capture

The Vulkan layer (`pellicle-vklayer`), the GL shim and its launcher
(`pellicle-glcap`) run inside games, so they take their names from build-time
environment variables (`pellicle_gamecap::brand`). Set them for your whole build,
e.g. in your `.cargo/config.toml`:

```toml
[env]
PELLICLE_BRAND = "myapp"            # log prefix; the launcher loads libmyapp_glcap.so
PELLICLE_BRAND_DIR = "myapp"        # $XDG_RUNTIME_DIR/myapp/game.sock, ~/.config/myapp/game-capture
PELLICLE_BRAND_ENV = "MYAPP"        # MYAPP_CAPTURE=1, MYAPP_CAPTURE_DISABLE=1, MYAPP_LAYER_LOG, ...
```

Build the layer and shim with the same values as your recorder (a mismatch means
games look for a socket nobody listens on), install `libpellicle_vklayer.so`,
`libpellicle_glcap.so` and `pellicle-gl` under your own names
(`libmyapp_glcap.so` must sit next to the launcher), and fill in
`packaging/pellicle_capture.json.in` for the layer manifest: `@LAYER_NAME@`
(e.g. `VK_LAYER_MYAPP_capture`), `@LIBRARY@`, `@ARCH@`, `@DESCRIPTION@` and `@ENV@`.

On NVIDIA, NVENC takes NV12 converted by a small CUDA kernel (`cuda/nv12.cu`,
BT.709 limited range, the same maths as the VA-API shader); if the kernel can't
load, NVENC gets BGRA as before. At 4K with lookahead 8 this keeps the encoder at
about 577 MiB of VRAM instead of 811 MiB. Measure on your own GPU with
`cargo test -p pellicle-recorder --release vram_probe -- --ignored --nocapture`.
