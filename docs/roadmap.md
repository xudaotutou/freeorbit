# Roadmap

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
  the container is a trust boundary again; see
  [ADR 0003](adr/0003-isolation-gateway.md).
- **a disposable workspace, and the answer to `rm -rf`** — `--ephemeral` copies the tree in
  and returns a `workspace.diff`; `--apply` carries edits and deletions back, and only a
  person can pass it. `host/src/workspace.rs`, `tests/workspace_tests.sh` and the read-only
  seed in `deploy/compose.ephemeral.yaml` pin it; the residual limit is in
  [limitations](limitations.md). jj's machine-local `.jj/` is not copied in, and the diff
  ignores `.jj/` and `.git/` on both sides, so a session's scratch history never becomes the
  patch a person is asked to apply.
- **jj as a sandbox tool, not a host pipeline** — `container/Containerfile.toolbox` (jj
  0.48.0, bash, ca-certificates, deliberately no git), built by `make image-toolbox`, plus a
  `skills/jj` catalog entry. The shipping image is unchanged, and the proposal it came from
  is adjudicated in [ADR 0007](adr/0007-tools-and-verification.md).
- **per-command process isolation** — each command runs in its own user+PID namespace
  (`busybox unshare`, +1.38 ms measured), so a broad `pkill -f` can no longer signal
  `orbitd`; a host that forbids nested namespaces degrades to the shared namespace and
  `orbitd doctor` says which mode is active (ADR 0004, revision v0.15).

Settled, so it stops being re-litigated: **the model's commands run in the agent's own
container** ([ADR 0004](adr/0004-execution-boundary.md)). Moving them into a second
sandbox costs +1–3 ms per command at best (or +96 ms through `podman exec`, measured, with
timeouts that do not kill the far side) and buys command egress control and per-sub-agent
isolation. The ADR records the four triggers that would reopen the decision — an actual
requirement for `--network=none`, per-sub-agent sandboxes, a microVM platform, or an
incident from the shared PID namespace — and the phase plan if one fires.

What is actually next, in order. The first three are the security stack of
[ADR 0005](adr/0005-security-posture.md) in the order it argues for: economic authority,
credential issuance, then visibility — with the runtime-side features after them.

1. **A shared budget across a session tree.** Each sub-agent currently bills its own counters
   against the same ceiling, so N children can each spend the full budget. A shared
   `Arc<AtomicU64>` across the tree is the missing accounting, and the driver already exists to
   carry it: this is the "economic authority" copy problem, not bookkeeping.
2. **Credential issuance, as a platform capability.** Short-lived, per-repository tokens
   (GitHub App installation tokens, OIDC → STS) are what makes "no long-lived key in the
   workspace" true by construction. The runtime should not grow an issuer: it should accept
   what a platform mints. Model-provider keys cannot be made ephemeral — see ADR 0005 — which
   is why the gateway stays the answer for that one.
3. **An audit trail that covers what ran, not only what was spent.** The gateway ledger is
   implemented: one hash-chained line per forwarded call, an independent verifier
   (`orbitd-audit verify/summary/export/seal`), attribution, and the console's own launch
   records. The host's `exec.jsonl` is chained the same way, but it lives in a directory the
   model can write, so "who can prove what happened" still ends at the gateway. Making the
   host's record tamper-evident needs a signing or witness route outside the sandbox, or
   ADR 0004's second execution boundary.
4. **Streaming, if it ever earns its keep.** The capability it was meant to deliver — reacting
   to output *while* a command runs — is now `stop_on`: the host watches the output and kills
   the group on a match, measured at 0.6 s for a command that would otherwise run 10 s. A real
   WIT stream would additionally need wasmtime's low-level `StreamProducer` plus
   `Config::concurrency_support`, and the guest cannot observe mid-command anyway (it is
   single-threaded inside `execute`). So it stays unimplemented, with a reason rather than a
   hope.
5. **Command egress control.** The credential is out of the sandbox but the network is not, and
   `unshare -n` is denied inside the container (measured). The two honest options are a second,
   network-less executor container — which costs ~100 ms per command as an RPC (measured) and
   puts a layer between the model and its machine — or a microVM platform that supplies
   per-sandbox egress. Neither is taken yet; the gateway is where agent traffic already
   converges, so it is the natural place to add a policy when one is chosen.
6. **Several sessions as ordinary orchestration**, now underway as the console's `Launcher`
   backends ([ADR 0006](adr/0006-console-control-plane.md)): the runtime still does not grow a
   scheduler — the console starts one container or Pod per session, and a `NoopLauncher` keeps
   a read-only deployment working. Originally: a compose file / systemd
   unit per host so "run four tasks" is four containers. Starting four sessions is a shell
   one-liner; losing one to a wedged or mis-recorded task is unrecoverable, so the task
   lifecycle and budget work above comes first. The runtime still does not grow a scheduler for
   it.
7. **Keep the image job honest**: it is manual/`v*`-only by design, and it now runs on a tag —
   green on `v0.14.0` (musl build, `version`, `doctor`, an offline session, and the gateway
   refusing to start without a credential). The next tags should keep paying that cost so the
   path cannot rot.

## Deliberately not built

- **An approval step inside the loop.** It would make the harness decide, which is the one
  thing Freehand's design refuses. The gate belongs in the environment: no credential, no
  route, a workspace that can be thrown away, deployment files reviewed by a person.
- **A scheduler.** One process, one session; several sessions are several processes or
  containers.
- **A credential issuer in the runtime.** Minting tokens is a platform property; the runtime
  consumes what it is given.
- **A memory compactor.** The model owns its memory; deleting stale context is its decision.
- **A second execution boundary**, until one of the triggers in
  [ADR 0004](adr/0004-execution-boundary.md) fires.
