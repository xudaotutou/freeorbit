# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, a MoonBit WebAssembly
component, stock Wasmtime, and a container as the only trust boundary.**

Freehand showed that for frontier models the best harness is the one that decides the
least. FreeOrbit asks what that looks like on many cheap VPS nodes: an ~88 KB component
that decides nothing about the task, a POSIX shell that owns the loop, and rootless Podman
around both. No Rust toolchain to deploy, no daemon, no custom host.

```
[ VPS host ]
  └── Podman container, rootless          ← boundary: namespaces, cgroups, fs, network
        │
        ├── runtime A: orbitd (Rust, embedded wasmtime)   ← the agent runtime
        │     └── orbit-agent.component.wasm in-process   (one warm instance, typed calls)
        │           import executor / memory / llm / config / meter
        │           export agent.run(task) -> result<string, string>
        │           ← the guest owns the whole loop
        │
        └── runtime B: orbit (POSIX sh)                   ← reference path, no Rust at all
              └── wasmtime run --invoke ...
                    orbit-kernel.component.wasm           (pure api: step / prompt / version)
```

Two components, two runtimes, one philosophy:

| | `orbit-agent` (Rust host) | `orbit-kernel` (shell driver) |
|---|---|---|
| who holds the loop | **the guest** | the driver |
| what the host injects | `executor`, `memory`, `llm`, `config`, `meter` | nothing (the component imports only WASI) |
| per-step cost | none: one warm instance | one process start |
| needs Rust | yes | no |

The agent runtime is the architecture the design asked for: the MoonBit component loops,
calls the model, runs commands and rewrites its own memory; the Rust host only makes those
capabilities possible and decides nothing about the task.

**The meter is part of that contract.** `meter.current()` returns what the run has really
spent — input, output and cached tokens, and micro-dollars — as the provider reported it.
The guest reads it and decides what to do; the host sets only a ceiling
(`config.max-cost-micros`, from `ORBIT_MAX_COST`) and refuses to buy more when it is
reached. Prices come from `ORBIT_PRICE_IN` / `ORBIT_PRICE_OUT` / `ORBIT_PRICE_CACHED`
(USD per 1M tokens), which makes micro-dollars exactly `tokens × price`.

```bash
# a run that stops itself at half a millidollar of real, reported usage
ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60 ORBIT_MAX_COST=0.0005 \
  orbitd run "inspect this repository"
```

## The typed boundary

The kernel is a real WebAssembly *component* with a WIT interface, so the host/kernel
contract is checked by the tools rather than by convention:

```wit
interface api {
  step: func(turn: u32, ctx-tokens: u32, ctx-limit: u32, reply: string) -> string;
  prompt: func() -> string;
  version: func() -> string;
}
world orbit-kernel { export api; }
```

`turn` and the meter numbers are typed; the model's reply is a string because it is model
output; the canonical action comes back as JSON so the driver can act on it without
trusting the reply it came from:

```
$ orbit kernel step 1 100 1000 '{"action":"exec","shell":"ls -la","timeout_s":30}'
{"v":1,"action":"exec","shell":"ls -la","timeout_s":30}

$ orbit kernel step 3 1 10 'Sure, I will run ls.'
{"v":1,"action":"retry","reason":"not-json: the reply was not a JSON object; ..."}
```

The kernel validates and clamps everything: action in `exec|done`, shell length, timeout
in `1..86400`, summary length. Every rejection is a typed reason the loop feeds back to the
model — never a driver guess. It also reads the meter and advises a context trim
(`memory.keep`) as the context fills.

The component imports **nothing**, so stock `wasmtime` runs it with no custom host:

```bash
$ make check-imports
kernel is a component with no imports (pure), interface: freeorbit:kernel/api@0.1.0
```

## What the toolchain actually allows

Each of these was measured, not assumed (wasmtime 48.0.11, MoonBit 0.1.20261126,
wit-bindgen 0.64.0, wasm-tools 1.264.0). Full reasoning in
[ADR 0001](docs/adr/0001-kernel-boundary.md):

