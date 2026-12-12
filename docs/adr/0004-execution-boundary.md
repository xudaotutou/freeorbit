# ADR 0004 — Where commands run: in-process, and why it stays that way for now

Status: accepted (decision recorded; not scheduled)
Date: 2026-12-10

## Context

FreeOrbit runs the model's commands with `bash -lc` **inside the same container as
`orbitd`**. That is the design that was shipped, and it looked wrong the moment the
credential question came up: a container that holds both the agent's loop and the model's
commands cannot hide anything from those commands.

Three arrangements were designed and measured before this decision was written down.

## The three paths

### A. Two containers: agent loop in one, commands in another (rejected)

The agent calls out to a shell service over a socket or `podman exec`.

Measured on AlmaLinux 9 + podman 5.8.2, 20 runs:

| command | wall |
|---|---|
| local `bash -lc 'echo hi'` | 68 ms |
| `podman exec <c> bash -lc 'echo hi'` | 174 ms (+96 ms, ~2.5×) |
| `podman exec <c> /bin/true` | 164 ms |

and killing the `podman exec` client after a timeout leaves the process **alive in the
container** (measured: `ps` still listed it), so the deadline semantics the runtime
guarantees — kill the whole process group — would have to be re-implemented on the other
side.

Beyond the numbers, it puts a decider between the model and its machine: every command
becomes a request someone could gate. That is the one thing this project refuses to build.
Rejected on both counts.

### B. Loop-outside: the agent in the host, commands in the sandbox (designed, not built)

The wasm component stays where it is (it imports `executor`/`tasks` either way); only the
*implementation* of those two imports moves to a small `sandboxd` inside a container, over
a unix socket, with the container as `--network=none`.

This was designed in full: protocol (`exec`, `task_spawn`, `task_cancel`, `ping`), process
groups and `stop_on` moved into the daemon, path mapping (host path vs. path injected into
commands), failure modes (daemon crash, host crash, resume), a `Sandbox` trait with
`LocalSandbox` and `ContainerSandbox`, and a test plan. Estimated 3.5–5 days.

Its cost is real: +1–3 ms per command (unix socket round trip and framing), a new protocol
surface, the reaper and process-group logic duplicated inside the daemon, and a second
image. Its benefit is equally real: per-command egress control (`--network=none`), one
sandbox per sub-agent, and a seam for microVMs later.

### C. In-process, in the container (current)

`orbitd` and `bash` share the container. The model's command is a local child process:
same filesystem, same process tree, no RPC, no extra latency (42 ms per command measured,
of which 41 ms is `bash -lc` itself).

## Decision

**Stay with C.** Do not build B yet. Revisit on a trigger, not on taste.

The argument that made A and B tempting was the credential: with `ORBIT_API_KEY` in the
sandbox, one command could read it. That is now solved where it belongs — the key moved to
a gateway sidecar ([ADR 0003](0003-isolation-gateway.md)) that shares only the network
namespace. The container is a trust boundary again for the asset that actually leaked.

What remains unsolved is **command egress**, and it is worth being precise: closing it is
the one thing B buys that C cannot. But B is not free, and C is not broken — it is a known,
documented gap with a known remedy.

## Triggers — build B when one of these is true

1. **Per-sub-agent isolation is required.** Two sub-agents currently share a workdir and a
   PID namespace; giving each its own sandbox is a B-shaped change.
2. **Real egress control is required.** The only arrangement that can run commands with
   `--network=none` while the model call still works is loop-outside (the call is in the
   host). `unshare -n` is EPERM inside the container, measured, so there is no cheaper way.
3. **A microVM platform is adopted** (E2B, OpenSandbox, or our own). The `Sandbox` trait is
   the seam; adopting without it means rewriting the executor twice.
4. **The shared PID namespace causes an incident.** A broad `pkill -f` can already signal
   `orbitd` itself, because the task text is in its argv; a per-session PID namespace would
   close it, and that is B's Phase 2.

