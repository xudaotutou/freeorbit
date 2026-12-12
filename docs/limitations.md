# Honest limitations

- **We pay for async ahead of the capability that needs it.** The shipped CLI runs one root
  session per process, so the async ABI's only real benefit — many instances on one bounded
  thread pool — is not used for concurrent root sessions. The instances that park on that
  pool are sub-agents, which is what it is there for: each sub-agent is another instance of
  the component in the same session tree. Meanwhile it costs ~41 KB of component, ~0.8 MB of
  host and a dependency on a feature wasmtime calls incomplete.
- **The async ABI is wasmtime's, and its support is still documented as incomplete.** Since
  wasmtime 48, `component-model-async` is a **default cargo feature**, so it no longer has to
  be named to get the bindings; the embedder still has to switch it on for the engine
  (`Config::wasm_component_model_async(true)`), which this host does. wasmtime's own docs still
  call its support *"very incomplete"* and a handful of edge cases are marked `should_panic`
  in its tests. It is what this runtime is built on now, so that risk is carried: the ABI can
  change under us.
- **One container, one human task.** `orbitd` runs one root session; a session tree
  (sub-agents) lives in that process; several tasks are several containers, never a built-in
  scheduler. The spend ceiling is the tree's; what stays per process is retries and the
  log/restart story.
- **Process ownership is enforced, and that changes one workflow.** The host declares itself
  a child subreaper and sweeps after every command: anything that reports the host as its
  parent but belongs to no command is killed and reaped. So a `setsid` escapee no longer
  survives its parent, and the sweep cascades through its children. The narrower boundary
  that remains: a process whose parent is *still alive* is not a stray yet, so it is only
  reclaimed once that parent exits (which the group kill guarantees) or at session end. A
  per-command cgroup or PID namespace would close even that, at a cost rootless deployment
  does not justify here.
- **The model's commands no longer share the host's PID namespace, when the host allows it.**
  Each command runs in its own user+PID namespace (`busybox unshare`, measured +1.38 ms per
  command), so a broad `pkill -f` can no longer signal `orbitd` itself — the incident that
  once killed a benchmark run. Inside the namespace `id` reports `nobody` (the uid is
  unmapped there); file ownership is unchanged. A host that forbids nested namespaces (some
  Kubernetes policies, older kernels) degrades to the shared namespace and `orbitd doctor`
  says so. What this does **not** separate is the filesystem (same uid, same session
  directory) and the network; those still need a second sandbox, which ADR 0004 has the
  numbers for.
- **Shell backgrounding is not a lifecycle.** `nohup cmd &` inside a command has no owner, so
  the next sweep takes it. That is deliberate — the `task` action is the managed way to keep
  work running, with a handle, a log and a deadline — but it means a model that backgrounds
  work with `&` will find it gone.
- **`orbitd` is 13.0 MB of Rust** (static musl), the gateway is 2.7 MB of MoonBit (static, linking
  OpenSSL for TLS), and each component is about 200 KB because it
  ships MoonBit's async runtime. The host is the price of embedding wasmtime.
- **The transcript is rewritten wholesale every turn.** Fine at these sizes; a very long
  session would want a log-structured format.
- **Retries are one process's, not a tree's.** A rate limit or a 5xx is retried with backoff,
  honouring `Retry-After` and capped at 60 s (`ORBIT_LLM_RETRIES`, default 3), but each process
  retries on its own: there is no tree-wide retry budget. The **spend** ceiling, unlike this,
  is shared by the tree ([budget](../host/src/budget.rs)) — the two are separate mechanisms.
- **The human's side is read-only to the session, and that is the wall.** Every command used
  to inherit `$ORBIT_INBOX`, the absolute path of the human's write surface, so
  `echo '{"pwned":1}' >> "$ORBIT_INBOX"` appended a line the host drained back as
  `[human] ...`: the model speaking in a person's voice. Three things changed: the variable is
  gone from the command environment (only `$ORBIT_TRANSCRIPT` and `$ORBIT_SESSION_DIR` remain,
  and both inbox names are stripped even when the deployment exports them), the host reads
  `<session>/human/inbox.jsonl` or `$ORBIT_HUMAN_DIR/inbox.jsonl`, and the shipped manifests
  mount that directory **read-only** into the agent container. So a model that guesses the path
  still cannot write it. Every path sets it: both manifests, `container/run.sh` (one directory
  per session under `$STATE_DIR/human/<session>`), and both launchers (a per-session directory
  mounted at `/human:ro`). What remains: a deployment that starts the runtime by hand with no
  `ORBIT_HUMAN_DIR` falls back to the session directory, where the model can write — the
  binary alone cannot tell a careful deployment from a careless one.

- **A disposable workspace is the default only where the console starts the session.** `run --ephemeral` copies
  the tree in and returns a diff, so `rm -rf` costs the copy. But the *source* is still mounted
  where the session can reach it by absolute path unless the deployment mounts it read-only,
  and a copy is a copy: a large tree pays the copy cost, and a session that ignores `$PWD` and
  writes to `/work/...` writes to the real tree when that mount is writable. The shipped
  `compose.ephemeral.yaml` mounts the seed read-only, which is the version with a physical
  guarantee rather than a procedural one. The console's launchers always mount the seed
  read-only; `container/run.sh` keeps the writable mount by default (`EPHEMERAL=1` switches
  it), because "work in this directory" is that script's bargain.
