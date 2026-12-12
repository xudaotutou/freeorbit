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

write kernel/gen/interface/limes/kernel/api/moon.pkg <<'PKG'
import {
  "limes/kernel/src" @protocol,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG

create kernel/gen/interface/limes/kernel/api/impl.mbt <<'MBT'
/// The generated package holds the component ABI; the agent logic lives in limes/kernel/src
/// so it stays an ordinary, unit-testable MoonBit library.

///|
pub fn step(turn : UInt, ctx_tokens : UInt, ctx_limit : UInt, reply : String) -> String {
  @protocol.step(turn.reinterpret_as_int(), ctx_tokens.reinterpret_as_int(),
    ctx_limit.reinterpret_as_int(), reply)
}

///|
pub fn prompt() -> String {
  // The fixture always describes the full surface: it exists to exercise the protocol.
  @protocol.system_prompt(true, [])
}

///|
pub fn version() -> String {
  @protocol.version_line()
}
MBT

write kernel/gen-agent/interface/limes/agent/agent/moon.pkg <<'PKG'
import {
  "limes/kernel/agent" @agent,
  "limes/kernel/async-core" @async-core,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG

create kernel/gen-agent/interface/limes/agent/agent/impl.mbt <<'MBT'
/// The generated package holds the component ABI; the loop lives in limes/kernel/agent
/// so it stays ordinary, testable MoonBit.

///|
pub async fn run(
  task : String,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[String, String] {
  @agent.run(task, background_group)
}

///|
pub async fn prompt(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @agent.system_prompt()
}

///|
pub async fn version(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @agent.version_line()
}
MBT

# The second harness is the same world, so it gets its own generated tree and its own shim:
# the ABI is identical, only the package the exports delegate to differs.
write kernel/gen-agent-plan/interface/limes/agent/agent/moon.pkg <<'PKG'
import {
  "limes/kernel/harnesses/plan" @plan,
  "limes/kernel/async-core" @async-core,
}

// The generated FFI uses inline wasm helpers the wasm backend warns about by design.
warnings = "-44"
PKG

create kernel/gen-agent-plan/interface/limes/agent/agent/impl.mbt <<'MBT'
/// The generated package holds the component ABI; the loop lives in limes/kernel/loop and
/// this harness is the policy limes/kernel/harnesses/plan adds to it.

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
