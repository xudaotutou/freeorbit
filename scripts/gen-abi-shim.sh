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

create() { # path, body: a file wit-bindgen does not write, kept reproducible by rewriting it
  cat > "$1"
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

# The second harness is the same world, so it gets its own generated tree and its own shim:
# the ABI is identical, only the package the exports delegate to differs.
write kernel/gen-agent-plan/interface/freeorbit/agent/agent/moon.pkg <<'PKG'
import {
  "freeorbit/kernel/harnesses/plan" @plan,
  "freeorbit/kernel/async-core" @async-core,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG

create kernel/gen-agent-plan/interface/freeorbit/agent/agent/impl.mbt <<'MBT'
/// The generated package holds the component ABI; the loop lives in freeorbit/kernel/loop and
/// this harness is the policy freeorbit/kernel/harnesses/plan adds to it.

///|
pub async fn run(
  task : String,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[String, String] {
  @plan.run(task, background_group)
}

///|
pub async fn prompt(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @plan.system_prompt()
}

///|
pub async fn version(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @plan.version_line()
}
MBT
