# Third-party notices

pellicle's own code is MIT OR Apache-2.0. These notices cover material it adapts
or ships. Cargo dependencies carry their own licences (see `cargo deny check`).

## Anti-cheat game list

`crates/pellicle-gamecap/src/anticheat.rs` is generated from the AreWeAntiCheatYet
games list (MIT); `cargo run -p pellicle-gamecap --example update-anticheat` regenerates it. Licence text:
`packaging/notices/awacy-LICENSE`.

## FFmpeg, Opus, dav1d

The recorder links FFmpeg's libavcodec/libavformat (LGPL-2.1+ builds only; see
`packaging/ffmpeg/build.sh`). Bundles that ship FFmpeg must carry its LGPL notice
and, for the configured codecs, `packaging/notices/opus-COPYING` and
`packaging/notices/dav1d-COPYING`.

## PipeWire Rust example

The PipeWire stream setup in `crates/pellicle-capture` (from Nanoleaf's `stream-probe`) adapts the PipeWire
Rust `examples/streams.rs` example, and its raw buffer accessors (`RawBuf` in
`stream.rs`) follow pipewire-rs' `Buffer::datas_mut` and `Buffer::find_meta`.
Source: https://gitlab.freedesktop.org/pipewire/pipewire-rs/-/blob/master/pipewire/examples/streams.rs

Copyright The pipewire-rs Contributors.

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next
paragraph) shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
