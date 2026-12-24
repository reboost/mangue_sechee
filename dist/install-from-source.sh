#!/usr/bin/env bash
# Build a native DEB/RPM package from source and install it with the system package manager.
#
# Usage:
#   sudo ./dist/install-from-source.sh          # detect DEB or RPM
#   sudo ./dist/install-from-source.sh --deb    # force DEB
#   sudo ./dist/install-from-source.sh --rpm    # force RPM
#
# This path requires systemd tooling. For a prebuilt bundle that does not
# require a local Rust toolchain or install a system service, use
# install-prebuilt.sh from the Linux release archive.

set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$REPO_ROOT/dist"

usage() {
  cat <<'EOF'
Usage: sudo ./dist/install-from-source.sh [--deb|--rpm]

Builds a native package from source and installs it through APT or DNF.
Run it with sudo from the desktop account that will use Manguesechee.
EOF
}

FORMAT=auto
for arg in "$@"; do
  case "$arg" in
    --help|-h) usage; exit 0 ;;
    auto|deb|rpm|--deb|--rpm) FORMAT="${arg#--}" ;;
    --update|--force) ;;
    *) usage >&2; echo "error: unknown argument: $arg" >&2; exit 2 ;;
  esac
done

if [[ "$EUID" -ne 0 ]]; then
  echo "error: this installer must run as root." >&2
  echo "hint: sudo ./dist/install-from-source.sh" >&2
  exit 1
fi

build_user="${SUDO_USER:-}"
if [[ -z "$build_user" || "$build_user" == root ]]; then
  echo "error: the desktop account is unknown." >&2
  echo "hint: run this script with sudo from the account that will use Manguesechee." >&2
  exit 1
fi

for command_name in getent id cut sort sudo; do
  if ! command -v "$command_name" >/dev/null 2>&1; then
    echo "error: required command is missing: $command_name" >&2
    exit 1
  fi
done
if ! getent passwd "$build_user" >/dev/null 2>&1; then
  echo "error: invoking desktop account '$build_user' does not exist." >&2
  exit 1
fi
build_home="$(getent passwd "$build_user" | cut -d: -f6)"
if [[ -z "$build_home" || ! -d "$build_home" ]]; then
  echo "error: could not resolve a valid home directory for '$build_user'." >&2
  exit 1
fi
if ! command -v systemctl >/dev/null 2>&1 || ! systemctl --version >/dev/null 2>&1; then
  echo "error: native DEB/RPM installation requires systemd tooling." >&2
  echo "hint: use the prebuilt Linux archive and its install-prebuilt.sh instead." >&2
  exit 1
fi

if [[ "$FORMAT" == auto ]]; then
  FORMAT="$(. "$DIST_DIR/platform.sh" && package_format)" || exit 1
fi
case "$FORMAT" in
  deb) command -v apt-get >/dev/null 2>&1 || { echo "error: APT is required for DEB installation." >&2; exit 1; } ;;
  rpm) command -v dnf >/dev/null 2>&1 || { echo "error: DNF is required for RPM installation." >&2; exit 1; } ;;
  *) echo "error: unsupported package format '$FORMAT'." >&2; exit 1 ;;
esac

as_builder() {
  sudo -H -u "$build_user" env PATH="$build_home/.cargo/bin:$PATH" "$@"
}
has_build_toolchain() {
  local compiler rust_version
  as_builder cargo --version >/dev/null 2>&1 || return 1
  compiler="$(as_builder rustc --version 2>/dev/null)" || return 1
  read -r _ rust_version _ <<< "$compiler"
  [[ "$(printf '%s\n' 1.92.0 "$rust_version" | sort -V | head -n1)" == 1.92.0 ]]
}

case "$FORMAT" in
  deb)
    apt-get update
    packages=(build-essential dpkg pkg-config libxkbcommon-dev libinput-dev wl-clipboard xclip libnotify-bin acl ca-certificates)
    if apt-cache show libfontconfig-dev >/dev/null 2>&1; then packages+=(libfontconfig-dev); else packages+=(libfontconfig1-dev); fi
    if ! has_build_toolchain; then packages+=(cargo rustc); fi
    apt-get install -y --no-install-recommends "${packages[@]}"
    ;;
  rpm)
    check_tool() {
      command -v "$1" >/dev/null 2>&1 && return 0
      echo "==> Installing build prerequisite: $2"
      dnf install -y "$2"
    }
    check_tool rpmbuild rpm-build
    check_tool pkg-config pkgconf-pkg-config
    if ! pkg-config --exists fontconfig 2>/dev/null; then dnf install -y fontconfig-devel; fi
    if ! pkg-config --exists xkbcommon 2>/dev/null; then dnf install -y libxkbcommon-devel; fi
    if ! pkg-config --exists libinput 2>/dev/null; then dnf install -y libinput-devel; fi
    if ! command -v notify-send >/dev/null 2>&1; then dnf install -y libnotify; fi
    if ! command -v wl-copy >/dev/null 2>&1 || ! command -v xclip >/dev/null 2>&1; then dnf install -y wl-clipboard xclip; fi
    if ! has_build_toolchain; then dnf install -y cargo rust; fi
    ;;
esac

if ! has_build_toolchain; then
  echo "error: Rust 1.92 or newer and Cargo are required for '$build_user'." >&2
  echo "hint: install/update the toolchain for that account, then rerun this installer." >&2
  exit 1
fi

echo "==> Building native package as '$build_user' (format: $FORMAT)…"
sudo -H -u "$build_user" env PATH="$build_home/.cargo/bin:$PATH" bash "$DIST_DIR/package.sh" "--$FORMAT"

case "$FORMAT" in
  deb) PKG="$DIST_DIR/$(. "$DIST_DIR/platform.sh" && deb_filename)" ;;
  rpm) PKG="$DIST_DIR/$(. "$DIST_DIR/platform.sh" && rpm_filename)" ;;
esac
if [[ -z "${PKG:-}" || ! -f "$PKG" ]]; then
  echo "error: package file was not produced: ${PKG:-unknown}" >&2
  exit 1
fi

echo "==> Installing $PKG"
case "$FORMAT" in
  deb) apt-get install -y --reinstall "$PKG" ;;
  rpm)
    installed="$(rpm -q --qf '%{NEVRA}' manguesechee 2>/dev/null)" || installed=
    built="$(rpm -qp --qf '%{NEVRA}' "$PKG")"
    if [[ "$installed" == "$built" ]]; then dnf reinstall -y "$PKG"; else dnf install -y "$PKG"; fi
    ;;
esac

echo "==> Installation finished. Launch manguesechee-ui from your desktop session."
