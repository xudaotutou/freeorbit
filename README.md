# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, one loop as a MoonBit
WebAssembly component, a harness the model picks per subtask, and a boundary stack that
starts before the container.**

| | |
|---|---|
| version | `0.16.0` on `main` (next tag `v0.16.0`): the harness set — one loop in one library, two policy components, a tree-wide budget, and the model choosing the harness when it delegates |
| checks | **810** offline shell checks and **215** Rust tests — no key, no network, no container (`make check`, ~1 min) |
| CI | green on `main`; the image job runs on tags |
| image | rebuilt on a tag; the source ships two components over one loop (200 KB and 201 KB) |
| licence | Apache-2.0 |

## What it is

Freehand showed that for frontier models the best harness is the one that decides the least.
FreeOrbit turns that into an architecture:

- the agent loop, its memory policy and its time budget live **inside a MoonBit component**;
- the loop exists **once**, as a library (`kernel/loop/`); a **harness** is a thin component that
  gives it a policy, and which harness approaches a subtask is the **model's** decision at
  delegation time — the runtime fixes only the boundary it may choose within;
- a small Rust host supplies only what a component cannot have — a process, a disk, a socket —
  and decides nothing about the task, including which loop runs;
- the model's commands are ordinary `bash -lc` in a hardened rootless container;
- the provider key lives in a gateway sidecar, outside what those commands can read.

There is one runtime. `orbitd` runs exactly one session per process — several tasks are
several processes (or containers), never a built-in scheduler. Parallelism *inside* a task is
the model's business, and the runtime gives it a primitive for that: a task handle, a tree-wide
budget, and a named loop to delegate to.

What it refuses on purpose: a scheduler, per-command policy or approval, fixed command
timeouts, a compactor that edits the model's memory, and a plugin API or marketplace for loops
(the harness set is a launch-time list of files the operator names, not a distribution system).
Approval is not in the loop: the gate for dangerous actions belongs in the environment
(no credential, no route, a workspace nobody minds losing), not in the harness.

## Architecture

```
[ host machine ]
  └── rootless, hardened containers                                    ← boundary 1: OS
        │
        ├── agent container ──────────────────────────────────────────────────────────
        │     │   image: freeorbit:dev, or freeorbit:toolbox for a session that needs jj
        │     ├── orbitd  (Rust, static musl, 13.0 MB)                 ← boundary 2: system host
        │     │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     │     one session per process; several sessions are several containers
        │     │     each command runs in its own user+PID namespace (ADR 0004)
        │     ├── orbit-agent.component.wasm       (MoonBit, 200 KB)   ← boundary 3: logic host
        │     │     the `minimal` harness: the loop with no extra policy
        │     │     imports 7 typed capabilities, exports run/prompt/version
        │     └── orbit-harness-plan.component.wasm (MoonBit, 201 KB)
        │           the `plan` harness: the same loop, a different policy
        │
        └── gateway container, sharing only the agent's netns          ← boundary 4: credential
            orbit-llm-gateway (MoonBit, native, static, 2.7 MB)
            holds the provider key, forwards model calls, runs no commands
```

| layer | only job | does not |
|---|---|---|
| container | keep damage inside | reason, schedule, decide |
| `orbitd` | run commands, persist the transcript, call the model, meter spend | parse model text, choose strategy, hold the credential |
| MoonBit component | loop, decide, remember, choose deadlines, fan out, choose the next subtask's harness | spawn processes, open sockets, touch the disk |
| gateway | hold the key, add the auth header, forward one request | run a command, read a file, retry |
| the model's command | run, observe its own namespace, die with its process group | see `orbitd`, signal it, outlive its namespace |

The full contract — all seven imports, what a turn's flow looks like, and what the toolchain
actually allows — is in **[docs/architecture.md](docs/architecture.md)**.

## Harnesses: the model picks the loop

Freehand's finding is that a preset fixed *before* the model sees the task is a crutch for a
weak model and a cage for a strong one. This runtime answers that one level up: the operator
names a **set** of loops, and the model chooses one when it delegates.

```bash
# two loops available to this run; the run's own component is `minimal` by default
export ORBIT_HARNESSES="plan=$PWD/dist/orbit-harness-plan.component.wasm"
```

```json
{"action":"task","op":"spawn","kind":"agent","harness":"plan",
 "spec":"split the migration into ordered steps, then do step one"}
```

- **Every delegation names a harness.** A missing or unknown name is a refused turn that lists
  the set; a `shell` task may not name one. There is no silent default for an agent task.
