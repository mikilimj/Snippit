#!/usr/bin/env bash
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
target=aarch64-apple-darwin
prefix=$(brew --prefix ffmpeg)
mkdir -p "$repo/src-tauri/binaries"

for tool in ffmpeg ffprobe; do
  source="$prefix/bin/$tool"
  if ! lipo -verify_arch arm64 "$source"; then
    echo "Not an ARM64 executable: $source" >&2
    exit 1
  fi
  # shortcut: uses Homebrew dylibs, bundle them for distribution.
  install -m 755 "$source" "$repo/src-tauri/binaries/$tool-$target"
done

bash "$repo/scripts/rclone/build.sh" "$target"
