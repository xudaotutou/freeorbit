# Operations: running, steering, moving

## Running in a container

For a deployment — Compose, Kubernetes, or podman without a cluster — see
[deploy](deploy.md). This section is the same arrangement, spelled out as flags.

## Where the session lives

The shipped manifests give the session its own volume: the agent's `ORBIT_HOME` is `/state`
(the `orbit-state` named volume in Compose, an `emptyDir` in the Kubernetes Pod), while the
project tree is `/work`. That split is the point — the model's commands can write the
workspace, so a session record kept under `/work` could be rewritten by the model, and
deleting the workspace would delete the record. Deleting `workspace/` therefore does not
delete session records: `orbitd sessions`, `show`, `ship` and `adopt` read the state volume,
and a record can be read from the host with `orbitd-tui --home <the mounted state volume>`.

The manual `podman run` below and `container/run.sh` still keep session state inside the
mounted workspace; use the manifests for the separated layout.

### The published image

Every `v*` tag is built by [release.yml](../.github/workflows/release.yml), smoke-tested, and
pushed to GitHub Container Registry with `:<version>`, `:<major.minor>`, `:latest` and
`:sha-<short>`; a manual run publishes `:edge`. A pre-release tag gets only its own version,
so `latest` and the `major.minor` alias always point at a stable release. The workflow attests provenance for the push, so
the digest can be verified rather than trusted:

```bash
docker pull ghcr.io/xudaotutou/freeorbit:latest
cosign verify-attestation --type slsaprovenance \
  --certificate-identity-regexp '^https://github.com/xudaotutou/freeorbit/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/xudaotutou/freeorbit@sha256:<digest>
```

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
ORBIT_API_KEY=... ./container/run.sh "inspect this repository"
# WORKDIR=/srv/project SESSION=nightly ORBIT_MODEL=... ./container/run.sh "..."
```

`container/run.sh` starts two containers that share a network namespace and nothing else:
the agent (`uid 1000`, `--cap-drop=ALL`, `--security-opt no-new-privileges`, read-only root
filesystem with a 64 MB `/tmp`, and the availability ceilings below) and the gateway holding
the key. Before starting, it scans the mounted directory with `scripts/workspace-scan.sh` and
warns about credentials it finds; `STRICT=1` refuses to start instead. The agent gets `ORBIT_LLM_PROXY=1` and no key at all; the gateway
answers on `127.0.0.1:18990` and forwards to the provider. Both are the same image, started
with different entry points.

The manual equivalent, if you would rather see the flags:

```bash
podman run --rm -it --userns=keep-id \
  --cap-drop=ALL --security-opt no-new-privileges \
  --pids-limit=256 --memory=1g --cpus=1 \
  --read-only --tmpfs /tmp:rw,size=64m \
  -v "$PWD:/work:z" \
  -e ORBIT_LLM_PROXY=1 -e ORBIT_API_BASE=http://127.0.0.1:18990/v1 \
  freeorbit:dev run "inspect this repository"          # note: no ORBIT_API_KEY here
