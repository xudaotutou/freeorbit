#!/bin/sh
# The kernel is a WebAssembly component that imports nothing (pure), so the stock
# wasmtime CLI can run it with no custom host and no embedding: that is the invariant
# the whole deployment rests on. Catch drift here instead of at runtime.
set -eu
KERNEL=${ORBIT_KERNEL:-tests/fixtures/orbit-kernel.component.wasm}
AGENT=${ORBIT_AGENT_COMPONENT:-dist/orbit-agent.component.wasm}
[ -f "$KERNEL" ] || { echo "kernel not found: $KERNEL" >&2; exit 1; }
command -v wasm-tools >/dev/null 2>&1 || {
  echo "wasm-tools not found: install it or put it on PATH — the import gate needs it" >&2
  exit 1
}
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

# ---- the shipped component: exactly the seven capabilities, no WASI -------------------
[ -f "$AGENT" ] || { echo "agent component not found: $AGENT" >&2; exit 1; }
agent_imports=$(wasm-tools component wit "$AGENT" | sed -n 's/^  import \(.*\);$/\1/p')
expected="freeorbit:agent/executor@0.1.0 freeorbit:agent/control@0.1.0 freeorbit:agent/tasks@0.1.0 freeorbit:agent/memory@0.1.0 freeorbit:agent/llm@0.1.0 freeorbit:agent/config@0.1.0 freeorbit:agent/meter@0.1.0"
if [ "$(printf '%s' "$agent_imports" | tr '\n' ' ' | sed 's/ *$//')" != "$expected" ]; then
  echo "the agent component's imports drifted from its capabilities:" >&2
  printf '%s\n' "$agent_imports" >&2
  exit 1
fi
wasi=$(printf '%s\n' "$agent_imports" | grep -c '^wasi:' || true)
if [ "$wasi" -ne 0 ]; then
  echo "the agent component imports WASI ($wasi interfaces); it must not" >&2
  exit 1
fi
printf 'agent imports exactly its seven capabilities, no WASI\n'
