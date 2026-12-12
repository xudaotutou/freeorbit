# Architecture and contract

## Architecture

```
[ host machine ]
  └── Podman rootless, hardened (uid 1000, no daemon, cap-drop ALL)  ← boundary 1: OS
        │   namespaces / cgroups / read-only rootfs / filesystem / network
        │
        ├── agent container ────────────────────────────────────────────────────────
        │     │   image: freeorbit:dev (shipped) or freeorbit:toolbox (jj, ADR 0007)
        │     ├── orbitd (Rust, static musl, 13.0 MB)          ← boundary 2: system host
        │     │     embeds wasmtime 48; supplies capabilities, makes no decisions
        │     │     one root session per process; a session tree lives in it
        │     │     several tasks are several containers
        │     │     holds: processes, disk, sockets, budget — and no credential
        │     │     each `bash -lc` runs in its own user+PID namespace (ADR 0004)
        │     │
        │     ├── orbit-agent.component.wasm (MoonBit, 200 KB) ← boundary 3: logic host
        │     │     the `minimal` harness: one warm instance per session, the agent brain
        │     └── orbit-harness-plan.component.wasm (MoonBit, 201 KB)
        │           the `plan` harness: the same loop with a different policy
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
              orbit-llm-gateway (MoonBit, native, static, 2.7 MB)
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

What is separated, and what is not: the guest cannot open a socket, spawn a process or read
the key (the WIT boundary enforces that), and each command now runs in its own user+PID
namespace so it cannot see or signal `orbitd` (ADR 0004, revision v0.15). The filesystem and
the network are still shared with the command — that is the container-level question ADR 0004
leaves open, with its four triggers.

### Command isolation

A command is an ordinary process, so the WIT boundary says nothing about it: `bash -lc` can do
whatever the container permits. What it can no longer do is see or signal the runtime. Each
command is wrapped in its own user+PID namespace with the busybox applet the image already
carries (`busybox unshare -U -p -f --mount-proc`):

| property | result |
|---|---|
| visibility | `ps` shows only the command; `kill -0 <orbitd pid>` → `No such process` |
| cost | +1.38 ms per command (300 × `bash -lc "echo hi"`: 6.85 → 8.23 ms) |
| ownership | files still land as uid 1000; inside the namespace `id` reports `nobody` (unmapped) |
| deadline | unchanged: the wrapper is the group leader, so the group kill reaches everything, and the namespace's init dies with the command |
| fallback | a host that forbids nested namespaces degrades to the shared namespace; `orbitd doctor` prints `commands: own PID namespace` or `shared PID namespace`, and `ORBIT_ISOLATE_COMMANDS=0` forces the old behaviour |

The subreaper sweep stays for the fallback path (a `setsid` escapee is reclaimed there), and
its tests run with isolation forced off so both mechanisms keep their coverage.

What this deliberately does **not** separate: the filesystem (same uid, same session
directory) and the network. Those remain the container-level question in ADR 0004.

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

## The control plane: three doors, one data model

The runtime has no interface of its own. `orbitd` runs one root session and writes it to disk;
everything that *drives* a session reads that directory and adds the one thing a file cannot:
a way to talk back. There are three such doors, and they differ only in what they need to exist.

| door | what it is | needs a service | can start a session |
|---|---|---|---|
| terminal | `orbitd run` and `watch` / `say` / `stop` | no — the files are enough | yes, `orbitd run` |
| browser | `ui/`: one static ES module (MoonBit + luna) served by the console | yes: a console process and a token | yes, `POST /api/sessions` |
| API | the console (`orbitd-console`), JSON over HTTP | yes: a console process and a token | yes, through a `Launcher` |

The browser never touches the disk: it is bytes served from the console plus `fetch` calls to
`/api/*`. The terminal never touches the network: it is the same binary that runs the session.
That asymmetry is deliberate — a browser cannot be given a filesystem, and a machine with no
daemon still needs a way to look at a run.

**One data model, including how the session was approached.** The directory now also answers
which harness ran it and which loop approached each delegated subtask: `meta.json` carries
`harness` plus the component digest, and `log/tasks/index.jsonl` carries the harness of every
delegated task. The API exposes both (`subtasks` on the session detail) and the browser renders
them, so a choice the model made at delegation time is visible without reading the transcript.

**One data model.** A session is a directory (`$ORBIT_HOME/sessions/<id>/`) and one process
owns it at a time (`flock`). Everyone who *displays* a session — the terminal door, the console
API, the browser timeline — reads it through `orbit-session`, so a change to the displayed
format is one change. The host has its own reader (`host/src/sessions.rs`) because it owns the
writer side and the lock; the two must be kept in step, which is a known cost of the split
rather than a fiction of a single parser. A session the console starts is still that directory
plus a record of who started it — the launcher does not invent a second kind of session.

**Who writes what.** Every file has exactly one writer, and the writers fall into two classes:
the people-side (trusted input to the agent) and the agent-side (untrusted content for a
person).

| file | writer | read by | is it evidence? |
|---|---|---|---|
| `transcript.json` | the model (it reads it back each turn) | the model | no — the model's own memory |
| `human/inbox.jsonl` | a person: the console API or `orbitd say` | the host, read-only mounted into the agent | yes — the model cannot write it |
| `stop` | a person: the console or `orbitd stop` | the host | yes |
| `meta.json`, `log/` | the host | the console, `orbitd show` | display only |
| `exec.jsonl` | the host, chained | `orbitd watch`, the console, `orbitd-audit` | the host's word; the model can rewrite it — see [limitations](limitations.md) |
| `usage.jsonl` | the gateway, chained | `orbitd-audit`, the console's quotas | yes, outside the sandbox's reach |
| `launches.jsonl`, `console-audit.jsonl` | the console | the console | yes — who started and stopped what |

**One resolution for the human side.** A launched session mounts its human directory read-only
at `/human`; a session started by hand keeps it under its own directory. Both are chosen by
`orbit_session::human_inbox_for` (deployment override, else the launched shape, else the
session default), because the three doors used to disagree about it and a message could land in
a file nobody read. [ADR 0006](adr/0006-console-control-plane.md) has the reasoning; the
deployment shapes — `none`, `local`, `k8s` — are in the console's own
[README](../console/README.md) and [deploying](deploy.md#the-console-optional).

## The contract

`kernel/wit-agent/world.wit` is the only contract that matters:

```wit
world orbit-agent {
    import executor;   // execute(shell, timeout-s) -> result<exec-result, string>
                       // execute-until(shell, timeout-s, stop-on)  stops on an output pattern
                       // execute-many(list<command>) -> list<result<exec-result, string>>
    import tasks;      // spawn/poll/wait/cancel/all over background work:
                       //   kind=shell  -> a command, output to a log file
                       //   kind=agent  -> another instance, on the harness it names
    import memory;     // read() -> string / write(transcript) -> result<_, string>
    import llm;        // complete(messages) -> result<string, string>
    import config;     // settings { max-turns, context-limit, max-cost-micros, harnesses }
    import meter;      // usage { input, output, cached tokens, cost-micros }
    export agent;      // run(task), prompt(), version()
}
```

Every one of those signatures is a deliberate choice, not a convenience:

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

### Harnesses: one loop, a policy per component

The loop is one implementation (`kernel/loop/`); a **harness** is a thin entry package that
gives it a policy and a component of its own. Two ship today: `minimal` (no extra policy,
what a run loads unless told otherwise) and `plan` (asks for a short numbered plan first and
re-states its position every third turn).

Which harness approaches a subtask is the **model's** decision, made when it delegates:

- the operator loads a named set: `ORBIT_HARNESSES="plan=dist/orbit-harness-plan.component.wasm"`;
- `tasks.spawn(kind = agent)` carries `harness` and **must** name one of them — a missing or
  unknown name is a refused turn that lists the set, and a `shell` task may not name one;
- `config.current().harnesses` gives the model the names and one-line hints, which the shared
  prompt renders as a capability notice;
- the host loads each component with the **same linker**, so a harness has the same seven
  imports and no WASI; the tree budget, the credential boundary and the ledger are runtime
  properties that no choice of loop can change;
- `log/tasks/index.jsonl` records which harness ran which subtask, and every `meta.json`
  (the root's and each sub-agent's) carries `harness` plus `component_sha256`: the loop's
  name and the digest of the bytes that ran it. Recorded is not pinned — only
  `ORBIT_AGENT_SHA256` pins the run's own component.

The root session's harness is the component the run was started with (`minimal`). Each level
chooses for the next; the rule is recursive and every edge is recorded. [ADR
0008](adr/0008-harness-selection.md) records what this deliberately does not do: no hot swap,
no plugin market, no per-harness digest pin yet, no fuel.

## How a step flows

```
orbitd run "task"                      ← one process, one root session, one Store
  ├─ one Store<HostState> + one component instance
  ├─ takes an exclusive lock on the session directory
  ├─ binds the seven imports and calls the guest's run(task)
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
                 host: bash -lc in its own process group and user+PID namespace;
                       the deadline kills the group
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

That one thing matters because a model can spawn sub-agents. Each
sub-agent is another instance with its own store; a thread per sub-agent would cap parallelism
at the thread count and cost a stack each. On the async ABI they are fibers — measured in
`host/tests/concurrency.rs`, six sessions parked on a command finish in ~1.4 s with the
thread count unchanged.

What the shipped CLI does *not* do today is use it for concurrent root sessions: `orbitd run`
is one root session per process by design, because how many independent tasks run at once
belongs to the operator (more containers), not the runtime. The instances that do use it are
sub-agents: a session tree's children are fibers parked on its driver thread, so a sub-agent
costs a store and a fiber, not a thread. For a root session that never delegates, the async ABI
is a cost paid ahead of the capability:

| | sync ABI | async ABI (now) |
|---|---|---|
| threads for one session | 1 | 9 measured (main + tokio workers = cores) |
| component | 96 KB | 184 KB (+41.5 KB was the async runtime alone) |
| static host | 11.2 MB | 12.7 MB |
| wasmtime feature | `component-model` | `component-model-async`, which its own docs still call *"very incomplete"* |

That trade is deliberate and recorded in [ADR 0002](adr/0002-rust-host.md): keep the
substrate for model-spawned sub-agents, and keep a test that fails if the pooling property
ever regresses.

## What the toolchain actually allows

Each of these was measured, not assumed (wasmtime 48.0.11, MoonBit 0.1.20261126,
wit-bindgen 0.64.0, wasm-tools 1.264.0). Full reasoning in
[ADR 0001](adr/0001-kernel-boundary.md) and [ADR 0002](adr/0002-rust-host.md).

| Question | Answer |
|---|---|
| Can MoonBit emit a component? | **Yes**: `wit-bindgen moonbit` + `wasm-tools component embed/new`. `wasmtime run --invoke 'add(10,20)'` → `30`. |
| Can stock `wasmtime` serve custom imports? | No. Only WASI; a custom import needs an embedded host — which is why `orbitd` exists. |
| Can the guest spawn a process or open a socket? | No. WASI has no `spawn`; preview1 under wasmtime has no usable `sock_open`. |
| `wasi:http` from the guest? | Reachable from a component in principle, but the outgoing handler is an `async` WIT function. |
| `async func` from MoonBit? | **Yes, and it is what this runtime uses.** All eleven imported/exported functions that can wait are `async func`; the host serves them with concurrent host functions. Since wasmtime 48 `component-model-async` is a **default cargo feature** (the engine still has to enable it explicitly), and wasmtime's own docs still call its support *"very incomplete"* — both statements are true and the risk is carried deliberately. See [docs/async-wasi.md](async-wasi.md). |
| `stream` / `future` from MoonBit? | **The bindings exist** (wit-bindgen 0.64 generates `@async-core.Stream[T]` / `Future[T]`, measured), so the blocker is no longer the ABI surface but the runtime semantics streaming needs. Not used yet; see roadmap. |

So `llm`, `executor` and the exports are **async**, and the rest (`memory`, `config`,
`meter`) stay synchronous because they never wait. Measured: two sessions that each sleep
1.5 s finish in 1.66 s together when driven by one process, and two 1 s commands issued in
one turn take 1.01 s instead of 2.02 s.

