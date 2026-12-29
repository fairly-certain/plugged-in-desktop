#!/usr/bin/env bash
# Build and install ~/.local/bin/plugged-in-desktop on Linux.
#
# Usage: install-linux.sh [--profile fast-release|release|dev] [--no-deps]
#   --profile P     build profile: fast-release (default), release, or dev
#   --no-deps       skip installing Linux build dependencies before building
#   PROFILE=P       fallback env var for --profile (default: fast-release)

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install-linux.sh only runs on Linux." >&2
  exit 1
fi

PROFILE="${PROFILE:-fast-release}"
BIN_DIR="${HOME}/.local/bin"
install_deps=1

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
    --no-deps)
      install_deps=0
      shift
      ;;
    -h | --help)
      sed -n '2,7p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      echo "Usage: $0 [--profile fast-release|release|dev] [--no-deps]" >&2
      exit 2
      ;;
  esac
done

ensure_linux_build_deps() {
  if command -v mold >/dev/null 2>&1 &&
    command -v pkg-config >/dev/null 2>&1 &&
    pkg-config --atleast-version=0.3.40 libpipewire-0.3 2>/dev/null &&
    pkg-config --exists xkbcommon wayland-client x11 2>/dev/null; then
    return 0
  fi

  local pm="" hint=""
  if command -v apt-get >/dev/null 2>&1; then
    pm="apt"
    hint="sudo apt-get update && sudo apt-get install -y mold libpipewire-0.3-dev pkg-config libxkbcommon-dev libwayland-dev libx11-dev"
  elif command -v dnf >/dev/null 2>&1; then
    pm="dnf"
    hint="sudo dnf install -y mold pipewire-devel pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel"
  elif command -v pacman >/dev/null 2>&1; then
    pm="pacman"
    hint="sudo pacman -S --needed --noconfirm mold pipewire pkgconf libxkbcommon wayland libx11"
  elif command -v zypper >/dev/null 2>&1; then
    pm="zypper"
    hint="sudo zypper install -y mold pipewire-devel pkg-config libxkbcommon-devel wayland-devel libX11-devel"
  else
    echo "Warning: missing Linux build libraries (mold, libpipewire-0.3 >= 0.3.40, pkg-config, xkbcommon, wayland, x11)." >&2
    echo "Install your distro's development packages for native remote cursor shapes and display support." >&2
    return 0
  fi

  local can_elevate=0
  if [[ "$(id -u)" -eq 0 ]]; then
    can_elevate=1
  elif command -v sudo >/dev/null 2>&1 && (sudo -n true 2>/dev/null || [[ -t 0 ]]); then
    can_elevate=1
  fi

  if [[ "$can_elevate" -ne 1 ]]; then
    echo "Warning: Linux build dependencies (including libpipewire-0.3 >= 0.3.40) are missing." >&2
    echo "Run: $hint" >&2
    return 0
  fi

  run_root() {
    if [[ "$(id -u)" -eq 0 ]]; then
      "$@"
    else
      sudo "$@"
    fi
  }

  echo "Installing Linux build dependencies (including libpipewire-0.3-dev for native remote cursor shapes)..."
  local ok=0
  case "$pm" in
    apt)
      run_root apt-get update &&
        run_root apt-get install -y mold libpipewire-0.3-dev pkg-config libxkbcommon-dev libwayland-dev libx11-dev &&
        ok=1 || true
      ;;
    dnf)
      run_root dnf install -y mold pipewire-devel pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel &&
        ok=1 || true
      ;;
    pacman)
      run_root pacman -S --needed --noconfirm mold pipewire pkgconf libxkbcommon wayland libx11 &&
        ok=1 || true
      ;;
    zypper)
      run_root zypper install -y mold pipewire-devel pkg-config libxkbcommon-devel wayland-devel libX11-devel &&
        ok=1 || true
      ;;
  esac

  if [[ "$ok" -ne 1 ]]; then
    echo "Warning: could not install Linux build dependencies automatically ($hint)." >&2
  fi
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"

if [[ "$install_deps" == 1 ]]; then
  ensure_linux_build_deps
fi

case "$PROFILE" in
  fast-release)
    CARGO_PROFILE="fast-release"
    TARGET_SUBDIR="fast-release"
    ;;
  release)
    CARGO_PROFILE="release"
    TARGET_SUBDIR="release"
    ;;
  dev | debug)
    CARGO_PROFILE="dev"
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use fast-release, release, or dev)" >&2
    exit 2
    ;;
esac

CARGO_CONFIG_ARGS=()
if [[ -f "$REPO_DIR/.cargo/config.toml" ]]; then
  CARGO_CONFIG_ARGS=(--config "$REPO_DIR/.cargo/config.toml")
fi

echo "Building plugged-in-desktop ($PROFILE)..."
if [[ "$CARGO_PROFILE" == "dev" ]]; then
  cargo build "${CARGO_CONFIG_ARGS[@]}" --manifest-path "$REPO_DIR/Cargo.toml" --profile "$CARGO_PROFILE"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build "${CARGO_CONFIG_ARGS[@]}" --manifest-path "$REPO_DIR/Cargo.toml" --profile "$CARGO_PROFILE"
fi

LIB_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/plugged-in-desktop"
mkdir -p "$BIN_DIR"

tmp_files=()
cleanup_tmp() {
  for path in "${tmp_files[@]:-}"; do
    [[ -n "$path" ]] && rm -rf -- "$path"
  done
}
trap cleanup_tmp EXIT

