# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, a MoonBit WebAssembly
component, and a container as the only trust boundary.**

Freehand showed that for frontier models the best harness is the one that decides the
least. FreeOrbit turns that into an architecture: the agent loop, its memory policy and its
time budget live **inside a MoonBit component**; a small Rust host supplies the capabilities
a component cannot have (a process, a socket, the disk) and decides nothing about the task;
rootless Podman is the boundary that makes the whole thing safe to run.

## Architecture

```
[ host machine ]
  └── Podman rootless container (uid 1000, no daemon)      ← boundary 1: OS isolation
        │   namespaces / cgroups / filesystem / network
        │
        ├── orbitd (Rust, static musl, ~12 MB)            ← boundary 2: system host
        │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     only this layer holds: processes, disk, sockets, budget
        │     drives N sessions on one tokio runtime
        │
        └── orbit-agent.component.wasm (MoonBit, ~145 KB)   ← boundary 3: logic host
              one warm instance per session, the agent brain
              import  executor  (execute, execute-many: async)
                      memory    (read, write: sync)
                      llm       (complete: async)
                      config    (settings: sync)
                      meter     (usage: sync)
              export  run(task) -> result<string, string>   (async)
              ↑ the whole agent loop lives in this layer, async, so the host can
                suspend this session and drive others meanwhile
```

Each layer does only what the others cannot:

| layer | only job | does not |
|---|---|---|
| container | keep damage inside | reason, schedule, decide |
| `orbitd` | run commands, persist the transcript, make HTTP calls, meter spend, set ceilings | parse model text, choose strategy, choose what to remember |
| MoonBit component | loop, decide, remember, choose deadlines | spawn processes, open sockets, touch the disk |

Everything a component cannot do is a typed import; everything the model should decide is
inside the component. That is the whole design in one sentence.

### The meter

`meter.current()` reports what the run has really spent — input, output and cached tokens,
and micro-dollars — exactly as the provider reported it. The guest reads those numbers and
decides what to do; the host sets only a ceiling (`config.max-cost-micros`, from
`ORBIT_MAX_COST`) and refuses to buy another call once it is reached. Prices come from
`ORBIT_PRICE_IN` / `ORBIT_PRICE_OUT` / `ORBIT_PRICE_CACHED` (USD per 1M tokens), which makes
micro-dollars exactly `tokens × price`.

```bash
# a run that stops itself at half a millidollar of real, reported usage
ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60 ORBIT_MAX_COST=0.0005 \
  orbitd run "inspect this repository"
```

### Two runtimes, one philosophy

| | `orbit-agent` (Rust host) | `orbit-kernel` (shell driver) |
|---|---|---|
| who holds the loop | **the guest** | the driver |
| what the host injects | `executor`, `memory`, `llm`, `config`, `meter` | nothing (the component imports only WASI) |
| per-step cost | none: one warm instance | one process start |
| concurrency | many sessions in one process, no head-of-line blocking | one process per session |
| needs Rust | yes | no |
| what it carries | the agent | sessions, fleets, cost, `ship`/`adopt` |

The kernel runtime is not legacy: it is the **no-Rust deployment path**, and it is where
the session, fleet and cross-node commands live. Both runtimes keep sessions as plain
directories, so a run started under one can be picked up by the other.

## The contract

`kernel/wit-agent/world.wit` is the only contract that matters for the agent runtime:

```wit
world orbit-agent {
    import executor;   // execute(shell, timeout-s) -> result<exec-result, string>
                       // execute-many(list<command>) -> list<result<exec-result, string>>
    import memory;     // read() -> string / write(transcript) -> result<_, string>
    import llm;        // complete(messages) -> result<string, string>
    import config;     // settings { max-turns, context-limit, max-cost-micros }
    import meter;      // usage { input, output, cached tokens, cost-micros }
    export agent;      // run(task) -> result<string, string>
}
```

Four of those signatures are deliberate choices, not conveniences:

- **`executor(shell, timeout_s)` — not `(cmd, args)`.** Freehand's primitive is a shell
  line, and *time* is the lever the model must hold: a fixed cutoff turns one long wait into
  hundreds of polls (Freehand measured 334 polling calls at 10× the cost of an agent that
  set its own timeout). Argument-list execution would look safer and would take that lever
  away.
- **`execute-many` exists, and the model asks for it in its reply.** Independent commands
  run concurrently because the model batches them, not because a harness heuristic guessed
  which ones are independent. Measured: two 1 s commands in one batch take ~1.15 s.
- **`memory.read` / `memory.write` — not `append` / `truncate`.** The model rewrites its own
  context as a whole. An append-only API with a truncate helper smuggles the harness's
  opinion about memory into the interface.
