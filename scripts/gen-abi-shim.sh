#!/bin/sh
# wit-bindgen owns kernel/gen and kernel/gen-agent; the one hand-written thing in each is
# the import that lets the generated ABI delegate to hand-written MoonBit. The agent shim
# also needs the async runtime types (its export is an `async func`). Keeping this here
# makes `make bindings` reproducible: regenerate, then re-apply this shim.
set -eu

write() { # path, body
  pkg=$1
  [ -f "$pkg" ] || { echo "generated package missing: $pkg (run make bindings)" >&2; exit 1; }
  cat > "$pkg"
}

write kernel/gen/interface/freeorbit/kernel/api/moon.pkg <<'PKG'
import {
  "freeorbit/kernel/src" @protocol,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG

write kernel/gen-agent/interface/freeorbit/agent/agent/moon.pkg <<'PKG'
import {
  "freeorbit/kernel/agent" @agent,
  "freeorbit/kernel/async-core" @async-core,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG
