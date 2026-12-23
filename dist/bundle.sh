#!/usr/bin/env bash
# Create a standalone Linux binary archive for non-systemd installations.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_DIR="${1:-$REPO_ROOT/dist}"
source "$REPO_ROOT/dist/platform.sh"

ARCH="$(uname -m)"
BASELINE="${MANGUESECHEE_GLIBC_BASELINE:-2.35}"
if [[ "$ARCH" != "x86_64" ]]; then
  echo "error: this bundle currently supports x86_64, got $ARCH" >&2
  exit 1
fi

for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  [[ -x "$REPO_ROOT/target/release/$binary" ]] || {
    echo "error: missing release binary: target/release/$binary" >&2
    exit 1
  }
done

NAME="manguesechee-${package_version}-linux-${ARCH}-glibc${BASELINE}"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
ROOT="$WORK_DIR/$NAME"

mkdir -p "$ROOT/bin" "$ROOT/share/udev/rules.d" "$ROOT/share/doc/manguesechee"
for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  install -m 0755 "$REPO_ROOT/target/release/$binary" "$ROOT/bin/$binary"
done

install -m 0644 "$REPO_ROOT/dist/antix/99-manguesechee-antix.rules" \
  "$ROOT/share/udev/rules.d/70-manguesechee.rules"
install -m 0755 "$REPO_ROOT/dist/antix/install.sh" "$ROOT/install-antix.sh"

for document in README.md LICENSE-MIT LICENSE-APACHE; do
  install -m 0644 "$REPO_ROOT/$document" "$ROOT/share/doc/manguesechee/$document"
done
for document in antix.md usage.md architecture.md; do
  install -m 0644 "$REPO_ROOT/docs/$document" "$ROOT/share/doc/manguesechee/$document"
done

mkdir -p "$OUTPUT_DIR"
tar --owner=0 --group=0 --numeric-owner -czf "$OUTPUT_DIR/$NAME.tar.gz" \
  -C "$WORK_DIR" "$NAME"
echo "Created $OUTPUT_DIR/$NAME.tar.gz"
