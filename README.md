# Limes

A cloud-native, minimal agent runtime: **Freehand's philosophy, one loop as a MoonBit
WebAssembly component, a harness the model picks per subtask, and a boundary stack that
starts before the container.**

| | |
|---|---|
| version | `0.17.0`: the rename release — one name for the runtime, the images and the environment ([renaming](docs/rename.md)) |
| checks | **819** offline shell checks and **215** Rust tests — no key, no network, no container (`make check`, ~1 min) |
| CI | `.github/workflows/ci.yml` runs the offline suite, the import audit and the browser UI build plus its wire test; `release.yml` builds and pushes the image on a `v*` tag |
| image | `ghcr.io/xudaotutou/limes` — Alpine + static `limes`, gateway, `limes-mcp`, `limes-audit` + both harness components (200 KB and 201 KB); the image is built by `release.yml` on a `v*` tag; v0.16.0's image stays under the pre-rename GHCR package (see [the rename](docs/rename.md)) |
| licence | Apache-2.0 |

## What it is

Freehand showed that for frontier models the best harness is the one that decides the least.
Limes turns that into an architecture:

- the agent loop, its memory policy and its time budget live **inside a MoonBit component**;
- the loop exists **once**, as a library (`kernel/loop/`); a **harness** is a thin component that
  gives it a policy, and which harness approaches a subtask is the **model's** decision at
  delegation time — the runtime fixes only the boundary it may choose within;
- a small Rust host supplies only what a component cannot have — a process, a disk, a socket —
  and decides nothing about the task, including which loop runs;
- the model's commands are ordinary `bash -lc` in a hardened rootless container;
- the provider key lives in a gateway sidecar, outside what those commands can read.

There is one runtime. A human task is one container; inside it `limes` runs one root session,
and a session tree (sub-agents) lives in that process. Several tasks are several containers,
never a built-in scheduler. Parallelism *inside* a task is the model's business, and the
runtime gives it a primitive for that: a task handle, a tree-wide budget, and a named loop to
delegate to.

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
        │     │   image: limes:dev, or limes:toolbox for a session that needs jj
        │     ├── limes  (Rust, static musl, 13.0 MB)                 ← boundary 2: system host
        │     │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     │     one root session per process; a session tree lives in it
        │     │     several tasks are several containers
        │     │     each command runs in its own user+PID namespace (ADR 0004)
        │     ├── limes-agent.component.wasm       (MoonBit, 200 KB)   ← boundary 3: logic host
        │     │     the `minimal` harness: the loop with no extra policy
        │     │     imports 7 typed capabilities, exports run/prompt/version
        │     └── limes-harness-plan.component.wasm (MoonBit, 201 KB)
        │           the `plan` harness: the same loop, a different policy
        │
        └── gateway container, sharing only the agent's netns          ← boundary 4: credential
            limes-llm-gateway (MoonBit, native, static, 2.7 MB)
            holds the provider key, forwards model calls, runs no commands
```

| layer | only job | does not |
|---|---|---|
| container | keep damage inside | reason, schedule, decide |
| `limes` | run commands, persist the transcript, call the model, meter spend | parse model text, choose strategy, hold the credential |
| MoonBit component | loop, decide, remember, choose deadlines, fan out, choose the next subtask's harness | spawn processes, open sockets, touch the disk |
| gateway | hold the key, add the auth header, forward one request | run a command, read a file, retry |
| the model's command | run, observe its own namespace, die with its process group | see `limes`, signal it, outlive its namespace |

The full contract — all seven imports, what a turn's flow looks like, and what the toolchain
actually allows — is in **[docs/architecture.md](docs/architecture.md)**.

## Harnesses: the model picks the loop

Freehand's finding is that a preset fixed *before* the model sees the task is a crutch for a
weak model and a cage for a strong one. This runtime answers that one level up: the operator
names a **set** of loops, and the model chooses one when it delegates.

```bash
# two loops available to this run; the run's own component is `minimal` by default
export LIMES_HARNESSES="plan=$PWD/dist/limes-harness-plan.component.wasm"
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
  `log/tasks/index.jsonl` records which harness ran each subtask, `limes doctor` lists the set,
  and the console shows the loop on the session and on every delegated subtask.
- **The root's loop is still the operator's.** `limes run` starts one root session with one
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
| terminal | `limes run` / `watch` / `say` / `stop` | no — the files are enough | `limes run` |
| browser | one static ES module (MoonBit + luna) served by the console | a console and a token | `POST /api/sessions` |
| API | the console (`limes-console`), JSON over HTTP | a console and a token | through a `Launcher` |

