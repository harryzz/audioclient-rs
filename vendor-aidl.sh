#!/usr/bin/env bash
# Regenerate the vendored AIDL closure under ./aidl/ from an AOSP checkout.
# ./aidl/ is committed (so the crate builds self-contained); run this only to
# refresh it against a different AOSP version.
#
# ‼️ The AOSP version MUST match the TARGET DEVICE's audioserver — the private
# `audio_track_cblk_t` struct and the AIDL transaction layout are version-specific.
#
# Usage:
#   ./vendor-aidl.sh <aosp-root>
# where <aosp-root> contains a (partial) AOSP tree with:
#   frameworks/av/media/libaudioclient/aidl
#   frameworks/av/media/libshmem/aidl
#   frameworks/av/aidl
#   frameworks/av/include/private/media/AudioTrackShared.h
#   system/hardware/interfaces/media/aidl
#
# Note: ./aidl/aidl-stubs/ holds minimal hand-written stand-ins for framework types
# that aren't shipped in the AOSP AIDL trees (AttributionSourceState, ParcelFileDescriptor,
# PersistableBundle). It is crate-owned and is NOT refreshed by this script.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="${1:-}"
DST="$HERE/aidl"

[ -n "$SRC" ] || { echo "usage: $0 <aosp-root>  (see header for the expected layout)"; exit 2; }
[ -d "$SRC/frameworks/av" ] || { echo "✗ no frameworks/av under $SRC"; exit 1; }

# (AOSP src-relative path | crate dst-relative path)
PAIRS=(
  "frameworks/av/media/libaudioclient/aidl|aosp-frameworks-av/media/libaudioclient/aidl"
  "frameworks/av/media/libshmem/aidl|aosp-frameworks-av/media/libshmem/aidl"
  "frameworks/av/aidl|aosp-frameworks-av/aidl"
  "system/hardware/interfaces/media/aidl|aosp-system-hardware-interfaces/media/aidl"
)

echo "▸ refreshing AIDLs from $SRC -> $DST  (aidl-stubs/ left untouched)"
for pair in "${PAIRS[@]}"; do
  s="$SRC/${pair%%|*}"
  d="$DST/${pair##*|}"
  [ -d "$s" ] || { echo "✗ missing source dir: $s"; exit 1; }
  rm -rf "$d"
  mkdir -p "$(dirname "$d")"
  cp -a "$s" "$d"
  echo "  copied  ${pair%%|*}"
done

# Reference copy of the private CBLK header to port to Rust (not used by codegen,
# but the source of truth for the audio_track_cblk_t struct layout).
CBLK_SRC="frameworks/av/include/private/media/AudioTrackShared.h"
CBLK_DST="aosp-frameworks-av/include/private/media/AudioTrackShared.h"
if [ -f "$SRC/$CBLK_SRC" ]; then
  mkdir -p "$DST/$(dirname "$CBLK_DST")"
  cp -a "$SRC/$CBLK_SRC" "$DST/$CBLK_DST"
  echo "  copied  $CBLK_SRC (reference for the CBLK port)"
fi

echo "✓ refreshed ./aidl/ . Rebuild + commit ./aidl/ ."
