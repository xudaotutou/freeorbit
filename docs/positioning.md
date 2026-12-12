# Positioning: where FreeOrbit sits

**Status: positioning, not a benchmark.** This page maps the competition around "agent
harnesses" and states where FreeOrbit differs. No head-to-head benchmark was run for it, and
none of the claims below is a measured result — the only measured numbers in this repository
live in [docs/benchmarks.md](benchmarks.md) and [docs/verification.md](verification.md).
Date: 2026-12-12.

"Harness" is not one market. There are at least four layers, and a project can be a
competitor at one layer and a customer at another.

## The four-layer map

| layer | who plays there | what they optimise | FreeOrbit's relationship |
|---|---|---|---|
| **1. the loop as swappable plugins** | [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) (its agent loop is a mounted Cordis plugin, `@deepseek-ai/dsh-agent-loop`); [Nexus AI Harness](https://pypi.org/project/nexus-ai-harness/) (loop, model, memory, tools, permissions and subagents are all plugins); [SuperQode](https://pypi.org/project/superqode/) (build or select a harness from a `HarnessSpec`) | flexibility: compose, swap, and re-wire the pieces inside one harness | **refuses this**: the loop is a pinned component and there is deliberately no plugin API for it |
| **2. whole-harness swap** | [Omnigent](https://www.databricks.com/blog/introducing-omnigent-meta-harness-combine-control-and-share-your-agents) (Databricks; one agent definition, swap the harness or model underneath, combine Claude Code/Codex/Cursor/Pi); [AC2 BYOH](https://docs.appliedcompute.com/platform/custom-harnesses) (bring an existing harness to evals and RL, with AC2 choosing tasks and models) | let a person or a training job pick the harness without rewriting the surrounding system | **adjacent and compatible**: the harness is the pinned component; the runtime around it does not change when the brain does |
| **3. harness evaluation and optimisation** | [@coder/aegis](https://www.npmjs.com/package/@coder/aegis) (A/B skills, prompts, models and harnesses on success, cost and latency); [Warp Factories Benchmarks](https://www.warp.dev/factories/benchmarks/warpbench) (benchmarks on your own tasks, varying model/harness/runner); [AWS Bedrock AgentCore harness](https://aws.amazon.com/blogs/machine-learning/amazon-bedrock-agentcore-harness-is-now-generally-available-go-from-idea-to-production-grade-agent-in-minutes/) (evaluate traces, then generate prompt/tool-description recommendations with online A/B) | measure and tune harnesses; make "which configuration wins" an experiment | **not a competitor**: this is the layer that measures work like FreeOrbit's, and FreeOrbit's own bench measures the harness rather than the model |
| **4. sandboxes and durable runtimes** | [E2B](https://e2b.dev), [Daytona](https://www.daytona.io), [Modal](https://modal.com), [Fly.io](https://fly.io) (sandboxes and machines); [Golem](https://golem.cloud) (durable, WASM-based agent runtime with replay and exactly-once execution) | isolation, durability, elastic execution for someone else's agent code | **a customer, not a vendor**: FreeOrbit assumes a container boundary and supplies the process/exec/metering contract inside it; it is not a sandbox product and not a durable-execution engine |

The layers stack. Layer 1 chooses how a harness is built; layer 2 chooses which harness runs;
layer 3 decides which one is better; layer 4 decides where it runs. FreeOrbit is not the
best at any of those four layers as a market — it is a fixed runtime contract that the other
layers can plug into.

## What FreeOrbit is not

- **Not a plugin marketplace, and not a plugin API for the loop.** The README says what the
  runtime refuses on purpose, and a plugin interface for the loop is one of them. A plugin
  system makes the loop's behaviour a property of what was installed at boot; FreeOrbit
  makes it a property of the pinned bytes. Layer-1 projects are the right tool when
  composability is the goal.
- **Not hot-swap of a running session.** There is no code reload into a live process: one
  session is one process with one component, and `ORBIT_AGENT_SHA256` can pin exactly which
  bytes run. Replacing the harness means starting a new session/process, not mutating a
  running one.
- **Does not trust third-party brains.** The runtime supplies capabilities; the component is
  the brain, and it is a small artifact the host loads rather than code the model can install
  into a live loop. Which loops a run may use is the operator's choice: the host loads the
  components made available to the run, and the model may pick among them at a delegation
  boundary — it never mutates the loop it is currently running.
- **Not competing with Codex, Claude Code or OpenCode as an end-user coding CLI.** Those are
  harnesses with their own UX, and the bench compares several of them on one model rather
  than claiming this repository is a better terminal agent. FreeOrbit is the layer *below*
  that question: which process, which capabilities, whose credential, which record.
- **Not a scheduler and not a multi-tenant service.** One runtime, one root session per
  process, one human task per container; the console starts sessions but does not supervise or
  multiplex them.

## The difference we can defend

**The model chooses the harness at the delegation boundary, while the runtime keeps its
invariants fixed.** Stated plainly, the loop's *policy* may change per delegation; what the
loop is *allowed* to do may not. The invariants the host enforces regardless of which brain
is loaded:

1. **A capability whitelist.** Exactly seven typed imports, no WASI: the guest cannot spawn a
   process, open a socket or read a file on its own; it can only ask the host, and the host
   makes those requests obey the session (workspace, task lifecycle, limits).
2. **A budget.** Ceilings for turns, context and spend are set by the host (`config`), so a
   different harness does not get a different economic authority.
3. **The credential outside the sandbox.** The provider key lives in the gateway sidecar, which
   shares only the network namespace with the agent; the model's commands cannot read it, and
   the gateway runs no command.
4. **A verifiable ledger.** Every model call and every command is a hash-chained line, verified
   by an independent binary, with the spend record outside the sandbox's reach.
5. **Self-hosted by default.** Static binaries, a Compose file and a Kubernetes Pod; no
   service, no control plane and no per-seat dependency to run a session.

Why that is the defensible position: layer-1 and layer-2 tools tend to inherit the trust model
of whichever harness they compose (its sandbox, its key handling, its record), and layer-4
products sell isolation without a harness contract. FreeOrbit fixes the contract around the
brain and leaves the brain's strategy open. It is also a narrow claim on purpose — it is
about *where the choice happens* and *what cannot change with it*, not about being a better
harness.

Honest limits of that position: it is an architectural claim about where the choice belongs,
not a measured result. In the v0.16.0 tree a session loads one pinned component plus an optional named set, and the host
only knows the loops it was configured with; a deployment that offers several is a
configuration question, not a benchmark of one. The invariant list above is what the runtime
enforces today, whichever brain is loaded. The tree's spend ceiling shipped in v0.16; what
remains on the roadmap is credential issuance, the gateway's economic backstop, and
tamper-evident exec records ([roadmap](roadmap.md)).

## What we are not claiming

- That these projects are wrong, or slower, or worse. They solve different layers; several are
  the right choice for the job.
- Any benchmark comparison. This page has no results table because none was run. See
  [benchmarks](benchmarks.md) for what was actually measured (the polling tax, and four
  harnesses on one model) and [verification](verification.md) for what the checks cover.
- That positioning survives contact with a benchmark. The claims here are a hypothesis about
  where the boundary should be; the roadmap is what would make the delegation-time choice
  real.
- That the external links stay current. They point at the projects' own pages as of the date
  above.