```

Passing `-e ORBIT_API_KEY` to the agent container still works and is **discouraged**: the
model's own commands run as the same uid, so they read that variable either way — inherited,
or from `/proc/<pid>/environ` of the host process. Clearing the child's environment does not
help, because the parent's is still readable (measured; see
[ADR 0003](adr/0003-isolation-gateway.md)). Where the key is must be verifiable, not
assumed: `orbitd doctor` prints `credential: no key here (credential gateway)` when a gateway
holds it, and `credential: key in this process` plus a warning naming both routes to it when
it is in the run's own environment.

The image is Alpine + two **statically linked** Rust binaries + the component: **25.8 MB**
(23.6 MB before the gateway), and it runs as UID 1000 with no daemon inside. `orbitd`
embeds wasmtime, so there is no `wasmtime` CLI in the image (it existed for the removed
shell driver); `curl` and `jq` are gone too, because the host uses `ureq` and `serde_json`. `bash` stays — that is how model
commands run. Measured on a real AlmaLinux 9 host with podman 5.8.2: `version`, `doctor`, a
scripted session, a background task, a keyless session through the gateway, and the hardened
flag set all run inside the container.



## What the limits are for

Three different things get called "hardening". They are not the same, and only one of them is
about keeping data in:

| class | flags | what it does | what it does not do |
|---|---|---|---|
| **availability** | `--memory`, `--cpus`, `--pids-limit`, tmpfs size | keeps the host up when a command misbehaves | does not stop exfiltration; a leak needs no memory |
| **blast radius** | `ORBIT_MAX_TASKS` (8), `ORBIT_MAX_SUBAGENTS` (4), `ORBIT_MAX_SUBAGENT_DEPTH` (2) | bounds how many independent actors one session can create, and keeps it observable | does not share a budget between them |
| **economic** | `ORBIT_MAX_COST`, `ORBIT_PRICE_*` | bounds what one session may spend | is per session: each sub-agent has its own ceiling (roadmap: shared budget) |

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
reach. That includes its environment: with `ORBIT_API_KEY` in it, one command —
`env | grep ORBIT_API_KEY` — reads the key and, because the sandbox has network access,
could send it anywhere. Dropping the variable is not a fix either: a process can read the
environment of another process with the same uid through `/proc`, so the key has to leave
the sandbox, not just its argv.

So it does. `orbit-llm-gateway` is a second, small process that holds the key and shares
only the agent's network namespace:

| | agent container | gateway container |
|---|---|---|
| runs | `orbitd` (the loop, commands, sessions) | `orbit-llm-gateway` (HTTP forwarding) |
| holds | processes, disk, budget | the provider key |
| credentials | none (`ORBIT_LLM_PROXY=1`) | `ORBIT_API_KEY` or `ORBIT_GATEWAY_KEY_FILE` |
| talks to the model | `POST 127.0.0.1:18990/v1/...` | the provider |

The gateway is not in the action path. It adds `Authorization` (or `x-api-key` and
`anthropic-version`), optionally injects `ORBIT_API_TAGS` into an OpenAI body, forwards the
request, and returns the provider's status and body unchanged — a 429 stays a 429, because
retrying is the agent's job and retrying in two places would double the wait. It has no
allowlist, no rewriting and no approval step, and it never runs a command or reads a file.

Settings live where they belong: model, base, retries and context limit are the agent's
(`ORBIT_MODEL`, `ORBIT_LLM_PROXY`, `ORBIT_API_BASE`); the credential, style and tags are the
gateway's.

**What this does not fix.** The gateway shares the network namespace, so the same transport
that reaches the provider also reaches the internet: command egress is still open. Closing
it needs either a per-command network namespace (`unshare -n` is denied inside the container,
measured) or a microVM platform that supplies egress control. It is listed as a limitation
rather than implied to be solved.

The gateway is also 25 offline checks of its own — see [Verification](verification.md) — and
the decisions, measurements and rejected alternatives are in
[ADR 0003](adr/0003-isolation-gateway.md).

## Watching and steering a run

`orbitd run` writes progress to stderr while it works, and every session keeps its state on
disk. The terminal UI reads that same session directory and adds the one thing a reader
cannot do: talk back.

The split is a contract: **stdout carries the summary and nothing else**, so
`orbitd run "…" > summary.txt` is safe to script; **stderr carries what is happening**, one
line per event, so a person watching a ten-minute run sees it move:

```
orbitd: turn 1 · ctx 2.4k/128.0k · 2.4k in / 39 out · $0.0004
orbitd: $ sleep 0.5; echo built
orbitd: turn 2 · ctx 2.4k/128.0k · 4.8k in / 78 out · $0.0008
orbitd: $ echo a   (2 commands, concurrent)
```

Commands are folded onto one line and bounded, so a heredoc shows what it builds instead of
`cat <<'EOF'`. `ORBIT_QUIET=1` silences all of it — for a cron job, or when a caller only
reads the summary. In a container the same lines arrive in `podman logs`, because they are
not gated on a terminal.

```bash
make tui                                # build it once
orbitd-tui                              # reads $ORBIT_HOME, or ./.orbit
orbitd-tui --home /mnt/state            # the container's /state volume, mounted on the host
```

```
┌ sessions ────────────────┬ rebuild ──────────────────────────────────────┐
│ ▶ probe     running  3   │ 3 turns · $0.0003 · tidy the build            │
│   bench     done     7   │ model  {"action":"exec","shell":"cargo build"}│
│   fix-ci    failed   2   │ tool   finished in 4.2s, exit 0               │
│                          │ human  use make -j4                           │
├──────────────────────────┴───────────────────────────────────────────────┤
│ say something: use make -j4_                                             │
└──────────────────────────────────────────────────────────────────────────┘
↑↓ select · Enter send · Esc stop command · Tab scroll · q quit
```

Two write surfaces, one owner each — this is the point, not a detail:

| who | file | why |
|---|---|---|
| the model | `transcript.json` | it reads the file at the top of a turn and writes it back after the reply, so a second writer would be silently overwritten |
| a person | `human/inbox.jsonl` | append-only; the guest drains it at a turn boundary and the lines arrive as `[human] ...` |
| a person | `stop` | touch it to end the command that is running now: the host kills its process group and returns exit 130 as a normal tool result, so the run continues |

**Enter** appends to the inbox when the session is live, and starts `orbitd run --session`
when it is idle. **Esc** touches `stop`. The UI never writes a transcript, never starts a
session twice, and opens no port — it can run on your laptop against a mounted volume.

The TUI is a separate crate: `ratatui` is not a dependency of `orbitd`, the binary is not in
the image, and `cargo build --bin orbitd` never compiles it.

### The same three actions without a full-screen UI

The TUI needs a terminal with a size, cursor keys and a redraw loop. For a run over SSH, in a
script, or on a machine where only files and `orbitd` exist, the same three things are small
commands:

```bash
orbitd watch <id>          # the timeline, printed and followed; exits when the session ends
orbitd watch <id> --json   # one JSON object per row, for a pipe
orbitd say <id> "use make -j4"    # append one line to the person's side
orbitd stop <id>           # ask the host to stop the command in flight
```

`watch` prints what the host saw — the model's steps, the commands and their exit codes from
`exec.jsonl`, the turn status — and then polls every 300 ms. It returns when the session is no
longer running and two consecutive polls bring nothing, so `orbitd watch "$id" | grep '^\$ '`
is a command log and `orbitd watch "$id"` is a tail. `say` and `stop` write through
`orbit_session::send_human` / the `stop` file — the same resolution the console API uses, so a
message to a session the console started lands in `<home>/human/<id>/`, where that session's
host actually reads it.

## Sessions and moving them between nodes

A session is a plain directory, so a run can be moved and continued elsewhere:

```bash
orbitd run --session night-1 "…"      # on node A
orbitd ship night-1 night-1.orbitpack
orbitd adopt night-1.orbitpack         # on node B
orbitd run --session night-1 "continue"
```

```
$ORBIT_HOME/sessions/<id>/transcript.json   the messages sent to the model
                                            (exposed to commands as $ORBIT_TRANSCRIPT;
                                             the model may rewrite it — edits stick)