Who writes which file, what counts as evidence and why the browser cannot touch the disk is
[the control plane](docs/architecture.md#the-control-plane-three-doors-one-data-model).

## Security posture

The boundary stack — the *limites*, the Latin plural of *limes* — is ordered by leverage.
Each layer fails differently, so none of them can be dropped — but the first two are where
the effort belongs.

| # | layer | here | if it fails |
|---|---|---|---|
| 1 | **credential lifecycle** | the provider key lives in a gateway the sandbox cannot read; nothing else long-lived is meant to be present | a key outlives its purpose, or was too broad |
| 2 | **reachability** | one directory mounted, no `$HOME`, no docker socket; `scripts/workspace-scan.sh` reports secrets in it before a run | a `.env`, an `.npmrc`, a token in `.git/config` |
| 3 | **container** | rootless, uid 1000, no capabilities, read-only root filesystem | shared kernel: it stops namespace-level damage, not everything |
| 4 | **availability limits** | `--memory`, `--cpus`, `--pids-limit` | none of these is a leak control; they keep the host up |

Two things follow, and both are in the code: the agent's container is scanned for secrets
before it starts (`STRICT=1` refuses), and `LIMES_AGENT_SHA256` pins the run's own component,
so a run refuses bytes that are not the ones you meant. The reasoning, including what
is deliberately *not* built (an approval step, a credential issuer), is
[ADR 0005](docs/adr/0005-security-posture.md).

## Quick start

Three commands. Requirements: a container runtime with Compose (Docker Compose v2, or
`docker-compose` over podman), a provider key, and the build toolchain from
[Development](docs/development.md) to build the image once.

```bash
make image                                   # ~2 min: the Alpine image, both components inside
export LIMES_API_KEY=sk-... LIMES_MODEL=<a model your endpoint serves>
docker compose -f deploy/compose.yaml up     # one session; it ends by itself
```

What you get: the session's summary on stdout, its exit code, and everything it wrote in
`workspace/`. The session itself is **not** there: it lives in a separate `limes_state`
volume (`/state/sessions/<id>/`), and that record survives losing the workspace. It is the
host's word, not proof against a hostile model — the chain makes an edit visible, it does not
prevent one ([limitations](docs/limitations.md), [audit](docs/audit.md)). Already have an
image? Skip the first command and set `LIMES_IMAGE=your/tag`.

Two containers, one network namespace: the **agent** runs the model loop and the model's
`bash -lc` commands with no credential and no capabilities; the **gateway** holds the key
and forwards model calls on `127.0.0.1`. Both run from the same image and share nothing else.

A session that needs local version control runs the **toolbox** image instead
(`make image-toolbox`, 63 MB): the shipped runtime plus Jujutsu, deliberately without git and
without a remote — local history only, publishing stays outside the sandbox
([ADR 0007](docs/adr/0007-tools-and-verification.md)).

```bash
LIMES_TASK="inspect this repository and write a report" WORKDIR=/srv/project \
  docker compose -f deploy/compose.yaml up
```

### Kubernetes

The same two containers as one Pod (containers in a Pod already share a network namespace):

```bash
kubectl create secret generic limes-credentials --from-literal=api-key="$LIMES_API_KEY"
kubectl apply -f deploy/kubernetes.yaml
kubectl logs -f limes-session -c agent
```

The Pod reaches `Succeeded` by itself. Without a cluster, the same manifest runs on a single
host: `podman play kube deploy/kubernetes.yaml` (see [deploy](docs/deploy.md)).

### Without containers

For development and for the offline suite:

```bash
make check                                   # 819 checks, no key, no network, no container (~1 min)
make host-agent TASK="write a hello world in Go and run it" WORKDIR=$PWD
```

A scripted model replays a session with no key at all — this is how every test is driven:

```bash
cat > /tmp/mock.txt <<'EOF'
{"action":"exec","shell":"printf 'hi\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
EOF
LIMES_MOCK=/tmp/mock.txt LIMES_AGENT_COMPONENT=$PWD/dist/limes-agent.component.wasm \
  ./host/target/release/limes run "write a greeting"
```

`limes doctor` says which component and harness set a run loads, and how processes are owned;
`limes sessions` lists what a machine has run; `limes watch` follows a live one.

## What's implemented

A short list; each line names the document that argues it.

**The runtime**

- **One loop, loadable harnesses** — the loop is a MoonBit component (`kernel/loop/`), and a
  harness is a policy component over it (`minimal`, `plan`). The model must name a harness when
  it delegates; every harness has the same 7 imports and no WASI, so the choice cannot buy a
  capability ([ADR 0008](docs/adr/0008-harness-selection.md)).
- **A spend ceiling per tree** — every agent under a session charges one counter, so a
  sub-agent cannot spend what its parent already used, and the meter reports the tree's spend.
- **Async WIT + owned processes** — `execute`/`tasks`/`complete` are `async func` on one tokio
  runtime; every command gets a process group, a deadline that kills the group, a subreaper
  sweep for escapees, and (where the host allows it) its own user+PID namespace
  ([ADR 0002](docs/adr/0002-rust-host.md), [ADR 0004](docs/adr/0004-execution-boundary.md)).
- **One task lifecycle** — background commands and sub-agents share spawn/poll/wait/cancel; the
  outcome is on disk and survives a restart.
- **A provider layer, not a framework** — OpenAI and Anthropic shapes, retries honouring
  `Retry-After`, typed error codes, context window from the endpoint
  ([contract](docs/architecture.md#the-model-layer)).
- **Sessions as data** — transcript is the model's memory, `meta.json` and the task ledger are
  the record, one owner per session via `flock`, `ship`/`adopt` between nodes.

**Driving a session**

- **A control plane, not a second runtime** — JSON API over a machine's sessions; starts one
  through a `Launcher` (`local`, `k8s`, or `none` for read-only). It holds no key and shows the
  harness that ran a session and each delegated subtask ([ADR 0006](docs/adr/0006-console-control-plane.md)).
- **Two other doors** — a browser page that can start and stop sessions, and
  `limes watch`/`say`/`stop` for a terminal with no service at all.
- **Multi-user, to the depth that is honest** — token, trusted-header or HS256-JWT identity;
  per-owner sessions and quotas; 404 (not 403) for someone else's session
  ([multi-user](docs/multi-user.md)).

**What is left behind**

- **A workspace the session cannot keep** — `--ephemeral` copies the tree in and returns a
  diff; `--apply` is a person's flag ([workspace](docs/operations.md)).
- **A verifiable ledger, not a log** — every model call is a hash-chained line in the gateway's
  `usage.jsonl`, and every command is a chained line in `<session>/exec.jsonl`;
  `limes-audit verify` recomputes both from raw bytes ([audit](docs/audit.md)).
- **Two deployment files and an image** — Compose and a Kubernetes Pod over the same pair of
  containers; the image ships both components ([deploying](docs/deploy.md)).
- **Measured, not asserted** — 819 offline shell checks and 215 Rust tests in `make check`, a
  benchmark suite that measures the harness rather than the model, and a three-arm runner for
  the model-chosen harness ([verification](docs/verification.md), [benchmarks](docs/benchmarks.md)).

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
| [Verification](docs/verification.md) | exactly what the 819 checks cover |
| [Benchmarks](docs/benchmarks.md) | the polling tax, four harnesses on one model, and the three-arm harness experiment |

**Why, and what is not solved**

| doc | what it covers |
|---|---|
| [Audit](docs/audit.md) | the hash-chained ledger and exec record: what they prove, and what they do not |
| [Honest limitations](docs/limitations.md) | what is not solved, and the measurement that shows it |
| [Positioning](docs/positioning.md) | the four-layer competition map, what Limes is not, and the difference it can defend |
| [Roadmap](docs/roadmap.md) | what happened, release by release; what is next; what is refused |
| [Renaming to Limes](docs/rename.md) | why the name, the full mapping from the pre-rename identifiers, and how to migrate a deployment |

**Working on it**

| doc | what it covers |
|---|---|
| [AGENTS.md](AGENTS.md) | the map an agent reads first: layout, build commands, invariants, where tests and docs go |
| [Development](docs/development.md) | the build loop, the toolchains, and the repository layout |
| [ADRs](docs/adr/) | kernel boundary, Rust host, credential gateway, execution boundary, security posture, the console control plane, tools and verification, harness selection |

## Licence

Apache-2.0. `NOTICE` carries the attribution and the bundled third-party licences; the
project's patent grant comes with the licence, which is why it was chosen over MIT.

One vendored component keeps its own copy: `kernel/async-core/` is MoonBit's async runtime,
Apache-2.0, and keeps its own licence and per-file headers ([why](kernel/async-core/README.md)).
The component embeds that runtime; the host embeds wasmtime, Apache-2.0 with the LLVM
exception. Both are compatible with the project licence, and both notices are in `NOTICE`.
