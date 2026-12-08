#!/bin/sh
# The kernel must import standard WASI preview1 and nothing else. This is the invariant
# that lets stock wasmtime (no custom host, no Rust) run it.
set -eu
KERNEL=${ORBIT_KERNEL:-dist/orbit-kernel.wasm}
[ -f "$KERNEL" ] || { echo "kernel not found: $KERNEL" >&2; exit 1; }
if command -v wasm-tools >/dev/null 2>&1; then
  imports=$(wasm-tools print "$KERNEL" | sed -n 's/.*(import "\([^"]*\)".*/\1/p' | sort -u)
else
  echo "wasm-tools not installed; skipping the import audit" >&2
  exit 0
fi
bad=$(printf '%s\n' "$imports" | grep -v '^wasi_snapshot_preview1$' | grep -v '^$' || true)
if [ -n "$bad" ]; then
  echo "the kernel imports non-WASI modules:" >&2
  printf '  %s\n' $bad >&2
  exit 1
fi
printf 'kernel imports standard WASI only: %s\n' "$(printf '%s' "$imports" | tr '\n' ' ')"