# A vendor libdrm (for example /opt/amdgpu) can shadow the version used by Mesa. Probe fresh
# registries so a cached negative result can't decide which stack wins.
system_lib=/usr/lib/x86_64-linux-gnu
use_system_mesa=0
registry=""
if [[ -d /opt/amdgpu && -f "$system_lib/libdrm_amdgpu.so.1" ]] &&
  command -v gst-inspect-1.0 >/dev/null && command -v timeout >/dev/null; then
  probe_dir="$(mktemp -d)"
  tmp_files+=("$probe_dir")
  wrapper_ld_library_path="${system_lib}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  # Unset both GST_REGISTRY and GST_REGISTRY_1_0 so an inherited versioned override cannot
  # invalidate either fresh probe.
  if ! env -u GST_REGISTRY_1_0 -u GST_REGISTRY GST_REGISTRY="$probe_dir/default.bin" \
    timeout 6 gst-inspect-1.0 vah265dec >/dev/null 2>&1 &&
    env -u GST_REGISTRY_1_0 -u GST_REGISTRY \
      LD_LIBRARY_PATH="$wrapper_ld_library_path" \
      GST_REGISTRY="$probe_dir/system.bin" \
      timeout 6 gst-inspect-1.0 vah265dec >/dev/null 2>&1; then
    registry="$HOME/.cache/plugged-in-desktop/va-ubuntu-registry.bin"
    mkdir -p "$(dirname "$registry")"
    # Atomically refresh the app-owned cache from this successful probe so a stale registry never
    # survives a reinstall. A missing cache is recoverable.
    if [[ -s "$probe_dir/system.bin" ]] &&
      seed="$(mktemp "$registry.XXXXXXXX")"; then
      tmp_files+=("$seed")
      if cat "$probe_dir/system.bin" >"$seed"; then
        mv -f -- "$seed" "$registry" 2>/dev/null || true
      fi
    fi
    use_system_mesa=1
  fi
fi

if [[ "$use_system_mesa" == 1 ]]; then
  mkdir -p "$LIB_DIR"
  real_bin="$LIB_DIR/plugged-in-desktop"
  installed_bin="$real_bin"
  bin_tmp="$(mktemp "$LIB_DIR/.plugged-in-desktop.tmp-XXXXXX")"
  tmp_files+=("$bin_tmp")
  install -m 0755 "$TARGET_DIR/$TARGET_SUBDIR/plugged-in-desktop" "$bin_tmp"
  mv -f -- "$bin_tmp" "$real_bin"

  wrapper_tmp="$(mktemp "$BIN_DIR/.plugged-in-desktop.tmp-XXXXXX")"
  tmp_files+=("$wrapper_tmp")
  {
    printf '%s\n' '#!/usr/bin/env bash'
    printf '%s\n' 'set -euo pipefail'
    printf 'system_lib=%q\n' "$system_lib"
    printf 'registry=%q\n' "$registry"
    # shellcheck disable=SC2016
    printf '%s\n' 'export LD_LIBRARY_PATH="${system_lib}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"'
    # shellcheck disable=SC2016
    printf '%s\n' 'if [[ -z "${GST_REGISTRY:-}" && -z "${GST_REGISTRY_1_0:-}" ]]; then'
    # shellcheck disable=SC2016
    printf '%s\n' '  export GST_REGISTRY="$registry"'
    printf '%s\n' 'fi'
    printf 'exec %q "$@"\n' "$real_bin"
  } >"$wrapper_tmp"
  chmod 0755 "$wrapper_tmp"
  mv -f -- "$wrapper_tmp" "$BIN_DIR/plugged-in-desktop"
  echo "Using system Mesa for Plugged-In Desktop (VA-API H.265 decoder verified)."
else
  installed_bin="$BIN_DIR/plugged-in-desktop"
  tmp="$(mktemp "$BIN_DIR/.plugged-in-desktop.tmp-XXXXXX")"
  tmp_files+=("$tmp")
  install -m 0755 "$TARGET_DIR/$TARGET_SUBDIR/plugged-in-desktop" "$tmp"
  mv -f -- "$tmp" "$BIN_DIR/plugged-in-desktop"
  # Leave any previous payload in $LIB_DIR intact so an already-launched wrapper's exec cannot
  # race with unlink during a wrapper-to-binary upgrade.
fi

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
    sha="$(sha256sum -- "$installed_path" | awk '{print $1}')"
    [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || { echo "error: failed to hash $installed_path" >&2; return 1; }
    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    dest="$receipt_dir/${component}.json"
    [[ ! -L "$dest" ]] || { echo "error: refusing symlink receipt file $dest" >&2; return 1; }
    if [[ -e "$dest" && ! -f "$dest" ]]; then
      echo "error: refusing non-regular receipt path $dest" >&2
      return 1
    fi
    tmp="$(mktemp "${receipt_dir}/.${component}.json.tmp-XXXXXX")"
    tmp_files+=("$tmp")
    jq -n \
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
      }' >"$tmp"
    chmod 0644 "$tmp"
    mv -f -- "$tmp" "$dest"
  else
    echo "error: python3 or jq is required to write component receipt" >&2
    return 1
  fi
}

PKG_VERSION="$(awk -F'"' '/^version = /{print $2; exit}' "$REPO_DIR/Cargo.toml")"
GIT_SHA="$(git -C "$REPO_DIR" rev-parse --short HEAD 2>/dev/null || echo "dev")"
write_component_receipt \
  "plugged-in-desktop" \
  "$PKG_VERSION" \
  "$GIT_SHA" \
  "local" \
  "true" \
  "$installed_bin" \
  ""

echo "Installed $BIN_DIR/plugged-in-desktop"
