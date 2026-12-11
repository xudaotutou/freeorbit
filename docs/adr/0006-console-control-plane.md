# ADR 0006 — The console is a control plane outside the runtime

Status: accepted
Date: 2026-12-11
Update (same day): the TUI named in the context has since been removed. `orbitd watch`,
`orbitd say` and `orbitd stop` are the terminal door, so the console is the only full-screen
UI and the terminal view lives in the one binary rather than a second application.

## Context

A person who is not an operator cannot use FreeOrbit today. Everything is a shell command,
and the TUI needs a terminal on the machine holding the sessions. Two requests arrived
together: a browser UI, and "several sessions, started from that UI".

The obvious shortcuts are wrong in ways this project has already refused once:

- **Put the UI in the gateway.** The gateway is the one container holding the provider key,
  and it shares a network namespace with the agent (`network_mode: service:gateway`). A UI
  there would be reachable by the model's own commands, and serving it would mean mounting a
  model-writable filesystem into the credential container. That breaks the first layer of
  ADR 0005.
- **Put the UI in the agent container.** One process per session, exits with it, read-only
  root — and the same reachability problem, closer.
- **Let the runtime grow a scheduler.** Refused in ADR 0004 and in the roadmap: one process,
  one session.

At the same time a review found a real hole that the UI makes worse: the model's commands get
`$ORBIT_INBOX`, so a session could write its own "human" messages, and `meta.json` (cost,
status) sat in the model-writable workspace. A console that trusted either would be reading
attacker-controlled data as if it were evidence.

## Decision

**The console is a separate control plane: its own container, its own network, no credential,
and no authority derived from anything the model can write.**

| concern | where it lives | why |
|---|---|---|
| browser UI | `ui/` (MoonBit + luna), static ES module | one language across the stack, no Node in production, no bundler (ADR-adjacent spike: `docs/ui-spike.md`) |
| console API | new Rust service | reuses the host's build chain; k8s/docker clients and TLS/auth live where they can be tested |
| starting a session | the console, through a `Launcher` backend (`LocalLauncher`, `K8sLauncher`, `NoopLauncher`) | scheduling belongs to operations; the unit is still one session = one container or Pod |
| the human channel | `human/inbox.jsonl` + `stop`, **read-only inside the agent** | one owner per write surface, and the model cannot forge the other owner |
| what was spent | the **gateway's** `usage.jsonl` (`ORBIT_AUDIT_FILE`) | written outside the sandbox's reach; `meta.json` is a convenience, not evidence |
| session lifetime | the console's own launch record + `ORBIT_DONE_FILE` | the console created it, so it knows what ended |

The direction of trust is asymmetric and that is the whole design:

- **console → agent** is trusted input: human messages, a stop request. The agent may only
  read it.
- **agent → console** is untrusted content: transcript, logs, artifacts, `meta.json`. Shown,
  never used to decide anything (quotas, "is it done", "who did it").

`transcript.json` therefore is **the model's working memory, not evidence** — it always was,
by design (the model is invited to rewrite it). Evidence is the gateway ledger plus the
console's launch records.

## What this explicitly does not do

- **No approval step.** A browser makes "Allow" the cheap button. The gate stays in the
  environment: a disposable workspace, no credential, no route (ADR 0005).
- **No policy in the console over what the model does.** The console may decide who may
  spend and how much (platform authority) and may not decide how a run works (that is the
  guest's).
- **No provider key in the console.** It names a Secret; the gateway mounts it.
- **No exec into the agent.** It would bypass both the audit trail and the boundary.

## The browser bootstrap

The console API needs a bearer token on every `/api/*` request, and a browser cannot send a
header before it has loaded any code. The decision: **the page shell is public, the data is
not.**

- `/` and the built script carry no session data and are identical for every viewer; they are
  served without a token so a browser can boot.
- every `/api/*` route, including one that does not exist, needs the token. The 401-before-404
  order means an unauthenticated caller cannot enumerate the API.
- the page asks for the token once, keeps it in `sessionStorage` (not `localStorage`, not the
  URL), and uses it for every fetch. A deployment behind an SSO proxy can have the proxy
  inject the header instead and skip the prompt.

The alternative — a token in the URL — would leak into history, logs and Referer, and a
cookie would need CSRF protection on the two write endpoints. Neither buys anything the
shell/data split does not already give.

## Consequences

- Three things had to be true before the console could be honest, and they are the first
  work items: the human channel is read-only inside the agent, session state lives outside
  the workspace (`/state`), and spend is recorded at the gateway.
- The UI is a static artifact served by the console API; `make ui` builds it, and the
  toolchain is pinned because luna is pre-1.0.
- Multi-user is a console concern (SSO, one namespace per user, quotas), not a runtime one:
  the runtime keeps refusing to schedule.
- A deployment without a console is unchanged: the CLI — including the terminal commands
  `orbitd watch`, `say` and `stop` — still works, and nothing in the runtime depends on the
  console existing.
