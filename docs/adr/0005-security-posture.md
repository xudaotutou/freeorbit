# ADR 0005 — The boundary is a stack, and the container is its last line

Status: accepted
Date: 2026-12-10

## Context

The project said "the container is the trust boundary". That sentence is true about *isolation*
and misleading about *security*: it invites the reading that everything inside the container is
a security control, when most of what is inside is either a convenience (resource ceilings) or
a fallback (the container itself).

A review made the sharper claim: the money should be spent where the leverage is — on making
credentials short-lived or absent, and on making things unreachable — not on hardening a
sandbox that already contains a long-lived key. That is right, with four corrections this ADR
records, and it changes how the repository describes itself.

## Decision

**Security is a stack, ordered by leverage, and each layer has a failure mode.** The container
is the last line, not the first, and it is kept because the layers above it are procedures and
procedures get skipped.

| # | layer | mechanism here | failure mode | owner |
|---|---|---|---|---|
| 1 | **credential lifecycle** | the key lives in a gateway the sandbox cannot read; no other long-lived credential is meant to be present | key outlives its purpose, scope too wide, rotation forgotten | platform + operator |
| 2 | **reachability** | one directory bind-mounted, no `$HOME`, no docker socket, no ssh agent; the workspace scanner reports secrets before a run | a `.env`, `.npmrc` or `.git/config` token in the mounted directory | operator |
| 3 | **container** | rootless, uid 1000, no capabilities, no new privileges, read-only root filesystem | shared kernel; it stops namespace-level damage, not everything | deployment |
| 4 | **availability limits** | `--memory`, `--cpus`, `--pids-limit`, tmpfs sizes | none of these is a leak control; they keep the host up | operator |

The ordering is a statement about where to spend effort, not a claim that a layer can be
dropped. Layer 3 is what remains when layers 1 and 2 were done by a human who was in a hurry.

## Corrections recorded

### Limits split three ways, not two

| class | examples | what it protects |
|---|---|---|
| availability | memory, cpus, pids, disk, tmpfs | the host from the session |
| blast radius | concurrent tasks (`ORBIT_MAX_TASKS`), sub-agents (`ORBIT_MAX_SUBAGENTS`), depth (`ORBIT_MAX_SUBAGENT_DEPTH`) | how many independent actors can act at once, and how observable the session stays |
| economic authority | the spend ceiling, and the fact that it is currently **per session** | how many copies of the budget exist; each sub-agent has its own, which is why a shared budget is on the roadmap |

Calling all of this "authority" would blur the last one, which is the real gap.

### "Eliminate the key" is not available for the model provider

Cloud and repository credentials can be short-lived tokens minted per session (OIDC → STS,
GitHub App installation tokens). Model-provider keys are long-lived by construction: the
providers do not issue ephemeral tokens. So for the credential this runtime actually needs,
the achievable property is **unreachable from the sandbox**, not **nonexistent**. The slogan
worth keeping is: *exposure can be eliminated; existence must be minimised.*

That is what the gateway buys ([ADR 0003](0003-isolation-gateway.md)), and it is why the
gateway holds exactly one credential: other credentials should be minted, not sandboxed.

### Irreversible actions split three ways

| class | example | handled by |
|---|---|---|
| irreversible because a credential exists | `git push --force`, a production `UPDATE` | layer 1: the credential is not there, or the route is not there |
| irreversible because the workspace is real | `rm -rf` an uncommitted tree; editing `deploy/*.yaml` so the next deployment runs the model's version | a **disposable workspace** (copy in, throw away, take a diff out); an approval prompt cannot fix this |
| irreversible because authority was deliberately granted | a deploy token, a production connection string | a gate, outside the runtime, with a person on it |

Only the third class needs an approval gate, and this runtime does not provide one.

### The gate and the philosophy conflict, and that is stated, not hidden

Per-command approval is "the harness decides", which this project refuses. The replacement is
an *environmental* gate: no credentials, no route to production, a workspace nobody minds
losing, deployment files reviewed by a person. A user who needs an approval step on actions
should put it outside the runtime (a CI gate, a review queue), not inside the loop.

## What was added as a result

- **`scripts/workspace-scan.sh`**, run by `container/run.sh` before a session: reports `.env*`,
  private keys, `.npmrc`/`.netrc`/`.git-credentials`, cloud credential files, key material,
  unix sockets in the workspace, and tokens embedded in `.git/config` remotes. Warns by
  default; `STRICT=1` refuses to start. Pinned by 16 fixture-driven checks.
- **`ORBIT_AGENT_SHA256`**: when set, the component is hashed before it is loaded and a
  mismatch refuses to run. The component decides everything, so "which bytes am I running"
  deserves an answer before the first token is spent. `orbitd doctor` prints the hash and
  whether a pin matches.
- README and the operations guide now classify the ceilings as availability, the task and
  sub-agent caps as blast radius, and the spend ceiling as economic.

## Residual risks (deliberately listed, not solved)

1. **The workspace is a bind mount of a real directory.** `rm -rf` inside it is irreversible
   for the operator. A disposable workspace is the fix; it is on the roadmap, not here.
2. **Command egress is open.** The agent shares the network namespace with the gateway, so a
   command can reach what the gateway can reach. Documented in
   [limitations](../limitations.md); closing it needs a different execution boundary
   ([ADR 0004](0004-execution-boundary.md)).
3. **The model-provider key is long-lived.** It is unreachable from the sandbox, and it is
   still a long-lived secret in the deployment.
4. **There is no tamper-evident audit.** Sessions keep a transcript and a `meta.json`; neither
   is signed, neither attributes actions beyond "the model did it". Whoever is responsible for
   a deployment cannot currently prove what happened.
5. **The component pin is optional.** Without `ORBIT_AGENT_SHA256`, whatever file is at the
   path runs.

## Consequences

- The README's one-line description no longer implies the container is the whole story.
- Security review of a deployment starts with questions 1 and 2 (what credentials exist, what
  is reachable), which is the order this ADR argues for.
- The runtime does not grow an approval mechanism, a credential issuer, or a scheduler; those
  live outside it, and the roadmap says so rather than leaving them implied.

## Update (v0.16.0 — economic authority)

The correction table above records the spend ceiling as "currently per session", with a shared
budget "on the roadmap". Both were closed by [`host/src/budget.rs`](../../host/src/budget.rs):
one `Arc<TreeBudget>` — one `AtomicU64` inside — is created for a session tree and carried by
every agent in it, so a child charges the same counter its parent does. The check runs before
a call and the charge after it, because a call's price is only known once the provider answers
— so a tree can overshoot its ceiling by at most one in-flight call per agent, not by a whole
budget. The separate gap that remains is the loopback gateway bypass: a command can call the
gateway directly, outside the host's tree budget (see [the ADR 0003 update](0003-isolation-gateway.md)
and [limitations](../limitations.md)).
