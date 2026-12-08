#!/bin/sh
# wit-bindgen owns kernel/gen; the one hand-written thing there is the import that lets
# the generated ABI delegate to the agent logic in kernel/src. Keeping it here makes
# `make bindings` reproducible: regenerate, then re-apply this shim.
set -eu
PKG=kernel/gen/interface/freeorbit/kernel/api/moon.pkg
[ -f "$PKG" ] || { echo "generated package missing: $PKG (run make bindings)" >&2; exit 1; }
cat > "$PKG" <<'PKGEOF'
import {
  "freeorbit/kernel/src" @protocol,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKGEOF
