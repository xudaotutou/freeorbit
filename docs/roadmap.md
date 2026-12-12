# Roadmap

Done, in the order it happened: one entry per tagged release, saying what changed the shape of
the project and linking the document that argues it. The prototypes before the first tag are not
in here; [ADR 0001](adr/0001-kernel-boundary.md) and [ADR 0002](adr/0002-rust-host.md) record what
they settled. Then what is actually next, then what is refused on purpose.

## v0.6.0 — one runtime, and async imports

The POSIX shell driver was removed: `orbitd` is the only runtime, one session per process, and
`sessions`/`show`/`ship`/`adopt`/`kernel`/`doctor` moved into it, including moving a session
between nodes with per-file hashes. The agent's WIT imports became `async func` served by one
tokio runtime, so a turn no longer blocks the host (two 1 s commands: 2.02 s → 1.01 s —
[async WIT](async-architecture.md)), and `execute-many` lets the model batch independent commands
in one reply. Background commands got the lifecycle they still have: the model holds a handle and
the host owns the process. A deadline now kills the command's whole **process group** (SIGTERM,
250 ms grace, SIGKILL), so a timed-out `make -j` cannot keep writing after the model was told it
stopped.

## v0.7.0 — the person can talk back

A person could start a session but not answer one. `control` added the human channel, the
transcript learned `[human] ...`, and a session reads its inbox at a turn boundary. The `meter`
gave the model the cost number Freehand's paper says it has, and a cleared transcript is honoured
instead of echoing stale context. Sub-agents arrived opt-in with a workdir each and one registry
per session — off in the environment, on by a flag, because an inherited variable must not start a
second model loop. **Process ownership** landed here: the host became a child subreaper and
sweeps anything reporting it as parent but belonging to no command, so a `setsid` escapee is killed
and reaped instead of leaking.

## v0.8.0 — the key leaves the sandbox

A measurement ended the "the container is enough" assumption: the model could read
`ORBIT_API_KEY` from its own `env` — and after the variable was dropped, from `/proc`. The key
moved to a gateway sidecar that shares only the network namespace, so the container is a trust
boundary again ([ADR 0003](adr/0003-isolation-gateway.md)).

**One task lifecycle** now serves background commands and sub-agents — spawn, poll, wait, cancel —
created on first use rather than with the session, and a stale signal no longer outlives its
process. The four-harness benchmark comparison landed too, which is where the polling tax this
harness pays got named ([benchmarks](benchmarks.md)).

## v0.9.0 — the gateway in MoonBit, and an image you can pull

The credential gateway was rewritten in MoonBit, because the language boundary is a trust
boundary. The first tag published an image to ghcr.io with provenance; Compose and a Kubernetes
Pod became the two deployment files; and the security posture became a written stack rather than a
feature list ([ADR 0005](adr/0005-security-posture.md)). A task's outcome started being appended to
`log/tasks/index.jsonl` as it happens and replayed on resume, so a restart turns "unknown task"
into "exited 0 at log/tasks/3.out" instead of leaving a crashed sub-agent saying "running".

## v0.9.1 — MIT, with the Apache copy the vendored runtime needs

The project was MIT; the vendored MoonBit async runtime is Apache-2.0, so its licence and
per-file headers ship beside it rather than being absorbed.

## v0.10.0 — one reader, and the forgery hole closed

`orbit-session` became the one crate that reads a session layout, for the terminal and the
console that was coming. The security work is the important part: a model could speak in a
person's voice (`echo '{"pwned":1}' >> "$ORBIT_INBOX"`), so the inbox variables were stripped from
the command environment, the human directory became a read-only mount with one owner, and session
state moved off the workspace volume. The skills catalog and the gateway ledger started here; a
luna spike proved a browser UI could render and react in a real DOM.

## v0.11.0 — the control plane ships

The console: a JSON API that lists, reads, messages and stops sessions and cannot be talked into
spending money, with a `Launcher` for `local` (podman/docker), `k8s`, and `none` so a read-only
deployment still works ([ADR 0006](adr/0006-console-control-plane.md)). Multi-user to the depth
that is honest — token, trusted-header or HS256-JWT identity; an owner per session; a 404 rather
than a 403 for someone else's; quotas; retention for the disposable copies
([multi-user](multi-user.md)). MCP tools through the gateway, so the client holds no credential.
The hash-chained ledger with an independent verifier (`verify`/`summary`/`spend`/`export`/`seal`),
and the disposable workspace: `--ephemeral` copies the tree in and returns `workspace.diff`,
`--apply` carries edits back, and only a person can pass it.

## v0.11.1 — a launched session keeps the manifest's properties

A session the console launched kept the hardened container's properties only by coincidence. The
launcher now builds the same mounts and environment the manifests do, so a launched session is not
a weaker session.

## v0.11.2 — the numbers are gated on the chain

`summary`/`spend`/`export` used to report numbers from a tampered ledger with exit 0. They now
refuse to (`--allow-broken` looks anyway), and a gateway call whose line cannot be written is a
500 with the setting named, not a silent 200.

## v0.12.0 — what actually ran

The transcript is the model's memory and `meta.json` is the outcome, so "which commands ran on
this machine?" had no answer but the model's own word. The host now appends one hash-chained line
per command to `<session>/exec.jsonl`, and the same verifier checks it, so an edit breaks at the
line it happened. It is the host's word, not a proof against the model: the file is in a
directory the model can write, and the limitation is written down rather than papered over
([audit](audit.md), [limitations](limitations.md)).

## v0.13.0 — the terminal door

`orbitd watch` / `say` / `stop`: what the full-screen TUI did, without the full-screen
application, so a machine with no service still has a way in and the same three actions compose
in a pipeline. One function now decides where a person's message goes — the console and the
terminal used to write different files, so a message sent to a console-launched session landed
in a file the host never reads while the terminal said it was delivered.

## v0.14.0 — the browser can start sessions, and the TUI is gone

`POST /api/sessions` and `DELETE /api/sessions/{id}` existed since the launcher landed, but only
curl could reach them. The page got a New-session form and a two-click Delete, and shows the
API's refusals verbatim — a read-only deployment answers 501 and the page says so in the
console's own words. The TUI was deleted in the same release: its reason to exist was being the
only interface, and the browser took one half while `watch`/`say`/`stop` took the other. The
wire test (98 assertions in jsdom) runs in CI.

## v0.15.0 — the command gets its own namespace, and a toolbox

Each command now runs in its own user+PID namespace (`busybox unshare`, +1.38 ms measured), so a
broad `pkill -f` cannot signal `orbitd` and `ps` shows only that command. A host that forbids
nested namespaces degrades to the shared namespace rather than failing, and `orbitd doctor` says
which mode is active ([ADR 0004](adr/0004-execution-boundary.md), revision). A separate toolbox
image — the shipped runtime plus jj 0.48.0, deliberately without git or a remote — gives a session
local history without adding tools to the image that ships
([ADR 0007](adr/0007-tools-and-verification.md)). The project licence moved to Apache-2.0, with a
`NOTICE` that carries what is bundled.

## v0.16.0 — the harness is a choice, and the budget is the tree's

The loop became a library and a harness became a policy component over it (`kernel/loop/`,
with `minimal` and `plan` shipping), so the operator loads a named set (`ORBIT_HARNESSES`) and
the **model** picks one when it delegates: `tasks.spawn(kind=agent)` must name a harness, an
unknown or missing name is a refused turn, and a shell task may not name one. Choosing a loop
cannot buy a capability — every harness is loaded with the same linker and the same seven
imports ([ADR 0008](adr/0008-harness-selection.md)). The choice is evidence, not a claim: the
session record carries `harness` plus the component digest, the task ledger names the harness of
every delegated task, `orbitd doctor` lists the set, and the console shows the loop on the
session and on each subtask.

The ceiling moved from the process to the tree: every agent under a session charges one counter
(`host/src/budget.rs`), so a sub-agent can no longer spend a budget its parent already used, and
`meter.cost-micros` reports what the tree has spent. A resumed session keeps what earlier runs
spent. The same pass removed the provider credential variables from every command's environment.

The experiment this exists for ships as a runner (`bench/harness-arms.sh`: minimal, plan, and
model-chosen) and is honestly labelled unmeasured until it runs against a frontier model. Also
new: `AGENTS.md` as the map an agent reads first, and `scripts/check-docs.sh` in `make check` so
links, page indexing, ADR headers and the published check counts cannot rot silently.

