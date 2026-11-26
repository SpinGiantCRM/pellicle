# Recorder optimisation (phase 1): results per change

Each change is checked with `scripts/bench/check_recorder.py` (must pass) and
measured with `scripts/bench/bench_recorder.py screen` and `game`, against
the build before it. Machine and method as in `baseline.md`; the GPU is
shared with other programs (listed per run), so encoder utilisation and the
game's frame rate are noisy. Runs alternate between builds; medians where
there are several.

Screen runs record the 4K monitor (desktop, mostly still) for 30 s, AV1
`very_high`, 60 fps. Game runs record `vkgears` at 3840×2160 in headless
gamescope for 30 s with two silent audio tracks. `vkgears` content varies
from run to run (the gears spin at ~1000 fps, sampled at 60), so its bitrate
is not comparable between runs.

## 1. Encode outside the ring lock

Encoded packets are collected per frame and pushed under a short lock;
saves copy packet handles under the lock and sort outside it; the frame
counter is an atomic.

| Run | CPU | `clipfall-record` | RSS growth | Encoder | Bitrate |
|---|---|---|---|---|---|
| Screen, master (2 runs) | 1.29 / 1.61% | 0.96 / 1.12% | 1.22 / 0.20 MB/s | 22% | 10.1 / 10.9 Mbit/s |
| Screen, this change (2 runs) | 1.26 / 1.35% | 0.93 / 0.96% | 1.33 / 1.43 MB/s | 22 / 46% | 10.9 / 11.8 Mbit/s |
| Game, master | 1.87% | 0.99% | 1.87 MB/s | 48% | content varies |
| Game, this change | 2.04% | 1.39% | 2.47 MB/s | 37% | content varies |

No measurable change in cost, as expected: every pipeline and (before
change 2) audio ran on the one recorder thread, so the lock was only
contended by saves, the session writer and status calls. What changes is
that a save or `buffered_secs` no longer waits behind an encode and its GPU
waits.

`check_recorder.py`: PASS (8.1 s for 8 s asked, 486/486 frames on the grid,
two audio tracks the full length, real-time GStreamer playback).

## 2. Audio on its own thread, PipeWire timestamps, bounded audio

Audio tracks run on their own PipeWire loop (`clipfall-audio`). Capture
times come from the stream's graph time minus the device delay, falling back
to arrival time when PipeWire reports none or a time more than 200 ms from
arrival. Screen frames use their buffer header's presentation time when it
is plausible on our monotonic clock (not in the future, at most 100 ms old).
The ring ages out a closed game's pictures once they are older than the
buffer length, so audio no longer grows without limit in game mode.

| Run | CPU | `clipfall-record` | `clipfall-audio` | RSS growth | Encoder |
|---|---|---|---|---|---|
| Screen, change 1 (2 runs) | 1.26 / 1.35% | 0.93 / 0.96% | – | 1.33 / 1.43 MB/s | 22 / 46% |
| Screen, this change (2 runs) | 1.29 / 1.59% | 0.93 / 0.96% | – (no audio tracks) | 1.21 / 1.34 MB/s | 22 / 64% |
| Game + 2 audio tracks, change 1 | 2.04% | 1.39% | – | 2.47 MB/s | 37% |
| Game + 2 audio tracks, this change | 2.34% | 1.02% | 0.39% | 2.51 MB/s | 49% |

Audio work moves off the video thread, with the same total cost. A game save
with two silent tracks: video 0–8.667 s (520 frames on the 60 fps grid),
audio 0.008–8.608 s.

`check_recorder.py`: PASS (8.12 s, 487/487 frames on the grid, two audio
tracks the full length, real-time playback).

Not measured: the A/V offset with real sound (a clap test needs the mic and
speakers, which the benchmarks never use).

## 3. Constant frame rate filled from a timer

