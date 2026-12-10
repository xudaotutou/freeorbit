# FreeOrbit

A cloud-native, minimal agent runtime: **Freehand's philosophy, a MoonBit WebAssembly
component, and a container as the only trust boundary.**

Freehand showed that for frontier models the best harness is the one that decides the
least. FreeOrbit turns that into an architecture: the agent loop, its memory policy and its
time budget live **inside a MoonBit component**; a small Rust host supplies the capabilities
a component cannot have (a process, a socket, the disk) and decides nothing about the task;
rootless Podman is the boundary that makes the whole thing safe to run.

There is one runtime. `orbitd` runs exactly one session per process — several tasks are
several processes (or containers), never a built-in scheduler. Parallelism *inside* a task
is the model's business, and the runtime gives it a primitive for that.

## Architecture

```
[ host machine ]
  └── Podman rootless, hardened (uid 1000, no daemon, cap-drop ALL)  ← boundary 1: OS
        │   namespaces / cgroups / read-only rootfs / filesystem / network
        │
        ├── agent container ────────────────────────────────────────────────────────
        │     │
        │     ├── orbitd (Rust, static musl, 12.8 MB)          ← boundary 2: system host
        │     │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     │     one session per process; several sessions are several containers
        │     │     holds: processes, disk, sockets, budget — and no credential
        │     │
        │     └── orbit-agent.component.wasm (MoonBit, 195 KB) ← boundary 3: logic host
        │           one warm instance per session, the agent brain
        │           import  executor  (execute, execute-many, execute-until: async)
        │                   control   (recv: async, the human's channel)
        │                   tasks     (spawn, poll, wait, cancel, all: async)
        │                   memory    (read, write: sync)
        │                   llm       (complete: async)
        │                   config    (settings: sync)
        │                   meter     (usage: sync)
        │           export  run(task), prompt, version          (all async)
        │           ↑ the whole agent loop lives in this layer
        │
        └── gateway container, same network namespace as the agent ← boundary 4: credential
              orbit-llm-gateway (Rust, static musl, 1.9 MB)
              holds the provider key; answers on 127.0.0.1:18990 and forwards to the provider
              never runs a command, never mounts a file, never reads the transcript
```

Each layer does only what the others cannot:

| layer | only job | does not |
|---|---|---|
| container | keep damage inside | reason, schedule, decide |
| `orbitd` | run commands, persist the transcript, make HTTP calls, meter spend, set ceilings | parse model text, choose strategy, choose what to remember, schedule a fleet, hold the credential |
| MoonBit component | loop, decide, remember, choose deadlines, fan commands out | spawn processes, open sockets, touch the disk |
| gateway | hold the key, add the auth header, forward one HTTP request | run a command, read a file, decide what a command may do, retry |

Everything a component cannot do is a typed import; everything the model should decide is
inside the component. That is the whole design in one sentence.

### The meter

`meter.current()` reports what the run has really spent — input, output and cached tokens,
and micro-dollars — exactly as the provider reported it. When a provider omits `usage`, the
host estimates at the conventional 4 bytes per token so the ceiling stays enforceable. The
guest reads those numbers and decides what to do; the host sets only a ceiling
(`config.max-cost-micros`, from `ORBIT_MAX_COST`) and refuses to buy another call once it is
reached. Prices come from `ORBIT_PRICE_IN` / `ORBIT_PRICE_OUT` / `ORBIT_PRICE_CACHED` (USD
per 1M tokens), which makes micro-dollars exactly `tokens × price`.

```bash
# a run that stops itself at half a millidollar of real, reported usage
ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60 ORBIT_MAX_COST=0.0005 \
  orbitd run "inspect this repository"
```

### The model layer

One WIT call (`llm.complete(messages) -> string`) hides everything the providers do
differently. The host has two request shapes — OpenAI Chat Completions and Anthropic
Messages — chosen by `ORBIT_API_STYLE=auto|openai|anthropic` (auto: an `anthropic` in the
base URL means Messages). Everything else is normalisation:

| what the provider varies | what the host does |
|---|---|
| `content` is a string, a block array, or `null` with `reasoning_content` | extracts the text from any of them |
| `finish_reason: length` / `stop_reason: max_tokens` | reports a **truncated** reply, and the guest tells the model to answer shorter instead of failing the run |
| `tool_calls` / `tool_use` | reports **tool-call**, and the guest tells the model this runtime takes one JSON object |
| `content_filter` / `refusal` | reports the refusal with the provider's reason |
| usage named `prompt/completion` or `input/output`, cache fields, a gateway-reported `cost` | one usage record; a reported cost is trusted over the price table |
| `system` inside `messages` vs. a top-level field | moved to the top level for Anthropic, where `max_tokens` is also required |
| HTTP 429/5xx/connect errors | retried with exponential backoff, honouring `Retry-After` (`ORBIT_LLM_RETRIES`, default 3) |
| HTTP 400 saying the context is too long | a typed `context-overflow`: the guest trims its memory and retries once |

Errors reach the guest with a stable prefix — `rate-limit`, `auth`, `model-not-found`,
`context-overflow`, `bad-request`, `upstream`, `network`, `protocol` — so it can react
instead of guessing from a status code.

The context window comes from the endpoint, not from a table compiled into the binary:
`orbitd models` lists what the endpoint offers (id, context, price per 1M) and the budget
uses the configured model's own `context_length`. A gateway that reports the cost of a call
is believed over `ORBIT_PRICE_*`.

### One runtime, and why

There used to be a second driver: a POSIX `sh` script that drove a pure kernel component
with stock `wasmtime`. It has been removed, and the reasons are worth stating because they
are the design:

- **Two runtimes meant two semantics.** Budget, resume, and error handling had to be kept
  in step by hand; the shell version used a `mkdir` lock that could leave a stale lock
  behind when it crashed.
- **Its commands were a scheduler wearing a command name.** `fleet --tasks --parallel`
  decided how many sessions to run at once. That decision belongs to the operator (start
  more containers) — or, inside one task, to the model — not to a CLI flag.
