# Renaming: FreeOrbit → Limes

Status: applied in 0.17.0
Date: 2026-12-12

The product was called **FreeOrbit** through v0.16.0. From 0.17.0 it is **Limes**: one name
for the runtime, the components, the image and the environment. This page is the mapping and
the migration notes. Where a document is recording history — an ADR, a benchmark output, a
figure from before the rename — it keeps the name it was written with; this page is what ties
the two names together.

## Why the name

*Limes* is Latin for **boundary** or **frontier**; its plural is *limites*. That is what this
repository is: a contract drawn around an agent loop. The runtime does not own the loop, the
model, the credential or the record — it owns the **boundaries** between them, and the four of
them are a stack. So the boundary stack is *the limites*, and the product that supplies it is
**Limes**. The old name described motion; the new one names the boundary the runtime actually
supplies — a contract that can be pointed at, inspected and verified.

## Mapping

| what | before | after |
|---|---|---|
| product | FreeOrbit | Limes |
| host binary | `orbitd` (`host/`) | `limes` |
| other binaries | `orbit-mcp`, `orbitd-audit`, `orbitd-console`, `orbit-llm-gateway` | `limes-mcp`, `limes-audit`, `limes-console`, `limes-llm-gateway` |
| session crate | `orbit-session` | `limes-session` |
| components (files) | `orbit-agent.component.wasm`, `orbit-harness-plan.component.wasm`, `orbit-kernel.component.wasm` | `limes-agent.component.wasm`, `limes-harness-plan.component.wasm`, `limes-kernel.component.wasm` |
| component names | `orbit-agent`, `orbit-harness-plan`, `orbit-kernel` | `limes-agent`, `limes-harness-plan`, `limes-kernel` |
| WIT namespaces | `freeorbit:agent@0.1.0`, `freeorbit:kernel@0.1.0` | `limes:agent@0.1.0`, `limes:kernel@0.1.0` |
| environment variables | `ORBIT_*` (incl. `ORBIT_API_KEY`, `ORBIT_HOME`, `ORBIT_MODEL`) | `LIMES_*` (`LIMES_API_KEY`, `LIMES_HOME`, `LIMES_MODEL`, …) |
| image override | `FREEORBIT_IMAGE` | `LIMES_IMAGE` |
| default home | `./.orbit` | `./.limes` |
| `container/run.sh` state dir | `./.orbit-state` | `./.limes-state` |
| default session bundle | `<id>.orbitpack` | `<id>.limespack` |
| Compose project / volumes | project `freeorbit`; volumes `freeorbit_orbit-state`, `freeorbit_orbit-audit`, `freeorbit_session` | project `limes`; volumes `limes_state`, `limes_audit`, `limes_session` |
| image | `ghcr.io/xudaotutou/freeorbit` | `ghcr.io/xudaotutou/limes` |
| local image tags | `freeorbit:dev`, `freeorbit:toolbox` | `limes:dev`, `limes:toolbox` |
| cosign identity | `https://github.com/xudaotutou/freeorbit/` | `https://github.com/xudaotutou/limes/` |
| Kubernetes objects | Pod `freeorbit-session`, Secret `freeorbit-credentials`, labels `freeorbit/*` | Pod `limes-session`, Secret `limes-credentials`, labels `limes/*` |
| browser token key | `sessionStorage["orbitToken"]` | `sessionStorage["limesToken"]` |

## Migrating a deployment

### Sessions keep their layout

The session directory layout did not change — `sessions/<id>/transcript.json`, `meta.json`,
`log/`, `exec.jsonl`, `human/`, `.lock`. A record written before the rename is still read
and resumed. Point the new runtime at an old home:

```bash
LIMES_HOME=/srv/old/.orbit limes sessions   # reads what the previous name wrote
```

The default moved to `./.limes`, so a machine that relied on the default keeps its old
sessions where they are but will not find them without `LIMES_HOME`; move the directory or
set the variable. `ship`/`adopt` bundles are the same format — only the default filename
changed, and `limes adopt old.orbitpack` works.

### Environment variables are not aliased

`ORBIT_*` variables are **ignored**; there are no compatibility aliases. A deployment that
still exports only `ORBIT_API_KEY` fails its own required-variable guard in
`deploy/compose.yaml` instead of silently running keyless, and `LIMES_HOME` unset means
`./.limes`. Rename every variable in the deployment:
provider (`LIMES_API_KEY`, `LIMES_API_BASE`, `LIMES_MODEL`), limits (`LIMES_MAX_*`), gateway
(`LIMES_GATEWAY_*`), console (`LIMES_CONSOLE_*`, `LIMES_LAUNCHER_*`), and so on — the full
list is under [Commands](operations.md#commands).

### Components must be rebuilt

A component's world carries its WIT package namespace, so a component built against
`freeorbit:agent` **does not load** in 0.17.0's host: it is a different type. Rebuild the
components (`make kernel`) and any harness files the operator names in `LIMES_HARNESSES`.
The environment variable a run loads a component from is `LIMES_AGENT_COMPONENT`, and the
image ships the new files at `/opt/limes/`.

### Images and verification

v0.16.0's image stays published under the old `ghcr.io/xudaotutou/freeorbit` package, and it
is still verified under the old identity
(`https://github.com/xudaotutou/freeorbit/`). New images are published as
`ghcr.io/xudaotutou/limes` and verified under
`https://github.com/xudaotutou/limes/` — see [The published image](operations.md#the-published-image).
An old tag does not migrate between packages, so pin the old digest or the old package if
that is what you are running.

### Compose and Kubernetes names

Compose derives volume names from the project name, so `freeorbit` volumes are not picked up
by the `limes` project: the old `freeorbit_orbit-state` volume is not the new `limes_state`
one. Either keep the old state by copying it into the new volume, or keep mounting it by
name; the layout inside is the same. The same applies to Kubernetes object names — a
pre-rename Pod or Secret is not adopted, so delete it and re-create it from the manifest.

### One UI action

The browser keeps its token in `sessionStorage["limesToken"]`; the old key is not read, so
the page asks for the token once more after the upgrade. Nothing else in the UI changes.

## What was not renamed: Freehand

**Freehand** is not this project. It is the external research project and paper whose
findings about harness design the README cites, and it keeps its own name — as it does in
the benchmark comparison and in ADR 0008. The rename is about this repository, not about the
work it builds on.

## The historical record

This page is a mapping, not a rewrite. ADRs keep the identifiers they quoted when they were
written (`package freeorbit:kernel@0.2.0`, `freeorbit:dev`, `bindings::OrbitAgent`, old
date-stamped numbers), because an ADR is evidence of what was decided at its date. Benchmark
outputs keep the pre-rename name they were produced under. Everything current-state — README,
AGENTS.md, `docs/*.md`, the sub-READMEs — reads Limes, `limes` and `LIMES_*`.
