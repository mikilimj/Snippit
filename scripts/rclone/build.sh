#!/usr/bin/env bash
set -euo pipefail

recipe=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$recipe/../.." && pwd)
version=v1.74.3
source_sha256=3ba8bc7fb216f8f0307357ac67842467f453050468d5751e9269954819148568
if [[ $# -gt 0 ]]; then
  target=$1
else
  case "$(go env GOHOSTOS)/$(go env GOHOSTARCH)" in
    linux/amd64) target=x86_64-unknown-linux-gnu ;;
    windows/amd64) target=x86_64-pc-windows-msvc ;;
    darwin/amd64) target=x86_64-apple-darwin ;;
    darwin/arm64) target=aarch64-apple-darwin ;;
    *) echo "Unsupported build host. Pass a Snippit target explicitly." >&2; exit 1 ;;
  esac
fi
case "$target" in
  x86_64-unknown-linux-gnu) export GOOS=linux GOARCH=amd64; extension= ;;
  x86_64-pc-windows-msvc) export GOOS=windows GOARCH=amd64; extension=.exe ;;
  x86_64-apple-darwin) export GOOS=darwin GOARCH=amd64; extension= ;;
  aarch64-apple-darwin) export GOOS=darwin GOARCH=arm64; extension= ;;
  *) echo "Unsupported Snippit sidecar target: $target" >&2; exit 1 ;;
esac
export CGO_ENABLED=0 GOTOOLCHAIN=go1.26.3

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
curl --fail --location --retry 3 \
  "https://codeload.github.com/rclone/rclone/tar.gz/refs/tags/$version" \
  --output "$work/rclone.tar.gz"
if [[ $(uname -s) == Darwin ]]; then
  printf '%s  %s\n' "$source_sha256" "$work/rclone.tar.gz" | shasum -a 256 -c
else
  printf '%s  %s\n' "$source_sha256" "$work/rclone.tar.gz" | sha256sum -c
fi
tar --extract --gzip --file "$work/rclone.tar.gz" --directory "$work" --strip-components=1
cd "$work"
git apply "$recipe/account-identity.patch"
cp "$recipe/drive_test.go" backend/drive/snippit_account_test.go
cp "$recipe/dropbox_test.go" backend/dropbox/snippit_account_test.go
GOOS=$(go env GOHOSTOS) GOARCH=$(go env GOHOSTARCH) \
  go test -mod=readonly ./backend/drive ./backend/dropbox -run '^TestSnippitAccountIdentity$'
go build -mod=readonly -trimpath -buildvcs=false \
  -ldflags '-X github.com/rclone/rclone/fs.VersionSuffix=snippit.1' -o "sidecar$extension" .
mkdir -p "$repo/src-tauri/binaries"
install -m 755 "sidecar$extension" "$repo/src-tauri/binaries/snippit-rclone-$target$extension"
