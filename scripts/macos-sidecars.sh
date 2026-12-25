#!/usr/bin/env bash
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
target=aarch64-apple-darwin

# Checksum-pinned standalone ARM64 FFmpeg/ffprobe builds from
# aagedal/ffmpeg-apple-silicon (FFmpeg 9.0.2 full). Unlike Homebrew's ffmpeg,
# these link only macOS system libraries so the app bundle is self-contained.
ffmpeg_static_release=v9.0.2-1
ffmpeg_static_url="https://github.com/aagedal/ffmpeg-apple-silicon/releases/download/$ffmpeg_static_release"
ffmpeg_static_zip=ffmpeg-9.0.2-full-macos-arm64.zip
ffmpeg_static_sha256=004ed3719259c9ce973b82ae399ada187bba62b2eba0c09e7751524b15cbaec3

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$repo/src-tauri/binaries"

verify_arm64_and_system_libs() {
  local binary="$1"
  local name="$2"
  if ! lipo -verify_arch arm64 "$binary" >/dev/null 2>&1; then
    echo "Not an ARM64 executable: $binary" >&2
    exit 1
  fi
  local deps
  deps=$(otool -L "$binary" | awk 'NR > 1 { print $1 }')
  local unbundled
  unbundled=$(printf '%s\n' "$deps" | grep -Ev '^(/System/Library/|/usr/lib/)' || true)
  if [ -n "$unbundled" ]; then
    echo "$name links non-system libraries:" >&2
    printf '%s\n' "$unbundled" >&2
    exit 1
  fi
}

archive="$work/$ffmpeg_static_zip"
curl --fail --location --retry 3 --silent --show-error \
  "$ffmpeg_static_url/$ffmpeg_static_zip" --output "$archive"
printf '%s  %s\n' "$ffmpeg_static_sha256" "$archive" | shasum -a 256 -c -
unzip -q "$archive" -d "$work/extract"
bundle="$work/extract/ffmpeg-9.0.2-full-macos-arm64"
for tool in ffmpeg ffprobe; do
  binary="$bundle/$tool"
  chmod 755 "$binary"
  verify_arm64_and_system_libs "$binary" "$tool"
  "$binary" -version >/dev/null 2>&1 || {
    echo "$tool failed to execute" >&2
    exit 1
  }
  install -m 755 "$binary" "$repo/src-tauri/binaries/$tool-$target"
  "$repo/src-tauri/binaries/$tool-$target" -version | sed -n '1p'
done

bash "$repo/scripts/rclone/build.sh" "$target"
rclone="$repo/src-tauri/binaries/snippit-rclone-$target"
verify_arm64_and_system_libs "$rclone" "snippit-rclone"
rclone_version=$("$rclone" version | sed -n '1p')
printf '%s\n' "$rclone_version"
if [[ "$rclone_version" != *snippit.1* ]]; then
  echo "snippit-rclone is not the private Snippit build: $rclone_version" >&2
  exit 1
fi
