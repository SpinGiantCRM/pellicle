# Contributing to pellicle

Thanks for helping. pellicle is Rust only; please don't add build steps or tools in
other languages.

## Before a pull request

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny check
```

CI runs the first three on stable and on the oldest supported Rust (1.95).

GPU and live-desktop tests are `#[ignore]`d and need real hardware; each test's doc
comment says how to run it. Run the ones near your change and say in the pull
request which you ran, on which GPU, driver and compositor.

## What to keep in mind

- **Compatibility contracts** ([docs/DESIGN.md](docs/DESIGN.md#compatibility-contracts)):
  apps brand the game layer and GL shim at build time
  (`pellicle_gamecap::brand`), and installed games and launch options rely on the
  resulting variable names and socket paths, and on the protocol version. Don't
  change how a brand maps to names without a migration plan.
- **No app names or app settings in pellicle.** Everything app-specific comes from
  the app: its identity, folders, token naming and every recorder setting.
  `RecorderConfig` has no `Default` on purpose. CI fails if an app's name shows up.
- **Compositor behaviour is data.** A workaround for one compositor or driver
  version belongs in `crates/pellicle-quirks/src/builtin.toml` with the evidence for
  it ([docs/QUIRKS.md](docs/QUIRKS.md)), not in an `if` in the stream code.
- **Colour is a contract.** pellicle never changes pixels on the capture path; the
  encoders' conversions are BT.709 limited range and covered by colour-bar tests.
- **Measure.** Performance changes come with numbers (before/after, method).
- **No personal data in the repository**: no machine paths, tokens, grants or
  personal settings in code, tests, docs or fixtures.

## Regenerating checked-in artefacts

- `crates/pellicle-recorder/cuda/nv12.ptx`: `scripts/gen-nv12-ptx.sh` (needs `nvcc`).
- `crates/pellicle-vklayer/shaders/tonemap.spv`: see the comment at the top of
  `tonemap.comp`.
- The anti-cheat list: `cargo run -p pellicle-gamecap --example update-anticheat`.

## Licence

By contributing you agree that your contribution is licensed under MIT OR
Apache-2.0, as the project is.