$ORBIT_HOME/sessions/<id>/meta.json         turns, tokens, cost, status, summary,
                                            started, finished
$ORBIT_HOME/sessions/<id>/log/              tool output, last command, tasks/<id>.out,
                                            tasks/index.jsonl (what each task did)
$ORBIT_HOME/sessions/<id>/.lock             flock: one owner at a time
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

## Commands

```
orbitd run [--session <id>] [--task-file <f>] [--allow-subagents] <task>
                                                        run one session
orbitd sessions [--json]                                list sessions
orbitd show <id>                                        a session's record and result
orbitd ship <id> [file]                                 bundle a session for another node
orbitd adopt <file>                                     unpack and verify a bundle
orbitd models                                           what the endpoint offers (context, price)
orbitd-tui [--home <path>]                              watch sessions and talk to them
orbitd prompt                                           the model-facing prompt
orbitd version                                          driver and component versions
orbitd doctor                                           what this process can do
orbitd kernel prompt|version|step …                      the kernel test fixture
```

`run` takes one task. Several tasks are several processes:

```bash
orbitd run "task A" & orbitd run "task B" & wait
```

Environment: `ORBIT_AGENT_COMPONENT`, `ORBIT_HOME` (default `./.orbit`; the shipped
manifests set it to `/state`), `ORBIT_WORKDIR`,
`ORBIT_MODEL`, `ORBIT_API_BASE`, `ORBIT_API_KEY`, `ORBIT_API_STYLE`, `ORBIT_API_TAGS`,
`ORBIT_ANTHROPIC_VERSION`, `ORBIT_MAX_TOKENS`, `ORBIT_TEMPERATURE`, `ORBIT_RESPONSE_FORMAT`,
`ORBIT_LLM_RETRIES`, `ORBIT_LLM_MIN_INTERVAL_MS`, `ORBIT_MAX_COMMAND_TIMEOUT`,
`ORBIT_CTX_LIMIT`, `ORBIT_MAX_TURNS`, `ORBIT_PRICE_IN`, `ORBIT_PRICE_OUT`,
`ORBIT_PRICE_CACHED`, `ORBIT_MAX_COST`, `ORBIT_MOCK`, `ORBIT_MOCK_USAGE`, `ORBIT_KERNEL`,
`ORBIT_MAX_SUBAGENTS`, `ORBIT_MAX_SUBAGENT_DEPTH`, `ORBIT_SKILLS`, `ORBIT_AUDIT_FILE`,
`ORBIT_HUMAN_DIR`.

