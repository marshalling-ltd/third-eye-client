#!/usr/bin/env bash
# Packages a built third-eye-client binary as a Debian .deb.
#
# Usage: scripts/build_deb.sh <binary> <output.deb> [ffmpeg]
#
# Shared by scripts/build_linux.sh and the build-linux job in release.yml so
# the local and CI packages are identical.
#
# Layout:
#   /usr/lib/third-eye-client/third-eye-client   the app
#   /usr/lib/third-eye-client/ffmpeg             bundled ffmpeg (optional)
#   /usr/bin/third-eye-client                    symlink to the app
#   /usr/share/applications/third-eye-client.desktop
#   /usr/share/pixmaps/third-eye-client.png
#
# The app finds ffmpeg next to its real executable (current_exe resolves the
# /usr/bin symlink), so the bundled copy is used without touching PATH.
set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
  echo "Usage: $0 <binary> <output.deb> [ffmpeg]" >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY="$(readlink -f "$1")"
OUTPUT="$2"
FFMPEG="${3:-}"
PKG="third-eye-client"

for tool in dpkg-deb dpkg-shlibdeps; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "Error: $tool not found (install dpkg-dev)." >&2
    exit 1
  fi
done
if [[ ! -f "$BINARY" ]]; then
  echo "Error: binary not found at $BINARY" >&2
  exit 1
fi

VERSION="$(grep -m1 -E '^version = "' "$ROOT_DIR/Cargo.toml" | cut -d'"' -f2)"
if [[ -z "$VERSION" ]]; then
  echo "Error: could not read version from Cargo.toml" >&2
  exit 1
fi

# Package files must be 755/644 regardless of the caller's umask.
umask 022
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/root"

install -Dm755 "$BINARY" "$STAGE/usr/lib/$PKG/$PKG"
if [[ -n "$FFMPEG" ]]; then
  install -Dm755 "$FFMPEG" "$STAGE/usr/lib/$PKG/ffmpeg"
fi
mkdir -p "$STAGE/usr/bin"
ln -s "../lib/$PKG/$PKG" "$STAGE/usr/bin/$PKG"

install -Dm644 "$ROOT_DIR/assets/logo.png" "$STAGE/usr/share/pixmaps/$PKG.png"
mkdir -p "$STAGE/usr/share/applications"
cat > "$STAGE/usr/share/applications/$PKG.desktop" << EOF
[Desktop Entry]
Type=Application
Name=Third Eye
Comment=Map, telemetry and live video for Third Eye devices
Exec=$PKG
Icon=$PKG
StartupWMClass=$PKG
Categories=Utility;
EOF

# Shared libraries the binary links against directly...
mkdir -p "$WORK/debian"
printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' "$PKG" "$PKG" > "$WORK/debian/control"
SHLIBS="$(cd "$WORK" && dpkg-shlibdeps -O "$STAGE/usr/lib/$PKG/$PKG" 2>/dev/null \
  | sed -n 's/^shlibs:Depends=//p')"
# ...plus the ones winit and the GL renderer load at runtime with dlopen,
# which dpkg-shlibdeps can't see.
DLOPENED="libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-cursor0, \
libwayland-egl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxrandr2, libegl1, libgl1"
DEPENDS="${SHLIBS:+$SHLIBS, }$DLOPENED"

INSTALLED_KB="$(du -sk "$STAGE" | cut -f1)"
mkdir -p "$STAGE/DEBIAN"
{
  echo "Package: $PKG"
  echo "Version: $VERSION"
  echo "Section: video"
  echo "Priority: optional"
  echo "Architecture: $(dpkg --print-architecture)"
  echo "Maintainer: Marshalling <noreply@marshalling.eu>"
  echo "Installed-Size: $INSTALLED_KB"
  echo "Depends: $DEPENDS"
  if [[ -z "$FFMPEG" ]]; then
    # Nothing bundled: the app falls back to ffmpeg on PATH.
    echo "Recommends: ffmpeg"
  fi
  echo "Description: Third Eye desktop client"
  echo " Desktop companion for Third Eye devices. Connects over"
  echo " Bluetooth or the network to show the device on a live map, display"
  echo " its telemetry, and play and record its live video stream."
} > "$STAGE/DEBIAN/control"

mkdir -p "$(dirname "$OUTPUT")"
dpkg-deb --root-owner-group --build "$STAGE" "$OUTPUT" >/dev/null
echo "Built $OUTPUT ($PKG $VERSION)"