A timer at the frame cadence repeats the last picture into slots that
passed without a frame, in every mode. It used to run only with several
monitors, every 100 ms. Before, a single screen that went still left up to
2 s of repeats to encode in one burst when the next frame came. The newest
three slots stay open for real frames still on their way. Saves now declare
the recording's frame rate instead of inferring it.

`still_screen_live` (new ignored test, 30 fps, 1.5 s with no frames): at most
1 picture encoded per timer tick, and 5 when the next real frame arrives,
where there used to be about 45 at once. Every gap is on the 33.3 ms grid.

| Run (screen 4K, alternating) | CPU | `clipfall-record` | RSS growth | Encoder |
|---|---|---|---|---|
| Change 2 (2 runs) | 1.22 / 1.06% | 0.96 / 0.79% | 1.37 / 1.48 MB/s | 26 / 22% |
| This change (2 runs) | 1.19 / 1.03% | 0.89 / 0.76% | 1.47 / 1.48 MB/s | 23 / 23% |

No change in screen-mode cost: Hyprland's portal keeps sending frames on a
still desktop, so the timer rarely fills. It matters for window capture and
compositors that stop sending, and in game mode between game frames.

`check_recorder.py`: PASS (8.22 s, 493/493 frames on the grid).

## 4. Capture only what gets encoded

Window capture asks for pictures on the recording's frame schedule, not right
after each arrives. Each of its three buffers tracks what changed since it
was last filled, so the compositor refreshes only that. A game frame whose
slot is taken is dropped before its GPU fence is waited on.

| Window capture, 4K Minecraft window at ~173 fps (5 s) | Copies per second |
|---|---|
| Before (copy right after each picture) | 173 |
| This change (paced to 60 fps) | 58 |

So about two thirds fewer 4K copies by the compositor for a window that
draws faster than it's recorded. The damage hint was the full frame for
Minecraft (the whole picture changes); a mostly still window like Clash of
Clans hints only what changed.

| Game, vkgears 4K (3 alternating runs each) | CPU | `clipfall-record` |
|---|---|---|
| Change 3 | 1.75 / 2.03 / 1.97% | 0.99 / 1.28 / 1.22% |
| This change | 2.46 / 1.91 / 2.58% | 1.21 / 1.22 / 1.16% |

No measurable difference in game mode. vkgears' own frame rate varied
from 580 to 3000 fps between runs on the shared GPU, so this case is noisy.

Fixed on the way: a new encoder's parameters were lost when its first
picture failed (an unimportable DMA-BUF before the shared-memory fallback),
so that window's clips couldn't be written.

`check_recorder.py`: PASS.

## 6. Live settings; the buffer survives a restart

Settings that don't change the stream apply to the running recorder without
a restart: shortcuts, notifications, autostart, full sessions, the output
folder, the buffer length and the games lists. When a restart is needed, the
native recorder hands its buffer to the new one. The new recorder continues
the old clock and puts its first picture on the old grid's next slot. The
gap is filled by repeating that picture, so the file has no hole. The
buffer is cleared instead when the stream differs: codec, frame rate or
audio tracks (checked before starting), or picture size, pixel format or
headers (checked at the first frame); or when the gap is longer than 2 s, or
several monitors are recorded. The VA-API encoder probe runs once per process.

Live check (isolated daemon, 4K60 AV1 screen): 8 s of recording, then a
live change (buffer length and shortcuts), then a restart that keeps the
stream (encoder `auto` → `nvenc`), then 10 s more, then a save of the whole
buffer:

| | Restarts after the live change | Carried | Clip | Frames off the 60 fps grid | Largest gap | GStreamer playback |
|---|---|---|---|---|---|---|
| Same stream | 0 | yes | 20.07 s, 1204 frames | 0 | 17 ms | 20.86 s (real time) |
| Frame rate 60 → 30 | 0 | no (starts again) | 9.73 s, 292 frames | 0 | 34 ms | 10.28 s |

`check_recorder.py`: PASS.

## 11. Recorder statistics

