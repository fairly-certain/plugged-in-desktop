#!/usr/bin/env bash
# Build, bundle, ad-hoc sign, and install Plugged-In.app on macOS.
#
# Usage:
#   scripts/install-macos.sh [--profile release|dev] [--dir /Applications] [--open]
#
# Re-run at any time after pulling or editing code to update /Applications/Plugged-In.app
# in place (preserving bundle ID `dev.fairlycertain.plugged-in` for macOS TCC permissions).

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-macos.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DESKTOP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="${PROFILE:-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
APP_NAME="Plugged-In.app"
BUNDLE_ID="dev.fairlycertain.plugged-in"
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
OPEN_AFTER=0

detect_codesign_identity() {
  local identities
  identities="$(security find-identity -v -p codesigning 2>/dev/null || true)"
  local pattern found
  for pattern in "Fairly Certain Dev" "Apple Development:" "Developer ID Application:"; do
    found="$(printf '%s\n' "$identities" | sed -n "s/.*\"\\([^\"]*${pattern}[^\"]*\\)\".*/\\1/p" | head -n 1)"
    if [[ -n "$found" ]]; then
      printf '%s\n' "$found"
      return 0
    fi
  done
  printf '%s\n' "-"
}

if [[ -z "$CODESIGN_IDENTITY" ]]; then
  CODESIGN_IDENTITY="$(detect_codesign_identity)"
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      PROFILE="${2:-}"
      shift 2
      ;;
    --dir)
      INSTALL_DIR="${2:-}"
      shift 2
      ;;
    --open)
      OPEN_AFTER=1
      shift
      ;;
    -h|--help)
      sed -n '2,9p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  release)
    CARGO_FLAGS=(--release)
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_FLAGS=()
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use release or dev)" >&2
    exit 2
    ;;
esac

echo "Building plugged-in-desktop ($PROFILE)..."
cargo build --manifest-path "$DESKTOP_DIR/Cargo.toml" "${CARGO_FLAGS[@]}"

BIN_PATH="$DESKTOP_DIR/target/$TARGET_SUBDIR/plugged-in-desktop"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary at $BIN_PATH" >&2
  exit 1
fi

PKG_VERSION="$(
  awk -F'"' '/^version = /{print $2; exit}' "$DESKTOP_DIR/Cargo.toml"
)"
if ! [[ "$PKG_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Cargo.toml version '$PKG_VERSION' must be strict MAJOR.MINOR.PATCH for CFBundleShortVersionString." >&2
  exit 1
fi
GIT_SHA="$(git -C "$DESKTOP_DIR" rev-parse --short HEAD 2>/dev/null || echo "dev")"
# G5 (ADR-006): CFBundleVersion is a monotonic integer build number, never `<semver>+<sha>`.
# CI sets BUILD_NUMBER; local builds fall back to the commit count. The SHA goes in SWBuildSHA.
BUILD_NUMBER="${BUILD_NUMBER:-$(git -C "$DESKTOP_DIR" rev-list --count HEAD 2>/dev/null || echo 1)}"
if ! [[ "$BUILD_NUMBER" =~ ^[0-9]+$ ]] || [[ "$BUILD_NUMBER" -lt 1 ]]; then
  echo "BUILD_NUMBER '$BUILD_NUMBER' must be a positive integer for CFBundleVersion." >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
STAGE_DIR="$(mktemp -d "${INSTALL_DIR}/.plugged-in-stage.XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

STAGE_APP="$STAGE_DIR/$APP_NAME"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

cp "$BIN_PATH" "$STAGE_APP/Contents/MacOS/plugged-in-desktop"
chmod 755 "$STAGE_APP/Contents/MacOS/plugged-in-desktop"

cat >"$STAGE_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Plugged-In</string>
	<key>CFBundleExecutable</key>
	<string>plugged-in-desktop</string>
	<key>CFBundleIdentifier</key>
	<string>${BUNDLE_ID}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Plugged-In</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${PKG_VERSION}</string>
	<key>CFBundleVersion</key>
	<string>${BUILD_NUMBER}</string>
	<key>SWBuildSHA</key>
	<string>${GIT_SHA}</string>
	<key>PluggedInBuildSHA</key>
	<string>${GIT_SHA}</string>
	<key>LSMinimumSystemVersion</key>
	<string>14.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key>
	<true/>
</dict>
</plist>
EOF

# Hardened builds need a library signed by the same team. Keep sound
# optional on developer machines without the Homebrew Opus package.
if [[ "$(uname -m)" == "arm64" ]]; then
  opus_root=/opt/homebrew/opt/opus
else
  opus_root=/usr/local/opt/opus
fi
if [[ -f "$opus_root/lib/libopus.0.dylib" && -f "$opus_root/COPYING" ]]; then
  mkdir -p "$STAGE_APP/Contents/Frameworks"
  opus_lib="$STAGE_APP/Contents/Frameworks/libopus.0.dylib"
  cp -L "$opus_root/lib/libopus.0.dylib" "$opus_lib"
  chmod 755 "$opus_lib"
  cp "$opus_root/COPYING" "$STAGE_APP/Contents/Resources/Opus-COPYING.txt"
  codesign --force --sign "$CODESIGN_IDENTITY" "$opus_lib"
else
  echo "Opus unavailable. Installing without bundled computer sound." >&2
fi

if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  codesign --force --deep --identifier "$BUNDLE_ID" --sign "-" "$STAGE_APP" >/dev/null
else
  codesign --force --deep --options runtime --identifier "$BUNDLE_ID" --sign "$CODESIGN_IDENTITY" "$STAGE_APP" >/dev/null
fi
codesign --verify --deep --strict "$STAGE_APP"

DEST_APP="$INSTALL_DIR/$APP_NAME"
if pgrep -x "plugged-in-desktop" >/dev/null 2>&1; then
  osascript -e 'tell application "Plugged-In" to quit' >/dev/null 2>&1 || true
  sleep 0.5
  pkill -x "plugged-in-desktop" 2>/dev/null || true
fi

rm -rf "$DEST_APP"
mv "$STAGE_APP" "$DEST_APP"

if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  echo "Installed $DEST_APP ($PKG_VERSION build $BUILD_NUMBER, $GIT_SHA, $BUNDLE_ID, ad-hoc signed)"
  echo "Tip: create a self-signed Code Signing cert named 'Fairly Certain Dev' in Keychain Access so macOS TCC permissions persist across rebuilds."
else
  echo "Installed $DEST_APP ($PKG_VERSION build $BUILD_NUMBER, $GIT_SHA, $BUNDLE_ID, signed with '$CODESIGN_IDENTITY')"
fi

if [[ "$OPEN_AFTER" -eq 1 ]]; then
  open -a "$DEST_APP"
fi
if [[ -f "$DESKTOP_DIR/../plugged-in/scripts/check-macos-codesign-contract.py" ]] && command -v python3 >/dev/null 2>&1; then
  python3 "$DESKTOP_DIR/../plugged-in/scripts/check-macos-codesign-contract.py" --verify-installed --warn-only || true
fi