| Question | Answer |
|---|---|
| Can MoonBit emit a component? | **Yes**: `wit-bindgen moonbit` + `wasm-tools component embed/new`. `wasmtime run --invoke 'add(10,20)'` → `30`. |
| Can stock `wasmtime` serve custom imports? | No. Only WASI; a custom `local:runtime/*` import needs an embedded host. |
| `wasi:http` from the guest? | From a component, yes in principle — but then the model call would move into a guest that still cannot execute anything. Not this version. |
| Can the guest spawn a process or open a socket? | No. WASI has no `spawn`; privileged effects stay host-side. |
| `async func` from MoonBit? | Not through MoonBit's own `async`, which needs 105 `moonbitlang/async` host imports on wasm. |

So the split is: **the kernel decides, the host does privileged things.** A Rust host with
`local:runtime` imports and an in-guest `wasi:http` call is the planned next step
(ADR 0002), and it changes the host, not the contract.

## Quick start

Requirements: [MoonBit](https://www.moonbitlang.com/), `wasmtime` 48+, `wasm-tools`,
`wit-bindgen`, `jq`, `bash`.

```bash
make check           # the fast loop: build both components + every offline check (~seconds)
make kernel          # compile + embed + component-new -> dist/orbit-*.component.wasm
make bindings        # regenerate kernel/gen + kernel/world after editing the WIT
make test            # 39 checks: component ABI, validation, loops, budget, resume, fleet, ship
make check-imports   # assert the components import nothing non-WASI
make host            # build orbitd for local work (glibc, fast iteration)
make host-musl       # build the static musl binary that ships (needs musl-gcc)
make host-run        # load the pure kernel in-process and call it
make host-test       # the agent runtime's offline suite: the guest owns the loop
make host-agent TASK="write a hello world" WORKDIR=$PWD   # run one task (WORKDIR = where commands run)
make image           # rootless container image
```

Run against a real model:

```bash
export ORBIT_API_KEY=sk-...
export ORBIT_MODEL=gpt-4o-mini
export ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60   # USD per 1M tokens, for the meter
./driver/orbit run "write a hello world in Go and run it"
```

Replay a scripted model (how the tests drive the loop):

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
ORBIT_MOCK=/tmp/mock.txt ./driver/orbit run "write a greeting"
```

Sessions, budget and fleet:

```bash
./driver/orbit sessions                       # every session under .orbit/sessions
./driver/orbit show <id>                      # record, spend, result
./driver/orbit run --session night-1 "..."    # resume that session (cross-node safe: it is a directory)
ORBIT_MAX_COST=2.00 ./driver/orbit run "..."  # stop the session at $2
ORBIT_MAX_COST=50 ./driver/orbit fleet --tasks ./tasks --parallel 4   # many agents, one budget
```

In a rootless container (both runtimes are inside; the embedded one is the entrypoint):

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
make check        # both components + 39 shell + 19 host + 9 http checks + import audit
```

| what | when | cost |
|---|---|---|
| `make check` locally | every change | seconds |
| CI `test` + `host` | every push / PR | ~1–2 min with cache |
| CI `image` | `workflow_dispatch` or a `v*` tag only | minutes (musl build + container) |
| `make image` locally | when the container itself changed | minutes |

The image job is deliberately manual: it compiles the musl toolchain target and builds a
container, which is not worth paying for on every push while the features are still moving.
Run it with `gh workflow run ci.yml --ref main` (or push a tag) when packaging matters.

## How a step flows

1. `orbit` appends the tool result and a status line to the session transcript.
2. It POSTs the transcript to the model (`curl`, OpenAI-compatible chat completions) and
   records real usage when the endpoint reports it, otherwise an estimate.
3. The model replies with one JSON envelope.
4. `orbit` calls the component: `wasmtime run --invoke 'step(turn, ctx, limit, "<reply>")'`.
5. The kernel parses, validates, clamps and returns the canonical action (plus a memory
   hint from the meter).
6. `orbit` executes it with `bash -lc` under `timeout`, or stops on `done`.
7. Rejections are appended back as a typed `[harness]` note and the loop continues.
8. Spend is charged to the session and to the fleet's shared budget file.

Session layout (`.orbit/`):

```
sessions/<id>/transcript.json      the messages sent to the model
sessions/<id>/meta.json            turns, tokens, cost, status, summary
sessions/<id>/log/outputs/tNNN.txt full tool output per turn
sessions/<id>/log/result.json      final summary
```

The session is a plain directory, so a run can be moved between nodes and continue there:

```bash
# on node A: stop where you like, then ship the session state
orbit ship night-1 night-1.tar.gz

# on node B: adopt it and keep going, with the same transcript and spend
orbit adopt night-1.tar.gz
orbit run --session night-1 "continue"
```

What travels is **session state** (transcript, meta, tool logs); the project tree is the
volume you mount into both nodes, and the shell runtime's `--budget-file` / the driver's
shared spend file is how a fleet keeps one budget across them. The embedded runtime
(`orbitd`) keeps the same layout under `ORBIT_SESSION`, so the two are interchangeable for
a hand-off.

That is the current multi-VPS story in whole: no scheduler, no service discovery — a
directory and a bundle. Placement is on the roadmap.

## Commands

```
orbit run [--session <id>] [--task-file <f>] <task>   run or resume a session
orbit sessions                                        list sessions
orbit show <id>                                       a session's record and result
orbit ship <id> [file]                                bundle a session for another node
orbit adopt <file>                                    unpack a bundle into this node
orbit fleet --tasks <dir> [--parallel N]              one session per *.task file
orbit kernel <prompt|version|step>                    talk to the component directly
orbit prompt | version | doctor
```

Environment: `ORBIT_MODEL`, `ORBIT_API_BASE`, `ORBIT_API_KEY`, `ORBIT_KERNEL`,
`ORBIT_WASMTIME`, `ORBIT_HOME`, `ORBIT_CTX_LIMIT`, `ORBIT_MAX_TURNS`, `ORBIT_PRICE_IN`,
`ORBIT_PRICE_OUT`, `ORBIT_PRICE_CACHED`, `ORBIT_MAX_COST`, `ORBIT_BUDGET_FILE`,
`ORBIT_MOCK`, `ORBIT_MOCK_USAGE`, `ORBIT_JSON`.

## Layout

```
kernel/wit/world.wit              the typed contract
kernel/src/                       agent logic: protocol.mbt, prompt.mbt (plain MoonBit library)
kernel/gen/, kernel/world/        generated by wit-bindgen (committed; regenerate with make bindings)
driver/orbit                      the harness loop (POSIX sh; needs only curl, jq, bash)
container/Containerfile           alpine + musl wasmtime + static orbitd + both components
scripts/check_imports.sh          fails if the component imports anything non-WASI
tests/run_tests.sh                34 offline checks (shell runtime)
tests/host_tests.sh               offline checks for the embedded runtime (guest loop, meter)
tests/http_tests.sh               the real transport: ureq, HTTP, usage, 429, budget
tests/mock_llm.py                 a local OpenAI-compatible endpoint for those tests
docs/adr/                         the measurements and decisions
```

## Honest limitations

- **One process per step.** WASI has no reactor we can drive without embedding, so each
  step pays a few ms of `wasmtime` startup. Model latency dominates, but this is not an
  in-process reactor; an embedded Rust host is the fix.
- **The model's `bash -lc` line is a shell line by design.** Type safety protects the
  harness boundary — the driver never splices model bytes into its own shell. Containment
  is the container's job: rootless Podman, a scoped key, no host mount.
- **Wave-encoding is not JSON.** `--invoke` values are WAT-escaped; the driver decodes
  them before `jq`. An embedded host would take the typed record instead.
- **`fleet` is deliberately small**: `xargs -P` over a task directory with one shared
  spend file. No scheduler, no retries, no node placement yet.
- **Budget accounting** uses provider usage when reported, otherwise `bytes/4`. Treat it
  as a guard rail, not billing.

## Roadmap

1. **Embedded Rust host (ADR 0002)**: `local:runtime/executor` and `local:runtime/memory`
   as real imports, `wasi:http` for the model call, a long-lived component instead of one
   process per step. The WIT contract gains typed actions; the driver disappears.
2. **Portable session store** so a run resumes on another node without copying directories.
3. **Fleet placement**: N containers per host, per-session directories, one budget across
   nodes; health and restart.
4. **Async kernel** once MoonBit's component output supports `async func`, so a long
   command does not block the step.
