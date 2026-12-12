# ADR 0002 — an embedded Rust host, and a guest that owns the whole loop

Status: accepted and implemented in v0.4 for the agent runtime; the pure kernel runtime
remains as the no-Rust path. Builds on [ADR 0001](0001-kernel-boundary.md).
Date: 2026-12-08

## Context

v0.3 runs the kernel as a component under stock `wasmtime run --invoke`, one process per
step, with the shell driver owning the loop, the model HTTP call and command execution.
That is honest but it leaves three things on the table:

1. **One process per step.** A few ms each, and no warm state between turns.
2. **The loop lives in the driver.** The guest compiles one reply at a time; it cannot
   itself ask for a command, because it has no import that could run one.
3. **The model call lives in the driver**, because the guest has no socket.

A Rust host changes all three without changing the philosophy: the model still decides
everything, and the host still only provides capabilities. It also restores the original
sketch's `local:runtime/executor` and `local:runtime/memory` imports — which the stock
`wasmtime` CLI cannot serve, but an embedded host can.

## Decision

Ship a second runtime, `orbitd`, a single Rust binary that embeds `wasmtime` (48.x) and
hosts the component in-process.

**WIT v0.2** grows imports, and the guest gains the loop:

```wit
package freeorbit:kernel@0.2.0;

interface executor {
    record exec-result { exit-code: u32, output: string }
    /// Runs bash -lc in the sandbox workdir; the timeout is the guest's choice.
    execute: func(shell: string, timeout-s: u32) -> result<exec-result, string>;
}

interface memory {
    /// The conversation as the guest wants it: read it, then write back a new one.
    read: func() -> string;
    write: func(transcript: string) -> result<_, string>;
}

interface llm {
    /// One completion; the host owns transport, retries and usage accounting.
    complete: func(messages: string) -> result<string, string>;
}

interface api {
    /// The whole agent: the guest loops until done and returns its summary.
    run: func(task: string) -> result<string, string>;
}

world orbit-kernel {
    import executor;
    import memory;
    import llm;
    export api;
}
```

Notes on the shape:

- **Imports are synchronous.** wasmtime blocks a guest call by suspending the host call;
  `tokenizer::process`-style blocking imports are the simple, well-trodden path. MoonBit
  cannot yet use component-model `async func` (its own `async` needs custom
  `moonbitlang/async` host imports), so sync imports are what the language can consume
  today. Real `stream`/`future` waits on MoonBit, not on our design.
- **`llm.complete` rather than `wasi:http`.** `wasi:http`'s outgoing handler is async in
  WIT, which the guest cannot await yet. Putting the HTTP call behind a sync import keeps
  the guest loop synchronous and still leaves transport out of the model's hands.
- **`memory` is a read/write pair, not an append log.** It keeps the guest's freedom to
  rewrite its own transcript — the centre of Freehand's design — while the host stays the
  only writer to disk.

**Host side** (`host/`, Rust):

- `wasmtime::component::bindgen!` generates the host traits; `executor` runs
  `tokio::process::Command` under a deadline and kills the process group on timeout;
  `llm` does an HTTP call with retries and returns the completion plus usage; `memory`
  reads/writes the session transcript with an atomic rename.
- One `orbitd` process per session, one warm `Store` + `Instance`. A session is still a
  directory, so `--resume` and cross-node moves keep working unchanged.
- The shell driver keeps a `--no-daemon` path that calls the component one step at a time,
  so a host without the Rust binary still works (air-gapped, tiny nodes). The two runtimes
  share the same WIT contract for the parts they both support.

**Deployment**: `orbitd` is a static-ish musl binary next to `wasmtime`'s CLI in the
container; `podman run --rm` with a mounted session directory is still the unit of work.

## Consequences

Good:

- The loop, the memory policy and the tool decisions move **into the guest**, which is
  what the first sketch wanted: the host injects capabilities, not decisions.
- One process per session instead of per step; no `--invoke` wave-encoding, no WAT
  unescaping — the host takes typed values from the component directly.
