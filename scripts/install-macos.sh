#!/usr/bin/env bash
# Build, bundle, ad-hoc sign, and install Plugged-In.app on macOS.
#
# Usage:
#   scripts/install-macos.sh [--profile fast-release|release|dev] [--dir /Applications] [--open]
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

PROFILE="${PROFILE:-fast-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
TARGET_DIR="${CARGO_TARGET_DIR:-$DESKTOP_DIR/target}"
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
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Missing value for --profile" >&2
        exit 2
      fi
      PROFILE="$2"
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
  fast-release)
    CARGO_PROFILE="fast-release"
    TARGET_SUBDIR="fast-release"
    ;;
  release)
    CARGO_PROFILE="release"
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_PROFILE="dev"
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use fast-release, release, or dev)" >&2
    exit 2
    ;;
esac

CARGO_CONFIG_ARGS=()
if [[ -f "$DESKTOP_DIR/.cargo/config.toml" ]]; then
  CARGO_CONFIG_ARGS=(--config "$DESKTOP_DIR/.cargo/config.toml")
fi

echo "Building plugged-in-desktop ($PROFILE)..."
if [[ "$CARGO_PROFILE" == "dev" ]]; then
  cargo build "${CARGO_CONFIG_ARGS[@]}" --manifest-path "$DESKTOP_DIR/Cargo.toml" --profile "$CARGO_PROFILE"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build "${CARGO_CONFIG_ARGS[@]}" --manifest-path "$DESKTOP_DIR/Cargo.toml" --profile "$CARGO_PROFILE"
fi

BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/plugged-in-desktop"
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
	<string>26.0</string>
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

write_component_receipt() {
  local component="$1" version="$2" commit="$3" channel="$4" dev_override="$5" installed_path="$6" service_unit="${7:-}"
  local home_dir="${HOME%/}"
  [[ -n "$home_dir" ]] || {
    echo "error: HOME is not set" >&2
    return 1
  }
  [[ "$dev_override" == "true" || "$dev_override" == "false" ]] || {
    echo "error: invalid dev_override value '$dev_override'" >&2
    return 1
  }
  if command -v python3 >/dev/null 2>&1; then
    python3 -I - "$home_dir" "$component" "$version" "$commit" "$channel" "$dev_override" "$installed_path" "$service_unit" <<'PY'
import datetime, hashlib, json, os, pathlib, stat, sys, tempfile

home_dir = pathlib.Path(sys.argv[1])
component, version, commit, channel, dev_override_raw, installed_path, service_unit = sys.argv[2:9]
if not component or "/" in component or "\\" in component or component in (".", ".."):
    raise SystemExit(f"error: invalid component name {component!r}")
installed_path = os.path.abspath(installed_path)
receipt_dir = home_dir
for part in (".local", "state", "somewhere", "components"):
    receipt_dir = receipt_dir / part
    try:
        st = os.lstat(receipt_dir)
    except FileNotFoundError:
        try:
            os.mkdir(receipt_dir, 0o755)
        except FileExistsError:
            pass
        st = os.lstat(receipt_dir)
    if stat.S_ISLNK(st.st_mode):
        raise SystemExit(f"error: refusing symlink receipt directory {receipt_dir}")
    if not stat.S_ISDIR(st.st_mode):
        raise SystemExit(f"error: refusing non-directory receipt path {receipt_dir}")
os.chmod(receipt_dir, 0o755)
h = hashlib.sha256()
with open(installed_path, "rb") as f:
    for chunk in iter(lambda: f.read(1024 * 1024), b""):
        h.update(chunk)
payload = {
    "schema_version": 1,
    "component": component,
    "version": version,
    "commit": commit,
    "channel": channel,
    "dev_override": dev_override_raw == "true",
    "installed_path": installed_path,
    "binary_sha256": f"sha256:{h.hexdigest()}",
    "service_unit": service_unit or None,
    "installed_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
}
dest = receipt_dir / f"{component}.json"
try:
    dest_st = os.lstat(dest)
except FileNotFoundError:
    dest_st = None
if dest_st is not None:
    if stat.S_ISLNK(dest_st.st_mode):
        raise SystemExit(f"error: refusing symlink receipt file {dest}")
    if not stat.S_ISREG(dest_st.st_mode):
        raise SystemExit(f"error: refusing non-regular receipt path {dest}")
fd, tmp_name = tempfile.mkstemp(prefix=f".{component}.json.tmp-", dir=str(receipt_dir))
try:
    with os.fdopen(fd, "w", encoding="utf-8") as tmp:
        tmp.write(json.dumps(payload, indent=2) + "\n")
        tmp.flush()
        os.fsync(tmp.fileno())
    os.chmod(tmp_name, 0o644)
    os.replace(tmp_name, dest)
except BaseException:
    try:
        os.unlink(tmp_name)
    except OSError:
        pass
    raise
PY
  elif command -v jq >/dev/null 2>&1; then
    local receipt_dir="$home_dir" seg
    for seg in .local state somewhere components; do
      receipt_dir="${receipt_dir}/${seg}"
      [[ ! -L "$receipt_dir" ]] || { echo "error: refusing symlink receipt directory $receipt_dir" >&2; return 1; }
      if [[ -e "$receipt_dir" && ! -d "$receipt_dir" ]]; then
        echo "error: refusing non-directory receipt path $receipt_dir" >&2
        return 1
      fi
      if [[ ! -d "$receipt_dir" ]]; then
        mkdir -m 0755 -- "$receipt_dir" || return 1
        [[ ! -L "$receipt_dir" && -d "$receipt_dir" ]] || { echo "error: refusing symlink or non-directory receipt path $receipt_dir" >&2; return 1; }
      fi
    done
    chmod 0755 "$receipt_dir"
    local sha ts dest tmp
    sha="$(shasum -a 256 -- "$installed_path" | awk '{print $1}')"
    [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || { echo "error: failed to hash $installed_path" >&2; return 1; }
    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    dest="$receipt_dir/${component}.json"
    [[ ! -L "$dest" ]] || { echo "error: refusing symlink receipt file $dest" >&2; return 1; }
    if [[ -e "$dest" && ! -f "$dest" ]]; then
      echo "error: refusing non-regular receipt path $dest" >&2
      return 1
    fi
    tmp="$(mktemp "${receipt_dir}/.${component}.json.tmp-XXXXXX")"
    if ! jq -n \
      --arg component "$component" \
      --arg version "$version" \
      --arg commit "$commit" \
      --arg channel "$channel" \
      --argjson dev_override "$dev_override" \
      --arg installed_path "$installed_path" \
      --arg binary_sha256 "sha256:${sha}" \
      --arg service_unit "$service_unit" \
      --arg installed_at "$ts" \
      '{
        schema_version: 1,
        component: $component,
        version: $version,
        commit: $commit,
        channel: $channel,
        dev_override: $dev_override,
        installed_path: $installed_path,
        binary_sha256: $binary_sha256,
        service_unit: (if $service_unit == "" then null else $service_unit end),
        installed_at: $installed_at
      }' >"$tmp"; then
      rm -f -- "$tmp"
      return 1
    fi
    chmod 0644 "$tmp"
    mv -f -- "$tmp" "$dest"
  else
    echo "error: python3 or jq is required to write component receipt" >&2
    return 1
  fi
}

write_component_receipt \
  "plugged-in-desktop" \
  "$PKG_VERSION" \
  "$GIT_SHA" \
  "local" \
  "true" \
  "${INSTALL_DIR}/${APP_NAME}/Contents/MacOS/plugged-in-desktop" \
  ""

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
