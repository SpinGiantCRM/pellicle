#!/usr/bin/env bash
# Build the LGPL-only FFmpeg that Clipfall's release bundles ship.
#   packaging/ffmpeg/build.sh            -> packaging/ffmpeg/out/{lib,bin}
#
# Licence: no --enable-gpl, no --enable-nonfree, so FFmpeg's configure
# refuses GPL/non-free components and the result is LGPL v2.1 or later
# (checked at the end with `ffmpeg -L`). Kept: NVENC (via MIT nv-codec-headers,
# loaded at run time), VA-API, Opus (BSD) and dav1d (BSD) for AV1 decoding.
# Run paths ($ORIGIN) make the programs and libraries find each other first.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FFMPEG_VERSION=9.1
FFMPEG_SHA256=${FFMPEG_SHA256:-}
NVHDR_TAG=n12.2.72.0       # driver 550+; SDK 13 would need driver 610+
WORK="$HERE/work"; OUT="$HERE/out"
mkdir -p "$WORK"
cd "$WORK"

fetch() { # url file
  [ -f "$2" ] || curl -fL --proto '=https' -o "$2.part" "$1" && { [ -f "$2" ] || mv "$2.part" "$2"; }
}
fetch "https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz" "ffmpeg-$FFMPEG_VERSION.tar.xz"
fetch "https://github.com/FFmpeg/nv-codec-headers/archive/refs/tags/$NVHDR_TAG.tar.gz" "nv-codec-headers-$NVHDR_TAG.tar.gz"
if [ -n "$FFMPEG_SHA256" ]; then
  echo "$FFMPEG_SHA256  ffmpeg-$FFMPEG_VERSION.tar.xz" | sha256sum -c -
fi
sha256sum "ffmpeg-$FFMPEG_VERSION.tar.xz" "nv-codec-headers-$NVHDR_TAG.tar.gz" > sources.sha256

# FFmpeg's x86 assembly needs nasm; build it locally if the system lacks it.
if ! command -v nasm >/dev/null; then
  NASM=2.16.03
  fetch "https://www.nasm.us/pub/nasm/releasebuilds/$NASM/nasm-$NASM.tar.xz" "nasm-$NASM.tar.xz"
  if [ ! -x "$WORK/tools/bin/nasm" ]; then
    rm -rf "nasm-$NASM"; tar xf "nasm-$NASM.tar.xz"
    (cd "nasm-$NASM" && ./configure --prefix="$WORK/tools" >/dev/null && make -j"$(nproc)" >/dev/null && make install >/dev/null)
  fi
  export PATH="$WORK/tools/bin:$PATH"
fi

rm -rf "ffmpeg-$FFMPEG_VERSION" "nv-codec-headers-$NVHDR_TAG" nvhdr
tar xf "ffmpeg-$FFMPEG_VERSION.tar.xz"
tar xf "nv-codec-headers-$NVHDR_TAG.tar.gz"
make -C "nv-codec-headers-$NVHDR_TAG" PREFIX="$WORK/nvhdr" install >/dev/null

cd "ffmpeg-$FFMPEG_VERSION"
PKG_CONFIG_PATH="$WORK/nvhdr/lib/pkgconfig" ./configure \
  --prefix=/ \
  --enable-shared --disable-static \
  --disable-doc --disable-ffplay --disable-debug \
  --disable-autodetect \
  --enable-ffnvcodec --enable-nvenc --enable-nvdec --enable-cuda \
  --enable-vaapi --enable-libdrm \
  --enable-libopus --enable-libdav1d \
  --enable-zlib \
  >"$WORK/configure.log" 2>&1 || { tail -30 "$WORK/configure.log"; exit 1; }
make -j"$(nproc)" >"$WORK/make.log" 2>&1 || { tail -30 "$WORK/make.log"; exit 1; }
rm -rf "$OUT"; mkdir -p "$OUT"
make DESTDIR="$OUT" install >/dev/null
# Find the bundled libraries first: programs go in libexec/, libraries in lib/.
command -v patchelf >/dev/null || { echo "patchelf is needed" >&2; exit 1; }
# Opus and dav1d (both BSD) come along so the bundle doesn't depend on them.
for dep in libopus.so.0 libdav1d.so.7; do
  src="$(ldd "$OUT/lib/libavcodec.so.63" | awk -v d="$dep" '$1 == d { print $3 }')"
  [ -n "$src" ] && cp -L "$src" "$OUT/lib/$dep"
done
for f in "$OUT"/lib/lib*.so.*.*; do patchelf --set-rpath '$ORIGIN' "$f"; done
patchelf --set-rpath '$ORIGIN' "$OUT/lib/libopus.so.0" "$OUT/lib/libdav1d.so.7" 2>/dev/null || true
for f in "$OUT"/bin/ffmpeg "$OUT"/bin/ffprobe; do patchelf --set-rpath '$ORIGIN/../lib' "$f"; done
cp "$WORK/sources.sha256" "$OUT/SOURCES.sha256"
cp COPYING.LGPLv2.1 "$OUT/COPYING.LGPLv2.1"
grep -E '^FFMPEG_CONFIGURATION|^ffmpeg' config.h | head -1 > "$OUT/CONFIGURATION" || true

licence="$(LD_LIBRARY_PATH="$OUT/lib" "$OUT/bin/ffmpeg" -hide_banner -L 2>&1 | head -3)"
echo "$licence"
case "$licence" in
  *"Lesser General Public"*) echo "OK: LGPL build in $OUT" ;;
  *) echo "NOT an LGPL build" >&2; exit 1 ;;
esac