- `exec` gains a structured result (`exit-code` + output) and the guest owns timeouts.

Bad, and accepted:

- A Rust binary (~10–20 MB with wasmtime) enters the deployment, and the container image
  grows from ~30 MB to ~80 MB. That is the price of in-process capability injection.
- Two runtimes to keep honest (CLI path and embedded path). Mitigation: the CLI path is
  the reference, and the offline suite runs both.
- The guest is trusted to end its own loop: a hung or looping guest needs a host-side turn
  and wall-clock budget, which the host enforces around `run`.

## Implementation notes (v0.4)

Built as specified, with three details the plan left open:

- **`wasi:http` stayed out.** `llm.complete` is a synchronous import whose host
  implementation makes the HTTP call. It was kept sync because nothing waits on the host
  while one process serves one session; async *does* work (measured in
  [docs/async-wasi.md](../async-wasi.md): a MoonBit guest awaiting an async import, served by
  `func_wrap_concurrent` on a tokio host) and is the path for many-session hosts and
  streaming.
- **`timeout(1)` executes the deadline**, the same primitive the shell driver uses, so the
  host needs no signal handling or libc for it. The guest still chooses the timeout value.
- **Two components, not one.** `orbit-agent` (imports + `run`) is the embedded runtime;
  `orbit-kernel` (pure `step`/`prompt`/`version`) stays for the shell driver and for
  testing the protocol without a host. They share `kernel/src` for the logic that both use.

`make host-test` proves the guest loop offline: scripted model, real `bash` commands, a
transcript the guest rewrites, and a typed failure when the turn budget is exhausted.

## Revision (v0.4): the imports are async

The original decision kept every import synchronous because nothing waited on the host while
one process served one session. That changed when the runtime started hosting several
sessions per process and the guest wanted to fan work out. Measured first, then migrated:

- two 1 s commands issued together by the guest: **2.02 s → 1.01 s**;
- two sessions in one process, each waiting 1.5 s: **1.66 s together**, not 3.0 s serial;
- `orbitd` (static musl) **11.2 MB → 12.0 MB**; the agent component **96 KB → 137 KB**
  (it ships MoonBit's async runtime now).

`execute`, `complete` and `run` are now `async func`; `memory`, `config` and `meter` stay
synchronous because they are file/arithmetic work that never waits. The host serves the async
ones with `func_wrap_concurrent` (bindgen's `HostWithStore` form) and drives sessions inside
`store.run_concurrent`, one tokio runtime for the process.

The cost accepted: wasmtime's `component-model-async` is a non-default feature its own docs
call "very incomplete", and the host now depends on tokio.

## Alternatives rejected

- **Keep one process per step.** Simplest, but it cannot give the guest the loop, and it
  pays a process start per turn forever.
- **`wasi:http` in the guest.** Blocks on MoonBit component `async` support, and does not
  answer the exec question anyway.
- **Async host imports.** Would let a long command overlap with reasoning, but MoonBit
  cannot await them yet; adding them later is additive, behind a new WIT version.

## Revision (v0.5): the shell driver was removed

Two runtimes meant two semantics for budget, resume and errors, kept in step by hand, and
the shell one used a `mkdir` lock that a crash could leave stale. Its `fleet --tasks
--parallel` was also a scheduler in a command: the number of concurrent sessions belongs to
the operator (more containers) or, inside one task, to the model.

So the shell driver is gone, and the Rust host grew the commands it alone had:
`sessions`, `show`, `ship`, `adopt`, `kernel`, `doctor`, `prompt`, `--session`. The kernel
component became a **test fixture** — its logic was already inside the agent component, and
it survives as the zero-import example ADR 0001 rests on.

Consequences accepted:

- one process runs one session; several tasks are several processes, which also means
  separate budgets, logs and restarts;
- the session lock is `flock`, released by the kernel if the process dies;
- the image no longer needs `bash`, `curl` or `jq`;
- the budget is per session, because a shared fleet ceiling has no owner without a fleet.

## Revision (v0.6): background jobs

Long commands had one shape: run and wait, where `timeout_s` was the only lever. Freehand's
paper allows a long task to be waited on once or handed to the background, and the model
should decide which. The host now offers that with an owned handle instead of shell
backgrounding:

    spawn(shell, timeout-s) -> job            # returns immediately
    poll(id) / wait(id, timeout-s) / cancel(id) / all()

Design notes that are decisions, not incidental:

- **Output goes to `log/jobs/<id>.out`, and `poll` returns state only.** A ring buffer in
  the reply would re-send the same tail into the transcript on every poll; a file costs no
  memory in the host and the model already knows how to read a file.
- **Jobs are process-local.** After a restart or a `ship`/`adopt`, an old id is a typed
  "unknown job" rather than a claim that it is still running. A session never ends with a
  live job behind it: the runtime kills every remaining group on success, failure and panic.
- **The interface is all-async.** Mixing sync and async functions in one WIT interface is
  untested territory for the generated host traits; keeping one shape per interface avoids
  that entirely.
- **Caps are explicit numbers**: 8 running jobs, 16 retained records. A refusal is a typed
  error the model can read.

## Revision (v0.7): the host owns its whole process tree

Group kills left one hole: a command that calls `setsid` is in a new group, so the deadline
misses it, and once its parent died it was reparented to whatever init the deployment had.

The host now declares `PR_SET_CHILD_SUBREAPER` (a stable prctl; libc does not export the
constant for linux-gnu, so the module carries it) and sweeps after every command, on
cancel, on interrupt and before exit: any direct child that no command owns is killed and
reaped, in up to five rounds, so the tree collapses a level at a time.

Two details that decided the design:

- **Never `waitpid(-1)`.** tokio reaps its own children with pid-specific waits
  (`try_wait`/pidfd), so a blanket wait would steal them and make `Child::wait` fail with
  ECHILD. The sweep only ever waits on pids it has already identified as strays.
- **The container was already doing half of this.** `orbitd` is PID 1 in the image, so
  orphans already arrived there — but nothing reaped them, and the guarantee was accidental.
  The flag makes it explicit and portable to non-init deployments (systemd, compose, a
  library embedding).

A latency bug surfaced while testing this: the two output pipes were drained
*sequentially*, each with a 2 s cap, so a stray holding one of them delayed the sweep by up
to four seconds — the escapee lived four seconds longer than it should have. The drains now
run concurrently with a 500 ms cap (after a kill, a stray's output is not worth waiting
for), and a test asserts the escapee stops ticking within ~2 s of its deadline instead of
at session end.

Accepted consequence: shell backgrounding (`nohup cmd &`) has no owner, so the next sweep
takes it. That is the point — `jobs` is the managed alternative — but it is a behaviour
change worth stating.

## Revision (v0.8): early stop instead of streaming

Streaming looked like the next capability: output reaching the guest while a command runs.
Two measurements changed that. First, the guest cannot act mid-command — it is a single
async task awaiting `execute`, so "output while it runs" has no reader until the call
returns. Second, the host side of a real WIT `stream` is wasmtime's low-level
`StreamProducer` plus `Config::concurrency_support`, not a writer handle; that is a large
amount of coupled machinery for a capability nobody can consume.

What the model actually needs is to stop a long command as soon as its output shows the
failure: `execute-until(shell, timeout-s, stop-on)`. The host reads the pipes while the
command runs, matches the pattern, kills the process group, and returns the partial output
with `stopped-early`. Measured: a command that loops for 10 s stopped at 0.6 s.

The streams route stays open (`@async-core.Stream[T]` is generated and wasmtime accepts a
stream-returning import), but it is not required for this, and the roadmap now says so.

## Revision (v0.9): the model layer became the hard part

Once a run reached a real endpoint, the weakest code was the 100 lines that spoke HTTP to a
model. Three problems, in the order they bit:

- **No retries.** A single 429 ended the run. Free tiers rate-limit constantly, so this was
  the difference between "works" and "does not".
- **A rigid response parser.** `content` had to be a string, which rejects block arrays,
  reasoning-only replies and `tool_calls`; `finish_reason` was ignored entirely, so a reply
  cut off at the output limit came back as "not JSON" and the model had no idea why.
- **Nothing used what the endpoint advertises.** The context window was a fixed 128k even
  for a 32k model or a 524k one.

The host now owns a small `llm` module: two request shapes (Chat Completions, Anthropic
Messages), normalisation of text/finish/usage, classified errors with a stable code prefix,
retry with backoff and `Retry-After`, and context/pricing read from `GET /models` rather
than compiled into the binary. The WIT contract is unchanged — provider quirks stay on the
host side of it.

Deliberately not done: streaming responses (the protocol needs a complete JSON action),
tool calling (the JSON protocol already works and changing it deserves its own evaluation),
and a provider plugin trait (two shapes, not ten).

## Revision (v0.10): an audit against Freehand's paper, and what it found

Auditing this runtime against the Freehand paper (rather than against my own summary of it)
found that A1 and A2 were faithfully reproduced and **A3 was not**. Three findings, worst
first:

1. **The prompt promised a status line that did not exist.** It told the model "each turn
   you receive one status line with the turn number, the current context size and its limit"
   — and the transcript showed the model receiving only its task and tool output. A harness
   that lies to its model is worse than one that tells it less.
2. **Memory was pruned by threshold, by the harness.** `memory_keep` trimmed to the last
   12/24 messages at 75%/90% of the window. That is precisely the preset Freehand's ablation
   measured as +19% cost at unchanged accuracy. It also meant `keep` was harness output, not
   model input.
3. **The model could not manage its own memory at all.** Its shell edits to
   `transcript.json` were overwritten by the guest's in-memory copy on the next write.

Fixed in one pass:

- `meter.usage` gains `elapsed-ms`; every observation now ends with
  `[turn N | M msgs | ctx X/Y | A in / B out | $C | Ts]`, built from real provider usage and
  the model's own context window. The prompt describes that line accurately.
- `memory_keep` and the `keep` field are deleted. The only automatic trim left is the
  one-shot fallback when the provider answers "context too long".
- The transcript is the source of truth: the assistant reply is persisted before the command
  runs, the file is re-read after it, and the observation is appended to whatever the model
  left there. Commands inherit `ORBIT_TRANSCRIPT` / `ORBIT_SESSION_DIR`, and the prompt says
  so.

Verified end to end: a run where the model deletes two messages with `jq` shows the shorter
context on its next turn and the deletion still present at session end.

Still divergent, deliberately: Freehand ends a run on a prose reply (no tool call), we require
an explicit `done` action; and our transcript cannot carry image blocks, so the
"insert a screenshot into your own context" trick is unavailable until the message schema
allows non-string content.

## Revision (v0.11): why async stays, even though the CLI does not use it

An audit found an uncomfortable sequence: the async migration justified itself with "one
orbitd drives several agents without a process each" (`bf367d5`), and three commits later
"one runtime, one session per process" (`72a612d`) removed exactly that, so the shipped path
paid ~41 KB of component, ~0.8 MB of host, a thread pool sized by core count and a dependency
on a feature wasmtime calls *very incomplete* — for nothing.

It stays, for a reason that only appeared afterwards: **the model should be able to spawn
sub-agents**. A sub-agent is another instance of the same component on the same runtime; a
thread per sub-agent would cap parallelism at the thread count and cost a stack each, while
fibers on one pool keep it flat. That is the same property the session case needed, which is
why the removed fan-out work is reusable rather than wasted.

The distinction that makes this consistent with the earlier decision is *who decides*: the
removed `fleet` decided concurrency for the operator; sub-agents let the model decide inside
its own task, exactly as `execute-many` does for commands. The harness supplies the mechanism.

Guard: `many_sessions_share_one_bounded_thread_pool` fails if instances ever become
thread-per-instance again, which would silently delete the reason for the async dependency.

## Revision (v0.12): sub-agents the model spawns

The async ABI was justified by a capability that did not exist yet. It exists now.

`subagents` is a seventh import with the same shape as `jobs` — spawn/poll/wait/cancel/all —
over a different object: another instance of the same component, with its own store, its own
transcript directory under the parent's session, and its own job table. A reply says
`{"action":"subagent","op":"spawn","task":"…"}` and the model holds a handle.

Two constraints shaped it, both found by measurement rather than design:

- **`run_concurrent` cannot recurse.** wasmtime's guard is thread-local, so it fires even for
  a different store: a parent inside its own event loop cannot drive a child. Hence a driver
  thread per session tree.
- **One driver thread is enough.** The guard is set and reset around each poll, so a
  single-threaded executor multiplexes many children: four sub-agents plus the parent run on
  10 threads, where one session alone was already 9. A thread-per-child design would have
  deleted the reason for the async dependency.

Cancellation needed care because aborting a future skips its cleanup: `cancel` kills the
child's process groups, aborts the run, then writes the child's own `meta.json` — and is
idempotent, since a session ending cancels every child, finished ones included.

Caps are explicit and configurable: 4 concurrent sub-agents, depth 2 (`ORBIT_MAX_SUBAGENTS`,
`ORBIT_MAX_SUBAGENT_DEPTH`), so a spawn cannot fork-bomb the machine. Not yet shared: the
budget — each child bills its own counters against the same ceiling.

## Revision (v0.13): the human channel, and what the async ABI is finally used for

Until now a session could only be started, never spoken to. The async ABI was justified by
sub-agents, which do not exist yet; the human channel is the first shipped use of it.

Two surfaces with one writer each, because the transcript already has an owner:

- the guest writes `transcript.json` (it reads it at the top of a turn and writes it back
  after the reply), so anything written there by someone else between those two points is
  lost — measured, the window is the whole model call;
- a person writes `inbox.jsonl`, append-only, and `control.recv(timeout-s)` is the guest's
  only way to read it.

`recv` is an async import that a background coroutine parks on for the life of the run, so
waiting for a human costs no thread and no guest time — the thing the async ABI is for. A
spike settled the two questions that decided the design, before any of it was built:

1. a background coroutine's host call does run while the main coroutine is inside its own
   (background `execute` returned at +0.73 s while the main one ran to +2.23 s);
2. a coroutine still parked when the main task returns does not hang `run_concurrent`
   (0.21 s, exit 0) and its command is killed by `kill_on_drop`, leaving no process behind.

Stopping a command is deliberately *not* a WIT call. The human touches `<session>/stop`; the
host kills that command's process group and returns exit 130 as an ordinary tool result, so
the run continues and the model can read what happened. A brake for a person is not a
capability for the model — the same line the paper draws when it refuses to give the model an
interactive terminal.

## Revision (v0.14): jobs and sub-agents were the same interface, so they are one

`jobs` and `subagents` had the same five operations, the same three terminal states and the
same handle record; only the success payload differed (`exited(u32)` vs `finished(string)`).
Two copies of one lifecycle meant two caps, two cleanup paths, and — concretely — the same
stale-signal bug found and fixed twice.

They are now one `tasks` interface with `kind: shell | agent`. What stayed distinct is what
actually differs, and it stayed in the payload rather than in the verbs:

- cost: a shell task spends CPU, an agent task spends tokens every turn;
- output: a shell task's `at` is a log path and its `done` carries an exit code; an agent
  task's `at` is its session directory and its `done` carries the summary;
- nesting: only agent tasks have a depth or need the driver thread.

`exec` keeps its `background: true` sugar, but it now compiles to the canonical task spawn,
so the guest sees one action shape. `{"action":"job",…}` and `{"action":"subagent",…}` remain
accepted as aliases (the old names implied the kind), which is why the existing suites passed
unchanged apart from their expected wording.

The model-facing surface went from four action kinds to three: `exec` (run and wait), `task`
(get a handle), `done`.
