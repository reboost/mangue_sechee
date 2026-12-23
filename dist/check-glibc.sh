#!/usr/bin/env bash
# Reject release binaries that require a GLIBC symbol newer than the baseline.
set -euo pipefail

BASELINE="${1:-2.35}"
shift || true
if [[ "$#" -eq 0 ]]; then
  echo "Usage: $0 <glibc-baseline> <binary>…" >&2
  exit 2
fi
command -v readelf >/dev/null
command -v ldd >/dev/null
command -v dpkg >/dev/null

failed=0
for binary in "$@"; do
  [[ -f "$binary" ]] || {
    echo "error: binary not found: $binary" >&2
    exit 1
  }

  required="$(
    readelf -W --version-info "$binary" \
      | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)*' \
      | sort -Vu \
      | tail -n 1 || true
  )"
  required="${required#GLIBC_}"

  if [[ -n "$required" ]] && dpkg --compare-versions "$required" gt "$BASELINE"; then
    echo "FAIL: $binary requires GLIBC $required (baseline $BASELINE)"
    failed=1
  else
    echo "PASS: $binary GLIBC requirement ${required:-none} (baseline $BASELINE)"
  fi

  dependencies="$(ldd "$binary" 2>&1)" || {
    echo "FAIL: ldd could not inspect $binary: $dependencies" >&2
    failed=1
    continue
  }
  if grep -q 'not found' <<<"$dependencies"; then
    echo "FAIL: unresolved shared libraries for $binary" >&2
    printf '%s\n' "$dependencies" >&2
    failed=1
  fi
done

exit "$failed"
