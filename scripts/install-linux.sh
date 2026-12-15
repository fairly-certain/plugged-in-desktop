#!/usr/bin/env bash
# Build and install ~/.local/bin/plugged-in-desktop on Linux.
#
# Usage: install-linux.sh [--no-deps]
#   --no-deps       skip installing Linux build dependencies before building
#   PROFILE=dev     build a debug binary (default: release)

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install-linux.sh only runs on Linux." >&2
  exit 1
fi

PROFILE="${PROFILE:-release}"
BIN_DIR="${HOME}/.local/bin"
install_deps=1

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-deps)
      install_deps=0
      shift
      ;;
    -h | --help)
      sed -n '2,6p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      echo "Usage: $0 [--no-deps]" >&2
      exit 2
      ;;
  esac
done

ensure_linux_build_deps() {
  if command -v pkg-config >/dev/null 2>&1 &&
    pkg-config --atleast-version=0.3.40 libpipewire-0.3 2>/dev/null &&
    pkg-config --exists xkbcommon wayland-client x11 2>/dev/null; then
    return 0
  fi

  local pm="" hint=""
  if command -v apt-get >/dev/null 2>&1; then
    pm="apt"
    hint="sudo apt-get update && sudo apt-get install -y libpipewire-0.3-dev pkg-config libxkbcommon-dev libwayland-dev libx11-dev"
  elif command -v dnf >/dev/null 2>&1; then
    pm="dnf"
    hint="sudo dnf install -y pipewire-devel pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel"
  elif command -v pacman >/dev/null 2>&1; then
    pm="pacman"
    hint="sudo pacman -S --needed --noconfirm pipewire pkgconf libxkbcommon wayland libx11"
  elif command -v zypper >/dev/null 2>&1; then
    pm="zypper"
    hint="sudo zypper install -y pipewire-devel pkg-config libxkbcommon-devel wayland-devel libX11-devel"
  else
    echo "Warning: missing Linux build libraries (libpipewire-0.3 >= 0.3.40, pkg-config, xkbcommon, wayland, x11)." >&2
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
        run_root apt-get install -y libpipewire-0.3-dev pkg-config libxkbcommon-dev libwayland-dev libx11-dev &&
        ok=1 || true
      ;;
    dnf)
      run_root dnf install -y pipewire-devel pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel &&
        ok=1 || true
      ;;
    pacman)
      run_root pacman -S --needed --noconfirm pipewire pkgconf libxkbcommon wayland libx11 &&
        ok=1 || true
      ;;
    zypper)
      run_root zypper install -y pipewire-devel pkg-config libxkbcommon-devel wayland-devel libX11-devel &&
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

CARGO_FLAGS=(--release)
TARGET_SUBDIR="release"
if [[ "$PROFILE" == "dev" || "$PROFILE" == "debug" ]]; then
  CARGO_FLAGS=()
  TARGET_SUBDIR="debug"
fi

echo "Building plugged-in-desktop ($PROFILE)..."
cargo build --manifest-path "$REPO_DIR/Cargo.toml" "${CARGO_FLAGS[@]}"

mkdir -p "$BIN_DIR"
tmp="$(mktemp "$BIN_DIR/.plugged-in-desktop.tmp-XXXXXX")"
trap 'rm -f -- "$tmp"' EXIT
install -m 0755 "$TARGET_DIR/$TARGET_SUBDIR/plugged-in-desktop" "$tmp"
mv -f -- "$tmp" "$BIN_DIR/plugged-in-desktop"
trap - EXIT

echo "Installed $BIN_DIR/plugged-in-desktop"