Triggers 1 and 4 are about correctness and isolation; 2 and 3 are about adopting a
platform. None of them is "the architecture would look cleaner".

## If B is scheduled: the shape it takes

| phase | content | verification |
|---|---|---|
| 0 | extract `Sandbox` trait + `LocalSandbox` from `agent_host.rs`/`tasks.rs`; behaviour unchanged | 226 checks unchanged |
| 1 | `sandboxd` binary (no wasmtime) + `ExecClient` + protocol; unit tests run without a container | ≥12 offline checks; p95 overhead < 5 ms |
| 2 | `ContainerSandbox` (`--network=none`, mounts, lifecycle), `ORBIT_SANDBOX=container`, second image | ≥8 container checks; no key in `env`/`/proc/1/environ` |
| 3 | docs, ADR revision, gated CI job | image verified on a tag |

Known constraints carried from the design: `podman exec` must **not** be the command
transport; the daemon has no credential and no host mount beyond the workdir and the session
directory; `stop_on`, process groups, the deadline kill and the subreaper sweep move with it.

## Consequences

- **The gap is documented, not fixed.** Command egress stays open, and
  [the limitations](../limitations.md) says so plainly.
- **The current arrangement is the cheap one.** No RPC per command, one image, one latency
  number a reader can predict.
- **The seam does not exist yet.** Extracting the trait now, with no consumer, would be
  speculative; when a trigger fires, Phase 0 is half a day and the rest follows the table
  above.
- **This decision is revisitable by evidence, not by argument.** A new measurement (a
  cheaper transport, a platform that hands us egress control for free) reopens it; a
  preference for tidier diagrams does not.

## Revision (after v0.14.0): process visibility is now separated, cheaply

ADR 0004 left the model's commands in the same PID namespace as `orbitd`, and recorded the
consequence honestly: a broad `pkill -f` could signal the runtime itself, because the task
text is in its argv (observed once, in the benchmark).

A measurement reopened that one dimension without touching the decision. Each command is now
wrapped in its own user+PID namespace (`busybox unshare -U -p -f --mount-proc`, an applet the
Alpine image already carries):

| item | measured (AlmaLinux 9, podman 5.8.2, project image) |
|---|---|
| constraints | uid 1000, `--cap-drop=ALL`, `no-new-privileges`, read-only rootfs: works |
| cost | `bash -lc "echo hi"` × 300: 6.85 ms → 8.23 ms (**+1.38 ms per command**) |
| visibility | `kill -0 <pid outside>` → `No such process`; `ps` shows only the command |
| file ownership | unchanged (files created inside are owned by uid 1000 outside) |
| uid inside | `nobody` (the uid is unmapped in the namespace) |

It keeps the process-group semantics intact: the wrapper is the group leader, so a deadline
still kills the whole group, and the namespace's init dies with it — which means an escapee
now dies with its command instead of being swept later.

What this does **not** do — and why the ADR's own decision stands:

- **The filesystem is still shared.** Same uid, same session directory. Separating it needs a
  second container or a different uid, both of which cascade into volume ownership.
- **The network is still shared.** Per-command egress control still requires the second
  sandbox whose cost this ADR measured (+96 ms via `podman exec`, +1–3 ms for the socket
  design).
- **It is per command, not per session.** Two commands of one turn cannot see each other,
  which is the point.

Fallback is explicit: a host that forbids nested namespaces degrades to the shared namespace,
`orbitd doctor` reports which mode is active, and `ORBIT_ISOLATE_COMMANDS=0` forces the old
behaviour. The subreaper sweep remains, and remains tested, for that fallback path.

The decision this revision does not change: commands still run in the agent's own container.
The four triggers this ADR recorded — an actual `--network=none` requirement, per-sub-agent
sandboxes, a microVM platform, an incident from the shared kernel — remain the conditions for
reopening the container-level question.