- **The choice cannot buy a capability.** Each harness is loaded with the same linker and has
  the same seven imports, no WASI. The tree budget, the credential boundary and the ledger are
  runtime properties, not properties of the loop.
- **The choice is evidence.** The session record carries `harness` and the component's digest,
  `log/tasks/index.jsonl` records which harness ran each subtask, `orbitd doctor` lists the set,
  and the console shows the loop on the session and on every delegated subtask.
- **The root's loop is still the operator's.** `orbitd run` starts one session with one
  component; delegation is where the model takes over.

It is not a plugin market and not a hot swap: the set is files the operator names at launch, a
running session never changes loop, and a second harness is not yet pinned by its own digest —
only recorded. [ADR 0008](docs/adr/0008-harness-selection.md) argues the decision and lists the
revisit triggers.

## Three ways in

The runtime has no interface of its own: a session is a directory and one process owns it.
Three clients drive it, and they differ only in what they need to exist.

| door | what it is | needs a service | starts sessions |
|---|---|---|---|
| terminal | `orbitd run` / `watch` / `say` / `stop` | no — the files are enough | `orbitd run` |
| browser | one static ES module (MoonBit + luna) served by the console | a console and a token | `POST /api/sessions` |
| API | the console (`orbitd-console`), JSON over HTTP | a console and a token | through a `Launcher` |