- **`meter` reports numbers, never advice.** The host says "you have spent 540 micros",
  never "you should compact now".

The reference runtime exposes a smaller, pure world (`kernel/wit/world.wit`):

```wit
interface api {
  step: func(turn: u32, ctx-tokens: u32, ctx-limit: u32, reply: string) -> string;
  prompt: func() -> string;
  version: func() -> string;
}
world orbit-kernel { export api; }
```

It imports **nothing**, so stock `wasmtime run --invoke` drives it with no embedding:

```bash
$ orbit kernel step 1 100 1000 '{"action":"exec","shell":"ls -la","timeout_s":30}'
{"v":1,"action":"exec","shell":"ls -la","timeout_s":30}

$ orbit kernel step 3 1 10 'Sure, I will run ls.'
{"v":1,"action":"retry","reason":"not-json: the reply was not a JSON object; ..."}
```

### Where the types are, and where a string is

| boundary | state |
|---|---|
| host ↔ component (5 imports, 1 export) | **fully typed**, generated by wit-bindgen and checked by wasmtime |
| `turn`, `ctx_tokens`, `timeout_s`, budget, usage | **numbers**, not strings |
| the model's reply | a string — it is model output and cannot be typed in advance |
| the compiled action | a real enum inside the guest; for the shell runtime it crosses as JSON because the consumer is `sh` |
| the model's own `bash -lc` line | **is a shell line, by design** |

Type safety protects the harness boundary: model bytes are never spliced into the host's own
command, and the host never parses model text. It does not — and cannot — make the model's
own commands safe. Containment is the container's job.

## How a step flows

```
orbitd run "task A" "task B"          ← several tasks = several sessions
  ├─ one Store<HostState> + one component instance per session
  ├─ binds the five imports and calls the guest's run(task)   ← then does nothing else
  └─ both sessions run inside store.run_concurrent on one tokio runtime
        │
        ├─ memory.read() ──→ the guest's own transcript
        ├─ first run: system prompt (owned by the kernel) + the user's task
        └─ loop {
              llm.complete(messages)                      (async: suspends this session)
                 host: ureq/rustls → API; decode content; charge reported usage
              meter.current()
                 over the ceiling? → Err, the run ends
              protocol.step(turn, ctx_tokens, ctx_limit, reply)
                 compile the reply into one canonical action:
                   exec(shell, timeout_s) | exec(commands[]) | done | retry
                 validate: action whitelist, shell sizes, count ≤ 8, timeouts 1..86400
              exec, one command  → executor.execute(shell, timeout_s)      (async)
              exec, a batch      → executor.execute-many(commands)          (async)
                 host: bash -lc, per-command deadline, results in input order
              retry → the typed reason goes back as a `[harness]` message
              trim memory from the meter, by the guest's own policy
              memory.write(transcript)   host: atomic rename
           }
```

The host has no `for turn in …` loop. It calls `run` once per session and multiplexes the
sessions; the loop is `kernel/agent/agent.mbt`. While one session waits on a model call or a
long command, the others keep running — that is what the async imports buy.

## What the toolchain actually allows

Each of these was measured, not assumed (wasmtime 48.0.11, MoonBit 0.1.20261126,
wit-bindgen 0.64.0, wasm-tools 1.264.0). Full reasoning in
[ADR 0001](docs/adr/0001-kernel-boundary.md) and [ADR 0002](docs/adr/0002-rust-host.md).

| Question | Answer |
|---|---|
| Can MoonBit emit a component? | **Yes**: `wit-bindgen moonbit` + `wasm-tools component embed/new`. `wasmtime run --invoke 'add(10,20)'` → `30`. |
| Can stock `wasmtime` serve custom imports? | No. Only WASI; a custom import needs an embedded host — which is why `orbitd` exists. |
| Can the guest spawn a process or open a socket? | No. WASI has no `spawn`; preview1 under wasmtime has no usable `sock_open`. |
| `wasi:http` from the guest? | Reachable from a component in principle, but the outgoing handler is an `async` WIT function. |
| `async func` from MoonBit? | **Yes, and it is what this runtime uses.** `execute`, `complete` and `run` are `async func`; the host serves them with concurrent host functions and drives sessions on one tokio runtime. Measured in [docs/async-wasi.md](docs/async-wasi.md) and [docs/async-architecture.md](docs/async-architecture.md); it sits behind wasmtime's non-default, explicitly incomplete `component-model-async` feature. |

So `llm`, `executor` and `run` are **async**, and the rest (`memory`, `config`, `meter`) stay
synchronous because they never wait. The host runs sessions on one tokio runtime with
`func_wrap_concurrent`: a session parked on a 20-minute command does not hold a thread, and
`orbitd run "task A" "task B"` drives both in one process. Measured: two sessions that each
sleep 1.5 s finish in 1.66 s together, and the earlier fan-out experiment took two 1-second
commands from 2.02 s to 1.01 s.

