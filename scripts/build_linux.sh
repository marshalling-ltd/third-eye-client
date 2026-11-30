#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "Error: scripts/build_linux.sh must be run on Linux." >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
EXECUTABLE_NAME="third-eye-client"
BUILD_PROFILE="${BUILD_PROFILE:-release}"
FFMPEG_SOURCE="${FFMPEG_SOURCE:-}"

if [[ "$BUILD_PROFILE" == "release" ]]; then
  CARGO_BUILD_ARGS=(--release)
  PROFILE_DIR="release"
elif [[ "$BUILD_PROFILE" == "debug" ]]; then
  CARGO_BUILD_ARGS=()
  PROFILE_DIR="debug"
else
  echo "Error: BUILD_PROFILE must be 'release' or 'debug' (got '$BUILD_PROFILE')." >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# System dependencies
# ---------------------------------------------------------------------------

# The package list is shared with ci.yml and release.yml so the three cannot
# drift apart.
PKG_LIST="$ROOT_DIR/scripts/linux-packages.txt"
if [[ ! -f "$PKG_LIST" ]]; then
  echo "Error: package list not found at $PKG_LIST" >&2
  exit 1
fi
mapfile -t REQUIRED_PKGS < <(grep -vE '^[[:space:]]*(#|$)' "$PKG_LIST")

MISSING_PKGS=()
for pkg in "${REQUIRED_PKGS[@]}"; do
  if ! dpkg -s "$pkg" >/dev/null 2>&1; then
    MISSING_PKGS+=("$pkg")
  fi
done

if [[ ${#MISSING_PKGS[@]} -gt 0 ]]; then
  echo "Installing missing system packages: ${MISSING_PKGS[*]}"
  sudo apt-get update -qq
  sudo apt-get install -y "${MISSING_PKGS[@]}"
fi

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

echo "Building $EXECUTABLE_NAME ($BUILD_PROFILE)..."
cargo build "${CARGO_BUILD_ARGS[@]}" --bin "$EXECUTABLE_NAME"

# Ask cargo where it put the build: target-dir may be overridden by
# CARGO_TARGET_DIR or a user-level ~/.cargo/config.toml.
CARGO_TARGET_DIR_RESOLVED="$(cd "$ROOT_DIR" && cargo metadata --no-deps --format-version 1 \
  | grep -o '"target_directory":"[^"]*"' | head -n1 | cut -d'"' -f4)"
CARGO_TARGET_DIR_RESOLVED="${CARGO_TARGET_DIR_RESOLVED:-$ROOT_DIR/target}"
BINARY_SOURCE="$CARGO_TARGET_DIR_RESOLVED/$PROFILE_DIR/$EXECUTABLE_NAME"
if [[ ! -f "$BINARY_SOURCE" ]]; then
  echo "Error: expected binary not found at $BINARY_SOURCE" >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# Assemble AppDir
# ---------------------------------------------------------------------------

APPDIR="$ROOT_DIR/target/AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin"

cp "$BINARY_SOURCE" "$APPDIR/usr/bin/$EXECUTABLE_NAME"
chmod +x "$APPDIR/usr/bin/$EXECUTABLE_NAME"

# ffmpeg — place beside the binary so locate_ffmpeg_binary() finds it
if [[ -z "$FFMPEG_SOURCE" ]]; then
  if [[ -x "$ROOT_DIR/bin/ffmpeg" ]]; then
    FFMPEG_SOURCE="$ROOT_DIR/bin/ffmpeg"
  elif command -v ffmpeg >/dev/null 2>&1; then
    FFMPEG_SOURCE="$(command -v ffmpeg)"
  fi
fi

if [[ -n "$FFMPEG_SOURCE" ]]; then
  cp "$FFMPEG_SOURCE" "$APPDIR/usr/bin/ffmpeg"
  chmod +x "$APPDIR/usr/bin/ffmpeg"
  echo "Bundled ffmpeg from: $FFMPEG_SOURCE"
else
  echo "Warning: ffmpeg not bundled. The stream feature requires ffmpeg in PATH at runtime."
  echo "         Set FFMPEG_SOURCE=/path/to/ffmpeg or install ffmpeg system-wide."
fi

# AppRun
cat > "$APPDIR/AppRun" << 'EOF'
#!/bin/bash
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:$PATH"
exec "$HERE/usr/bin/third-eye-client" "$@"
EOF
chmod +x "$APPDIR/AppRun"

# .desktop file (required by appimagetool)
cat > "$APPDIR/$EXECUTABLE_NAME.desktop" << 'EOF'
[Desktop Entry]
Type=Application
Name=Third Eye
Comment=Map, telemetry and live video for Third Eye devices
Exec=third-eye-client
Icon=logo
StartupWMClass=third-eye-client
Categories=Utility;
EOF

# Icon (required by appimagetool)
cp "$ROOT_DIR/assets/logo.png" "$APPDIR/logo.png"

# ---------------------------------------------------------------------------
# Create AppImage
# ---------------------------------------------------------------------------

APPIMAGETOOL="$ROOT_DIR/target/appimagetool"
if [[ ! -x "$APPIMAGETOOL" ]]; then
  echo "Downloading appimagetool..."
  curl -fsSL \
    "https://github.com/AppImage/AppImageKit/releases/download/continuous/appimagetool-x86_64.AppImage" \
    -o "$APPIMAGETOOL"
  chmod +x "$APPIMAGETOOL"
fi

APPIMAGE_PATH="$ROOT_DIR/target/$EXECUTABLE_NAME-linux-x64.AppImage"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL" "$APPDIR" "$APPIMAGE_PATH"
chmod +x "$APPIMAGE_PATH"

# ---------------------------------------------------------------------------
# Create .deb
# ---------------------------------------------------------------------------

DEB_PATH="$ROOT_DIR/target/$EXECUTABLE_NAME-linux-$(dpkg --print-architecture).deb"
DEB_ARGS=("$BINARY_SOURCE" "$DEB_PATH")
[[ -n "$FFMPEG_SOURCE" ]] && DEB_ARGS+=("$FFMPEG_SOURCE")
"$ROOT_DIR/scripts/build_deb.sh" "${DEB_ARGS[@]}"

echo ""
echo "Done."
echo "  AppImage: $APPIMAGE_PATH"
echo "  Debian:   $DEB_PATH"
echo ""
echo "Run the AppImage: $APPIMAGE_PATH"
echo "Or install the package: sudo apt install $DEB_PATH"
