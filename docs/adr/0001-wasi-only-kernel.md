# ADR 0001 — the kernel is a WASI-only core module, not a component

Status: accepted (v0.1)

## Context

The first design sketch for FreeOrbit had three layers: a Podman container, a Rust +
Wasmtime host that implemented `local:runtime/executor` and `local:runtime/memory` as
custom imports, and a MoonBit control plane compiled to a WebAssembly *component* that
called `wasi:http` for the model and `async func` for execution.

We measured that sketch against the toolchain actually available, rather than assuming
it. Findings, each reproduced on this machine (wasmtime 48.0.11, MoonBit 0.1.20261126):

| # | Claim in the sketch | Measured reality |
|---|---|---|
| 1 | A Rust host adds `local:runtime/*` imports | Only true with a hand-written host. The `wasmtime` CLI cannot define custom imports: `unknown import: orbit:host::exec has not been defined`. Dropping Rust means the guest gets **standard WASI only**. |
| 2 | MoonBit compiles to a component and calls `wasi:http` | MoonBit emits **core wasm** (preview1). It has no component-model target, no `wit-bindgen`, and `moonc` has no component output. `wasi:http` exists only for components, so it is unreachable from MoonBit. |
| 3 | MoonBit `async fn` gives native async across the boundary | MoonBit's `async`/`http` on the wasm target pull in **105 `moonbitlang/async`** custom host imports, and its `env`/`fs` packages pull `__moonbit_fs_unstable`. Stock wasmtime serves neither. `async func` from WIT is a component-model feature and is not available here either. |
| 4 | The guest executes commands (or reaches the network) itself | Stock wasmtime's preview1 surface has no `sock_open` (`unknown import: wasi_snapshot_preview1::sock_open`) and WASI has no `spawn` at all. A guest **cannot** start a process or open a socket. |

What *does* work, verified end to end:

- MoonBit with `pkgtype(kind: "foreign_library")` + `#export_name(...)` emits a stable
  reactor ABI; an ordinary executable package with a `main` is simpler and is what we use.
- A MoonBit guest reads `argv` through raw `args_get`/`args_sizes_get` declared with
  `extern "wasm"`, and writes with the runtime's `fd_write`. Passing `FixedArray[Byte]`
  under `#borrow` gives the compiler a pointer, so no host shim is needed.
- The resulting module imports exactly `wasi_snapshot_preview1` and runs on stock
  `wasmtime run`.

## Decision

The kernel is a **stdlib-only MoonBit core module, invoked once per step**, and the
boundary between host and guest is **argv in, stdout out** — standard WASI primitives,
no custom host, no Rust, no Wasmtime embedding.

The host side is a POSIX `sh` driver that owns what a guest provably cannot do:

- the loop, transcript persistence and the meter (no sockets, no processes in guest);
- model HTTP via `curl` (guest has no sockets);
- command execution via `bash -lc` inside the container (guest has no `spawn`).

## Consequences

Good:

- FreeOrbit runs on `wasmtime` **as shipped**. No Rust toolchain, no custom linker, no
  host ABI to version; the deployment artifact is a ~90 KB `.wasm` plus a shell script.
- The kernel is a pure, deterministic function of its argv. It is trivially testable
  offline, and every rejection is typed and unit-tested (21 checks, `make test`).
- The type-safety boundary is real rather than aspirational: the model's text is parsed
  and validated in MoonBit, and the driver executes a canonical action. Model bytes are
  never spliced into the driver's own shell.

Bad, and stated plainly:

- One process start per step (a few ms). Model latency dominates; still, this is not a
  long-lived reactor.
- Input arrives via `argv`, bounded by `ARG_MAX`. The driver therefore sends the model
  reply plus a meter, not the whole transcript; the transcript stays on disk.
- The model's own `bash -lc` line is a shell line by design. Type safety protects the
  harness boundary, **not** the model's commands: containment is the container's job.
- A component-model kernel (true `wasi:http`, `async func`, `stream`) is a later step and
  depends on MoonBit gaining component output. The current boundary is deliberately the
  smallest thing that works today.

## Alternatives rejected

- **Embed Wasmtime in Rust** (the sketch): reintroduces the exact dependency the user
  removed, and buys only in-process custom imports.
- **Python wasm guest**: out of scope by request; MoonBit only.
- **Keep the loop inside the guest**: impossible — the guest cannot block on a socket or
  spawn a process, so a single invocation can never complete a turn.
- **A JSON-RPC host bridge over stdin/stdout with a long-lived guest**: the guest cannot
  read stdin either (it needs `fd_read` with an iovec pointing at a guest buffer, and
  MoonBit exposes no way to build that iovec), so a per-step process is the honest model.