- **The kernel component's logic was already inside the agent component.** Both are built
  from `kernel/src/protocol.mbt`; exporting it separately was a second artifact for no
  second capability.

The pure kernel component still exists as a **test fixture**
(`tests/fixtures/orbit-kernel.component.wasm`): it is how the project keeps a working
example of "MoonBit produces a component with zero imports that stock wasmtime can run",
which is the measurement ADR 0001 rests on. It is not in the image.

## The contract

`kernel/wit-agent/world.wit` is the only contract that matters:

```wit
world orbit-agent {
    import executor;   // execute(shell, timeout-s) -> result<exec-result, string>
                       // execute-until(shell, timeout-s, stop-on)  stops on an output pattern
                       // execute-many(list<command>) -> list<result<exec-result, string>>
    import tasks;      // spawn/poll/wait/cancel/all over background work:
                       //   kind=shell  -> a command, output to a log file
                       //   kind=agent  -> another instance of this agent
    import memory;     // read() -> string / write(transcript) -> result<_, string>
    import llm;        // complete(messages) -> result<string, string>
    import config;     // settings { max-turns, context-limit, max-cost-micros }
    import meter;      // usage { input, output, cached tokens, cost-micros }
    export agent;      // run(task), prompt(), version()
}
```

Six of those signatures are deliberate choices, not conveniences:

- **`executor(shell, timeout_s)` — not `(cmd, args)`.** Freehand's primitive is a shell
  line, and *time* is the lever the model must hold: a fixed cutoff turns one long wait into
  hundreds of polls (Freehand measured 334 polling calls at 10× the cost of an agent that
  set its own timeout). Argument-list execution would look safer and would take that lever
  away.
- **`execute-many` exists, and the model asks for it in its reply.** Independent commands
  run concurrently because the model batches them, not because a harness heuristic guessed
  which ones are independent. A reply may carry
  `{"action":"exec","commands":[...]}`; results come back in input order. Measured: two 1 s
  commands in one batch take ~1.15 s.
- **`execute-until` stops on an output pattern.** The model names the text it is waiting
  for — `error:`, `tests passed`, a URL — and the host watches the output while the command
  runs, killing the process group the moment it appears. A build that fails in the first two
  seconds then ends in the first two seconds instead of running to its deadline. Measured:
  a 10 s loop stopped at 0.6 s.
- **`tasks` gives the model a handle, not a scheduler.** Background work is started, polled,
  waited on and cancelled — the model decides when. The host owns the process: `cancel` and a
  task's own deadline kill its whole process group, and a session never ends with a live task
  behind it. A command's output goes to `log/tasks/<id>.out` rather than into the reply, so
  polling does not grow the transcript.
- **One lifecycle, two kinds.** `kind: "shell"` is a command (spends CPU); `kind: "agent"` is
  another instance of this agent with its own context and session directory (spends tokens on
  every turn). They share spawn/poll/wait/cancel/all because the lifecycle is identical —
  keeping two copies of it duplicated every cap, every cleanup path and every bug. `kind`
  is what tells the model which cost it is buying.
- **Agent tasks are opt-in per run (`orbitd run --allow-subagents`), and off otherwise.** A sub-agent is a second
  model loop; discovering it should be a decision, not a surprise. With the flag off the
  prompt does not mention sub-agents at all (374 words instead of 490), the guest refuses an
  `agent` spawn locally *before* calling the host, and the host refuses it again if anything
  bypasses that — the refusal says only "not available in this session", never the switch's
  name, because the model cannot set it and should not be taught to ask. The old
  `ORBIT_SUBAGENTS` environment variable is deliberately **ignored**: an inherited
  environment must not start a second model loop, so enabling it is an argument on the
  command line. `orbitd doctor` says so when the variable is set. It is the same shape as a background task, over a different object: a sub-agent is
  another instance of the same component with its own context and its own session
  directory; the model gets a handle and decides how much parallelism is worth its cost.
  The harness supplies the mechanism, never the number. Measured: four sub-agents plus the
  parent run on **10 threads** — one driver thread for the whole tree, not one per agent.
  `spawn` also takes an optional `workdir`, because sub-agents share the parent's directory by
  default and two agents doing read-modify-write on the same file lose updates silently
  (measured: a 200-increment counter ended at 101, and two `git commit`s collided on
  `.git/index.lock`).
- **`memory.read` / `memory.write` — not `append` / `truncate`.** The whole transcript moves
  as one value, so nothing in the interface suggests when or what to forget. And the model
  reaches the same file directly: every command runs with `ORBIT_TRANSCRIPT` pointing at it,
  and the transcript is re-read from disk at the top of every turn, so an edit made with
  `jq`/`sed` is what the model sees next — the harness never overwrites it.
- **`meter` reports numbers, never advice — and the model can read them.** Every observation
  ends with one line: turn, message count, context size against the model's own limit,
  cumulative tokens, cumulative cost, elapsed time. The host never says "you should compact
  now"; it says what was spent.

There is **no threshold compaction**. An earlier version trimmed to the last 12/24 messages
at 75%/90% of the window; that is exactly the preset Freehand's ablation measured as +19%
cost at unchanged accuracy, and it took the decision away from the model. It is gone: the
only automatic trim left is the one-shot fallback when the provider itself answers
"context too long".

### Where the types are, and where a string is

| boundary | state |
|---|---|
| host ↔ component (7 imports, 3 exports) | **fully typed**, generated by wit-bindgen and checked by wasmtime |
| `turn`, `ctx_tokens`, `timeout_s`, budget, usage | **numbers**, not strings |
| the model's reply | a string — it is model output and cannot be typed in advance |
| the compiled action | a real enum inside the guest |
| the model's own `bash -lc` line | **is a shell line, by design** |

Type safety protects the harness boundary: model bytes are never spliced into the host's own
command, and the host never parses model text. It does not — and cannot — make the model's
own commands safe. Containment is the container's job.

