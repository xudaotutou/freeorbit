# Async WASI: what actually works (measured)

This note records an experiment, because an earlier version of this repository claimed
async was blocked on MoonBit and that claim turned out to be wrong.

Everything below was run on this machine with wasmtime 48.0.11, MoonBit 0.1.20261126,
wit-bindgen 0.64.0, wasm-tools 1.264.0.

## The short answer

- **`async func` in WIT parses and generates bindings today**, for both the Rust and the
  MoonBit backends.
- **A MoonBit guest can await an async import**, and a **Rust host can serve it without
  blocking** — verified end to end, with a real 20 ms suspension.
- The async ABI depends on `component-model-async`, which has been a **default cargo feature
  since wasmtime 48** (the embedder still enables it on the engine explicitly). wasmtime's own
  docs call its support *"very incomplete"*. It is real, not production-hardened.

## What was measured

### 1. The WIT parser accepts `async func`

`wasm-tools component embed` on

```wit
package test:ademo@0.1.0;
interface timer { tick: async func(ms: u32) -> u32; }
interface api   { run:  async func(x: u32) -> u32; }
world ademo { import timer; export api; }
```

succeeds, and `wasm-tools component wit` reads the async-ness back.

> Pitfall that produced the original wrong conclusion: `async` is a **reserved word**, so
> `package test:async@0.1.0;` fails to parse with "expected an identifier or string, found
> keyword `async`". The failure is in the package name, not in `async func`.

### 2. Both guest backends generate async bindings

```bash
wit-bindgen rust    wit --out-dir gen-rust    # -> async fn run(x: String) -> String
wit-bindgen moonbit wit --out-dir gen-moon    # -> pub async fn run(x, background_group) -> String
```

The MoonBit backend also emits an `async-core` package (scheduler, task groups, promises,
coroutines) written in MoonBit, and the generated import wrapper suspends with
`@async-core.suspend_for_subtask(...)` — a real suspension, not a busy wait.

### 3. A MoonBit async component runs on the stock `wasmtime` CLI

```
$ wasmtime run --invoke 'run("hi")' async.component.wasm
"hi"
```

The component carries the async canonical ABI (`[async-lift]…`, `[waitable-set-new]`,
`[task-return]`, `[stream-*]`), and the CLI runs it with default flags.

### 4. A Rust host can serve an async import and call an async export

The spike (not in this tree) used `wasmtime` with `features = ["component-model-async"]`,
`tokio`, and:

```rust
let mut config = Config::new();
config.wasm_component_model_async(true);

// an `async func` import needs a *concurrent* host function
timer.func_wrap_concurrent("tick", |_accessor: &Accessor<()>, (ms,): (u32,)| {
    Box::pin(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok((ms + 100,))
    })
})?;

let instance = linker.instantiate_async(&mut store, &component).await?;
let result: u32 = store
    .run_concurrent(async |accessor| {
        let (v,) = run.call_concurrent(accessor, (7,)).await?;
        Ok::<u32, wasmtime::Error>(v)
    })
    .await??;
```

Output:

```
[host] tick(7) served asynchronously
[host] run(7) -> 108 in 21.656755ms
```

108 is the expected value (host returns `ms+100`, guest adds one) and **21.6 ms** is the
proof: the guest was suspended for exactly the host's 20 ms sleep and then resumed. A
blocking implementation would have printed the same result but the timing would not match a
real suspension, and the host could not have done anything else meanwhile.

### 5. The naming trap that cost the most time

`func_wrap_async` does **not** implement an `async func` import — despite the name. Wasmtime
says so precisely:

> this import is declared `async func` in WIT, but was satisfied with a sync-style host
> function (`func_new`/`func_wrap`, or `func_new_async`/`func_wrap_async` …); use
> `func_new_concurrent`/`func_wrap_concurrent` instead

So: async WIT imports → `func_wrap_concurrent`; async-lifted exports → `call_concurrent`
inside `store.run_concurrent`; and `func_wrap_async`/`call_async` are for *sync* WIT
functions whose host implementation is asynchronous (blocking host code that yields).

## What it would change for FreeOrbit

Right now every import is synchronous: the guest calls `executor.execute`, the host blocks,
the answer comes back. Nothing in the agent loop is *waiting* on anything the host cannot
answer immediately, so async buys no tokens, no turns and no accuracy.

It becomes worth it when one of these is true:

1. **One host, many sessions.** Async lets a single `orbitd` drive N stores while one
   session waits on a 24-minute command. Today the answer is "N processes", which is
   cheaper to reason about and needs no async at all.
2. **Streaming.** With `async func` plus `stream`, a command's output or a model's tokens
   could reach the guest while the operation is still running, instead of at the barrier:
   the guest could start reading a failing build before it finishes.
3. **Concurrent tool use.** The guest could run `cargo test` and `cargo clippy` at once and
   wait on both, matching what a person does.

The price: a wasmtime feature that is explicitly *incomplete*, tokio in the host, async
plumbing through the whole guest, and MoonBit's `async-core` runtime in every component.

## Recommendation

Stay synchronous for now; keep the async path as a measured option rather than a
speculation. The migration is additive — a WIT version with `async func` imports and an
`orbitd --async` runtime — and the experiment above says it will work when a concrete
feature needs it.

The **musl** check is done: the async host rebuilds for `x86_64-unknown-linux-musl`, links
statically, and reproduces both measurements (numbers in
[async-architecture.md](async-architecture.md)). One deployment detail: upstream's musl
`wasmtime` CLI is *dynamically* linked against musl + `libgcc_s`, so an image that runs it
needs `libgcc` installed. Alpine has it — the image smoke test prints
`freeorbit-kernel 0.7.0` from inside the container, so wasmtime does execute there — and the
Containerfile now asks for `libgcc` explicitly rather than relying on that.

Still to check: behaviour under the pooled-stack limits (wasmtime's own tests include a
`should_panic` case in debug builds for a re-entrancy edge).
