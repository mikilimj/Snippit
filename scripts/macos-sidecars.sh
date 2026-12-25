#!/usr/bin/env bash
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
target=aarch64-apple-darwin

# Checksum-pinned standalone ARM64 FFmpeg/ffprobe 9.1 builds from
# ffmpeg.martin-riedl.de (built against the macOS 12.3 SDK so otool/lipo on
# older Xcode runners can inspect them). Unlike Homebrew's ffmpeg, these link
# only macOS system libraries so the app bundle is self-contained.
ffmpeg_build_url="https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1"
ffmpeg_sha256=1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1
ffprobe_sha256=6ef2df5f575042923a28537ab37adf936f28bf3e7b85de23a1447ed447ec1dbd

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$repo/src-tauri/binaries"

verify_arm64_and_system_libs() {
  local binary="$1"
  local name="$2"
  case "$(file -b "$binary")" in
    *"Mach-O 64-bit executable arm64"*) ;;
    *)
      echo "Not an ARM64 executable: $binary" >&2
      file "$binary" >&2 || true
      exit 1
      ;;
  esac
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

for tool in ffmpeg ffprobe; do
  if [ "$tool" = ffmpeg ]; then
    sha256=$ffmpeg_sha256
  else
    sha256=$ffprobe_sha256
  fi
  archive="$work/$tool.zip"
  curl --fail --location --retry 3 --silent --show-error \
    "$ffmpeg_build_url/$tool.zip" --output "$archive"
  printf '%s  %s\n' "$sha256" "$archive" | shasum -a 256 -c -
  unzip -q "$archive" -d "$work/extract"
  binary="$work/extract/$tool"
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
