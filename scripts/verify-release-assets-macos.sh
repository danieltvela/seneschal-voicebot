#!/usr/bin/env bash
# Clean target verification for published macOS release assets (issue #55).
# Tests artifacts matching the host architecture; inspects both archs.
set -euo pipefail
ASSETS_DIR="${1:?usage: verify-release-assets-macos.sh <release-assets-dir>}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
log() { echo "  [+] $*"; }
fail() { echo "[FAIL] $*" >&2; exit 1; }
find_one() { find "$ASSETS_DIR" -maxdepth 1 -type f -name "$1" -print -quit; }
HOST_ARCH="$(uname -m)"
if [[ "$HOST_ARCH" == "arm64" ]]; then ARCH=aarch64; else ARCH=x64; fi

# CLI tarball for the host architecture.
TARBALL="$ASSETS_DIR/seneschal-aarch64-apple-darwin.tar.gz"
if [[ "$HOST_ARCH" != "arm64" ]]; then
    fail "CLI releases are Apple Silicon only; use an arm64 runner for CLI execution"
fi
[[ -f "$TARBALL" ]] || fail "CLI arm64 tarball missing"
( cd "$ASSETS_DIR" && shasum -a 256 -c "$(basename "$TARBALL").sha256" ) || fail "CLI checksum mismatch"
mkdir -p "$TMP/cli"
tar -xzf "$TARBALL" -C "$TMP/cli"
[[ -x "$TMP/cli/seneschal" ]] || fail "CLI binary missing"
"$TMP/cli/seneschal" --print-providers >/dev/null || fail "CLI binary did not start"
log "CLI tarball installed and started"

# Updater app bundle for the host architecture: structure + code signature + sidecar.
APPTGZ="$(find_one "*_${ARCH}.app.tar.gz")"
[[ -n "$APPTGZ" ]] || fail "app.tar.gz for $ARCH missing"
mkdir -p "$TMP/app"
tar -xzf "$APPTGZ" -C "$TMP/app"
APP="$(find "$TMP/app" -maxdepth 2 -type d -name '*.app' -print -quit)"
[[ -n "$APP" ]] || fail "no .app inside $APPTGZ"
codesign --verify --deep --strict "$APP" || fail "invalid code signature for $APP"
SIDECAR="$(find "$APP/Contents/MacOS" -maxdepth 1 -type f -name 'seneschal-*' -print -quit)"
[[ -x "$SIDECAR" ]] || fail "sidecar missing from $APP"
"$SIDECAR" --print-providers >/dev/null || fail "app bundle sidecar did not start"
log "Updater app bundle verified and sidecar started"

# DMG for the host architecture: verify, mount, code-sign the app.
DMG="$(find_one "*_${ARCH}.dmg")"
[[ -n "$DMG" ]] || fail "DMG for $ARCH missing"
hdiutil verify "$DMG" >/dev/null || fail "DMG verification failed"
MOUNT="$TMP/dmg"
mkdir -p "$MOUNT"
hdiutil attach -nobrowse -readonly -mountpoint "$MOUNT" "$DMG" >/dev/null
trap 'hdiutil detach "$MOUNT" >/dev/null 2>&1 || true; rm -rf "$TMP"' EXIT
MOUNTED_APP="$(find "$MOUNT" -maxdepth 1 -type d -name '*.app' -print -quit)"
[[ -n "$MOUNTED_APP" ]] || fail "no .app in DMG"
codesign --verify --deep --strict "$MOUNTED_APP" || fail "DMG app signature invalid"
log "DMG verified, mounted and app signature valid"