## Settled: the command runs in the agent's container

This one is not re-litigated: **the model's commands run in the agent's own container**
([ADR 0004](adr/0004-execution-boundary.md)). Moving them into a second sandbox costs +1–3 ms per
command at best (or +96 ms through `podman exec`, measured, with timeouts that do not
kill the far side) and buys command egress control and per-sub-agent isolation. The ADR records
the four triggers that would reopen the decision — an actual requirement for `--network=none`,
per-sub-agent sandboxes, a microVM platform, or an incident from the shared PID namespace — and
the phase plan if one fires.

## What is next

The first three are the security stack of [ADR 0005](adr/0005-security-posture.md) in the order it
argues for: economic authority at the gateway, credential issuance, then visibility. The
runtime-side features follow them.

1. **What the gateway may refuse.** It is an unauthenticated loopback server in the agent's
   network namespace, so a command can spend through it outside the host's tree budget (the
   ledger still records it). An authenticated channel is hard when both share a uid; a
   gateway-side spend ceiling is the cheap backstop. Decide before calling the economics done.
2. **Credential issuance, as a platform capability.** Short-lived, per-repository tokens
   (GitHub App installation tokens, OIDC → STS) are what makes "no long-lived key in the
   workspace" true by construction. The runtime should not grow an issuer: it should accept what
   a platform mints. Model-provider keys cannot be made ephemeral — see ADR 0005 — which is why
   the gateway stays the answer for that one.
3. **A record that is evidence, not just a record.** `exec.jsonl` exists and is chained, but it
   lives where the model can write, so "who can prove what happened" still ends at the gateway.
   Making the host's record tamper-evident needs a witness outside the sandbox — a signing
   route, an append-only sink, or ADR 0004's second execution boundary.
4. **Command egress control.** The credential is out of the sandbox but the network is not, and
   `unshare -n` is denied inside the container (measured). The two honest options are a second,
   network-less executor container — ~100 ms per command as an RPC (measured), with a layer
   between the model and its machine — or a microVM platform that supplies per-sandbox egress.
   On Kubernetes there is a cheaper first step: the session Pod has unrestricted egress by
   default and no NetworkPolicy is applied, so it can reach cluster services and, on a
   cloud, the node metadata service. `deploy/networkpolicy.yaml` is the opt-in first step now —
   a Pod-level step a person applies — but enforcement is the CNI's (`kind`'s default does not
   enforce one) and it is untested on a cluster that enforces one.
5. **Streaming, if it ever earns its keep.** The capability it was meant to deliver — reacting to
   output *while* a command runs — is now `stop_on`: the host watches the output and kills the
   group on a match, measured at 0.6 s for a command that would otherwise run 10 s. A real WIT
   stream would additionally need wasmtime's low-level `StreamProducer` plus
   `Config::concurrency_support`, and the guest cannot observe mid-command anyway (it is
   single-threaded inside `execute`). So it stays unimplemented, with a reason rather than a hope.
6. **A real browser in CI.** The wire test proves the DOM and the requests against jsdom; it does
   not prove rendering, layout or focus. A Playwright job is the missing half, and it belongs in
   CI because the development container has no `libglib`/`nss`.
7. **Keep the image job honest.** It is manual/`v*`-only by design and it now runs on a tag —
   green on `v0.15.0` (musl build, `version`, `doctor`, an offline session, and the gateway
   refusing to start without a credential). The next tags should keep paying that cost so the
   path cannot rot.

## Deliberately not built

- **An approval step inside the loop.** It would make the harness decide, which is the one thing
  Freehand's design refuses. The gate belongs in the environment: no credential, no route, a
  workspace that can be thrown away, deployment files reviewed by a person.
- **A scheduler.** One root session per process; one human task per container; several tasks
  are several containers. The console's `Launcher` starts them; the runtime still does not
  schedule them.
- **A credential issuer in the runtime.** Minting tokens is a platform property; the runtime
  consumes what it is given.
- **A memory compactor.** The model owns its memory; deleting stale context is its decision.
- **A second execution boundary**, until one of the triggers in
  [ADR 0004](adr/0004-execution-boundary.md) fires.