## Quick start

Requirements: [MoonBit](https://www.moonbitlang.com/), `wasmtime` 48+, `wasm-tools`,
`wit-bindgen`, `jq`, `bash`; Rust with `musl-tools` only for the embedded runtime.

```bash
make check           # the fast loop: build both components + every offline check (~seconds)
make kernel          # compile + embed + component-new -> dist/orbit-*.component.wasm
make host            # build orbitd for local work (glibc, fast iteration)
make host-musl       # build the static musl binary that ships
make bindings        # regenerate kernel/gen + kernel/gen-agent after editing the WIT
make image           # Alpine image: musl wasmtime + static orbitd + both components
```

Run against a real model:

```bash
export ORBIT_API_KEY=sk-...
export ORBIT_MODEL=gpt-4o-mini
export ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60   # USD per 1M tokens, for the meter
make host-agent TASK="write a hello world in Go and run it" WORKDIR=$PWD
```

Replay a scripted model (how the tests drive everything, no key):

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
ORBIT_MOCK=/tmp/mock.txt ORBIT_AGENT_COMPONENT=$PWD/dist/orbit-agent.component.wasm \
  ./host/target/release/orbitd run "write a greeting"
```

The reference runtime, same task shape:

```bash
ORBIT_MOCK=/tmp/mock.txt ./driver/orbit run "write a greeting"
```

In a rootless container (both runtimes inside; the embedded one is the entrypoint):

```bash
make image
podman run --rm -it --userns=keep-id \
  -v "$PWD:/work:z" -e ORBIT_API_KEY -e ORBIT_MODEL \
  freeorbit:dev run "inspect this repository"

# the no-Rust reference runtime, same image (the entrypoint is orbitd, so override it):
podman run --rm -it --userns=keep-id -v "$PWD:/work:z" \
  -e ORBIT_API_KEY -e ORBIT_MODEL --entrypoint /usr/local/bin/orbit freeorbit:dev \
  run "inspect this repository"
```

The image is Alpine + musl `wasmtime` + a **statically linked** `orbitd` + both components;
it runs as UID 1000 and needs no daemon inside. `orbitd` has no libc, OpenSSL or `curl`
dependency: the model call is made by `ureq`/rustls inside the host.

## Development loop

Keep the loop local and cheap; CI is a gate, not a build farm.

```bash
make check        # both components + 44 shell + 26 host + 9 http checks + import audit
```

| what | when | cost |
|---|---|---|
| `make check` locally | every change | seconds |
| CI `test` + `host` | every push / PR | ~1–2 min with cache |
| CI `image` | `workflow_dispatch` or a `v*` tag only | minutes (musl build + container) |
| `make image` locally | when the container itself changed | minutes |

The image job is deliberately off the per-push path: it compiles the musl target and builds
a container, which is not worth paying for on every push while features are moving. Trigger
it with `gh workflow run ci.yml --ref main` (or push a tag) when packaging matters.

## Sessions and moving them between nodes

A session is a plain directory, so a run can be moved and continued elsewhere:

```bash
orbit ship night-1 night-1.tar.gz     # on node A
orbit adopt night-1.tar.gz            # on node B
orbit run --session night-1 "continue"
```

```
.orbit/sessions/<id>/transcript.json      the messages sent to the model
.orbit/sessions/<id>/meta.json            turns, tokens, cost, status, summary
.orbit/sessions/<id>/log/outputs/tNNN.txt full tool output per turn
.orbit/sessions/<id>/log/result.json      final summary
```

What travels is **session state**; the project tree is the volume you mount into both nodes.
`orbitd` keeps the same layout under `ORBIT_SESSION`, so the two runtimes are interchangeable
for a hand-off. There is no scheduler or service discovery — that is stated plainly rather
than implied.

## Commands

```
orbitd run <task> [<task>...]                         agent runtime; each task is a session
orbitd smoke                                          load the pure kernel in-process
orbitd version

orbit run [--session <id>] [--task-file <f>] <task>   run or resume a session
orbit sessions                                        list sessions
orbit show <id>                                       a session's record and result
orbit ship <id> [file]                                bundle a session for another node
orbit adopt <file>                                    unpack a bundle into this node
orbit fleet --tasks <dir> [--parallel N]              one session per *.task file
orbit kernel <prompt|version|step>                    talk to the kernel component directly
orbit prompt | version | doctor
```

Environment: `ORBIT_MODEL`, `ORBIT_API_BASE`, `ORBIT_API_KEY`, `ORBIT_KERNEL`,
`ORBIT_AGENT_COMPONENT`, `ORBIT_WASMTIME`, `ORBIT_HOME`, `ORBIT_SESSION`, `ORBIT_WORKDIR`,
`ORBIT_CTX_LIMIT`, `ORBIT_MAX_TURNS`, `ORBIT_PRICE_IN`, `ORBIT_PRICE_OUT`,
`ORBIT_PRICE_CACHED`, `ORBIT_MAX_COST`, `ORBIT_BUDGET_FILE`, `ORBIT_MOCK`,
`ORBIT_MOCK_USAGE`, `ORBIT_JSON`.

## Layout

```
kernel/wit-agent/world.wit        the agent contract (imports + run)
kernel/wit/world.wit              the pure kernel contract (step / prompt / version)
kernel/agent/agent.mbt            the agent loop, in the guest (async)
kernel/src/protocol.mbt           typed action compilation and validation
kernel/src/prompt.mbt             everything the model sees, ~180 words
kernel/gen-agent/, kernel/gen/    wit-bindgen output (committed; make bindings regenerates)
host/src/agent_host.rs            the five imports: process, batch process, disk, HTTP, meter
host/src/kernel_host.rs           embedding smoke test for the pure kernel
driver/orbit                      the reference runtime (POSIX sh)
container/Containerfile           alpine + musl wasmtime + static orbitd + components
scripts/check_imports.sh          fails if a component imports anything non-WASI
tests/                            79 offline checks + the local mock OpenAI endpoint
docs/adr/                         the measurements and the decisions behind them
docs/async-wasi.md                async WIT: what works, measured
docs/async-architecture.md        what async changes, with measurements and stages
```

## Verification

```bash
make check   # 79 checks, no network, no model, no container
```

- **44 shell-runtime checks**: component ABI and import audit, action validation and
  clamping, batch validation (empty, oversized, missing shell, timeout clamping), typed
  rejections, budget stop, session resume, fleet parallelism, `ship`/`adopt`.
- **26 embedded-runtime checks** (async host): the guest loop really runs commands, its
  output reaches the transcript the guest keeps, a prose reply is rejected inside the loop and
  the loop continues, the meter charges reported usage, a turn-budget stop is a typed failure,
  a batch of two 1 s commands finishes in ~1.15 s with both results in one turn, and two
  sessions in one process overlap (two 1.5 s sessions in ~1.7 s).
- **9 transport checks**: the host talks real HTTP to a local OpenAI-compatible endpoint —
  two calls, the second carrying the first turn's tool result, usage driving the budget stop,
  a 429 surfacing as a typed failure.

CI runs the same scripts, plus a container job that builds the Alpine image and smoke-tests
both runtimes inside it — on demand and on tags only.

**Not verified yet**: a real model endpoint (every check scripts its replies or uses the local
mock), a real workload inside the container, and process-tree cleanup when a command outlives
its deadline — the deadline kills the child it spawned, not the child's whole process group
(roadmap item 1).

## Honest limitations

- **The model's `bash -lc` line is a shell line by design.** Type safety protects the harness
  boundary; containment is the container's job — rootless Podman, a scoped key, no host mount.
  Never run FreeOrbit on a host you would not let the model damage.
- **The async ABI is a non-default, explicitly incomplete wasmtime feature.** It is what
  this runtime is built on now, so that risk is carried: `component-model-async` can change
  under us, and a handful of edge cases are marked `should_panic` in wasmtime's own tests.
- **One process per fleet, not per task by default.** `orbitd run` with one task keeps the
  single-session shape; pass several tasks (or launch several `orbitd`s) for a fleet.
- **`orbitd` is ~12 MB of Rust** (static musl), and the agent component is ~145 KB because
  it ships MoonBit's async runtime. The host is the price of embedding wasmtime; the async
  runtime is the price of concurrency.
- **Budget accounting** uses provider-reported usage for `orbitd` and `bytes/4` estimates in
  the shell runtime. Treat it as a guard rail, not billing.

## Roadmap

1. **Process-group deadlines**: run each command in its own session (`setsid`) and kill the
   whole group on timeout, so a command that spawns children cannot leave them behind.
2. **A real-model smoke test**: one scripted task against a real endpoint, kept out of
   default CI, as the end-to-end proof the mock cannot give.
3. **Streaming observations** (Stage C in
   [docs/async-architecture.md](docs/async-architecture.md)): command output reaching the
   guest while it runs, so a failing build is visible before it finishes. Last, because
   wasmtime's stream support is the least complete part of the async ABI.
4. **Fleet placement**: N containers per host, per-session directories, one budget across
   nodes, health and restart. Not started, and not implied by what exists.
