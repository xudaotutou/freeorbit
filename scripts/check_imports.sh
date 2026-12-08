#!/bin/sh
# The kernel is a WebAssembly component that imports nothing but WASI, so the stock
# wasmtime CLI can run it with no custom host and no embedding: that is the invariant
# the whole deployment rests on. Catch drift here instead of at runtime.
set -eu
KERNEL=${ORBIT_KERNEL:-dist/orbit-kernel.component.wasm}
[ -f "$KERNEL" ] || { echo "kernel not found: $KERNEL" >&2; exit 1; }
command -v wasm-tools >/dev/null 2>&1 || { echo "wasm-tools not installed; skipping" >&2; exit 0; }
if ! wasm-tools component wit "$KERNEL" >/dev/null 2>&1; then
  echo "$KERNEL is not a WebAssembly component" >&2
  exit 1
fi
imports=$(wasm-tools component wit "$KERNEL" | sed -n 's/^  import \(.*\);/\1/p')
bad=$(printf '%s\n' "$imports" | grep -v '^wasi:' | grep -v '^$' || true)
if [ -n "$bad" ]; then
  echo "the kernel imports non-WASI interfaces:" >&2
  printf '  %s\n' $bad >&2
  exit 1
fi
if [ -n "$imports" ]; then
  printf 'kernel imports WASI only: %s\n' "$(printf '%s' "$imports" | tr '\n' ' ')"
else
  printf 'kernel is a component with no imports (pure), interface: %s\n' \
    "$(wasm-tools component wit "$KERNEL" | sed -n 's/^  export \(.*\);/\1/p' | tr '\n' ' ')"
fi
