#!/usr/bin/env bash
# Install the prebuilt archive on antiX without invoking Cargo or systemd.
set -euo pipefail

BUNDLE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${PREFIX:-/usr/local}"
TARGET_USER="${1:-}"
ROLE="${2:-host}"

if [[ "$EUID" -ne 0 ]]; then
  echo "Run as root: sudo ./install-antix.sh <desktop-user> [host|both]" >&2
  exit 1
fi
if [[ -z "$TARGET_USER" ]] || ! id "$TARGET_USER" >/dev/null 2>&1; then
  echo "error: provide an existing desktop username as the first argument" >&2
  exit 2
fi
case "$ROLE" in
  host|both) ;;
  *)
    echo "Usage: $0 <desktop-user> [host|both]" >&2
    exit 2
    ;;
esac

for group in input uinput; do
  if ! getent group "$group" >/dev/null; then
    groupadd --system "$group"
  fi
done

install -d "$PREFIX/bin" /etc/udev/rules.d
for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  install -m 0755 "$BUNDLE_ROOT/bin/$binary" "$PREFIX/bin/$binary"
done
install -m 0644 \
  "$BUNDLE_ROOT/share/udev/rules.d/70-manguesechee.rules" \
  /etc/udev/rules.d/70-manguesechee.rules

if [[ "$ROLE" == "host" ]]; then
  usermod -aG input "$TARGET_USER"
else
  usermod -aG input,uinput "$TARGET_USER"
  install -d /etc/modules-load.d
  if ! grep -qxF uinput /etc/modules-load.d/manguesechee.conf 2>/dev/null; then
    printf '%s\n' uinput >> /etc/modules-load.d/manguesechee.conf
  fi
  modprobe uinput
fi

udevadm control --reload-rules
udevadm trigger --subsystem-match=input || true
udevadm trigger --subsystem-match=misc || true

cat <<EOF
Installed Manguesechee binaries under $PREFIX/bin.
Installed eudev rules under /etc/udev/rules.d.

User configured: $TARGET_USER
Role: $ROLE

Sign out and back in so the new group membership takes effect.
Do not start the agent as root. Start it from the Sway desktop session.
EOF
