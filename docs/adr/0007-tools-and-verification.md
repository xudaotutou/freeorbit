# ADR 0007 — Tools and verification: what the runtime adopts, and what it refuses

Status: accepted (two items adopted, five refused, two deferred)
Date: 2026-12-11

## Context

A proposal arrived for FreeOrbit as a single pipeline:

> explore in `jj` → solidify into a commit → prove the MoonBit package with `moon prove` →
> distribute the tool and its proof as an OCI image from Harbor → load tools dynamically in
> the wasmtime host.

The attractive part is that every component is real: Jujutsu exists, `moon prove` exists,
wasmtime can load components from files, registries can hold images. The dangerous part is
the shape. It asks the runtime to decide which phase comes next, what counts as solidified,
what must be proved and what may be distributed — and then to grow a tool distribution
system. That is the decision the host refuses to make ([ADR 0001](0001-kernel-boundary.md),
[ADR 0002](0002-rust-host.md)), and the credentials it refuses to hold
([ADR 0005](0005-security-posture.md)).

The rule this ADR applies is the one the other ADRs already use: **measure the claim before
accepting or rejecting it.** What follows was measured against the toolchain this repository
actually pins (wasmtime 48.0.11, the shipping image, the current host).

## What was measured

| claim | measured result |
|---|---|
| `moon prove` is a real subcommand | **Yes.** Its help line is "Prove the current package"; why3 ships with the MoonBit toolchain. |
| `moon prove` runs with just the toolchain | **No.** It needs an external SMT solver. With none on `PATH` it fails: `failed to locate any SMT solver for moon prove: searched for alt-ergo, cvc5, z3 in PATH`. |
| a component is loaded with `Component::load_component_file` | **No such API in wasmtime 48.0.11.** The call is `Component::from_file(&engine, path)`, which `host/src/agent_host.rs` already uses. |
| the guest's `run` is reached with `get_typed_func("run")` | **Not on the component-model-async path.** The generated bindings expose `bindings::OrbitAgent::instantiate_async`, and the call is driven through `Store::run_concurrent` — the shape the host already implements. |
| a limiter is installed with `set_resource_limiter(Box<dyn ResourceLimiter>)` | **Not in this API.** Limits are `StoreLimits` applied with `store.limiter(\|state\| &mut state.limits)`. `ResourceLimiter` has no `fuel_consumed`; fuel is a separate counter. |
| the shipping image can carry git, jj, moon, z3 or podman | **No.** `container/Containerfile` installs `bash` and `ca-certificates` on Alpine and copies four static binaries plus the component. Nothing else is in it. |
| the sandbox can push to a registry | **No credential route.** The gateway is the only process holding a credential, and its routes are `/v1/*` (model calls) and `/mcp/<server>/<tool>` (MCP). No registry proxy exists — by design, not by omission. |
| the runtime needs a VCS to get a disposable workspace | **No.** `host/src/workspace.rs` already implements `prepare` (copy in), `diff` (compare and write `workspace.diff`), `apply` and `discard`; the CLI exposes `--ephemeral` and `--apply`, and `tests/workspace_tests.sh` pins the behaviour. |

The API rows are checked against `host/Cargo.lock` (wasmtime 48.0.11) and the code that calls
it; the image rows against `container/Containerfile`; the workspace rows against
`host/src/workspace.rs` and its test suite. The solver failure was reproduced on the MoonBit
toolchain installed here.

## Decision

