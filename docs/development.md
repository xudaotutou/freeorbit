# Development

## Development loop

Keep the loop local and cheap; CI is a gate, not a build farm. The console is the one crate
whose release profile carries LTO and `codegen-units = 1` (a ~40 s relink after a one-line
change), so it has its own inner loop: edit with `make console-check`, and build a release
binary only when you need one.

```bash
make check        # build the components + every offline check (~1 min, no key, no network)
make kernel       # MoonBit -> core wasm -> both components + the kernel fixture
make host         # orbitd for local work (glibc, fast iteration)
make host-musl    # the static musl binary that ships
make gateway      # the credential gateway, static (MoonBit native; needs gcc + ar)
make bindings     # regenerate kernel/gen, gen-agent and gen-agent-plan after editing the WIT

make console-check # type-check the control-plane API: the inner loop, sub-second once warm
make console      # the control-plane API, release with LTO (glibc, for local work)
make console-dev  # the same, debug: when you need a binary to run by hand
make console-musl # the same, static, for the console image
make ui           # build the browser UI into ui/dist (MoonBit -> one ES module)
make ui-check     # type-check the UI without building it
make mcp          # orbit-mcp: the client the model runs for external tools
make audit        # orbitd-audit: verify, summarize, seal a chained ledger

make image        # Alpine image: orbitd + gateway + mcp + audit + both components (~28 MB)
make image-toolbox  # manual only: the shipped image + jj 0.48.0, no git (~63 MB; needs `image`)
make smoke-model  # one task against a real endpoint; skips unless ORBIT_API_KEY is set
```

Each crate also has its own test target — `make console-test`, `make mcp-test`,
`make audit-test`, `make session-test` — and the suites that need a server start one on ports
the operating system picks (`tests/ports.sh`), so they can run in parallel with a build.

`make host-agent TASK="..." WORKDIR=...` builds the host and runs one session against a real
model; `make run-hardened` does the same inside the two hardened containers.

## Layout

```
kernel/wit-agent/world.wit        the agent contract (imports + run/prompt/version)
kernel/wit/world.wit              the pure kernel contract, for the test fixture
kernel/loop/loop.mbt              the agent loop, in the guest (async), parameterised by a Profile
kernel/agent/agent.mbt             the `minimal` harness: an entry package over the loop
kernel/harnesses/plan/plan.mbt     the `plan` harness: the same loop, a different policy
kernel/src/protocol.mbt           typed action compilation and validation
kernel/src/prompt.mbt             everything the model sees, ~450 words
kernel/gen-agent/, kernel/gen-agent-plan/, kernel/gen/
                                  wit-bindgen output (committed; make bindings re-applies)
host/src/main.rs                  the CLI entry point
host/src/cli.rs                   run / sessions / show / watch / say / stop / ship / adopt / doctor
host/src/agent_host.rs            the imports: process, batch, stop_on, disk, HTTP, meter
host/src/tasks.rs                 background tasks and sub-agents, one driver thread per tree
host/src/llm.rs                   provider shapes, retries, error codes, context discovery
host/src/exec_log.rs              the chained record of every command the host started
host/src/budget.rs                one spend ceiling for a whole session tree
host/src/reaper.rs                subreaper: adopt, sweep and reap what a command left behind
host/src/workspace.rs             the disposable workspace: copy in, diff out
host/src/kernel_host.rs           drives the kernel test fixture
host/src/sessions.rs              session layout, meta.json, the per-session flock
host/tests/concurrency.rs         regression: sessions overlap, one owner per session
session/                          the one reader of a session directory (timeline, human channel)
console/                          the control plane: API, auth, ownership, quotas, launchers
ui/                               the browser UI: MoonBit + luna, one static ES module
mcp/                              orbit-mcp: JSON-RPC through the gateway, no credential here
audit/                            orbitd-audit: verify, summarize, export, seal a chained file
gateway/gateway.mbtx              the credential gateway (MoonBit native): forwards model
                                  calls, holds the key
tests/fixtures/                   the kernel component, built but never shipped
tests/                            offline checks + mock OpenAI endpoint and mock provider
container/Containerfile           Alpine + static orbitd + gateway + mcp + audit + both components
container/Containerfile.toolbox   the shipped image + jj, deliberately no git:
                                  manual only, never in a release (ADR 0007)
container/entry.sh                waits for the gateway when keyless, then execs orbitd
container/run.sh                  hardened two-container run: agent + credential sidecar
deploy/                           Compose, Kubernetes, the console, and the ephemeral override
skills/jj/SKILL.md                the model's jj instructions: local only, no git, no remote
bench/                            deterministic tasks, two timeout arms, a four-harness
                                  comparison, the three harness arms, and the numbers in
                                  docs/benchmarks.md
```

## Licence

The project is Apache-2.0, not MIT: `LICENSE` at the root is the licence text, and `NOTICE`
carries the attribution and the bundled third-party licences. The vendored
`kernel/async-core` async runtime keeps its own Apache-2.0 copy and its per-file headers, and
the wasmtime embedded in `orbitd` is Apache-2.0 with the LLVM exception; `NOTICE` names both.

