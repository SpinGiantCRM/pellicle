#!/usr/bin/env bash
# Regenerate crates/pellicle-recorder/cuda/nv12.ptx from nv12.cu. The PTX is
# lowered to ISA 6.0 / sm_50 (Maxwell, driver 384+): the kernel uses nothing
# newer, and the driver JIT-compiles it for the GPU it runs on.
set -euo pipefail
d=$(git -C "$(dirname "$0")/.." rev-parse --show-toplevel)/crates/pellicle-recorder/cuda
nvcc -ptx -arch=compute_75 -O3 "$d/nv12.cu" -o "$d/nv12.ptx.tmp"
sed -E -e 's/^\.version .*/.version 6.0/' -e 's/^\.target .*/.target sm_50/' \
    -e '/^\/\/ Compiler Build ID|^\/\/ Cuda compilation tools|^\/\/ Based on /d' \
    "$d/nv12.ptx.tmp" > "$d/nv12.ptx"
rm "$d/nv12.ptx.tmp"
