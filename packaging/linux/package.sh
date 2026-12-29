#!/usr/bin/env bash
# Build and package GigaMux for Linux x86_64:
#   $DIST/gigamux-<version>-linux-x86_64.tar.gz
#   $DIST/gigamux-<version>-linux-x86_64.AppImage
#
# Usage: packaging/linux/package.sh [--skip-build]
# Needs: cargo, curl, sha256sum. Windows helper: GIGAMUX_WINDOWS_HELPER or _helper_windows/gigamux-check.exe.
# Build on Ubuntu 22.04 (glibc 2.35) so the binary also runs on newer distros. ffmpeg stays a host dependency.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
HERE="$ROOT/packaging/linux"
SKIP_BUILD=0
if [[ "${1:-}" == "--skip-build" ]]; then
  SKIP_BUILD=1
elif [[ $# -gt 0 ]]; then
  echo "usage: packaging/linux/package.sh [--skip-build]" >&2
  exit 2
fi

VERSION="${GIGAMUX_VERSION:-}"
if [[ -z "$VERSION" ]]; then
  VERSION="$(awk '
    $0 == "[workspace.package]" { in_pkg=1; next }
    in_pkg && /^\[/ { exit }
    in_pkg && $1 == "version" { gsub(/"/, "", $3); print $3; exit }
  ' "$ROOT/Cargo.toml")"
fi
if [[ -z "$VERSION" ]]; then
  echo "could not read [workspace.package] version from Cargo.toml" >&2
  exit 1
fi

ARCH="$(uname -m)"
if [[ "$ARCH" != "x86_64" ]]; then
  echo "unsupported architecture $ARCH (Linux packages are x86_64)" >&2
  exit 2
fi

DIST="${DIST:-$ROOT/dist/release}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="$TARGET_DIR/release"
BASENAME="gigamux-$VERSION-linux-x86_64"
mkdir -p "$DIST"

WIN_HELPER="${GIGAMUX_WINDOWS_HELPER:-}"
if [[ -z "$WIN_HELPER" ]]; then
  WIN_HELPER="$ROOT/_helper_windows/gigamux-check.exe"
fi
if [[ ! -f "$WIN_HELPER" ]]; then
  echo "Windows helper missing: $WIN_HELPER (set GIGAMUX_WINDOWS_HELPER)" >&2
  exit 1
fi

echo "==> GigaMux $VERSION for Linux $ARCH"

if [[ "$SKIP_BUILD" == 0 ]]; then
  bash "$ROOT/scripts/ensure-winit-patch.sh"
  (cd "$ROOT" && cargo build --release --locked -p GigaMux -p gigamux-check)
fi

for need in GigaMux gigamux-check; do
  if [[ ! -f "$BIN/$need" ]]; then
    echo "missing $BIN/$need" >&2
    exit 1
  fi
done

WORK="$TARGET_DIR/linux-package"
rm -rf "$WORK"
PORTABLE="$WORK/portable"
APPDIR="$WORK/GigaMux.AppDir"
mkdir -p "$PORTABLE/helpers" "$APPDIR/usr/bin/helpers" "$APPDIR/usr/lib/gigamux/helpers" \
  "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/256x256/apps"

install -m755 "$BIN/GigaMux" "$PORTABLE/gigamux"
install -m755 "$BIN/gigamux-check" "$PORTABLE/helpers/gigamux-check"
install -m755 "$WIN_HELPER" "$PORTABLE/helpers/gigamux-check.exe"
install -m644 "$ROOT/LICENSE" "$PORTABLE/LICENSE"
install -m644 "$HERE/gigamux.desktop" "$PORTABLE/gigamux.desktop"
install -m644 "$HERE/gigamux.png" "$PORTABLE/gigamux.png"

install -m755 "$HERE/AppRun" "$APPDIR/AppRun"
install -m755 "$BIN/GigaMux" "$APPDIR/usr/bin/gigamux"
install -m755 "$BIN/gigamux-check" "$APPDIR/usr/bin/helpers/gigamux-check"
install -m755 "$WIN_HELPER" "$APPDIR/usr/bin/helpers/gigamux-check.exe"
install -m755 "$BIN/gigamux-check" "$APPDIR/usr/lib/gigamux/helpers/gigamux-check"
install -m755 "$WIN_HELPER" "$APPDIR/usr/lib/gigamux/helpers/gigamux-check.exe"
install -m644 "$HERE/gigamux.desktop" "$APPDIR/usr/share/applications/gigamux.desktop"
install -m644 "$HERE/gigamux.desktop" "$APPDIR/gigamux.desktop"
install -m644 "$HERE/gigamux.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/gigamux.png"
install -m644 "$HERE/gigamux.png" "$APPDIR/gigamux.png"
ln -s gigamux.png "$APPDIR/.DirIcon"

mv "$PORTABLE" "$WORK/$BASENAME"
tar -C "$WORK" -czf "$DIST/$BASENAME.tar.gz" "$BASENAME"
echo "wrote $DIST/$BASENAME.tar.gz"

# appimagetool 1.9.1 + pinned type2 runtime (same pins ArtCraft uses for x86_64).
APPIMAGETOOL_VERSION=1.9.1
RUNTIME_VERSION=20251108
APPIMAGETOOL_SHA256=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
RUNTIME_SHA256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
RUNTIME="$TARGET_DIR/appimage-runtime-$RUNTIME_VERSION-$ARCH"
if [[ ! -f "$RUNTIME" ]]; then
  curl --proto '=https' -fsSL -o "$RUNTIME.download" \
    "https://github.com/AppImage/type2-runtime/releases/download/$RUNTIME_VERSION/runtime-$ARCH"
  printf '%s  %s\n' "$RUNTIME_SHA256" "$RUNTIME.download" | sha256sum -c -
  mv "$RUNTIME.download" "$RUNTIME"
fi
printf '%s  %s\n' "$RUNTIME_SHA256" "$RUNTIME" | sha256sum -c -

TOOL="${APPIMAGETOOL:-$(command -v appimagetool || true)}"
if [[ -z "$TOOL" ]]; then
  TOOL="$TARGET_DIR/appimagetool-$APPIMAGETOOL_VERSION-$ARCH.AppImage"
  if [[ ! -x "$TOOL" ]]; then
    curl --proto '=https' -fsSL -o "$TOOL.download" \
      "https://github.com/AppImage/appimagetool/releases/download/$APPIMAGETOOL_VERSION/appimagetool-$ARCH.AppImage"
    printf '%s  %s\n' "$APPIMAGETOOL_SHA256" "$TOOL.download" | sha256sum -c -
    chmod 755 "$TOOL.download"
    mv "$TOOL.download" "$TOOL"
  fi
fi

# Absolute paths: appimagetool may be invoked from another cwd, and APPIMAGETOOL can be relative.
TOOL="$(readlink -f "$TOOL")"
RUNTIME="$(readlink -f "$RUNTIME")"
export APPIMAGE_EXTRACT_AND_RUN=1
ARCH="$ARCH" "$TOOL" --runtime-file "$RUNTIME" "$APPDIR" "$DIST/$BASENAME.AppImage"
chmod 755 "$DIST/$BASENAME.AppImage"
echo "wrote $DIST/$BASENAME.AppImage"
