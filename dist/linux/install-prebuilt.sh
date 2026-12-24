#!/usr/bin/env bash
# Install the prebuilt Linux archive without compiling or installing a system service.
#
# Required arguments:
#   --user USER             Existing, non-root desktop account
#   --access capture|inject|both
#       capture: read physical input devices (/dev/input/event*)
#       inject:  create virtual input devices (/dev/uinput)
#       both:    capture and inject
#
# Optional:
#   --prefix PATH           Binary installation prefix (default: /usr/local)

set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  sudo ./install-prebuilt.sh --user USER --access capture|inject|both [--prefix PATH]

Required:
  --user USER        Existing non-root desktop account that will run the agent.
  --access MODE      Explicit input permission: capture, inject, or both.

The installer does not guess the desktop account or grant both permissions by
default. Missing required arguments cause it to exit before changing the system.
EOF
}

fail() {
  echo "error: $*" >&2
  exit 1
}

TARGET_USER=""
ACCESS=""
PREFIX="${PREFIX:-/usr/local}"

while (($#)); do
  case "$1" in
    --help|-h) usage; exit 0 ;;
    --user)
      (($# >= 2)) || { usage >&2; fail "--user requires an account name"; }
      TARGET_USER="$2"
      shift 2
      ;;
    --access)
      (($# >= 2)) || { usage >&2; fail "--access requires capture, inject, or both"; }
      ACCESS="$2"
      shift 2
      ;;
    --prefix)
      (($# >= 2)) || { usage >&2; fail "--prefix requires a path"; }
      PREFIX="$2"
      shift 2
      ;;
    *) usage >&2; fail "unknown argument: $1" ;;
  esac
done

[[ -n "$TARGET_USER" ]] || { usage >&2; fail "--user is required; provide the desktop account explicitly"; }
[[ -n "$ACCESS" ]] || { usage >&2; fail "--access is required; choose capture, inject, or both"; }
case "$ACCESS" in
  capture|inject|both) ;;
  *) fail "invalid --access value '$ACCESS'; choose capture, inject, or both" ;;
esac
[[ "$PREFIX" == /* ]] || fail "--prefix must be an absolute path"

[[ "$EUID" -eq 0 ]] || fail "run as root, for example: sudo ./install-prebuilt.sh --user USER --access capture"
[[ "$TARGET_USER" != root ]] || fail "the agent must run as a desktop user, not root"

for command_name in uname getconf ldd grep id getent groupadd usermod install udevadm; do
  command -v "$command_name" >/dev/null 2>&1 || fail "required command is missing: $command_name"
done
if [[ "$ACCESS" == inject || "$ACCESS" == both ]]; then
  command -v modprobe >/dev/null 2>&1 || fail "modprobe is required for virtual input-device access"
fi

user_id="$(id -u "$TARGET_USER" 2>/dev/null)" || fail "desktop account '$TARGET_USER' does not exist"
[[ "$user_id" != 0 ]] || fail "the agent must run as a non-root desktop account"
getent passwd "$TARGET_USER" >/dev/null 2>&1 || fail "could not resolve desktop account '$TARGET_USER'"

BUNDLE_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(uname -m)" == x86_64 ]] || fail "this release archive supports x86_64 only (detected: $(uname -m))"

for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  [[ -x "$BUNDLE_ROOT/bin/$binary" ]] || fail "bundle is incomplete: missing executable bin/$binary"
done
RULES="$BUNDLE_ROOT/share/udev/rules.d/70-manguesechee-input.rules"
[[ -r "$RULES" ]] || fail "bundle is incomplete: missing share/udev/rules.d/70-manguesechee-input.rules"

glibc_info="$(getconf GNU_LIBC_VERSION 2>/dev/null)" || fail "GNU libc is required; this prebuilt archive is not a musl build"
if [[ ! "$glibc_info" =~ ^glibc[[:space:]]+([0-9]+\.[0-9]+)$ ]]; then
  fail "could not determine the GNU libc version (reported: '$glibc_info')"
fi
glibc_version="${BASH_REMATCH[1]}"
IFS=. read -r glibc_major glibc_minor _ <<< "$glibc_version"
if [[ ! "$glibc_major" =~ ^[0-9]+$ || ! "$glibc_minor" =~ ^[0-9]+$ ]]; then
  fail "could not parse the GNU libc version: $glibc_version"
fi
if (( glibc_major < 2 || (glibc_major == 2 && glibc_minor < 35) )); then
  fail "glibc 2.35 or newer is required; detected $glibc_version"
fi

for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  dependencies="$(ldd "$BUNDLE_ROOT/bin/$binary" 2>&1)" || fail "could not inspect runtime dependencies for $binary: $dependencies"
  if grep -q 'not found' <<< "$dependencies"; then
    printf '%s\n' "$dependencies" >&2
    fail "runtime libraries are missing for $binary; install the libraries shown above and rerun"
  fi
done

if [[ "$ACCESS" == inject || "$ACCESS" == both ]]; then
  modprobe uinput || fail "could not load the uinput kernel module; install/enable kernel support for uinput"
  [[ -c /dev/uinput ]] || fail "uinput did not create /dev/uinput; virtual input injection is unavailable"
fi

for group in input uinput; do
  if ! getent group "$group" >/dev/null 2>&1; then
    groupadd --system "$group" || fail "could not create the '$group' group"
  fi
done

install -d "$PREFIX/bin" /etc/udev/rules.d
for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  install -m 0755 "$BUNDLE_ROOT/bin/$binary" "$PREFIX/bin/$binary"
done
install -m 0644 "$RULES" /etc/udev/rules.d/70-manguesechee-input.rules

case "$ACCESS" in
  capture) usermod -aG input "$TARGET_USER" ;;
  inject) usermod -aG uinput "$TARGET_USER" ;;
  both) usermod -aG input,uinput "$TARGET_USER" ;;
esac

if [[ "$ACCESS" == inject || "$ACCESS" == both ]]; then
  install -d /etc/modules-load.d
  MODULES_FILE=/etc/modules-load.d/manguesechee.conf
  if ! grep -qxF uinput "$MODULES_FILE" 2>/dev/null; then
    printf '%s\n' uinput >> "$MODULES_FILE"
  fi
fi

udevadm control --reload-rules || fail "udevadm could not reload the installed rules"
if [[ "$ACCESS" == capture || "$ACCESS" == both ]]; then
  udevadm trigger --subsystem-match=input || fail "udevadm could not apply input-device permissions"
fi
if [[ "$ACCESS" == inject || "$ACCESS" == both ]]; then
  udevadm trigger --subsystem-match=misc || fail "udevadm could not apply virtual-device permissions"
fi

cat <<EOF
Installed Manguesechee binaries under $PREFIX/bin.
Installed udev rules under /etc/udev/rules.d/70-manguesechee-input.rules.
Configured account: $TARGET_USER
Input access: $ACCESS

Sign out and back in so the new group membership takes effect.
Do not run the agent as root. Start it from the user's graphical session with:
  $PREFIX/bin/manguesechee-cli daemon start
EOF