- **Workspace hygiene is a step, not a boundary.** `scripts/workspace-scan.sh` reports the
  credential files it knows about (`.env*`, private keys, `.npmrc`, `.git-credentials`, cloud
  credential files, key material, tokens in `.git/config`, sockets) before a container starts,
  and `STRICT=1` refuses to start. It is a scanner: a secret it does not recognise, or a
  workspace mounted by something other than `container/run.sh`, is not covered.
- **A harness is chosen at delegation time, and that is the only time it is chosen.** There
  is no hot swap: a session keeps the loop it started with, and a subtask keeps the loop it
  was delegated with. `ORBIT_HARNESSES` is a launch-time list of files — no registry, no
  signature policy, no pull. Only `ORBIT_AGENT_SHA256` pins a component (the run's own); a
  second harness is loaded without its own digest being pinned — though every record now
  carries the digest that actually ran, so a wrong harness is at least visible afterwards. And the claim
  that model-chosen harnesses beat a fixed one is **not measured yet**: the machinery, the
  two loops and the three-arm runner (`bench/harness-arms.sh`) exist, the numbers do not.
- **`make bindings` output ordering is not stable.** wit-bindgen emits the same code in a
  different order between runs, so regenerating churns `kernel/gen*` and `kernel/interface/`
  with reorder-only diffs. Validate the component afterwards; do not read a reorder as a
  semantic change.
- **The provider key is long-lived.** It is unreachable from the sandbox, and it still exists
  as a long-lived secret in the deployment: model providers do not mint per-session tokens.
  "Exposure eliminated" is the honest claim, not "key eliminated".
- **The session layout has two readers.** `orbit-session` is what the terminal door, the console
  API and the browser read; `host/src/sessions.rs` is what the host uses to take the lock, write
  `meta.json` and list sessions. Both parse the same small layout, so a new field has to be
  added in two places and both suites have to pass. Folding them would mean the host depending
  on the reader it feeds — worth doing only if the format grows.

- **The exec record is the host's word, not a proof against the model.** Every command the host
  starts is written to `<session>/exec.jsonl` as a hash-chained line, so a person can see what
  ran instead of what the model says it ran, and an edit breaks the chain where it happened.
  But the file lives in the session directory, which must be writable (the transcript is
  there), and the host and the model's commands share one container and one uid: a model that
  deliberately rewrites the record can. It catches accidents and after-the-fact edits; it is
  not accountability against a hostile model. That needs the executor outside the sandbox —
  [ADR 0004](adr/0004-execution-boundary.md)'s second boundary, with its four triggers.

- **The audit chain proves the ledger was not edited after the fact, and nothing more.** Each
  line carries `prev`/`hash`, so a changed digit or a deleted line is reported where it
  happened; `orbitd-audit seal` catches the tail truncation a chain cannot. It does not prove
  that nothing was *left out*: a gateway that never wrote a line leaves a perfectly valid
  chain, and a gateway that was modified could write a valid-looking one. Attribution is still
  "the model did it" — a session has no per-user identity inside it. The transcript remains the
  model's draft, not evidence.
- **The runtime has no per-command egress policy.** The credential is outside it (see
  [the gateway](operations.md#the-credential-gateway)), but the network is not: a command can
  still reach the internet. `unshare -n` is denied inside the container, so closing this at
  runtime needs a per-command namespace we cannot create or a microVM platform that provides
  one. On Kubernetes the opt-in first step is `deploy/networkpolicy.yaml`, a Pod-level step a
  person applies; the enforcement is the CNI's (`kind`'s default does not enforce one) and it
  is untested on a cluster that enforces one.
- **The gateway is a loopback HTTP server, and it does not authenticate the caller.** It
  shares the agent's network namespace, and that namespace includes the model's commands, so
  a command can `POST 127.0.0.1:18990/v1/chat/completions` directly: the call is forwarded,
  the tokens are spent, and the host's tree budget is not in that path. The gateway appends a
  ledger line for each forwarded call ([audit](audit.md)) — a failed append is only a 500
  under `ORBIT_AUDIT_STRICT=1` — so the spend is visible even when it is outside the ceiling.
  An authenticated channel is hard when the host and the commands
  share one uid — a token a command can read is not a secret
  ([ADR 0003](adr/0003-isolation-gateway.md)) — so a gateway-side spend ceiling is the cheap
  backstop, and it is on the [roadmap](roadmap.md).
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
- **The console starts sessions but does not supervise them.** A launched container or Pod is
  recorded in `launches.jsonl` and can be stopped from the UI; there is no restart, no health
  reconciliation, and no per-user quota yet. `ORBIT_DONE_FILE`'s handshake is not wired into the
  launcher, so a gateway container outlives its agent until someone stops the session.
- **The budget is per session tree, not per fleet.** Two root sessions (two containers) have
  two ceilings; a fleet-wide ceiling would need an external counter and was deliberately
  dropped with the shell runtime.

