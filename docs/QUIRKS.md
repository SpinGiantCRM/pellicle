# Quirks

Compositors and drivers differ in ways that matter for screen capture. pellicle
keeps what is known about them in a table, so a fix or a newly verified version
reaches every app without rebuilding it.

See what applies on your machine:

```bash
cargo run -p pellicle-quirks --example show /dev/dri/renderD128
```

## Where the table comes from

1. Built-in entries: [`crates/pellicle-quirks/src/builtin.toml`](../crates/pellicle-quirks/src/builtin.toml).
2. Your overrides: `$XDG_CONFIG_HOME/pellicle/quirks.toml` (usually
   `~/.config/pellicle/quirks.toml`). An entry with the same `id` as a built-in one
   replaces it; a new `id` is added after the built-in entries. A broken file is
   reported as a warning and ignored.

Entries apply in order. Each one sets only the fields it names, on top of what
earlier matching entries set. With nothing matching, the safest defaults apply
(implicit sync, colour unverified, frame rate enforced by pellicle).

## Writing an override

Example: you re-tested Hyprland 0.58 and its colours are still exact.

```toml
schema = 1

[[quirk]]
id = "hyprland-0.57-colour"          # same id: replaces the built-in entry
note = "Re-probed 0.58.1 on 2026-12-01: SDR sRGB bytes unchanged"
match = { compositor = "hyprland", version = [["0.57.0", "0.59.0"]] }
colour_contract_verified = true
sdr_under_hdr = true
```

`match` keys (all given keys must match):

| Key | Meaning |
| --- | --- |
| `compositor` | `hyprland`, `kwin`, or the first `XDG_CURRENT_DESKTOP` name in lower case |
| `version` | list of `[first, end)` ranges, `major.minor.patch` |
| `gpu_vendor` | `nvidia`, `amd`, `intel` (the GPU that imports frames) |

Fields:

| Field | Values | Meaning |
| --- | --- | --- |
| `explicit_sync` | bool | Request SyncTimeline buffers |
| `acquire_wait_needed` | bool | Wait on the producer's implicit fence before reading |
| `max_framerate` | `unknown`, `honoured`, `negotiated_but_exceeded`, `ignored` | What the compositor does with a requested maximum rate |
| `colour_contract_verified` | bool | Pixels verified as display-referred sRGB on this version |
| `sdr_under_hdr` | bool | SDR bytes even on an HDR output (never decode PQ/HLG) |
| `output_match` | `mapping_id`, `position_size` | How a stream is matched to a monitor |
| `cursor_modes` | list of `hidden`, `embedded`, `metadata` | What the portal offers |
| `blocks_direct_scanout` | bool | A monitor stream stops direct scanout of fullscreen apps |
| `render_per_stream` | bool | Each stream costs its own render pass |
| `prefer_alpha_format` | bool | Prefer ARGB8888 for zero-copy import |
| `token_name` | string | Restore tokens are stored per compositor under this name |

Found something that holds for everyone? Please send it upstream with how you
measured it, so the built-in table improves.