## How a step flows

```
orbitd run "task"                      ← one process, one session, one Store
  ├─ one Store<HostState> + one component instance
  ├─ takes an exclusive lock on the session directory
  ├─ binds the five imports and calls the guest's run(task)
  └─ then does nothing else; the loop is kernel/agent/agent.mbt
        │
        ├─ memory.read() ──→ the guest's own transcript
        ├─ first run: system prompt (owned by the kernel) + the user's task
        └─ loop {
              llm.complete(messages)                      (async: awaits the API)
                 host: ureq/rustls → API; decode content; charge reported usage
              meter.current()
                 over the ceiling? → Err, the run ends
              protocol.step(turn, ctx_tokens, ctx_limit, reply)
                 compile the reply into one canonical action:
                   exec(shell, timeout_s) | exec(commands[]) | done | retry
                 validate: action whitelist, shell sizes, count ≤ 8, timeouts 1..86400
              exec, one command  → executor.execute(shell, timeout_s)      (async)
              exec, a batch      → executor.execute-many(commands)          (async)
              exec, stop_on      → executor.execute-until(shell, timeout, pat)   (async)
                                     host watches output; the match kills the group
              exec, background   → tasks.spawn("shell", shell, timeout)     (async)
                                     handle returned; output to log/tasks/<id>.out
              a sub-agent        → tasks.spawn("agent", task, timeout)       (async)
              task poll/wait/cancel/all → tasks.*                           (async)
                 host: bash -lc in its own process group; the deadline kills the group
                       (SIGTERM, 250 ms grace, SIGKILL), results in input order
              retry → the typed reason goes back as a `[harness]` message
              re-read the transcript from disk   ← the model's own edits win
              append the observation + one status line, e.g.
                [turn 4 | 9 msgs | ctx 18.4k/524.2k | 22.1k in / 640 out | $0.0031 | 4m12s]
              memory.write(transcript)   host: atomic rename
           }
```

The host has no `for turn in …` loop. It calls `run` once; the loop is
`kernel/agent/agent.mbt`.

### Why the ABI is async, and what it costs

The async ABI buys exactly one thing: **many component instances can be parked at once on one
bounded thread pool**. Nothing else in the runtime needs it — every import would behave the
same as a synchronous call, because the guest has nothing else to do while it waits.

That one thing matters for where this is going: **a model that spawns sub-agents**. Each
sub-agent is another instance with its own store; a thread per sub-agent would cap parallelism
at the thread count and cost a stack each. On the async ABI they are fibers — measured in
`host/tests/concurrency.rs`, six sessions parked on a command finish in ~1.4 s with the
thread count unchanged.

What the shipped CLI does *not* do today is use it: `orbitd run` is one session per process
by design, because how many sessions run at once belongs to the operator, not the runtime.
So for a `orbitd run` invocation the async ABI is a cost paid ahead of the capability:

| | sync ABI | async ABI (now) |
|---|---|---|
| threads for one session | 1 | 9 measured (main + tokio workers = cores) |
| component | 96 KB | 184 KB (+41.5 KB was the async runtime alone) |
| static host | 11.2 MB | 12.7 MB |
| wasmtime feature | `component-model` | `component-model-async`, which its own docs still call *"very incomplete"* |

That trade is deliberate and recorded in [ADR 0002](docs/adr/0002-rust-host.md): keep the
substrate for model-spawned sub-agents, and keep a test that fails if the pooling property
ever regresses.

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
| `async func` from MoonBit? | **Yes, and it is what this runtime uses.** All eleven imported/exported functions that can wait are `async func`; the host serves them with concurrent host functions. Since wasmtime 48 `component-model-async` is a **default cargo feature** (the engine still has to enable it explicitly), and wasmtime's own docs still call its support *"very incomplete"* — both statements are true and the risk is carried deliberately. See [docs/async-wasi.md](docs/async-wasi.md). |
| `stream` / `future` from MoonBit? | **The bindings exist** (wit-bindgen 0.64 generates `@async-core.Stream[T]` / `Future[T]`, measured), so the blocker is no longer the ABI surface but the runtime semantics streaming needs. Not used yet; see roadmap. |

So `llm`, `executor` and the exports are **async**, and the rest (`memory`, `config`,
`meter`) stay synchronous because they never wait. Measured: two sessions that each sleep
1.5 s finish in 1.66 s together when driven by one process, and two 1 s commands issued in
one turn take 1.01 s instead of 2.02 s.

## Quick start