Who writes which file, what counts as evidence and why the browser cannot touch the disk is
[the control plane](docs/architecture.md#the-control-plane-three-doors-one-data-model).

## Security posture

The boundary is a stack, ordered by leverage. Each layer fails differently, so none of them
can be dropped — but the first two are where the effort belongs.

| # | layer | here | if it fails |
|---|---|---|---|
| 1 | **credential lifecycle** | the provider key lives in a gateway the sandbox cannot read; nothing else long-lived is meant to be present | a key outlives its purpose, or was too broad |
| 2 | **reachability** | one directory mounted, no `$HOME`, no docker socket; `scripts/workspace-scan.sh` reports secrets in it before a run | a `.env`, an `.npmrc`, a token in `.git/config` |
| 3 | **container** | rootless, uid 1000, no capabilities, read-only root filesystem | shared kernel: it stops namespace-level damage, not everything |
| 4 | **availability limits** | `--memory`, `--cpus`, `--pids-limit` | none of these is a leak control; they keep the host up |

Two things follow, and both are in the code: the agent's container is scanned for secrets
before it starts (`STRICT=1` refuses), and `ORBIT_AGENT_SHA256` can pin the component — the
brain — so a run refuses bytes that are not the ones you meant. The reasoning, including what
is deliberately *not* built (an approval step, a credential issuer), is
[ADR 0005](docs/adr/0005-security-posture.md).

## Quick start

Three commands. Requirements: a container runtime with Compose (Docker Compose v2, or
`docker-compose` over podman), a provider key, and the build toolchain from
[Development](docs/development.md) to build the image once.

```bash
make image                                   # ~2 min: the Alpine image, both components inside
export ORBIT_API_KEY=sk-... ORBIT_MODEL=gpt-4o-mini
docker compose -f deploy/compose.yaml up     # one session; it ends by itself
```

What you get: the session's summary on stdout, its exit code, and everything it wrote in
`workspace/`. The session itself is **not** there: it lives in a separate `orbit-state`
volume (`/state/sessions/<id>/`), so throwing the workspace away does not throw away the
record of what happened — and a model that wrecks its own directory still cannot rewrite
that record. Already have an image? Skip the first command and set
`FREEORBIT_IMAGE=your/tag`.

Two containers, one network namespace: the **agent** runs the model loop and the model's
`bash -lc` commands with no credential and no capabilities; the **gateway** holds the key
and forwards model calls on `127.0.0.1`. Both run from the same image and share nothing else.

A session that needs local version control runs the **toolbox** image instead
(`make image-toolbox`, 63 MB): the shipped runtime plus Jujutsu, deliberately without git and
without a remote — local history only, publishing stays outside the sandbox
([ADR 0007](docs/adr/0007-tools-and-verification.md)).

```bash
ORBIT_TASK="inspect this repository and write a report" WORKDIR=/srv/project \
  docker compose -f deploy/compose.yaml up
```

### Kubernetes

The same two containers as one Pod (containers in a Pod already share a network namespace):

```bash
kubectl create secret generic freeorbit-credentials --from-literal=api-key="$ORBIT_API_KEY"
kubectl apply -f deploy/kubernetes.yaml
kubectl logs -f freeorbit-session -c agent
```

The Pod reaches `Succeeded` by itself. Without a cluster, the same manifest runs on a single
host: `podman play kube deploy/kubernetes.yaml` (see [deploy](docs/deploy.md)).

### Without containers

For development and for the offline suite:

```bash
make check                                   # 810 checks, no key, no network, no container (~1 min)
make host-agent TASK="write a hello world in Go and run it" WORKDIR=$PWD
```

A scripted model replays a session with no key at all — this is how every test is driven:

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
ORBIT_MOCK=/tmp/mock.txt ORBIT_AGENT_COMPONENT=$PWD/dist/orbit-agent.component.wasm \
  ./host/target/release/orbitd run "write a greeting"
```

`orbitd doctor` says where the credential lives and which component is loaded; `orbitd
sessions` lists what a machine has run; `orbitd watch` follows a live one.

## What's implemented

### The runtime

- **Async WIT imports** — `execute`, `execute-many`, `execute-until`, `tasks`, `complete` are
  `async func` served by one tokio runtime (two 1 s commands: 2.02 s → 1.01 s).
- **Process ownership** — every command runs in its own process group, the deadline kills the
  group, and the host is a child subreaper that sweeps `setsid` escapees.
- **Command isolation** — each command also runs in its own user+PID namespace (busybox
  `unshare`, measured +1.38 ms per command), so `ps` shows only that command and it cannot
  signal `orbitd`. A host that forbids nested namespaces degrades to the shared namespace,
  `orbitd doctor` reports which mode is active, and `ORBIT_ISOLATE_COMMANDS=0` forces the old
  behaviour. The filesystem and the network stay shared — [ADR 0004](docs/adr/0004-execution-boundary.md).
- **One task lifecycle** — background commands and sub-agents share spawn/poll/wait/cancel;
  a task's outcome is recorded on disk and survives a restart.
- **A harness the model picks when it delegates** — the loop lives in one place
  (`kernel/loop/`), and each harness is a component over it (`minimal`, `plan`).
  `ORBIT_HARNESSES` names the set, `tasks.spawn(kind=agent)` must name one, the ledger and the
  session record say which loop ran what, and the console shows it. Every harness has the same
  seven imports, so choosing a loop cannot buy a capability
  ([ADR 0008](docs/adr/0008-harness-selection.md)).
- **One spend ceiling per tree** — every agent in a session tree charges one counter
  (`host/src/budget.rs`), so a sub-agent cannot spend a budget its parent already used, and
  `meter.cost-micros` reports the tree's spend, not the agent's. A resumed session starts with
  what earlier runs spent.
- **A provider layer that is not a framework** — OpenAI and Anthropic shapes, retries that
  honour `Retry-After`, typed error codes, context-window discovery.
- **The credential gateway** — the key is not in the sandbox the model's commands run in.
- **Sessions as data** — the transcript is the model's memory (it may rewrite it), `meta.json`,
  one owner per session via `flock`, `ship`/`adopt` between nodes with per-file hashes.
- **Skills and MCP** — a read-only skills catalog the model opens only when a task matches, and
  `orbit-mcp call` for external tools whose credentials never enter the sandbox (the gateway
  adds them).
- **A checked workspace and a pinned brain** — `workspace-scan.sh` reports credentials before a
  container starts, and `ORBIT_AGENT_SHA256` refuses a component whose bytes are not the ones
  you pinned.

### Driving a session

- **A console that is a control plane, not a second runtime** — a JSON API over the sessions on
  a machine; `POST /api/sessions` starts one through a `Launcher` (`local` podman/docker, `k8s`
  Pod, or `none` for a read-only deployment). It holds no provider key and decides nothing with
  model-written content ([ADR 0006](docs/adr/0006-console-control-plane.md)).
- **A browser that can start and stop work** — the page lists sessions, shows a timeline with
  incremental polling, sends a message, requests a stop, creates a session and deletes one it
  started. A read-only deployment answers 501 and the page shows that sentence verbatim, so the
  same build is honest in both modes.
- **A terminal door that needs no service** — `orbitd watch` follows a timeline (and stops when
  the session ends), `orbitd say` writes one line to the person's side, `orbitd stop`
  interrupts the command in flight. This replaced the full-screen TUI: same three actions, one
  binary, same channel resolution.
- **Multi-user, to the depth that is honest** — token, trusted-header or HS256-JWT identity;
  every session has an owner; a user sees only their own and gets a 404 (not a 403) for anyone
  else's; per-owner session and spend quotas; retention for the disposable copies.

### What is left behind

- **A workspace the session cannot keep** — `--ephemeral` copies the tree in and returns a
  diff; `--apply` gives it back, and only a person can pass that.
  `deploy/compose.ephemeral.yaml` mounts the seed read-only, which makes the guarantee physical
  rather than procedural.
- **A toolbox image for version control** — `make image-toolbox` is the shipped runtime plus jj,
  deliberately without git or a network remote, so a session can have local history without
  adding tools to the image that ships. The refusals around it are
  [ADR 0007](docs/adr/0007-tools-and-verification.md).
- **A ledger you can check** — every model call is one hash-chained line in the gateway's
  `usage.jsonl`; `orbitd-audit verify` recomputes the chain from raw bytes, `summary`/`spend`
  aggregate by model and owner, and `seal` catches the tail truncation a chain cannot.
- **A record of what actually ran** — every command the host starts is one hash-chained line in
  `<session>/exec.jsonl`, checked by the same verifier and shown by the console and
  `orbitd watch`. It is the host's word, not the model's; the limitation that follows from a
  shared container is written down rather than papered over.
- **Two deployment files** — Compose and a Kubernetes Pod, both the same pair of containers,
  both verified against podman ([deploying](docs/deploy.md)).

**Measurement** — 810 offline shell checks and 215 Rust tests in one `make check`, plus a
benchmark suite that measures the harness rather than the model.

## Documentation

**Using it**

| doc | what it covers |
|---|---|
| [Deploying](docs/deploy.md) | Compose, Kubernetes and podman; the toolbox; the optional console |
| [Operations](docs/operations.md) | running, the terminal door, sessions and moving them, the credential gateway, every command |
| [The console](console/README.md) | the API and its launcher backends: endpoints, auth, what it refuses |
| [The browser UI](ui/README.md) | the static page: token bootstrap, build, the luna notes that matter |
| [Multi-user console](docs/multi-user.md) | identity modes (token/header/jwt), ownership, quotas, retention, the console's audit trail |
| [Skills](skills/README.md) | a read-only catalog the model opens only when a task matches |
| [MCP](docs/mcp.md) | external tools through the gateway: the client holds no credential (Phase 1) |
| [The human side](human/README.md) | the one file a person writes, and why the model cannot |

**How it works**

| doc | what it covers |
|---|---|
| [Architecture and contract](docs/architecture.md) | the four boundaries, the control plane, all seven imports, a turn's flow, the meter |
| [The session reader](session/README.md) | the crate every reader uses: layout, timeline, the human channel |
| [Async WIT, in depth](docs/async-architecture.md) | what the async ABI changed in the runtime, measured |
| [The async toolchain's limits](docs/async-wasi.md) | what wasmtime's component-model async does and does not allow |
| [Verification](docs/verification.md) | exactly what the 810 checks cover |
| [Benchmarks](docs/benchmarks.md) | the polling tax, and four harnesses on one model |
| [Development](docs/development.md) | the build loop, the toolchains, and the repository layout |

**Why, and what is not solved**

| doc | what it covers |
|---|---|
| [Audit](docs/audit.md) | the hash-chained ledger and exec record: what they prove, and what they do not |
| [Honest limitations](docs/limitations.md) | what is not solved, and the measurement that shows it |
| [Positioning](docs/positioning.md) | the four-layer competition map, what FreeOrbit is not, and the difference it can defend |
| [Roadmap](docs/roadmap.md) | what happened, release by release; what is next; what is refused |
| [AGENTS.md](AGENTS.md) | the map an agent reads first: layout, build commands, invariants, where tests and docs go |
| [ADRs](docs/adr/) | kernel boundary, Rust host, credential gateway, execution boundary, security posture, the console control plane, tools and verification, harness selection |

## Licence

Apache-2.0. `NOTICE` carries the attribution and the bundled third-party licences; the
project's patent grant comes with the licence, which is why it was chosen over MIT.

One vendored component keeps its own copy: `kernel/async-core/` is MoonBit's async runtime,
Apache-2.0, and keeps its own licence and per-file headers ([why](kernel/async-core/README.md)).
The component embeds that runtime; the host embeds wasmtime, Apache-2.0 with the LLVM
exception. Both are compatible with the project licence, and both notices are in `NOTICE`.
