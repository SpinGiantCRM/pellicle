# Using pellicle from an app

pellicle is consumed as a git dependency pinned to a tag or commit (it is not on
crates.io yet). Builds work with `--locked --offline` once `cargo fetch --locked`
has run, and need Rust 1.95 or newer.

```toml
[dependencies]
pellicle-capture = { git = "https://github.com/SpinGiantCRM/pellicle", rev = "<commit>" }
pellicle-broker  = { git = "https://github.com/SpinGiantCRM/pellicle", rev = "<commit>" }
```

The repository is private for now: CI and packaging need read access (a deploy
key or token) until it is opened up.

## Screen capture without sharing (`pellicle-capture`)

1. Detect the system and resolve quirks:
   `pellicle_quirks::Table::load().resolve(&pellicle_quirks::System::detect())`.
2. Open the portal: `portal::Session::open(&portal::Options { token, cursor, handle_prefix })`.
   Keep your app's token directory (`TokenStore::new(dir)`), so existing grants keep
   working. `tokens.file(&quirks.token_name)` reproduces Nanoleaf's file names
   (`portal-token`, `portal-token-hyprland`).
3. Match the monitor: `outputs::match_stream(quirks.output_match, &outputs::outputs()?, &session, target)`.
4. Run the stream with your own `stream::Sink`:
   `stream::run(remote, session.target(), config, sink, |sink, stats| keep_going)`.

The sink receives `Frame`s with DMA-BUF planes (fd, offset, stride, size), the
modifier and format, presentation time, sequence number, a `BufferId` for import
caches, and how sync was handled. `Sink::invalidate` reports format changes,
discontinuities, corrupt buffers and pauses. **When `Sink::frame` returns, the
buffer goes back to the compositor**: finish or wait for GPU work on it first.

Config notes:
- `dmabuf`: your importer's modifiers per format (Nanoleaf: one-plane BGRA
  modifiers from its Vulkan device). Leave `shm` empty for DMA-BUF only.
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
    app: "Nanoleaf".into(),
    demand: pellicle_broker::Demand::LatestOnRequest, // or Every / MaxRate(hz)
    cursor: pellicle_broker::Cursor::Hidden,
    output: "DP-1".into(),          // empty: any monitor
    max_fps: 60,
    allow_picker: false,            // true only with a person present
    formats: vec![(stream::PixelFormat::Bgra, modifiers)],
};
let own = pellicle_broker::Own { tokens, handle_prefix: "nanoleaf".into() };
pellicle_broker::open(&request, &own, sink, |route| log(route), |sink, control| {
    if usb_about_to_free() { control.pull(); }
    keep_running
})?;
```

- With a broker running and the app approved, frames come from the shared
  stream; otherwise (no broker, declined, different monitor or cursor, can't
  import the modifier) the app opens its own stream, as today. `on_route` says
  which and why.
- The own stream must show one whole monitor (`output` when it names one,
  matched the way the quirks say); otherwise `open` fails and forgets the saved
  permission so the next start asks again (Nanoleaf's rule).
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
  cursor, so Nanoleaf's hidden cursor and Clipfall's embedded cursor don't share on
  Hyprland unless Clipfall opts into a hidden cursor) and the same monitor.

## Recording (`pellicle-recorder`)

`NativeReplay` is Clipfall's controller, unchanged apart from types:

| Clipfall today | pellicle |
| --- | --- |
| `clipfall_core::CaptureConfig` | `pellicle_recorder::config::RecorderConfig` (same field names; set `audio_sources` to what `CaptureConfig::sources()` returns) |
| `clipfall_core::config::{AudioSource, VOICE_APPS}` | `pellicle_recorder::config::{AudioSource, VOICE_APPS}` |
| `clipfall_capture::CaptureEvent` (from the native recorder) | `pellicle_recorder::config::RecorderEvent` (same variants) |
| `clipfall_recorder::{NativeReplay, Carry, CaptureStats, available, policy_of, window, ring, spill}` | `pellicle_recorder::…` (same names) |
| `clipfall_gamecap::…` | `pellicle_gamecap::…` |

The game layer and GL shim keep their library names, layer name, `CLIPFALL_*`
variables, socket paths and protocol version, so installed layers and Steam launch
options keep working; packaging copies `libclipfall_vklayer.so`,
`libclipfall_glcap.so` and `clipfall-gl` from pellicle's build instead.
`restart_needed` stays in Clipfall (it decides on Clipfall's settings).

Until Clipfall switches, recorder changes keep landing in Clipfall;
`scripts/sync-from-clipfall.sh` brings them across.

pellicle's recorder now differs from Clipfall's: NVENC takes NV12 from a CUDA
kernel (`cuda/nv12.cu`, BT.709 limited, the VA-API shader's maths) instead of
BGRA, which cuts the encoder's VRAM at 4K with lookahead 8 from 811 MiB to
about 577 MiB. A sync touching `encoder.rs`, `backend.rs` or `cuda.rs` needs a
hand merge; switching Clipfall over to pellicle-recorder ends the syncs.
Measure with `cargo test -p pellicle-recorder --release vram_probe -- --ignored --nocapture`.
