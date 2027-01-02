#!/usr/bin/env bash
# Clean target verification for published Linux release assets (issue #55).
# Run on a clean Ubuntu/Debian host with only the release assets directory.
set -euo pipefail
ASSETS_DIR="${1:?usage: verify-release-assets-linux.sh <release-assets-dir>}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
log() { echo "  [+] $*"; }
fail() { echo "[FAIL] $*" >&2; exit 1; }
find_one() { find "$ASSETS_DIR" -maxdepth 1 -type f -name "$1" -print -quit; }

# 1. CLI tarball: checksum, extraction, startup/self-report.
TARBALL="$(find_one 'seneschal-x86_64-unknown-linux-gnu.tar.gz')"
[[ -n "$TARBALL" ]] || TARBALL="$(find_one 'voicebot-x86_64-unknown-linux-gnu.tar.gz')"
[[ -n "$TARBALL" ]] || fail "CLI Linux tarball missing"
( cd "$ASSETS_DIR" && sha256sum -c "$(basename "$TARBALL").sha256" ) || fail "CLI checksum mismatch"
mkdir -p "$TMP/cli"
tar -xzf "$TARBALL" -C "$TMP/cli"
[[ -x "$TMP/cli/seneschal" ]] || fail "CLI binary missing in tarball"
"$TMP/cli/seneschal" --print-providers >/dev/null || fail "CLI binary did not start"
log "CLI tarball installed and started"

# 2. Debian package: apt install and start the installed sidecar.
DEB="$(find_one '*.deb')"
[[ -n "$DEB" ]] || fail "Debian package missing"
if [[ "$(id -u)" == "0" ]]; then APT=(apt-get); else APT=(sudo apt-get); fi
"${APT[@]}" update -qq >/dev/null
"${APT[@]}" install -y -qq "$DEB" >/dev/null
[[ -x /usr/bin/seneschal ]] || fail ".deb did not install /usr/bin/seneschal"
/usr/bin/seneschal --print-providers >/dev/null || fail "installed .deb sidecar did not start"
log "Debian package installed with apt and started"

# 3. AppImage: extract without FUSE, verify bundled sidecar starts.
APPIMAGE="$(find_one '*.AppImage')"
[[ -n "$APPIMAGE" ]] || fail "AppImage missing"
chmod +x "$APPIMAGE"
mkdir -p "$TMP/appimage"
( cd "$TMP/appimage" && "$APPIMAGE" --appimage-extract >/dev/null 2>&1 )
SIDECAR="$(find "$TMP/appimage/squashfs-root" -type f -path '*/usr/bin/seneschal' -print -quit 2>/dev/null || true)"
[[ -x "$SIDECAR" ]] || fail "AppImage sidecar missing"
"$SIDECAR" --print-providers >/dev/null || fail "AppImage sidecar did not start"
log "AppImage extracted and bundled sidecar started"
