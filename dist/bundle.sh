#!/usr/bin/env bash
# Create the prebuilt Linux archive. The target needs compatible runtime
# libraries but does not need Cargo, a compiler, or a native package manager.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_DIR="${1:-$REPO_ROOT/dist}"
source "$REPO_ROOT/dist/platform.sh"

ARCH="$(uname -m)"
BASELINE="${MANGUESECHEE_GLIBC_BASELINE:-2.35}"
if [[ "$ARCH" != "x86_64" ]]; then
  echo "error: the current prebuilt archive supports x86_64 only, got $ARCH" >&2
  exit 1
fi

for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  [[ -x "$REPO_ROOT/target/release/$binary" ]] || {
    echo "error: missing release binary: target/release/$binary" >&2
    exit 1
  }
done

RULES="$REPO_ROOT/dist/linux/70-manguesechee-input.rules"
INSTALLER="$REPO_ROOT/dist/linux/install-prebuilt.sh"
for file in "$RULES" "$INSTALLER" "$REPO_ROOT/docs/linux-installation.md"; do
  [[ -f "$file" ]] || { echo "error: missing bundle input: $file" >&2; exit 1; }
done

NAME="manguesechee-${package_version}-linux-${ARCH}-glibc${BASELINE}"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
ROOT="$WORK_DIR/$NAME"

mkdir -p "$ROOT/bin" "$ROOT/share/udev/rules.d" "$ROOT/share/doc/manguesechee"
for binary in manguesechee-agent manguesechee-cli manguesechee-ui; do
  install -m 0755 "$REPO_ROOT/target/release/$binary" "$ROOT/bin/$binary"
done

install -m 0644 "$RULES" "$ROOT/share/udev/rules.d/70-manguesechee-input.rules"
install -m 0755 "$INSTALLER" "$ROOT/install-prebuilt.sh"

for document in README.md LICENSE-MIT LICENSE-APACHE; do
  install -m 0644 "$REPO_ROOT/$document" "$ROOT/share/doc/manguesechee/$document"
done
for document in linux-installation.md usage.md architecture.md; do
  install -m 0644 "$REPO_ROOT/docs/$document" "$ROOT/share/doc/manguesechee/$document"
done

mkdir -p "$OUTPUT_DIR"
tar --owner=0 --group=0 --numeric-owner -czf "$OUTPUT_DIR/$NAME.tar.gz" \
  -C "$WORK_DIR" "$NAME"
echo "Created $OUTPUT_DIR/$NAME.tar.gz"
