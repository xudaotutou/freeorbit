#!/bin/sh
# wit-bindgen owns kernel/gen; the one hand-written thing there is the import that lets
# the generated ABI delegate to the agent logic in kernel/src. Keeping it here makes
# `make bindings` reproducible: regenerate, then re-apply this shim.
set -eu
# Two generated packages delegate to hand-written MoonBit: the pure kernel (step/prompt/
# version) and the agent (the loop). Regeneration resets their moon.pkg, so re-apply.
set_pkg() {
  pkg=$1 alias=$2 import_path=$3
  [ -f "$pkg" ] || { echo "generated package missing: $pkg (run make bindings)" >&2; exit 1; }
  cat > "$pkg" <<PKGEOF
import {
  "$import_path" @$alias,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKGEOF
}

set_pkg kernel/gen/interface/freeorbit/kernel/api/moon.pkg protocol freeorbit/kernel/src
set_pkg kernel/gen-agent/interface/freeorbit/agent/agent/moon.pkg agent freeorbit/kernel/agent