`GET /api/capture/stats` (see `docs/architecture/api.md`) reports pictures
in and out per second, repeats, drops, the mean encode time, the buffer's
size and length, and the encoder and its settings. `bench_recorder.py`
records drops, repeats and rates over each run.

First readings (20 s each):

| Run | Pictures in/s | Encoded/s | Drops | Repeats | Encode | Buffer |
|---|---|---|---|---|---|---|
| Screen 4K, 60 fps recording | 90.8 | 60.0 | 638 | 18 | 0.24 ms | 27.8 MB |
| Game, vkgears 4K | 64.7 | 60.0 | 121 | 27 | 0.18 ms | 63.8 MB |

- The portal delivers about 91 screen frames a second to a 60 fps
  recording, so a third are dropped after the compositor made them.
- An NVENC encode call takes 0.24 ms (the copy and submit; encoding is
  asynchronous), which bounds what asynchronous GPU sync can save on NVIDIA.

## 4b. Screen capture asks for the recording's frame rate

The screen-cast format offer now carries `maxFramerate` = the recording's
fps. Hyprland's portal honours it only in part:

| Screen 4K, 60 fps (2 alternating runs, 20 s) | Pictures in/s | Drops |
|---|---|---|
| Before | 109.5 / 111.6 | 1004 / 1051 |
| After | 95.3 / 94.2 | 718 / 708 |

About 30% fewer frames are made and then dropped. xdg-desktop-portal-hyprland has its
own `screencopy:max_fps` setting for the rest (the user's config).

## 7. RAM buffer with disk spill

The ring counts its bytes. Past the "Buffer memory limit" (Settings →
Capture; automatic = the smaller of 1.5 GB and a tenth of the machine's
memory), the oldest whole GOPs move to append-only 256 MB segment files in
this instance's own `<cache>/spill/<pid>/`. A segment deletes itself when
its last packet ages out. Saves read spilled packets back one at a time
while writing. At start an instance removes spill folders of processes that
no longer run. The limit can change while recording.

Live check (4K60 AV1 screen, 60 s buffer, a 20 MB limit for the test, 40 s
of recording):

| | Buffer in RAM | On disk | Whole-buffer save | Frames off the grid | GStreamer playback | Segments after stop |
|---|---|---|---|---|---|---|
| 20 MB limit | 20.1 MB | 15.0 MB | 40.25 s, 2415 frames, no decode errors | 0 | 40.94 s (real time) | 0 |

| Screen 4K, 40 s | CPU | Buffer in RAM | RSS at the end |
|---|---|---|---|
| No limit reached | 1.29% | 41.1 MB | 439 MB |
| 20 MB limit | 1.29% | 20.4 MB | 365 MB |

With the automatic limit nothing spills for a typical buffer (180 s of 4K at
the 40 Mbit/s of a real game is about 900 MB). Longer buffers now cost disk
instead of RAM.

## 5. GPU sync without waiting (VA-API)

The VA-API path's colour conversion no longer ends in `glFinish`. Its EGL
native fence is exported as a sync file and attached to the encoder
surface's DMA-BUFs (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`), so the encoder's read
waits for it on the GPU. Drivers or kernels without either fall back to
`glFinish`. `vaSyncSurface` runs only when a pool surface is reused.

| Screen 4K on the AMD iGPU (VA-API HEVC, shared memory; 2 alternating runs, 20 s) | CPU | `clipfall-record` | Encode per picture |
|---|---|---|---|
| Before | 14.3 / 10.7% | 13.2 / 10.0% | 6.94 / 5.44 ms |
| After | 12.8 / 10.2% | 12.3 / 9.8% | 3.79 / 2.87 ms |

NVENC was left as it is. Its whole encode call takes about 0.24 ms (change
11's stats), and the CUDA copy must finish before the capture buffer goes
back to the compositor anyway, so an asynchronous copy would save at most a
fraction of that.

`check_recorder.py`: PASS on NVENC, and on VA-API HEVC (485/485 frames on
the grid, real-time playback). The VA-API colour-bar tests (which decode
and check the pixels) pass.
