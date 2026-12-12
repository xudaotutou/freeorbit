# Development

## Development loop

Keep the loop local and cheap; CI is a gate, not a build farm.

```bash
make check        # 734 shell checks + 206 Rust tests, all offline (the per-suite
                  # breakdown is in docs/verification.md)
```

| what | when | cost |
|---|---|---|
| `make check` locally | every change | ~1 min (measured 61 s) |
| CI `test` | every push / PR | ~5 min with cache (measured 293–353 s) |
| CI `image` | `workflow_dispatch` or a `v*` tag only | minutes (musl build + container) |
| `make image` locally | when the container itself changed | minutes |

`make check` runs the shell suites in `tests/` and the host's own unit tests. One of those
suites is `tests/isolation_tests.sh` (5 checks): `orbitd doctor` reports which command-
isolation mode is active, a host that forbids nested namespaces degrades to the shared PID
namespace and says so, `ORBIT_ISOLATE_COMMANDS=0` forces the old behaviour, a forced-off
command still sees the shared process tree, and the deadline still kills the whole group
under isolation.

The image job is deliberately off the per-push path: it compiles the musl target and builds
a container, which is not worth paying for on every push while features are moving. Push a
tag (or run the workflow manually) when packaging matters.

The toolbox image is outside that path on purpose: `make image-toolbox` is manual, it is not
part of `make image`, and neither the release workflow nor `make check` references
`container/Containerfile.toolbox` — a broken toolbox cannot affect a published tag
([ADR 0007](adr/0007-tools-and-verification.md)).

## Build targets

```bash
make check        # build both components + every offline check (~1 min, no key, no network)
make kernel       # MoonBit -> core wasm -> component (dist/ + tests/fixtures/)
make host         # orbitd for local work (glibc, fast iteration)
make host-musl    # the static musl binary that ships
make gateway      # the credential gateway (small, no wasmtime)
make gateway      # static MoonBit gateway for the image (needs gcc + ar)
make bindings     # regenerate kernel/gen + kernel/gen-agent after editing the WIT
make image        # Alpine image: static orbitd + gateway + the component (28.2 MB)
make image-toolbox  # manual only: the shipped image + jj 0.48.0, no git (63 MB; needs `image`)
make smoke-model  # one task against a real endpoint; skips unless ORBIT_API_KEY is set
```

`make host-agent TASK="..." WORKDIR=...` builds the host and runs one session against a real
model; `make run-hardened` does the same inside the two hardened containers.

## Layout

```
kernel/wit-agent/world.wit        the agent contract (imports + run/prompt/version)
kernel/wit/world.wit              the pure kernel contract, for the test fixture
kernel/agent/agent.mbt            the agent loop, in the guest (async)
kernel/src/protocol.mbt           typed action compilation and validation
kernel/src/prompt.mbt             everything the model sees, ~450 words
kernel/gen-agent/, kernel/gen/    wit-bindgen output (committed; make bindings re-applies)
host/src/main.rs                  the CLI entry point
host/src/cli.rs                   run / sessions / show / watch / say / stop / ship / adopt / doctor
host/src/agent_host.rs            the imports: process, batch, stop_on, disk, HTTP, meter
host/src/tasks.rs                 background tasks and sub-agents, one driver thread per tree
host/src/llm.rs                   provider shapes, retries, error codes, context discovery
host/src/reaper.rs                subreaper: adopt, sweep and reap what a command left behind
host/src/kernel_host.rs           drives the kernel test fixture
host/src/sessions.rs              session layout, meta.json, the per-session flock
host/tests/concurrency.rs         regression: sessions overlap, one owner per session
gateway/src/main.rs               the credential gateway: forwards model calls, holds the key
tests/fixtures/                   the kernel component, built but never shipped
tests/                            offline checks + mock OpenAI endpoint and mock provider
container/Containerfile           Alpine + static orbitd + gateway + the component
container/Containerfile.toolbox   the shipped image + jj, deliberately no git:
                                  manual only, never in a release (ADR 0007)
container/entry.sh                waits for the gateway when keyless, then execs orbitd
container/run.sh                  hardened two-container run: agent + credential sidecar
skills/jj/SKILL.md                the model's jj instructions: local only, no git, no remote
bench/                            deterministic tasks, two harness arms, a four-harness
                                  comparison, and the generated reports
docs/adr/0003-isolation-gateway.md  why the key is outside the sandbox, and what was rejected
docs/adr/0004-execution-boundary.md  why commands stay in-process, and the triggers to move them
docs/adr/                         the measurements and the decisions behind them
docs/async-wasi.md                async WIT: what works, measured
docs/async-architecture.md        what async changes, with measurements and stages
```

## Licence

The project is Apache-2.0, not MIT: `LICENSE` at the root is the licence text, and `NOTICE`
carries the attribution and the bundled third-party licences. The vendored
`kernel/async-core` async runtime keeps its own Apache-2.0 copy and its per-file headers, and
the wasmtime embedded in `orbitd` is Apache-2.0 with the LLVM exception; `NOTICE` names both.

