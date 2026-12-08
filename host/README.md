# orbitd — the embedded host

A single Rust binary that embeds `wasmtime`, loads `orbit-kernel.component.wasm`, and
calls its typed interface in-process. This is ADR 0002's runtime: the component keeps its
WIT contract, the host supplies the capabilities it cannot have (process execution, the
transcript on disk, the model HTTP call), and the loop can move into the guest.

Today it proves the embedding — it instantiates the component with stock WASI only and
calls `version()`, `prompt()` and `step()`:

```bash
cargo build --release            # ~5-8 min the first time (wasmtime)
cargo run --release -- ../dist/orbit-kernel.component.wasm
```

The next step (ADR 0002) extends `kernel/wit/world.wit` with `executor`, `memory` and
`llm` imports and a single exported `run(task)`, implements those imports here with
`std::process::Command` and an HTTP client, and keeps one warm instance per session.

Deliberately not here yet: async imports. MoonBit cannot consume component-model
`async func` yet, so the imports are synchronous and a long command simply blocks the
guest call — which is fine for one agent per process, and is why `orbitd` stays one
process per session.
