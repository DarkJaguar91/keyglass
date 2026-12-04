#!/usr/bin/env bash
# Signs a macOS Keyglass Studio.app bundle consistently across GitHub Releases and local installs.
#
# Crucially, `keyglassd`, `keyglass-ffmpeg`, and `keyglass-ffprobe` are signed with the app's
# bundle identifier (`dev.keyglass.studio`) so macOS Local Network privacy attributes LAN sockets
# opened by the background daemon (MQTT, local HTTP proxy for host helpers) and RTSP camera
# streams to Keyglass Studio even after the Studio UI window is closed.
#
# Usage:
#   sign-macos-bundle.sh --app <Keyglass Studio.app> --identity <codesign identity or "-"> \
#       [--keychain <path>] [--entitlements <path>] [--no-timestamp]

set -euo pipefail

die() { echo "sign-macos-bundle: $*" >&2; exit 1; }

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
app=""
identity=""
keychain=""
entitlements="${repo}/host/packaging/macos/entitlements.plist"
no_timestamp=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --app) app="${2:-}"; shift 2 ;;
        --identity) identity="${2:-}"; shift 2 ;;
        --keychain) keychain="${2:-}"; shift 2 ;;
        --entitlements) entitlements="${2:-}"; shift 2 ;;
        --no-timestamp) no_timestamp=1; shift ;;
        *) die "unknown argument: $1" ;;
    esac
done

[ -n "$app" ] && [ -d "$app" ] || die "--app <path to .app> is required"
[ -n "$identity" ] || die "--identity is required"
[ -f "$entitlements" ] || die "entitlements not found: $entitlements"

bundle_id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "${app}/Contents/Info.plist" 2>/dev/null || true)"
[ -n "$bundle_id" ] || die "missing CFBundleIdentifier in ${app}/Contents/Info.plist"

sign_args=(--force --sign "$identity")
if [ "$identity" != "-" ]; then
    sign_args+=(--options runtime --entitlements "$entitlements")
    if [ "$no_timestamp" -eq 1 ]; then
        sign_args+=(--timestamp=none)
    else
        sign_args+=(--timestamp)
    fi
fi
if [ -n "$keychain" ]; then
    sign_args+=(--keychain "$keychain")
fi

# Binaries that perform LAN I/O independently of the GUI window must carry the app's own
# CFBundleIdentifier so macOS Sequoia/Tahoe Local Network privacy keeps allowing them when
# Keyglass Studio.app is closed.
lan_bins=" keyglassd keyglass-ffmpeg keyglass-ffprobe "

for bin in "${app}/Contents/MacOS/"*; do
    [ -f "$bin" ] || continue
    name="$(basename "$bin")"
    [ "$name" = "keyglass-studio" ] && continue
    if [[ "$lan_bins" == *" ${name} "* ]]; then
        codesign "${sign_args[@]}" --identifier "$bundle_id" "$bin"
    else
        codesign "${sign_args[@]}" "$bin"
    fi
done

codesign "${sign_args[@]}" "$app"
codesign --verify --deep --strict "$app"

for name in keyglassd keyglass-ffmpeg keyglass-ffprobe; do
    bin="${app}/Contents/MacOS/${name}"
    [ -f "$bin" ] || continue
    got_id="$(codesign -dv "$bin" 2>&1 | sed -n 's/^Identifier=//p' | head -n 1)"
    [ "$got_id" = "$bundle_id" ] || die "${name} signed with '${got_id}', expected '${bundle_id}'"
done
