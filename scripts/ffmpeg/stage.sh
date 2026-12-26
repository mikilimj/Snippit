#!/usr/bin/env bash
set -euo pipefail

recipe=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$recipe/../.." && pwd)
target=${1:-$(rustc -vV | sed -n 's/^host: //p')}
# shellcheck source=pins.sh
source "$recipe/pins.sh"
extension=
case "$target" in
  x86_64-unknown-linux-gnu) archive=$linux_archive; sha256=$linux_sha256 ;;
  x86_64-pc-windows-msvc) archive=$windows_archive; sha256=$windows_sha256; extension=.exe ;;
  aarch64-apple-darwin|x86_64-apple-darwin)
    # macOS development uses the builder's installed media tools.
    mkdir -p "$repo/src-tauri/binaries"
    for tool in ffmpeg ffprobe; do
      input=$(command -v "$tool") || { echo "Install $tool and add it to PATH." >&2; exit 1; }
      install -m 755 "$input" "$repo/src-tauri/binaries/$tool-$target"
    done
    exit 0 ;;
  *) echo "Unsupported Snippit sidecar target: $target" >&2; exit 1 ;;
esac

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cache=${SNIPPIT_FFMPEG_ARCHIVE_DIR:-$scratch}
mkdir -p "$cache"
download="$cache/$archive"
if [[ ! -f "$download" ]]; then
  curl --fail --location --retry 3 \
    "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/$release/$archive" \
    --output "$scratch/$archive"
  mv -- "$scratch/$archive" "$download"
fi
# Check the archive even on a cache hit, before extracting or staging anything.
if [[ $(uname -s) == Darwin ]]; then
  verify=(shasum -a 256 -c)
else
  verify=(sha256sum -c)
fi
if ! printf '%s  %s\n' "$sha256" "$download" | "${verify[@]}"; then
  echo "Remove the invalid archive at $download and retry." >&2
  exit 1
fi

mkdir -p "$scratch/extracted" "$repo/src-tauri/binaries"
case "$archive" in
  *.tar.xz) tar -xJf "$download" -C "$scratch/extracted" ;;
  *.zip) unzip -q "$download" -d "$scratch/extracted" ;;
esac
folder=${archive%.tar.xz}
folder=${folder%.zip}
for tool in ffmpeg ffprobe; do
  install -m 755 "$scratch/extracted/$folder/bin/$tool$extension" \
    "$repo/src-tauri/binaries/$tool-$target$extension"
done
