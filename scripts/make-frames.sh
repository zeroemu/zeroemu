#!/bin/sh
# Redraws the Galaxy phones' frames, packaging/frames/galaxy_*.webp, from
# packaging/frames/galaxy.swift, and prints the numbers src/gpu/frames.rs has for them.
# Only needed after galaxy.swift changes; the pictures are committed so building zeroemu
# needs neither Swift nor cwebp. The Pixels' (pixel_*.webp) are the Android Open Source
# Project's own files, and aren't drawn here (see NOTICE).
set -eu
cd "$(dirname "$0")/.."
[ "$(uname -s)" = Darwin ] || { echo "the frames are drawn with macOS's CoreGraphics" >&2; exit 1; }
command -v cwebp >/dev/null || { echo "cwebp makes the .webp files: brew install webp" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
swift packaging/frames/galaxy.swift "$tmp"
# One at a time on each core: each takes seconds.
printf '%s\0' "$tmp"/*.png | xargs -0 -n 1 -P "$(sysctl -n hw.ncpu)" sh -c '
    out=packaging/frames/$(basename "$1" .png).webp
    cwebp -quiet -lossless -z 9 "$1" -o "$out" && echo "wrote $out"' -