Requirements: [MoonBit](https://www.moonbitlang.com/), `wasm-tools`, `wit-bindgen`, `jq`,
`bash`; Rust with `musl-tools` for the host.

```bash
make check           # the fast loop: build both components + every offline check (~seconds)
make smoke-model     # one task against a real endpoint (skipped unless ORBIT_API_KEY is set)
make kernel          # compile + embed + component-new -> dist/ + tests/fixtures/
make host            # build orbitd for local work (glibc, fast iteration)
make host-musl       # build the static musl binary that ships
make bindings        # regenerate kernel/gen + kernel/gen-agent after editing the WIT
make image           # Alpine image: static orbitd + the component (~24 MB)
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

Then look at what it left behind:

```bash
orbitd sessions                  # one line per session: id, status, turns, spend, task
orbitd show <id>                 # the session's meta.json and result
orbitd ship <id> [bundle]        # bundle it (manifest + sha256 per file)
orbitd adopt <bundle>            # land it on another node, verifying the hashes
```

In a rootless container, with the credential outside the sandbox:

```bash
make image
ORBIT_API_KEY=... ./container/run.sh "inspect this repository"
# WORKDIR=/srv/project SESSION=nightly ORBIT_MODEL=... ./container/run.sh "..."
```

`container/run.sh` starts two containers that share a network namespace and nothing else:
the agent (`uid 1000`, `--cap-drop=ALL`, `--security-opt no-new-privileges`,
`--pids-limit`, `--memory`, `--cpus`, read-only root filesystem with a 64 MB `/tmp`) and the
gateway holding the key. The agent gets `ORBIT_LLM_PROXY=1` and no key at all; the gateway
answers on `127.0.0.1:18990` and forwards to the provider. Both are the same image, started
with different entry points.

The manual equivalent, if you would rather see the flags:

```bash
podman run --rm -it --userns=keep-id \
  --cap-drop=ALL --security-opt no-new-privileges \
  --pids-limit=256 --memory=1g --cpus=1 \
  --read-only --tmpfs /tmp:rw,size=64m \
  -v "$PWD:/work:z" \
  -e ORBIT_LLM_PROXY=1 -e ORBIT_API_BASE=http://127.0.0.1:18990/v1 \
  freeorbit:dev run "inspect this repository"          # note: no ORBIT_API_KEY here
```

Passing `-e ORBIT_API_KEY` to the agent container still works and is **discouraged**: the
model's own commands can read that variable, and one command that prints its environment
publishes the key. See [ADR 0003](docs/adr/0003-isolation-gateway.md) for the measurement
and for the alternatives that were rejected. Where the key is must be verifiable, not
assumed: `orbitd doctor` prints `credential: no key here (credential gateway)` or
`credential: key in this process`.

The image is Alpine + two **statically linked** Rust binaries + the component: **25.8 MB**
(23.6 MB before the gateway), and it runs as UID 1000 with no daemon inside. `orbitd`
embeds wasmtime, so there is no `wasmtime` CLI in the image (it existed for the removed
shell driver); `curl` and `jq` are gone too, because the host uses `ureq` and `serde_json`. `bash` stays — that is how model
commands run. Measured on a real AlmaLinux 9 host with podman 5.8.2: `version`, `doctor`, a
scripted session, a background task, a keyless session through the gateway, and the hardened
flag set all run inside the container.

## The credential gateway

The model runs `bash -lc` in the sandbox, so anything that process can reach, the model can
reach. That includes its environment: with `ORBIT_API_KEY` in it, one command —
`env | grep ORBIT_API_KEY` — reads the key and, because the sandbox has network access,
could send it anywhere. Dropping the variable is not a fix either: a process can read the
environment of another process with the same uid through `/proc`, so the key has to leave
the sandbox, not just its argv.

So it does. `orbit-llm-gateway` is a second, small process that holds the key and shares
only the agent's network namespace:

| | agent container | gateway container |
|---|---|---|
| runs | `orbitd` (the loop, commands, sessions) | `orbit-llm-gateway` (HTTP forwarding) |
| holds | processes, disk, budget | the provider key |
| credentials | none (`ORBIT_LLM_PROXY=1`) | `ORBIT_API_KEY` or `ORBIT_GATEWAY_KEY_FILE` |
| talks to the model | `POST 127.0.0.1:18990/v1/...` | the provider |

The gateway is not in the action path. It adds `Authorization` (or `x-api-key` and
`anthropic-version`), optionally injects `ORBIT_API_TAGS` into an OpenAI body, forwards the
request, and returns the provider's status and body unchanged — a 429 stays a 429, because
retrying is the agent's job and retrying in two places would double the wait. It has no
allowlist, no rewriting and no approval step, and it never runs a command or reads a file.

Settings live where they belong: model, base, retries and context limit are the agent's
(`ORBIT_MODEL`, `ORBIT_LLM_PROXY`, `ORBIT_API_BASE`); the credential, style and tags are the
gateway's.

**What this does not fix.** The gateway shares the network namespace, so the same transport
that reaches the provider also reaches the internet: command egress is still open. Closing
it needs either a per-command network namespace (`unshare -n` is denied inside the container,
measured) or a microVM platform that supplies egress control. It is listed as a limitation
rather than implied to be solved.

The gateway is also 25 offline checks of its own — see [Verification](#verification) — and
the decisions, measurements and rejected alternatives are in
[ADR 0003](docs/adr/0003-isolation-gateway.md).

## Development loop

Keep the loop local and cheap; CI is a gate, not a build farm.

```bash
make check        # 231 offline checks: 59 protocol+loop, 95 host, 22 cli, 9 http,
                  # 21 llm, 25 gateway
```

| what | when | cost |
|---|---|---|
| `make check` locally | every change | seconds |
| CI `test` + `host` | every push / PR | ~1–2 min with cache |
| CI `image` | `workflow_dispatch` or a `v*` tag only | minutes (musl build + container) |
| `make image` locally | when the container itself changed | minutes |

The image job is deliberately off the per-push path: it compiles the musl target and builds
a container, which is not worth paying for on every push while features are moving. Push a
tag (or run the workflow manually) when packaging matters.

## Watching and steering a run

`orbitd run` writes to stderr while it works, and every session keeps its state on disk. The
terminal UI reads that same session directory and adds the one thing a reader cannot do:
talk back.

```bash
make tui                                # build it once
orbitd-tui                              # reads $ORBIT_HOME, or ./.orbit
orbitd-tui --home /mnt/volume/.orbit    # a volume mounted from a container
```

```
┌ sessions ────────────────┬ rebuild ──────────────────────────────────────┐
│ ▶ probe     running  3   │ 3 turns · $0.0003 · tidy the build            │
│   bench     done     7   │ model  {"action":"exec","shell":"cargo build"}│
│   fix-ci    failed   2   │ tool   finished in 4.2s, exit 0               │
│                          │ human  use make -j4                           │
├──────────────────────────┴───────────────────────────────────────────────┤
│ say something: use make -j4_                                             │
└──────────────────────────────────────────────────────────────────────────┘
↑↓ select · Enter send · Esc stop command · Tab scroll · q quit
```

Two write surfaces, one owner each — this is the point, not a detail:

| who | file | why |
|---|---|---|
| the model | `transcript.json` | it reads the file at the top of a turn and writes it back after the reply, so a second writer would be silently overwritten |
| a person | `inbox.jsonl` | append-only; the guest drains it at a turn boundary and the lines arrive as `[human] ...` |
| a person | `stop` | touch it to end the command that is running now: the host kills its process group and returns exit 130 as a normal tool result, so the run continues |

**Enter** appends to the inbox when the session is live, and starts `orbitd run --session`
when it is idle. **Esc** touches `stop`. The UI never writes a transcript, never starts a
session twice, and opens no port — it can run on your laptop against a mounted volume.

The TUI is a separate crate: `ratatui` is not a dependency of `orbitd`, the binary is not in
the image, and `cargo build --bin orbitd` never compiles it.

## Sessions and moving them between nodes

A session is a plain directory, so a run can be moved and continued elsewhere:

```bash
orbitd run --session night-1 "…"      # on node A
orbitd ship night-1 night-1.orbitpack
orbitd adopt night-1.orbitpack         # on node B
orbitd run --session night-1 "continue"
```

```
$ORBIT_HOME/sessions/<id>/transcript.json   the messages sent to the model
                                            (exposed to commands as $ORBIT_TRANSCRIPT;
                                             the model may rewrite it — edits stick)
$ORBIT_HOME/sessions/<id>/meta.json         turns, tokens, cost, status, summary,
                                            started, finished
$ORBIT_HOME/sessions/<id>/log/              tool output, last command, tasks/<id>.out,
                                            tasks/index.jsonl (what each task did)
$ORBIT_HOME/sessions/<id>/.lock             flock: one owner at a time
```

A resumed session keeps its record: `started` never moves, and turns, tokens and cost
accumulate across runs instead of being reset. A run stopped with Ctrl-C is recorded as
`interrupted` (exit code 130) after the host kills whatever was running — the in-flight
command's process group and every background job — so the record never says `running` for
something that is gone.

What travels is **session state**; the project tree is the volume you mount. A bundle
carries a manifest with a sha256 per file, and `adopt` refuses a bundle that does not match
it. There is no scheduler or service discovery — several sessions are several processes,
and that is stated plainly rather than implied.

## Commands

```
orbitd run [--session <id>] [--task-file <f>] [--allow-subagents] <task>
                                                        run one session
orbitd sessions [--json]                                list sessions
orbitd show <id>                                        a session's record and result
orbitd ship <id> [file]                                 bundle a session for another node
orbitd adopt <file>                                     unpack and verify a bundle
orbitd models                                           what the endpoint offers (context, price)
orbitd-tui [--home <path>]                              watch sessions and talk to them
orbitd prompt                                           the model-facing prompt
orbitd version                                          driver and component versions
orbitd doctor                                           what this process can do
orbitd kernel prompt|version|step …                      the kernel test fixture
```

`run` takes one task. Several tasks are several processes:

```bash
orbitd run "task A" & orbitd run "task B" & wait
```

Environment: `ORBIT_AGENT_COMPONENT`, `ORBIT_HOME` (default `./.orbit`), `ORBIT_WORKDIR`,
`ORBIT_MODEL`, `ORBIT_API_BASE`, `ORBIT_API_KEY`, `ORBIT_API_STYLE`, `ORBIT_API_TAGS`,
`ORBIT_ANTHROPIC_VERSION`, `ORBIT_MAX_TOKENS`, `ORBIT_TEMPERATURE`, `ORBIT_RESPONSE_FORMAT`,
`ORBIT_LLM_RETRIES`, `ORBIT_LLM_MIN_INTERVAL_MS`, `ORBIT_MAX_COMMAND_TIMEOUT`,
`ORBIT_CTX_LIMIT`, `ORBIT_MAX_TURNS`, `ORBIT_PRICE_IN`, `ORBIT_PRICE_OUT`,
`ORBIT_PRICE_CACHED`, `ORBIT_MAX_COST`, `ORBIT_MOCK`, `ORBIT_MOCK_USAGE`, `ORBIT_KERNEL`,
`ORBIT_MAX_SUBAGENTS`, `ORBIT_MAX_SUBAGENT_DEPTH`.

`ORBIT_MAX_COMMAND_TIMEOUT` is an operator's ceiling on the timeout the model asks for (a
smaller model-chosen timeout is kept): the enforced half of a fixed-cutoff harness, which is
what the benchmark's `fixed30` arm uses. `ORBIT_LLM_MIN_INTERVAL_MS` spaces model requests
apart inside one process, for endpoints that rate-limit by the second.

`ORBIT_API_TAGS` is a comma-separated list put on the request body as `"tags": [...]`. Some
gateways require it for attribution — the Nous Portal, for example, rejects requests without
a `user=…` tag.

## Layout

```
kernel/wit-agent/world.wit        the agent contract (imports + run/prompt/version)
kernel/wit/world.wit              the pure kernel contract, for the test fixture
kernel/agent/agent.mbt            the agent loop, in the guest (async)
kernel/src/protocol.mbt           typed action compilation and validation
kernel/src/prompt.mbt             everything the model sees, ~450 words
kernel/gen-agent/, kernel/gen/    wit-bindgen output (committed; make bindings re-applies)
host/src/main.rs                  the CLI entry point
host/src/cli.rs                   run / sessions / show / ship / adopt / models / doctor
host/src/agent_host.rs            the imports: process, batch, stop_on, disk, HTTP, meter
host/src/tasks.rs                 background tasks and sub-agents, one driver thread per tree
host/src/llm.rs                   provider shapes, retries, error codes, context discovery
host/src/reaper.rs                subreaper: adopt, sweep and reap what a command left behind
host/src/kernel_host.rs           drives the kernel test fixture
host/src/sessions.rs              session layout, meta.json, the per-session flock
host/tests/concurrency.rs         regression: sessions overlap, one owner per session
gateway/src/main.rs               the credential gateway: forwards model calls, holds the key
tests/fixtures/                   the kernel component, built but never shipped
tests/                            offline checks + mock OpenAI endpoint and mock provider
container/Containerfile           Alpine + static orbitd + gateway + the component
container/entry.sh                waits for the gateway when keyless, then execs orbitd
container/run.sh                  hardened two-container run: agent + credential sidecar
tui/                              ratatui terminal UI (separate crate, not in the image)
bench/                            deterministic tasks, two harness arms, a four-harness
                                  comparison, and the generated reports
docs/adr/0003-isolation-gateway.md  why the key is outside the sandbox, and what was rejected
docs/adr/0004-execution-boundary.md  why commands stay in-process, and the triggers to move them
docs/adr/                         the measurements and the decisions behind them
docs/async-wasi.md                async WIT: what works, measured
docs/async-architecture.md        what async changes, with measurements and stages
```

## Verification

Everything below is offline: no network, no model API, no container.

```bash
make check   # 231 checks: 206 runtime + 25 credential gateway
```

- **59 protocol and loop checks**: the kernel fixture's ABI and zero imports, action
  validation and clamping, batch validation (empty, oversized, missing shell, timeout
  clamping), background flags and the `job` action (ops, ids, timeout clamping), typed
  rejections, UTF-8 and quotes across the ABI, the full loop against a scripted model,
  budget stops, session resume, `ship`/`adopt` between two nodes.
- **95 embedded-runtime checks**: the guest loop really runs commands, its output reaches the
  transcript the guest keeps, a prose reply is rejected inside the loop and the loop
  continues, the meter charges reported usage, a turn-budget stop is a typed failure, a batch
  of two 1 s commands finishes in ~1.15 s with both results in one turn, a timed-out
  command's whole process group is killed, and background tasks behave: handle returned
  without blocking, poll/wait report the real state, the log carries output, `cancel` and the
  per-task deadline kill the group, a session reclaims its tasks, an unknown id is an error,
  and the concurrency cap holds. A resumed session still reports how a finished task ended,
  a task the process died in the middle of is reported as unfinished rather than unknown, and
  a sub-agent cancelled the moment it was spawned ends as cancelled instead of running on. A resumed session keeps its start time and accumulates
  its turns and spend, an interrupt exits 130, records `interrupted`, and stops the
  in-flight command's whole group; and a `setsid` escapee is reclaimed by the subreaper
  sweep without touching a running job, the escapee is reclaimed right after its deadline
  rather than at session end, every observation carries the status footer, and the model's
  own edit to its transcript survives the session, and a sub-agent gets its own session
  directory, can be waited on or cancelled, cannot nest past the cap, and is stopped when
  its parent ends. A command with `stop_on` stops on the pattern
  (0.6 s for a 10 s loop), leaves nothing behind, and runs to completion when the pattern
  never appears.
- **22 CLI checks**: one run one session, `sessions`/`show`, the refusal of a second task,
  `ship`/`adopt` including a damaged bundle, one-owner-per-session locking, and
  `prompt`/`version` coming from the component, and `sessions --json` being parseable.
- **9 HTTP checks** against a local mock endpoint: request shape, usage decoding, errors.
- **6 TUI checks** (`make tui-test`, separate because they pull ratatui): the session list,
  the transcript pane, the input line, and that sending to a live session writes the inbox
  while sending to an idle one starts a run instead of touching the transcript.
- **21 model-layer checks**: a 429 is retried and `Retry-After` honoured, a 400 is not
  retried and is classified, a truncated reply becomes a correction instead of a dead run, a
  context overflow makes the guest trim and recover, the Anthropic shape sends `system` at
  the top level with `max_tokens` and reads its blocks/usage, and `orbitd models` reports the
  endpoint's context windows.
- **25 credential-gateway checks**: the key is added by the gateway and absent from the
  agent, an OpenAI body carries the injected tags, the Anthropic shape gets `x-api-key` and
  a version header, a 429 is passed through rather than retried twice, an unreachable
  provider is a 502 with no credential in the body, `/v1/models` is forwarded with the
  credential, `/health` answers, an unknown path is a 404, a gateway with no key refuses to
  start, a run with no key and no gateway fails with a message naming the alternative, the
  same run completes through the gateway, and `doctor` says where the key lives without
  printing it.
- Plus three Rust integration tests (`cargo test --test concurrency`): two sessions in one
  process overlap (1.68 s for two 1.5 s sessions), six sessions share one bounded thread pool
  (~1.4 s, thread count unchanged — the property sub-agents will depend on), and a session
  has exactly one owner.

The offline suite never calls a model. For that there is `make smoke-model`: one small
self-checking task (the agent must write a file) against a real OpenAI-compatible endpoint.
It skips unless `ORBIT_API_KEY` and `ORBIT_MODEL` are set, so CI and the local loop stay
key-free. Verified against the Nous Portal's free model `upstage/solar-mini-4-5:free`
(2 turns, $0, `hello.txt` written, record done with a finish time).

The container itself is verified by hand on an AlmaLinux 9 host (podman 5.8.2):
`version`, `doctor`, a scripted session and a background job, all offline.

## Benchmarks

Freehand's evaluation is five benchmarks on frontier models; we cannot reproduce that model
side. We can reproduce its measurement shape and the claim that matters most for a harness
of this design — **who sets the command timeout, and what polling costs**. `bench/` runs six
deterministic tasks whose success a shell verifier decides (no LLM judge), on one machine,
against one model, in two arms:

- **default** — the runtime as shipped: the model chooses each command's timeout.
- **fixed30** — `ORBIT_MAX_COMMAND_TIMEOUT=30` plus an instruction to poll: the enforced
  fixed cutoff Freehand's Figure 7c is about.

Model: `upstage/solar-mini-4-5:free` (the only free model on the endpoint), 3 rounds per
cell, priced at its list $0.01/$0.04 per 1M tokens. Host: AlmaLinux 9.9, 4 vCPU.

| arm | valid runs | success | turns | in tok | out tok | cost/task | wall/task |
|---|---|---|---|---|---|---|---|
| default | 16 | 94% | 3.3 | 3,648 | 195 | $0.000044 | 20.7 s |
| fixed30 | 15 | 73% | 7.0 | 16,162 | 4,707 | $0.000350 | 85.9 s |

**The polling tax**, on a task whose build takes 45 s and whose final artifact must exist:

| arm | ok | turns | in tok | out tok | wall |
|---|---|---|---|---|---|
| default | 3/3 | 3.7 | 3,519 | 131 | 55 s |
| fixed30 | 0/3 | 24.3 | 69,724 | 22,911 | 396 s |

Under a hard 30 s cutoff the build is killed before it can finish, so the model polls and
retries: **20× the input tokens, 175× the output tokens, 7× the wall time, and it never
succeeds.** This is the same effect Freehand measured as 334 polling calls at over 10× the
cost; the mechanism is the fixed cutoff, not the model.

Runtime overhead, same host, scripted model (so it measures the runtime): 323 ms from
process start to the first model call, 42 ms per command — of which 41 ms is `bash -lc`
itself on this host, so the runtime's own share is about 1 ms — 30.9 MB resident per
session, 25.8 MB image (the gateway added 2.2 MB), 1.15 s container start.

**Cross-harness comparison.** The same six tasks, the same model
(`deepseek/deepseek-v4.1-flash`, the cheapest model on the catalog) and the same verifiers,
run through four harnesses, three rounds each, interleaved so API-latency drift cannot be
attributed to whichever ran first. All four passed all 18 runs — these tasks are too easy
for this model, so the table measures efficiency, not capability:

| harness | success | turns | in tok/run | cache read/run | wall median |
|---|---|---|---|---|---|
| FreeOrbit | 100% | 3.7 | 3,735 | 1,515 | 8.6 s |
| Pi | 100% | 3.6 | 3,572 | 2,503 | 7.9 s |
| OpenCode | 100% | 3.6 | 11,421 | 7,026 | 9.5 s |
| Command Code | 100% | 4.0 | 64,364 | 52,800 | 17.1 s |

The striking number is the static prefix each harness pays on every call: Command Code sends
about 15.8K input tokens per model call, four times Pi's 1.2K — the same shape Freehand
reports for Codex (~15.1K) versus Pi (~1.2K). FreeOrbit sits with Pi. Our first pass ran the
harnesses sequentially and made FreeOrbit look 3× slower; that was an API-latency window, not
the harness, and the interleaved rerun is why this table is worth trusting. Method, versions
and caveats: [bench/COMPARE.md](bench/COMPARE.md).

**Caveats, stated rather than implied:** the model is a free mini model, so absolute success
rates say nothing about frontier capability — only the within-model arm comparison is
meaningful. 5 of 36 runs are excluded because the free tier answered 429 before the task
started. One run ended `interrupted` because the model issued a broad `pkill -f` whose
pattern matched the host's own argv (the task text is in it); the verifier still decides
success.

```bash
export ORBIT_API_KEY=... ORBIT_MODEL=... ORBIT_API_BASE=...
sh bench/selftest.sh                       # prove the verifiers are not lying
BENCH_BIN=./host/target/release/orbitd BENCH_COMPONENT=./dist/orbit-agent.component.wasm \
BENCH_ROUNDS=3 bench/run-all.sh > bench/results.jsonl
python3 bench/report.py bench/results.jsonl > bench/REPORT.md
```

The raw rows are in [bench/results.jsonl](bench/results.jsonl) and the generated report in
[bench/REPORT.md](bench/REPORT.md); overhead numbers in [bench/overhead.txt](bench/overhead.txt).

## Honest limitations

- **We pay for async ahead of the capability that needs it.** The shipped CLI runs one
  session per process, so the async ABI's only real benefit — many instances on one bounded
  thread pool — is not used yet; it is there for sub-agents. Meanwhile it costs ~41 KB of
  component, ~0.8 MB of host and a dependency on a feature wasmtime calls incomplete.
- **The async ABI is a non-default, explicitly incomplete wasmtime feature.** It is what
  this runtime is built on now, so that risk is carried: `component-model-async` can change
  under us, and a handful of edge cases are marked `should_panic` in wasmtime's own tests.
- **One process, one session.** Several tasks are several processes. That is a deliberate
  refusal to build a scheduler, not a missing feature; it also means each session gets its
  own budget, log and restart story.
- **Process ownership is enforced, and that changes one workflow.** The host declares itself
  a child subreaper and sweeps after every command: anything that reports the host as its
  parent but belongs to no command is killed and reaped. So a `setsid` escapee no longer
  survives its parent, and the sweep cascades through its children. The narrower boundary
  that remains: a process whose parent is *still alive* is not a stray yet, so it is only
  reclaimed once that parent exits (which the group kill guarantees) or at session end. A
  per-command cgroup or PID namespace would close even that, at a cost rootless deployment
  does not justify here.
- **The model's commands share the host's PID namespace.** A broad `pkill -f` can signal
  `orbitd` itself, because the task text is in its argv (observed once, in the benchmark). A
  per-session PID namespace would close this; it is not worth the plumbing yet, but it is a
  real containment gap rather than a hypothetical one.
- **Shell backgrounding is not a lifecycle.** `nohup cmd &` inside a command has no owner, so
  the next sweep takes it. That is deliberate — the `task` action is the managed way to keep
  work running, with a handle, a log and a deadline — but it means a model that backgrounds
  work with `&` will find it gone.
- **`orbitd` is 12.8 MB of Rust** (static musl), the gateway is 1.9 MB, and the component is 195 KB because it
  ships MoonBit's async runtime. The host is the price of embedding wasmtime.
- **The transcript is rewritten wholesale every turn.** Fine at these sizes; a very long
  session would want a log-structured format.
- **Retries are one process's, not a tree's.** A rate limit or a 5xx is retried with
  backoff, honouring `Retry-After` and capped at 60 s (`ORBIT_LLM_RETRIES`, default 3), but
  each process keeps its own count and its own ceiling: sub-agents do not share a budget.
- **The sandbox has no egress policy.** The credential is outside it (see
  [the gateway](#the-credential-gateway)), but the network is not: a command can still reach
  the internet. `unshare -n` is denied inside the container, so closing this needs a
  per-command namespace we cannot create or a microVM platform that provides one.
- **The credential gateway is not in the action path, and must stay that way.** It was
  rejected as a place to enforce command policy: that would put a decider between the model
  and its machine, which is the one thing this design refuses to do.
- **A task handle is process-local; its record is not.** After a restart the handle is gone
  (there is nothing left to wait on or cancel), but `log/tasks/index.jsonl` keeps what each
  task did, and a resumed session replays it: `poll` answers with the recorded exit code,
  summary or cancellation instead of "unknown task". A task the process died in the middle of
  is recorded as *unfinished*, not as never having existed — that distinction is the whole
  point, because the model asked for the work and its log file may still hold the output.
  Only the most recent 16 records are replayed.
- **The budget is per session.** Two processes have two ceilings; a shared fleet ceiling
  would need an external counter and was deliberately dropped with the shell runtime.

## Roadmap

Done since the first release, and why it changed the shape of the project:

- **async imports** — `execute`, `execute-many`, `complete`, `run`, `prompt`, `version` are
  `async func`, served by one tokio runtime (2.02 s → 1.01 s for two 1 s commands).
- **`execute-many`** — the model can batch independent commands in one reply; the results
  come back in input order inside one turn.
- **one runtime** — the POSIX shell driver was removed; `orbitd` is the only runtime, one
  session per process, with `sessions/show/ship/adopt/kernel/doctor` moved into it.
- **process-group deadlines** — every command runs in its own process group and the deadline
  kills the group (SIGTERM, 250 ms grace, SIGKILL), so a timed-out `make -j` no longer keeps
  writing the workdir after the model was told it stopped.
- **process ownership** — the host is a child subreaper and sweeps anything that reports it
  as parent but belongs to no command, so a `setsid` escapee is killed and reaped instead of
  leaking. In the container the host is already PID 1; the subreaper flag makes the same
  guarantee hold under a supervisor, and `orbitd doctor` says which mode is active.
- **sub-agents** — the model spawns another instance of itself, gets a handle, and decides
  when to wait or cancel; one driver thread serves the whole tree.
- **a real-model smoke test** — `make smoke-model` runs one self-checking task against a
  real endpoint (skipped without a key); verified on a free model at the Nous Portal.
- **background tasks** — a command can be started in the background; the model gets a handle
  and decides when to poll, wait or cancel, while the host owns the process and reclaims it
  at session end.
- **task records that outlive the process** — a task's outcome is appended to
  `log/tasks/index.jsonl` as it happens and replayed on resume, so a restart turns "unknown
  task" into "exited 0 at log/tasks/3.out", and a task the process died inside of into
  "unfinished". Every runner also exits through one guard, so a panic or an abort can no
  longer leave a task marked `running` with nothing running it.
- **the credential outside the sandbox** — a measurement showed the model could read
  `ORBIT_API_KEY` from its own environment (`env`), and also from `/proc` after the variable
  was dropped. The key moved to a gateway sidecar that shares only the network namespace, so
  the container is a trust boundary again. 25 offline checks; see
  [ADR 0003](docs/adr/0003-isolation-gateway.md).

Settled, so it stops being re-litigated: **the model's commands run in the agent's own
container** ([ADR 0004](docs/adr/0004-execution-boundary.md)). Moving them into a second
sandbox costs +1–3 ms per command at best (or +96 ms through `podman exec`, measured, with
timeouts that do not kill the far side) and buys command egress control and per-sub-agent
isolation. The ADR records the four triggers that would reopen the decision — an actual
requirement for `--network=none`, per-sub-agent sandboxes, a microVM platform, or an
incident from the shared PID namespace — and the phase plan if one fires. What is actually
next, in order:

1. **Streaming, if it ever earns its keep.** The capability it was meant to deliver — reacting
   to output *while* a command runs — is now `stop_on`: the host watches the output and kills
   the group on a match, measured at 0.6 s for a command that would otherwise run 10 s. A
   real WIT stream would additionally need wasmtime's low-level `StreamProducer` plus
   `Config::concurrency_support`, and the guest cannot observe mid-command anyway (it is
   single-threaded inside `execute`). So it stays unimplemented, with a reason rather than a
   hope.
2. **A shared budget across a session tree.** Each sub-agent currently bills its own counters
   against the same ceiling, so N children can each spend the full budget. A shared
   `Arc<AtomicU64>` across the tree is the missing accounting, and the driver already exists
   to carry it. This is stability, not bookkeeping: a sub-agent that cannot overspend its
   parent is one that cannot take the session down with it.
3. **Command egress control.** The credential is out of the sandbox but the network is not,
   and `unshare -n` is denied inside the container (measured). The two honest options are a
   second, network-less executor container — which costs ~100 ms per command as an RPC
   (measured) and puts a layer between the model and its machine — or a microVM platform
   that supplies per-sandbox egress. Neither is taken yet; the gateway is where agent traffic
   already converges, so it is the natural place to add a policy when one is chosen.
4. **Several sessions as ordinary orchestration**, last on purpose: a compose file / systemd
   unit per host so "run four tasks" is four containers. Starting four sessions is a shell
   one-liner; losing one to a wedged or mis-recorded task is unrecoverable, so the task
   lifecycle and budget work above comes first. The runtime still does not grow a scheduler
   for it.
5. **Verify the image on a tag**: the image job is manual/`v*`-only by design. It is now
   verified by hand (podman 5.8.2 on AlmaLinux 9: version, doctor, a scripted session, a
   background task, a keyless session through the gateway, and the hardened flag set); a tag
   should exercise the same path in CI so it cannot rot.
