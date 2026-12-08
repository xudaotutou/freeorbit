# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, a MoonBit kernel, stock
Wasmtime, and a container as the only trust boundary.**

Freehand showed that for frontier models the best harness is the one that decides the
least. FreeOrbit asks what that looks like when the harness has to run on many cheap VPS
nodes: a ~90 KB `.wasm` that decides nothing about the task, a POSIX shell that owns the
loop, and rootless Podman around both.

```
[ VPS host ]
  └── Podman container, rootless           ← boundary: namespaces, cgroups, filesystem, network
        │
        ├── driver: orbit (POSIX sh)       ← the loop, the transcript, the meter, model HTTP, exec
        │
        └── wasmtime run orbit-kernel.wasm <mode> [request-json]
              │
              └── kernel (MoonBit → core wasm)
                    imports: wasi_snapshot_preview1 only
                    argv in ──► typed action out
```

## What the kernel does, and what it deliberately cannot

One invocation per step. The kernel receives the model's reply and the context meter, and
compiles them into one canonical action:

| in (argv) | out (stdout) |
|---|---|
| `{"ctx_tokens":950,"ctx_limit":1000,"reply":"{\"action\":\"exec\",\"shell\":\"ls -la\",\"timeout_s\":30}"}` | `{"v":1,"action":"exec","shell":"ls -la","timeout_s":30,"memory":{"keep":12}}` |

It validates everything and rejects with a typed reason the loop feeds back to the model:

```json
{"v":1,"action":"retry","reason":"unknown-action: action must be exec or done, got: rm -rf /"}
```

So the type-safety boundary is real: model text is parsed and checked in MoonBit, and the
driver only ever executes a canonical action. Model bytes are never spliced into the
driver's own shell.

## The four things that changed from the first design

The original sketch had a Rust + Wasmtime host implementing `local:runtime/executor` and
`local:runtime/memory` as custom imports, with a MoonBit *component* calling `wasi:http`
and `async func` across the boundary. Each of those assumptions was measured on the real
toolchain (wasmtime 48.0.11, MoonBit 0.1.20261126) and three of them do not hold:

| Sketch | Measured |
|---|---|
| Rust host adds custom imports | The `wasmtime` CLI cannot define custom imports (`unknown import: orbit:host::exec`). Without Rust, the guest gets **standard WASI only**. |
| MoonBit → component → `wasi:http` | MoonBit emits **core wasm/preview1** only: no component target, no `wit-bindgen`, no `moonc` component output. `wasi:http` is component-only, so it is unreachable. |
| `async func` across the boundary | MoonBit `async`/`http` on wasm need **105 `moonbitlang/async` host imports**; `env`/`fs` need `__moonbit_fs_unstable`. Stock wasmtime serves neither. WIT `async func` is component-model anyway. |
| Guest executes commands / opens sockets | Preview1 under wasmtime has no `sock_open`, and WASI has no `spawn`. A guest **cannot** fork a process or open a socket. |

What survived, and is now the design: a MoonBit guest can read `argv` through raw
`args_get`/`args_sizes_get` (declared with `extern "wasm"`; `FixedArray[Byte]` under
`#borrow` gives the compiler a pointer) and write through `fd_write`. That is enough for
a typed step compiler, and it runs on stock `wasmtime`.

Full reasoning, alternatives and consequences: [ADR 0001](docs/adr/0001-wasi-only-kernel.md).

## Quick start

Requirements: [MoonBit](https://www.moonbitlang.com/), `wasmtime` 48+, `jq`, `bash`.
`wasm-tools` is optional (import audit).

```bash
make kernel          # build dist/orbit-kernel.wasm  (~90 KB)
make test            # 21 offline checks, no network, no model API
make check-imports   # assert the kernel imports standard WASI only
```

Run the harness against a real model:

```bash
export ORBIT_API_KEY=sk-...
export ORBIT_MODEL=gpt-4o-mini
./driver/orbit run "write a hello world in Go and run it"
```

Or replay a scripted model, which is how the tests drive the loop:

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
ORBIT_MOCK=/tmp/mock.txt ./driver/orbit run "write a greeting"
```

In a rootless container:

```bash
make image
podman run --rm -it --userns=keep-id \
  -v "$PWD:/work:z" -e ORBIT_API_KEY -e ORBIT_MODEL \
  freeorbit:dev run "inspect this repository"
```

## How a step flows

1. `orbit` appends the tool result and a status line to `transcript.json`.
2. It POSTs the transcript to the model (`curl`, OpenAI-compatible chat completions).
3. The model replies with one JSON envelope.
4. `orbit` calls `wasmtime run orbit-kernel.wasm step '<request>'`.
5. The kernel parses, validates and clamps; it may also advise a memory trim from the meter.
6. `orbit` executes the canonical action with `bash -lc` under `timeout`, or stops on `done`.
7. Rejected steps are appended back as a typed `[harness]` note and the loop continues.

Session layout (`.orbit/`):

```
transcript.json        the messages sent to the model (the only state that matters)
log/outputs/tNNN.txt   full tool output, per turn
log/result.json        turns and final summary
```

## Commands

```
orbit run <task>   run an agent loop in the current directory
orbit prompt       print the model-facing system prompt (from the kernel)
orbit version      versions of the driver and the kernel
orbit doctor       check the runtime this machine provides
```

Environment: `ORBIT_MODEL`, `ORBIT_API_BASE`, `ORBIT_API_KEY`, `ORBIT_KERNEL`,
`ORBIT_WASMTIME`, `ORBIT_HOME`, `ORBIT_CTX_LIMIT`, `ORBIT_MAX_TURNS`, `ORBIT_MOCK`.

## Layout

```
kernel/                     MoonBit kernel: wasi.mbt, prompt.mbt, protocol.mbt, main.mbt
driver/orbit                the harness loop (POSIX sh, no dependencies beyond curl/jq/bash)
container/Containerfile     alpine + pinned wasmtime + kernel, non-root
scripts/check_imports.sh    fails if the kernel ever imports anything but WASI
tests/run_tests.sh          offline suite: kernel unit checks + scripted end-to-end loops
docs/adr/                   architecture decisions and the measurements behind them
```

## Honest limitations

- **One process per step.** WASI has no long-lived reactor we can drive without a custom
  host, so each step pays a few ms of `wasmtime` startup. Model latency dominates, but
  this is not an in-process reactor.
- **`ARG_MAX` bounds the input.** The driver sends the model reply plus a meter, not the
  whole transcript; the transcript stays on disk and is windowed by the loop.
- **The model's `bash -lc` line is a shell line by design.** Type safety protects the
  harness boundary. Containment is the container's job — rootless Podman, no host mount,
  a scoped key. Never run FreeOrbit on a host you would not let the model damage.
- **The kernel imports no sockets**, so the model endpoint is reached by the driver, not
  by the guest. A true `wasi:http` kernel waits on MoonBit gaining component output.
- **Not yet multi-VPS.** The design is placed for it (stateless kernel, per-session
  directory, no daemon), but scheduling and fleet management are not written.

## Roadmap

1. Session store behind `transcript.json` so a run can resume on another node.
2. A fleet mode: N rootless containers per host, one shared model budget, per-session dirs.
3. Component-model kernel when MoonBit can emit one: `wasi:http` for the model call and
   real `stream`/`future` for in-flight commands, keeping the same typed action contract.
4. Tool allowlist policies at the driver boundary (resource limits, network egress).
