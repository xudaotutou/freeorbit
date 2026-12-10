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
  the container is a trust boundary again. 25 offline checks; see
  [ADR 0003](adr/0003-isolation-gateway.md).

Settled, so it stops being re-litigated: **the model's commands run in the agent's own
container** ([ADR 0004](adr/0004-execution-boundary.md)). Moving them into a second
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
5. **Keep the image job honest**: it is manual/`v*`-only by design, and it now runs on a
   tag — green on `v0.8.0` (musl build, `version`, `doctor`, an offline session, and the
   gateway refusing to start without a credential). The next tags should keep paying that
   cost so the path cannot rot; the local recipe is verified separately on AlmaLinux 9 with
   podman 5.8.2 (hardened flags, keyless session through the gateway).
