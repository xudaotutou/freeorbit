# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, a MoonBit WebAssembly
component, and containers as the trust boundary.**

| | |
|---|---|
| version | `0.8.0` (tag `v0.8.0`); `main` carries later task-lifecycle fixes |
| checks | **231** offline — no key, no network, no container (`make check`, ~1 min) |
| CI | green on `main`; the image job runs on tags |
| image | 25.8 MB (Alpine + two static binaries + a 195 KB component) |
| licence | Apache-2.0 |

## What it is

Freehand showed that for frontier models the best harness is the one that decides the least.
FreeOrbit turns that into an architecture:

- the agent loop, its memory policy and its time budget live **inside a MoonBit component**;
- a small Rust host supplies only what a component cannot have — a process, a disk, a socket —
  and decides nothing about the task;
- the model's commands are ordinary `bash -lc` in a hardened rootless container;
- the provider key lives in a gateway sidecar, outside what those commands can read.

There is one runtime. `orbitd` runs exactly one session per process — several tasks are
several processes (or containers), never a built-in scheduler. Parallelism *inside* a task is
the model's business, and the runtime gives it a primitive for that.

What it refuses on purpose: a scheduler, per-command policy or approval, fixed command
timeouts, a compactor that edits the model's memory, and a plugin API for the loop.

## Architecture

```
[ host machine ]
  └── rootless, hardened containers                                    ← boundary 1: OS
        │
        ├── agent container ──────────────────────────────────────────────────────────
        │     ├── orbitd  (Rust, static musl, 12.8 MB)                 ← boundary 2: system host
        │     │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     │     one session per process; several sessions are several containers
        │     └── orbit-agent.component.wasm  (MoonBit, 195 KB)        ← boundary 3: logic host
        │         the loop, its memory policy and its time budget
        │         imports 7 typed capabilities, exports run/prompt/version
        │
        └── gateway container, sharing only the agent's netns          ← boundary 4: credential
            orbit-llm-gateway (Rust, static musl, 1.9 MB)
            holds the provider key, forwards model calls, runs no commands
```

| layer | only job | does not |
|---|---|---|
| container | keep damage inside | reason, schedule, decide |
| `orbitd` | run commands, persist the transcript, call the model, meter spend | parse model text, choose strategy, hold the credential |
| MoonBit component | loop, decide, remember, choose deadlines, fan out | spawn processes, open sockets, touch the disk |
| gateway | hold the key, add the auth header, forward one request | run a command, read a file, retry |

The full contract — all seven imports, what a turn's flow looks like, and what the toolchain
actually allows — is in **[docs/architecture.md](docs/architecture.md)**.

## Quick start

Requirements: [MoonBit](https://www.moonbitlang.com/), `wasm-tools`, `wit-bindgen`, `jq`,
`bash`; Rust with `musl-tools` for the static build; podman for the container path.

### 1. Build and verify (~1 minute, no network)

```bash
make check
```

### 2. Run one task against a real model

```bash
export ORBIT_API_KEY=sk-...
export ORBIT_MODEL=gpt-4o-mini
export ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60   # USD per 1M tokens, for the meter
make host-agent TASK="write a hello world in Go and run it" WORKDIR=$PWD
```

### 3. Replay a scripted model (no key — this is how the tests drive everything)

After `make host`:

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
ORBIT_MOCK=/tmp/mock.txt ORBIT_AGENT_COMPONENT=$PWD/dist/orbit-agent.component.wasm \
  ./host/target/release/orbitd run "write a greeting"
```

### 4. Run it in a hardened container, with the key outside the sandbox

```bash
make image
ORBIT_API_KEY=... ./container/run.sh "inspect this repository"
# WORKDIR=/srv/project SESSION=nightly ORBIT_MODEL=... ./container/run.sh "..."
```

### 5. Watch or steer a running session

```bash
make tui && ./tui/target/release/orbitd-tui    # sessions, transcript, one-line messages
```

`orbitd doctor` says where the credential lives, which process reaping mode is active and
which component is loaded; `orbitd sessions` lists what a machine has run.

## What's implemented

- **Async WIT imports** — `execute`, `execute-many`, `execute-until`, `tasks`, `complete` are
  `async func` served by one tokio runtime (two 1 s commands: 2.02 s → 1.01 s).
- **Process ownership** — every command runs in its own process group, the deadline kills the
  group, and the host is a child subreaper that sweeps `setsid` escapees.
- **One task lifecycle** — background commands and sub-agents share spawn/poll/wait/cancel;
  a task's outcome is recorded on disk and survives a restart.
- **A provider layer that is not a framework** — OpenAI and Anthropic shapes, retries that
  honour `Retry-After`, typed error codes, context-window discovery.
- **The credential gateway** — the key is not in the sandbox the model's commands run in.
- **Sessions as data** — the transcript is the model's memory (it may rewrite it), `meta.json`,
  one owner per session via `flock`, `ship`/`adopt` between nodes with per-file hashes.
- **Measurement** — 231 offline checks, 4 TUI checks, 3 Rust concurrency tests, and a
  benchmark suite that measures the harness rather than the model.

## Documentation

| doc | what it covers |
|---|---|
| [Architecture and contract](docs/architecture.md) | the four boundaries, all seven imports, a turn's flow, the meter, the toolchain's limits |
| [Operations](docs/operations.md) | running, steering, sessions and moving them, the credential gateway, every command |
| [Development](docs/development.md) | build targets, repository layout, what CI costs |
| [Verification](docs/verification.md) | exactly what the 231 checks cover |
| [Benchmarks](docs/benchmarks.md) | the polling tax, and four harnesses on one model |
| [Honest limitations](docs/limitations.md) | what is not solved, and the measurement that shows it |
| [Roadmap](docs/roadmap.md) | what is next, and what is deliberately not |
| [ADRs](docs/adr/) | the decisions and numbers behind them: kernel boundary, Rust host, credential gateway, execution boundary |

## Licence

Apache-2.0. The component embeds MoonBit's async runtime; the host embeds wasmtime.
