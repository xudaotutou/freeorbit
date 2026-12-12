# ADR 0001 — the kernel is a WebAssembly component; the host stays small

Status: accepted (v0.3)
Date: 2026-12-08
Supersedes: the first draft of this ADR, which wrongly concluded MoonBit could not
target the component model. See "Revision" at the end.

## Context

FreeOrbit has to answer one question before any code: **where is the line between the
agent brain and the machine it runs on?** The first sketch drew it inside Wasmtime with a
Rust host (`local:runtime/executor`, `local:runtime/memory`) and a MoonBit component that
called `wasi:http` and `async func`. We measured every part of that against the toolchain
that actually exists (wasmtime 48.0.11, MoonBit 0.1.20261126, wit-bindgen 0.64.0,
wasm-tools 1.264.0):

| Assumption | Measured result |
|---|---|
| `wasmtime` CLI can serve custom imports | No. `unknown import: orbit:host::exec has not been defined`. Only WASI (and component-model WASI) is provided. |
| MoonBit cannot emit a component | **Wrong.** `wit-bindgen moonbit` + `wasm-tools component embed/new` produces a real component; `wasmtime run --invoke 'add(10,20)'` returned `30`. |
| `wasi:http` is reachable | Yes, from a **component** (`--invoke`/`serve`), not from a core module. |
| `async func` / `stream` | Component-model features; available to components on wasmtime, not to MoonBit's `async` on the wasm target (which needs 105 custom `moonbitlang/async` imports). |
| A guest can spawn a process or open a socket | No. WASI has no `spawn`; preview1 under wasmtime has no `sock_open`. Privileged effects stay host-side. |

## Decision

1. **The kernel is a MoonBit WebAssembly component.** WIT (`kernel/wit/world.wit`) defines
   the only contract:

   ```wit
   interface api {
     step: func(turn: u32, ctx-tokens: u32, ctx-limit: u32, reply: string) -> string;
     prompt: func() -> string;
     version: func() -> string;
   }
   world orbit-kernel { export api; }
   ```

   `turn` and the two meter numbers are typed numbers; the model's reply is a string
   because it is model output; the canonical action comes back as JSON so any driver can
   act on it without trusting the reply. The component currently imports **nothing**, so
   stock `wasmtime` runs it with no custom host.

2. **The host owns privileged effects and nothing else.** A POSIX `sh` driver holds the
   loop, the transcript, the meter, the model HTTP call and command execution. It never
   parses model text: it hands the reply to `step()` and executes the canonical action
   under a timeout.

3. **One process per step** (`wasmtime run --invoke ...`). WASI has no reactor we can
   drive without embedding, and the guest cannot block on a socket or spawn a process, so
   a long-lived guest would have to be driven by an embedded host. That is the next step,
   not this one.

## Consequences

Good:

- A ~88 KB component, a ~200-line shell script, and stock `wasmtime`. No Rust toolchain to
  deploy, no host ABI to version, no daemon.
- The typed boundary is enforced by the component interface, not by convention: the driver
  receives typed values, and the kernel rejects bad input with a typed reason that the loop
  feeds back to the model.
- The kernel is a pure function of its arguments; `orbit kernel step ...` exercises it
  directly, which is how the 34 offline checks test it.

Bad, stated plainly:

- Per-step process start (a few ms). Model latency dominates; it is still not a reactor.
- The model's own `bash -lc` line is a shell line by design. Type safety protects the
  harness boundary; containment is the container's job.
- The guest cannot reach the network, so the model call lives in the driver. A
  `wasi:http` kernel needs an embedded host (see ADR 0002, planned).
- `--invoke` returns a wave-encoded value whose string escapes are WAT's, not JSON; the
  driver decodes them (`wat_unescape`). An embedded host would take the typed record
  instead.

## Revision

The first version of this ADR claimed MoonBit could not target the component model, based
on `moon build --target wasm` alone. That was wrong: the missing step was the external
toolchain (`wit-bindgen moonbit`, then `wasm-tools component embed/new`). The user pointed
at the official tutorial, we reproduced it end to end, and the kernel was rebuilt as a
component in v0.3. Everything else in the first version's measurement table still holds.

## Revision (v0.5): the kernel component is a fixture

The claim this ADR rests on — MoonBit can emit a WebAssembly component with zero imports
that stock `wasmtime` runs — is still measured, but it is no longer a shipped artifact. The
kernel component is built into `tests/fixtures/` because the agent component now carries the
same protocol (`kernel/src/protocol.mbt`) as one of its own exports, and one runtime replaced
the two. The invariant check stayed: `scripts/check_imports.sh` asserts the fixture imports
nothing and that the shipped component imports exactly its five capabilities.
