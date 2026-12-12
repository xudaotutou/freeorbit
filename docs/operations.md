# Operations: running, steering, moving

## Running in a container

For a deployment — Compose, Kubernetes, or podman without a cluster — see
[deploy](deploy.md). This section is the same arrangement, spelled out as flags.

## Where the session lives

The shipped manifests give the session its own volume: the agent's `LIMES_HOME` is `/state`
(the `limes_state` named volume in Compose, an `emptyDir` in the Kubernetes Pod), while the
project tree is `/work`. That split is the point — the model's commands can write the
workspace, so a session record kept under `/work` could be rewritten by the model, and
deleting the workspace would delete the record. Deleting `workspace/` therefore does not
delete session records: `limes sessions`, `show`, `ship` and `adopt` read that volume,
and a record can be read from the host with `LIMES_HOME=<the mounted state volume>` and
`limes sessions` (then `limes show <id>`), or followed live with `limes watch`.

The manual `podman run` below and `container/run.sh` still keep session state inside the
mounted workspace; use the manifests for the separated layout.

### The published image

Every `v*` tag is built by [release.yml](../.github/workflows/release.yml), smoke-tested, and
pushed to GitHub Container Registry with `:<version>`, `:<major.minor>`, `:latest` and
`:sha-<short>`; a manual run publishes `:edge`. A pre-release tag gets only its own version,
so `latest` and the `major.minor` alias always point at a stable release. The workflow attests provenance for the push, so
the digest can be verified rather than trusted:

```bash
docker pull ghcr.io/xudaotutou/limes:latest
cosign verify-attestation --type slsaprovenance \
  --certificate-identity-regexp '^https://github.com/xudaotutou/limes/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/xudaotutou/limes@sha256:<digest>
```

The v0.16.0 image remains under the pre-rename GHCR package and is verified under the
pre-rename cosign identity: an old tag does not move between packages, so pin the old
digest or the old package if that is what runs. [The rename](rename.md) maps the two.

The image is amd64 only: the host is a musl cross-build and the gateway is a MoonBit native
build through the system C compiler, so an arm64 image needs a separate toolchain job rather
than a matrix.

**How publishing works.** The workflow follows the official GitHub pattern: `build-push-action`
builds and pushes, `metadata-action` derives the tags and labels from the ref, `login-action`
authenticates. The image carries `org.opencontainers.image.source`, and that label is what
GHCR uses to link the package to this repository — a package pushed without it is not linked,
and `GITHUB_TOKEN` may only write a package that is linked. That is the whole reason the first
publish of a tag can be refused with `denied` while the token itself is fine.

If a package with this name already exists and belongs somewhere else, the label cannot
re-link it. Either delete it (the next publish recreates it, linked) or add a repository
secret `GHCR_TOKEN` holding a PAT with `write:packages`, which the workflow prefers over
`GITHUB_TOKEN`.

In a rootless container, with the credential outside the sandbox:

```bash
make image
LIMES_API_KEY=... ./container/run.sh "inspect this repository"
# WORKDIR=/srv/project SESSION=nightly LIMES_MODEL=... ./container/run.sh "..."
```

`container/run.sh` starts two containers that share a network namespace and nothing else:
the agent (`uid 1000`, `--cap-drop=ALL`, `--security-opt no-new-privileges`, read-only root
filesystem with a 64 MB `/tmp`, and the availability ceilings below) and the gateway holding
the key. Before starting, it scans the mounted directory with `scripts/workspace-scan.sh` and
warns about credentials it finds; `STRICT=1` refuses to start instead. The agent gets `LIMES_LLM_PROXY=1` and no key at all; the gateway
answers on `127.0.0.1:18990` and forwards to the provider. Both are the same image, started
with different entry points.

The manual equivalent, if you would rather see the flags:

```bash
podman run --rm -it --userns=keep-id \
  --cap-drop=ALL --security-opt no-new-privileges \
  --pids-limit=256 --memory=1g --cpus=1 \
  --read-only --tmpfs /tmp:rw,size=64m \
  -v "$PWD:/work:z" \
  -e LIMES_LLM_PROXY=1 -e LIMES_API_BASE=http://127.0.0.1:18990/v1 \
  limes:dev run "inspect this repository"          # note: no LIMES_API_KEY here
```

Passing `-e LIMES_API_KEY` to the agent container still works and is **discouraged**: the
model's own commands run as the same uid, so they read that variable either way — inherited,
or from `/proc/<pid>/environ` of the host process. Clearing the child's environment does not
help, because the parent's is still readable (measured; see
[ADR 0003](adr/0003-isolation-gateway.md)). Where the key is must be verifiable, not
assumed: `limes doctor` prints `credential: no key here (credential gateway)` when a gateway
holds it, and `credential: key in this process` plus a warning naming both routes to it when
it is in the run's own environment.

`limes doctor` also says how much of the process table a command can see: the line after
`processes:` is `commands:  own PID namespace` when the host permits nested namespaces, and
`commands:  shared PID namespace` when it does not. Each `bash -lc` is wrapped in its own
user+PID namespace with the busybox applet the image already carries
(`busybox unshare -U -p -f --mount-proc`): `ps` shows only that command, `kill -0` on a
process outside it returns `No such process`, and the files it writes are still owned by
uid 1000 (inside the namespace `id` reports `nobody`, because the uid is unmapped). The
process-group semantics do not change — the wrapper is the group leader, so a deadline still
kills the whole group, and an escapee dies with its command's namespace instead of being
swept later. It costs +1.38 ms per command (300 × `bash -lc "echo hi"`: 6.85 → 8.23 ms on
AlmaLinux 9 + podman 5.8.2), it separates process visibility only (the filesystem and the
network stay shared), and a host that forbids nested namespaces degrades to the shared
namespace instead of failing — [ADR 0004](adr/0004-execution-boundary.md) records the
process-isolation revision. Which mode is active is reported, not assumed;
`LIMES_ISOLATE_COMMANDS` is described under [Commands](#commands).

The image is Alpine + three **statically linked** Rust binaries (`limes`, `limes-mcp`,
`limes-audit`) + the static MoonBit gateway + both harness components: **28.5 MB** on disk
(about 12.2 MB compressed; the size that ships is the size of the next tag's build), and it
runs as UID 1000 with no daemon inside. `limes` embeds
wasmtime, so there is no `wasmtime` CLI in the image (it existed for the removed shell
driver); `git`, `curl`, `jq` and a MoonBit toolchain are absent too — the host uses `ureq`
and `serde_json`, so this image stays free of version control. A task that wants version
control uses a separate, manually built image instead: `limes:toolbox` (Alpine + bash +
jj 0.48.0 added, deliberately no git, 63 MB) built by `make image-toolbox` — it is built FROM
the shipped image, so the runtime, entrypoint, uid and env are the same —
it is not part of `make image`, `make check` or a release, and it is described under
[Version control in a session](#version-control-in-a-session) and in
[ADR 0007](adr/0007-tools-and-verification.md). `bash` stays — that is how model commands
run. Measured on a real AlmaLinux 9 host with podman 5.8.2: `version`, `doctor`, a
scripted session, a background task, a keyless session through the gateway, and the hardened
flag set all run inside the container.

Licence: the project is Apache-2.0 — the root `LICENSE` is the licence text, and `NOTICE`
carries the attribution and the bundled third-party licences (the vendored
`kernel/async-core` async runtime, which keeps its own Apache-2.0 copy, and wasmtime,
Apache-2.0 with the LLVM exception). Keep `LICENSE` and `NOTICE` with the image when it is
mirrored or redistributed.

## What the limits are for

Three different things get called "hardening". They are not the same, and only one of them is
about keeping data in:

| class | flags | what it does | what it does not do |
|---|---|---|---|
| **availability** | `--memory`, `--cpus`, `--pids-limit`, tmpfs size | keeps the host up when a command misbehaves | does not stop exfiltration; a leak needs no memory |
| **blast radius** | `LIMES_MAX_TASKS` (8), `LIMES_MAX_SUBAGENTS` (4), `LIMES_MAX_SUBAGENT_DEPTH` (2) | bounds how many independent actors one session can create, and keeps it observable | does not bound what they spend — the tree budget does |
| **economic** | `LIMES_MAX_COST`, `LIMES_PRICE_*` | bounds what one **session tree** may spend: every agent in it charges one counter (`host/src/budget.rs`), and `meter.cost-micros` reports the tree's spend | does not price a call before it is made, so the tree can overshoot by at most one in-flight call per agent |

The security properties come from the layers above these: no credential in the sandbox
(the gateway), and a workspace with nothing secret in it (the scanner).

## Session ids

A session id is a single path component: no `/`, no `..`, no leading dot, at most 128 bytes.
`run --session`, `show`, `ship` and `adopt` all refuse anything else, and `adopt` refuses it
*after* reading the bundle's manifest, because that id came from another machine.

This is a boundary, not pedantry: `adopt` deletes the destination before moving the bundle in,
so an unchecked id from a hand-written bundle is an arbitrary write and an arguably worse
delete. The check is `sessions::validate_id`, and a test builds a bundle that names `../../`
to prove the target survives.

## The credential gateway

The model runs `bash -lc` in the sandbox, so anything that process can reach, the model can
reach. That includes its environment: with `LIMES_API_KEY` in it, one command —
`env | grep LIMES_API_KEY` — reads the key and, because the sandbox has network access,
could send it anywhere. Dropping the variable is not a fix either: a process can read the
environment of another process with the same uid through `/proc`, so the key has to leave
the sandbox, not just its argv. Two things are true and worth stating separately: commands no
longer inherit the key variables at all (`host/src/agent_host.rs::command_env` removes them,
measured by `tests/capability_tests.sh`), and a same-uid process can still read `/proc` of the
host — which is why the deployment form, not the runtime, is the boundary.

So it does. `limes-llm-gateway` is a second, small process that holds the key and shares
only the agent's network namespace:

| | agent container | gateway container |
|---|---|---|
| runs | `limes` (the loop, commands, sessions) | `limes-llm-gateway` (HTTP forwarding) |
| holds | processes, disk, budget | the provider key |
| credentials | none (`LIMES_LLM_PROXY=1`) | `LIMES_API_KEY` or `LIMES_GATEWAY_KEY_FILE` |
| talks to the model | `POST 127.0.0.1:18990/v1/...` | the provider |

The gateway is not in the action path. It adds `Authorization` (or `x-api-key` and
`anthropic-version`), optionally injects `LIMES_API_TAGS` into an OpenAI body, forwards the
request, and returns the provider's status and body unchanged — a 429 stays a 429, because
retrying is the agent's job and retrying in two places would double the wait. It has no
allowlist, no rewriting and no approval step, and it never runs a command or reads a file.

Settings live where they belong: model, base, retries and context limit are the agent's
(`LIMES_MODEL`, `LIMES_LLM_PROXY`, `LIMES_API_BASE`); the credential, style and tags are the
gateway's.

**What this does not fix.** The gateway shares the network namespace, so the same transport
that reaches the provider also reaches the internet: command egress is still open. Closing
it needs either a per-command network namespace (`unshare -n` is denied inside the container,
measured) or a microVM platform that supplies egress control. It is listed as a limitation
rather than implied to be solved.

The gateway is also 27 gateway checks of its own — see [Verification](verification.md) — and
the decisions, measurements and rejected alternatives are in
[ADR 0003](adr/0003-isolation-gateway.md).

## Watching and steering a run

`limes run` writes progress to stderr while it works, and every session keeps its state on
disk. The console and the terminal commands below read that same session directory and add
the one thing a reader cannot do: talk back.

The split is a contract: **stdout carries the summary and nothing else**, so
`limes run "…" > summary.txt` is safe to script; **stderr carries what is happening**, one
line per event, so a person watching a ten-minute run sees it move:

```
limes: turn 1 · ctx 2.4k/128.0k · 2.4k in / 39 out · $0.0004
limes: $ sleep 0.5; echo built
limes: turn 2 · ctx 2.4k/128.0k · 4.8k in / 78 out · $0.0008
limes: $ echo a   (2 commands, concurrent)
```

Commands are folded onto one line and bounded, so a heredoc shows what it builds instead of
`cat <<'EOF'`. `LIMES_QUIET=1` silences all of it — for a cron job, or when a caller only
reads the summary. In a container the same lines arrive in `podman logs`, because they are
not gated on a terminal.

Two writers, one surface each — this is the point, not a detail:

| who | file | why |
|---|---|---|
| the model | `transcript.json` | it reads the file at the top of a turn and writes it back after the reply, so a second writer would be silently overwritten |
| a person | `human/inbox.jsonl` | append-only; the guest drains it at a turn boundary and the lines arrive as `[human] ...` |
| a person | `stop` | touch it to end the command that is running now: the host kills its process group and returns exit 130 as a normal tool result, so the run continues |

The console's message endpoint and `limes say` append to the inbox; its stop action and
`limes stop` touch `stop`. No reader writes a transcript, and a session is started only by a
person — with `limes run`, or by the console through its configured launcher.

### The terminal door: watch, say, stop

The console needs a browser and a token. For a run over SSH, in a script, or on a machine
where only files and `limes` exist, the same three things are small commands:

```bash
limes watch <id>          # the timeline, printed and followed; exits when the session ends
limes watch <id> --json   # one JSON object per row, for a pipe
limes say <id> "use make -j4"    # append one line to the person's side
limes stop <id>           # ask the host to stop the command in flight
```

`watch` prints what the host saw — the model's steps, the commands and their exit codes from
`exec.jsonl`, the turn status — and then polls every 300 ms. It returns when the session is no
longer running and two consecutive polls bring nothing, so `limes watch "$id" | grep '^\$ '`
is a command log and `limes watch "$id"` is a tail. `say` and `stop` write through
`limes_session::send_human` / the `stop` file — the same resolution the console API uses, so a
message to a session the console started lands in `<home>/human/<id>/`, where that session's
host actually reads it.

## Sessions and moving them between nodes

A session is a plain directory, so a run can be moved and continued elsewhere:

```bash
limes run --session night-1 "…"      # on node A
limes ship night-1 night-1.limespack
limes adopt night-1.limespack         # on node B
limes run --session night-1 "continue"
```

```
$LIMES_HOME/sessions/<id>/transcript.json   the messages sent to the model
                                            (exposed to commands as $LIMES_TRANSCRIPT;
                                             the model may rewrite it — edits stick)
$LIMES_HOME/sessions/<id>/meta.json         turns, tokens, cost, status, summary,
                                            started, finished
$LIMES_HOME/sessions/<id>/log/              tool output, last command, tasks/<id>.out,
                                            tasks/index.jsonl (what each task did)
$LIMES_HOME/sessions/<id>/.lock             flock: one owner at a time
```

A resumed session keeps its record: `started` never moves, and turns, tokens and cost
accumulate across runs instead of being reset. A run stopped with Ctrl-C is recorded as
`interrupted` (exit code 130) after the host kills whatever was running — the in-flight
command's process group and every background job — so the record never says `running` for
something that is gone.

What travels is **session state**; the project tree is a different volume. In the shipped
deployments the two are separate mounts (`/state` for the session, `/work` for the tree), so
deleting or replacing the workspace leaves the record, and the record is what a bundle moves
to the next node. A bundle carries a manifest with a sha256 per file, and `adopt` refuses a
bundle that does not match it. There is no scheduler or service discovery — several sessions
are several processes, and that is stated plainly rather than implied.

## Harnesses: what a run may load, and what it records

A session tree runs one loop per agent, chosen by whoever delegated. The operator decides
*which* loops exist, never which one is used:

| variable | what it does | default |
|---|---|---|
| `LIMES_AGENT_COMPONENT` | the component the run itself starts with | `dist/limes-agent.component.wasm` |
| `LIMES_HARNESS_NAME` | the name that component is offered under | `minimal` |
| `LIMES_HARNESSES` | extra harnesses, `name=path` separated by commas | none |

```bash
# one run, two loops: the model may delegate a subtask to `plan`
LIMES_HARNESSES="plan=$PWD/dist/limes-harness-plan.component.wasm" \
  limes run --allow-subagents "migrate the config loader; split it if that helps"
```

A malformed list is a startup error, not a silently smaller set. `limes doctor` prints what a
run offers and what it was started with:

```
component: dist/limes-agent.component.wasm
  sha256:  bdf3545a…
harnesses: minimal, plan (default: minimal)
```

An `agent` task must name one of those names; a missing or unknown name is a refused turn that
lists the set, and a `shell` task may not name one. The choice is recorded three times: the
session's `meta.json` (`harness`, `component_sha256`), the task ledger
(`log/tasks/index.jsonl`, one `harness` per delegated task), and the console's session detail
(`harness` plus a `subtasks` array). Recorded is not pinned — only `LIMES_AGENT_SHA256` pins the
run's own component, and the set is a launch-time list of files, not a registry.

The image ships both components (`/opt/limes/limes-agent.component.wasm` and
`limes-harness-plan.component.wasm`), so a container deployment opts in with
`-e LIMES_HARNESSES=plan=/opt/limes/limes-harness-plan.component.wasm`.

## Commands

```
limes run [--session <id>] [--task-file <f>] [--allow-subagents]
           [--ephemeral] [--apply] <task>               run one session
limes sessions [--json]                                list sessions
limes show <id>                                        a session's record and result
limes ship <id> [file]                                 bundle a session for another node
limes adopt <file>                                     unpack and verify a bundle
limes models                                           what the endpoint offers (context, price)
limes watch [<id>] [--json]                            follow a session's timeline
limes say <id> <text>                                  append a line to the human channel
limes stop <id>                                        stop the command in flight
limes prompt                                           the model-facing prompt
limes version                                          driver and component versions
limes doctor                                           what this process can do
limes kernel prompt|version|step …                      the kernel test fixture
```

`limes` is the runtime; `limes-console` is the control plane, `limes-audit` verifies the
chained files and `limes-mcp` is the tool client the model runs. Each has its own README under
its crate; the console's endpoints are in [console/README.md](../console/README.md).

`run` takes one task. Several tasks are several processes:

```bash
limes run "task A" & limes run "task B" & wait
```

Environment, grouped by what it changes. Anything unset keeps the value in the last column.

| variable(s) | what it changes | default |
|---|---|---|
| `LIMES_HOME` | where sessions live; the shipped manifests set `/state` | `./.limes` |
| `LIMES_WORKDIR` | the directory commands run in | `.` |
| `LIMES_AGENT_COMPONENT` | the component this run starts with | `dist/limes-agent.component.wasm` |
| `LIMES_AGENT_SHA256` | pin that component: different bytes refuse to start | unset (accept) |
| `LIMES_HARNESSES`, `LIMES_HARNESS_NAME` | the extra loops a delegated task may name, and the name of the run's own | unset, `minimal` ([harnesses](#harnesses-what-a-run-may-load-and-what-it-records)) |
| `LIMES_MAX_COST`, `LIMES_PRICE_IN/OUT/CACHED` | the tree's spend ceiling in USD and the per-1M-token prices that make it real | unset, `0.15/0.60` |
| `LIMES_MAX_TURNS`, `LIMES_CTX_LIMIT` | the turn ceiling, and a context window override (default: the model's own) | `40`, from the endpoint |
| `LIMES_MAX_TASKS`, `LIMES_MAX_SUBAGENTS`, `LIMES_MAX_SUBAGENT_DEPTH` | how many background tasks and sub-agents one session may create, and how deep they nest | `8`, `4`, `2` |
| `LIMES_MAX_COMMAND_TIMEOUT`, `LIMES_ISOLATE_COMMANDS` | an operator cap on a model-chosen timeout, and a force-off for command namespaces | unset, on |
| `LIMES_MODEL`, `LIMES_API_BASE`, `LIMES_API_STYLE` | which model and endpoint, and `openai`/`anthropic`/`auto` | endpoint's first model / provider default / `auto` |
| `LIMES_API_KEY`, `LIMES_LLM_PROXY` | the credential (a development convenience), or "no key: talk to the gateway" | unset |
| `LIMES_API_TAGS`, `LIMES_ANTHROPIC_VERSION` | gateway-side request tags, and the Anthropic version header | unset |
| `LIMES_LLM_RETRIES`, `LIMES_LLM_MIN_INTERVAL_MS` | retries for 429/5xx, and a floor between calls | `3`, unset |
| `LIMES_MAX_TOKENS`, `LIMES_TEMPERATURE`, `LIMES_RESPONSE_FORMAT` | sampling knobs forwarded to the provider | provider defaults |
| `LIMES_EPHEMERAL`, `LIMES_EXEC_LOG`, `LIMES_HUMAN_DIR`, `LIMES_SKILLS` | copy-in workspace, the command record's path, the human's directory, the skill catalog | off, `<session>/exec.jsonl`, `<session>/human`, `/skills` |
| `LIMES_QUIET` | silence the stderr progress lines | unset |
| `LIMES_MOCK`, `LIMES_MOCK_USAGE`, `LIMES_KERNEL` | scripted model and scripted usage (tests), and the kernel fixture path | unset |
| `LIMES_DEBUG_INBOX`, `LIMES_SWEEP_DEBUG` | debug tracing of the human channel and the subreaper sweep | unset |

`LIMES_SUBAGENTS` is deliberately **ignored**: a second model loop has to be asked for with
`--allow-subagents`, so an inherited environment cannot start one. Commands see
`LIMES_TRANSCRIPT` and `LIMES_SESSION_DIR`; the host strips the human-channel variables and
the credential variables from their environment before it runs them.

`LIMES_EXEC_LOG` (default `<session>/exec.jsonl`) is the host's record of every command it
started: one chained line per command with the shell, its working directory, exit code and
duration. It is what the console (and `limes watch`) show as the commands of a turn, and
`limes-audit verify` checks it with the same code it uses for the usage ledger.

`LIMES_HUMAN_DIR` (default `<session>/human`) is where the host reads the human side of a
conversation from. It is **not** passed to the model's commands: the human channel is a write
surface with one owner, and the write owner is a person, not the session.

`LIMES_MAX_COMMAND_TIMEOUT` is an operator's ceiling on the timeout the model asks for (a
smaller model-chosen timeout is kept): the enforced half of a fixed-cutoff harness, which is
what the benchmark's `fixed30` arm uses. `LIMES_LLM_MIN_INTERVAL_MS` spaces model requests
apart inside one process, for endpoints that rate-limit by the second.

`LIMES_ISOLATE_COMMANDS=auto|0|1` (default `auto`) controls the per-command user+PID
namespace described under [The published image](#the-published-image). `auto` and `1` probe
the host once, at the first command; `0` forces the shared namespace, which is the fallback
path the subreaper sweep exists for. A host that forbids nested namespaces falls back to the
shared namespace either way rather than failing the run, and `limes doctor` prints the mode
that is actually active, so it can be checked instead of assumed.

### A workspace the session may destroy

`limes run --ephemeral` copies the workspace into the session's state directory, runs there,
and writes a unified diff next to the session record:

```bash
limes run --ephemeral "refactor the parser"      # edits happen in a copy
limes run --ephemeral --apply "refactor the parser"   # a person applies them afterwards
```

The real tree is untouched without `--apply`, so `rm -rf` in the workspace costs the copy.
`LIMES_EPHEMERAL=1` does the same for a container, where the entrypoint passes no flags. The
diff is at `$LIMES_HOME/ephemeral/<session>/workspace.diff`; the console shows it. Copying
skips `target/`, `node_modules/`, `.mooncakes/`, `_build/` and `__pycache__/`, and reproduces
symlinks instead of following them.

For the guarantee to be physical rather than procedural, mount the seed **read-only** and let
the copy be the only writable place (see `deploy/compose.ephemeral.yaml`).

A session the console starts always gets this shape, whether it is a container or a Pod: the
seed is read-only, the copy is `$LIMES_HOME/ephemeral/<session>/work`, and the person's side is
`$LIMES_HOME/human/<session>/inbox.jsonl`, mounted at `/human` read-only inside the agent. The
console writes messages there and the host reads them from there, so the model can read what a
person said and cannot write it — the same property the manifests have, for the path that
starts sessions from the UI.

`LIMES_SKILLS` (default `/skills`) is a **read-only** directory of `SKILL.md` files. The host
scans it once per run and writes `<session>/skills/index.json`; the prompt points at that
index, and the model reads whichever skill it decides it needs. Nothing is injected into the
prompt — a catalog the model never opens costs no tokens.

`LIMES_AUDIT_FILE` (default `/audit/usage.jsonl`, empty disables) is the gateway's usage
ledger: one JSON line per forwarded model call. It is written where the agent's container
cannot reach, so a session cannot rewrite what it spent; `meta.json` is a convenience. The
shipped manifests mount it as its own volume.

`LIMES_API_TAGS` is a comma-separated list put on the request body as `"tags": [...]`. Some
gateways require it for attribution — the Nous Portal, for example, rejects requests without
a `user=…` tag.

## Version control in a session

The shipped image has no VCS at all, so a session that needs local history uses a second one:
`make image-toolbox` builds `limes:toolbox` (63 MB, FROM the shipped image) from
`container/Containerfile.toolbox` — the shipped image plus jj 0.48.0 (static musl, release
tarball pinned by sha256), and **deliberately no git**. It is manual only:
`make image` does not build it, and neither `make check` nor the release workflow references
it, so a mistake there cannot reach a published tag.

The missing git is the boundary, not an oversight. jj's Git backend is native for local work,
so `jj git init --colocate` reads an existing `.git/` history with no git binary, and
`status`, `diff`, `log`, `describe`, `new`, `absorb`, `bookmark`, `squash` and `undo` all run
offline. `clone`, `fetch` and `push` shell out to `git`, so they fail: there is no remote and
no credential in the image, because credentials live in the gateway and the platform, never in
a sandbox. The identity is baked in as `JJ_USER=agent` / `JJ_EMAIL=agent@localhost`; override
it with `-e JJ_USER=...`. [ADR 0007](adr/0007-tools-and-verification.md) records why jj is
inside the sandbox and why distribution and credentials stay outside it.

Run it against a workspace by hand:

```bash
make image-toolbox
podman run --rm -it --entrypoint /bin/bash -v "$PWD:/work" -w /work limes:toolbox -lc 'jj status'
```

In a session, `LIMES_WORKDIR` names the tree and the agent's image is the toolbox variant, so
the model's `bash -lc` gets the same shell plus `jj` and still no `git`; the deployment shape
is in [deploy](deploy.md#a-session-that-needs-version-control). The model's instructions are
[skills/jj/SKILL.md](../skills/jj/SKILL.md) — indexed like any other skill, with no part of it
in the prompt unless the model opens it.

