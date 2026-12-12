# ADR 0008 — A harness is chosen by the model at delegation time

Status: accepted, implemented in v0.16.0 (spawn-time harness selection, shared tree budget)
Date: 2026-12-12
Related: [ADR 0001](0001-kernel-boundary.md), [ADR 0002](0002-rust-host.md),
[ADR 0005](0005-security-posture.md), [ADR 0007](0007-tools-and-verification.md)

## Context

Freehand measured that a preset is a crutch for a weak model and a cage for a strong one,
because every preset is fixed before the model has seen the task. This runtime already gave
the model the decisions *inside* a loop — strategy, timeouts, memory, when to fan out — but
the loop itself was fixed at launch: one component, chosen by whoever started the process.

That is the same problem one level up. The operator picks a harness before the task exists;
the model, which has read the repository and seen the failing test, has no say.

The obvious fix — let the operator switch something, or let the model rewrite its own loop —
has two failure modes. An operator switch is still a decision made before the task. A
mid-session switch needs two loops to agree on one in-memory transcript format, and gives
the model a knob that costs tokens to turn.

## Decision

**Which loop runs a subtask is the model's decision, made at the moment it delegates, and the
runtime fixes the boundary it may choose within.**

- The operator loads a **named set** of harnesses: `ORBIT_HARNESSES="minimal=<path>,plan=<path>"`.
  The run's own component is always present as `minimal`; a malformed list is a startup
  error, never a silent reduction.
- Every `tasks.spawn(kind = agent)` **must** name one of them. A missing or unknown name is
  a rejected turn with the offered set in the message; a `shell` task may not name one.
  There is no default harness for an agent task: the choice has to be explicit.
- The root session's harness is `minimal` (the component the run was started with). Each
  level chooses for the next; the rule is recursive and every edge is recorded.
- The model reads the offered set (name + one-line hint) in its prompt. That is a
  **capability notice**, like the list of actions, not a prescribed workflow.
- Each sub-agent is a separate instance of the chosen component, with its own session
  directory, the same 7 typed imports and no WASI. **Selecting a harness cannot buy a
  capability**: the contract, the tree budget, the credential boundary and the evidence
  chain are properties of the runtime, not of the loop.

The tree budget ([`host/src/budget.rs`](../../host/src/budget.rs)) is the prerequisite that
made the numbers honest: every agent in the tree charges one counter, so a child cannot
spend a ceiling a parent has already used, and `meter.cost-micros` reports the tree's spend.

One security fix rides with this change because the same tests measured it: the provider
credential variables (`ORBIT_API_KEY` and the key-file variants) are **removed from the
environment of every command**, so a development run that holds a key in the host no longer
hands it to `bash -lc` and its `env`.

## What this explicitly does not do

- **No hot swap.** A running session never changes harness. Its transcript, turn counter and
  budget belong to one loop.
- **No plugin market, no distribution.** The set is files the operator names at launch. No
  registry, no signature policy, no pull. ADR 0007 keeps dynamic tool distribution deferred
  for the same three unanswered trust questions; this ADR does not answer them.
- **No per-harness digest pin yet.** `ORBIT_AGENT_SHA256` still pins the run's own component;
  a second harness is loaded without its own pin. Recording each harness digest in the
  session record is the next step, not a claim this ADR makes.
- **No fuel.** ADR 0007 refused fuel as a limiter (the work is subprocesses), and its revisit
  trigger — "wasm that is not this agent" — is not pulled by this change: every shipped
  harness is built from this repository and named by the operator. `StoreLimits` for the
  guest's linear memory remains the right bound when one is needed.

## Consequences

- A run gains a capability the operator must express: without `ORBIT_HARNESSES` there is
  exactly one loop, and agent tasks name it.
- The prompt grows by one line per harness. The harness-budget question (how much prompt a
  capability may cost) is now visible in a way it was not before.
- The experiment this exists for becomes possible: same tasks, same model, three arms —
  `fixed minimal`, `fixed plan`, and the model choosing. The metric is not only score and
  cost but *when* the model delegates to the heavier loop.
- Recording which harness ran which subtask turns the choice into evidence in
  `log/tasks/index.jsonl`, which is what makes "the model picked plan for the third step"
  auditable rather than anecdotal.

## Revisit triggers

1. A harness that must be pinned or signed per run: then a digest (and a signature policy)
   joins `ORBIT_HARNESSES`, before any distribution story.
2. A harness that must be loaded from outside this repository: then the trust questions of
   ADR 0007 apply again, and the answer is a policy, not a flag.
3. Evidence that model-chosen harnesses do not beat a fixed one on score or cost: then the
   set collapses to one loop and this ADR is revised with the measurement, not defended.

## Update (v0.16.0 — digests recorded)

The decision above said "no per-harness digest pin yet", and named recording the digest as
the next step. That step is done: every session record (`meta.json`, root and sub-agent)
carries `harness` and `component_sha256`, so a record answers *which loop* and *which bytes*
without trusting a label. Nothing was pinned: `ORBIT_AGENT_SHA256` still only pins the run's
own component, and a second harness is loaded on the operator's word. The distinction the
audit depends on — recorded is not the same as pinned — is now the honest one to state.