| proposal | verdict | reasoning |
|---|---|---|
| A host-side "explore → solidify → prove → distribute" pipeline | **Refused** | It puts the plan — which phase next, what to keep, what to prove, what to publish — inside the host. That is the Plan tool these ADRs keep out of the runtime: the model decides, the host executes. Implemented as chained steps it would also mean synchronous `Command::output` on the tokio runtime that serves the async imports, blocking every other session the process drives. |
| `moon prove` as a gate before distribution | **Refused** | The tool is real, the gate is not cheap: an external SMT solver must be installed and maintained wherever the gate runs, and carrying a package to a proof is an estimate of person-days to person-weeks. The runtime ships a component, not a proof obligation. |
| Injecting WASI into the guest so tools can be loaded | **Refused** | The agent world imports zero WASI interfaces (`scripts/check_imports.sh` fails if any appear). WASI is filesystem and network for the brain; granting it to make a tool convenient breaks [ADR 0005](0005-security-posture.md) layers 1–2, which exist to make exactly those unreachable. |
| `podman push` to Harbor from inside the sandbox | **Refused** | It would put a registry credential where the model's own `bash -lc` can read it — the leak [ADR 0003](0003-isolation-gateway.md) and ADR 0005 removed. The image has no podman, and the gateway deliberately has no registry route. |
| Fuel as the primary resource limiter | **Refused** | Fuel counts wasm instructions, and the instructions are not where the time goes: the work is subprocesses. The limits that bind a session are the wall-clock deadline, the process-group kill, the subreaper sweep and the container's memory/CPU ceilings; `StoreLimits` is the right tool if the guest's own linear memory needs a cap. Fuel would give a precise number about the wrong thing. |
| jj | **Adopted, inside the sandbox** | `container/Containerfile.toolbox` is built **from the shipped image** (`FROM freeorbit:dev`) and adds jj 0.48.0 (pinned by tarball sha256, deliberately no git), so it is a variant of the runtime, not a second one: same component, entrypoint, uid and hardening. `make image-toolbox` is manual only and not in `make check`. It gives a session local history without moving a decision into the host. |
| `moon prove` | **Adopted, narrowly** | As a CI gate for stable, pure-function packages, where the proof has a clear subject and failure means "do not merge"; and as an optional capability in a sandbox image, added only when a solver is in that image. Never on the runtime's path and never in the shipping image. |
| OCI tool distribution (Harbor or any registry) | **Deferred** | Three trust questions have no answers yet: who signs a tool image, who verifies it before a session gets it, and what happens when it is withdrawn or fails to pull. Without those answers, "install the tool from the registry" turns an unreviewed binary into a capability. |
| Dynamically loaded wasm tools | **Deferred** | It needs a linker narrower than the agent's (no `executor`, no `tasks`) and a digest pin per tool. Loading a component is milliseconds; microsecond switching would need precompiled `.cwasm` caching — optimisation before the feature has a user. |

## Revisit triggers — what would reopen each refusal

1. **A proof obligation from outside the project.** If a customer, a standard or a security
   review names packages that must be proved, re-evaluate `moon prove` as a CI gate first:
   the cost is the solver and the proofs, not the runtime.
2. **Tools that must be distributed and versioned per session.** When the jj-only toolbox is
   not enough, answer the trust three questions (who signs, who verifies, what on withdrawal
   or a failed pull) and then adopt OCI with a verification policy. Harbor is one registry;
   the decision is about signing and pinning, not the vendor.
3. **A tool that cannot be a container.** If a tool must load into the running host rather
   than be spawned as a command, the narrow-linker design becomes the thing to build — with a
   digest pin — and the load path is measured again.
4. **Untrusted wasm code that must be bounded.** If the engine runs wasm that is not this
   agent, fuel plus `StoreLimits` plus an epoch deadline becomes the right triple. Until
   then, fuel measures the wrong work.
5. **A need for the VCS to be part of the runtime**, rather than a tool in the image. That is
   an execution-boundary question ([ADR 0004](0004-execution-boundary.md)) and this table is
   revised with it, not before.

## Consequences

- **The shipping image is unchanged**: Alpine + bash + ca-certificates + four static binaries
  + the component. No toolchain, no VCS, no registry credential, no solver.
- **A session can have jj, and the runtime still owns irreversibility.** jj lives in a
  variant of the shipped image, built on top of it; the disposable workspace copies the worktree, skips jj's
  machine-local `.jj/` and ignores both `.jj/` and `.git/` in the diff, so a session's
  scratch history never becomes the patch a person is asked to apply.
- **The roadmap's disposable-workspace item is implemented, not open**: `--ephemeral`,
  `--apply`, `host/src/workspace.rs`, `tests/workspace_tests.sh`.
- **`moon prove` stays a CI topic with a named condition.** Nothing in the guest, the host or
  the gateway grows a proof surface.
- **Harbor/OCI tooling and dynamic wasm tools remain deferred with explicit questions**, so
  the next proposal starts from those questions instead of a blank page.