`ORBIT_EXEC_LOG` (default `<session>/exec.jsonl`) is the host's record of every command it
started: one chained line per command with the shell, its working directory, exit code and
duration. It is what the TUI and the console show as the commands of a turn, and
`orbitd-audit verify` checks it with the same code it uses for the usage ledger.

`ORBIT_HUMAN_DIR` (default `<session>/human`) is where the host reads the human side of a
conversation from. It is **not** passed to the model's commands: the human channel is a write
surface with one owner, and the write owner is a person, not the session.

`ORBIT_MAX_COMMAND_TIMEOUT` is an operator's ceiling on the timeout the model asks for (a
smaller model-chosen timeout is kept): the enforced half of a fixed-cutoff harness, which is
what the benchmark's `fixed30` arm uses. `ORBIT_LLM_MIN_INTERVAL_MS` spaces model requests
apart inside one process, for endpoints that rate-limit by the second.

### A workspace the session may destroy

`orbitd run --ephemeral` copies the workspace into the session's state directory, runs there,
and writes a unified diff next to the session record:

```bash
orbitd run --ephemeral "refactor the parser"      # edits happen in a copy
orbitd run --ephemeral --apply "refactor the parser"   # a person applies them afterwards
```

The real tree is untouched without `--apply`, so `rm -rf` in the workspace costs the copy.
`ORBIT_EPHEMERAL=1` does the same for a container, where the entrypoint passes no flags. The
diff is at `$ORBIT_HOME/ephemeral/<session>/workspace.diff`; the console shows it. Copying
skips `target/`, `node_modules/`, `.mooncakes/`, `_build/` and `__pycache__/`, and reproduces
symlinks instead of following them.

For the guarantee to be physical rather than procedural, mount the seed **read-only** and let
the copy be the only writable place (see `deploy/compose.ephemeral.yaml`).

A session the console starts always gets this shape, whether it is a container or a Pod: the
seed is read-only, the copy is `$ORBIT_HOME/ephemeral/<session>/work`, and the person's side is
`$ORBIT_HOME/human/<session>/inbox.jsonl`, mounted at `/human` read-only inside the agent. The
console writes messages there and the host reads them from there, so the model can read what a
person said and cannot write it — the same property the manifests have, for the path that
starts sessions from the UI.

`ORBIT_SKILLS` (default `/skills`) is a **read-only** directory of `SKILL.md` files. The host
scans it once per run and writes `<session>/skills/index.json`; the prompt points at that
index, and the model reads whichever skill it decides it needs. Nothing is injected into the
prompt — a catalog the model never opens costs no tokens.

`ORBIT_AUDIT_FILE` (default `/audit/usage.jsonl`, empty disables) is the gateway's usage
ledger: one JSON line per forwarded model call. It is written where the agent's container
cannot reach, so a session cannot rewrite what it spent; `meta.json` is a convenience. The
shipped manifests mount it as its own volume.

`ORBIT_API_TAGS` is a comma-separated list put on the request body as `"tags": [...]`. Some
gateways require it for attribution — the Nous Portal, for example, rejects requests without
a `user=…` tag.

