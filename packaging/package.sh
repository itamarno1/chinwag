#!/usr/bin/env bash
# Builds the release files for one version: a .tar.xz archive and an AppImage.
#
#   packaging/package.sh v0.1.0 [path/to/chinwag]
#
# Needs linuxdeploy (downloaded to .cache/ if missing). Output goes to dist/.
set -euo pipefail

version="${1:?usage: package.sh VERSION [BINARY]}"
binary="${2:-target/release/chinwag}"
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
dist="$root/dist"
rm -rf "$dist"
mkdir -p "$dist"

# --- .tar.xz: the binary with its README and licence ---
name="chinwag-${version}-x86_64-linux"
mkdir -p "$dist/$name"
install -m755 "$binary" "$dist/$name/chinwag"
cp README.md LICENSE "$dist/$name/"
tar -C "$dist" -cJf "$dist/$name.tar.xz" "$name"
rm -rf "${dist:?}/$name"

# --- AppImage ---
tools="$root/.cache/packaging"
mkdir -p "$tools"
linuxdeploy="$tools/linuxdeploy-x86_64.AppImage"
if [[ ! -x "$linuxdeploy" ]]; then
    curl -fsSL -o "$linuxdeploy" \
        https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage
    chmod +x "$linuxdeploy"
fi
appdir="$dist/AppDir"
# PipeWire and ALSA come from the system: their plugins and module paths
# must match the installed versions. Opus and the rest are bundled.
APPIMAGE_EXTRACT_AND_RUN=1 \
LDAI_OUTPUT="$dist/chinwag-${version}-x86_64.AppImage" \
OUTPUT="$dist/chinwag-${version}-x86_64.AppImage" \
    "$linuxdeploy" --appdir "$appdir" \
    --executable "$binary" \
    --desktop-file packaging/chinwag.desktop \
    --icon-file packaging/chinwag.svg \
    --exclude-library 'libpipewire-0.3.so*' \
    --exclude-library 'libasound.so*' \
    --output appimage
rm -rf "$appdir"

cd "$dist"
sha256sum chinwag-* > SHA256SUMS
ls -l "$dist"
