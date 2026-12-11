# orbitd-console — the FreeOrbit control plane

The console is the service the browser UI talks to. It reads a FreeOrbit session directory
and exposes it as JSON, serves the static UI `make ui` builds, appends a line to the human's
inbox, touches the stop file, and — **when the deployment opts in** — starts and stops whole
sessions. It is the implementation of
[ADR 0006](../docs/adr/0006-console-control-plane.md): **a control plane outside the
runtime, with its own network, no authority derived from anything the model can write, and
scheduling in the console rather than in the runtime.**

```
console/
  src/lib.rs        the router, AppState, serve() / serve_with_shutdown()
  src/config.rs     environment parsing; no token means no process
  src/auth.rs       bearer-token middleware for every route but /api/health
  src/ids.rs        session id validation (one path component, never escapes the root)
  src/api.rs        the /api handlers and their JSON
  src/launcher.rs   the Launcher seam: NoopLauncher / LocalLauncher / K8sLauncher, and launches.jsonl
  src/assets.rs     static files from ui/dist, with a traversal-proof resolver
  src/main.rs       the binary: config, bind, print, serve
  tests/common/     fixture home, ephemeral server, hand-written HTTP/1.1 client
  tests/http.rs     the HTTP contract and the security cases
  tests/launcher.rs the launcher contract, with a fake `podman` and a fake `kubectl` shell script
  tests/security.rs source checks for the ADR 0006 promises
  tests/startup.rs  the process: fail closed, then serve for real
```

## Security model

Everything below is enforced by code and by tests in `tests/`.

| promise | how |
|---|---|
| No credential of its own | The console never uses a provider key for a model call and has no code path that could. Two narrow exceptions are deliberate and tested: `LocalLauncher` reads `ORBIT_PROVIDER_KEY_FILE` at launch time to hand the value to a session's **gateway** container's environment (never an argv); `K8sLauncher` either reads the same file and inlines it into the Pod spec sent to `kubectl` on **stdin**, or — preferred — writes a `secretKeyRef` and never reads the key at all. `tests/security.rs` fails if any module other than `src/launcher.rs` names a provider credential, and `tests/launcher.rs` proves the value is in the gateway's environment only — never an argv, never the agent container, never a log or the launch record. |
| No open control plane | `ORBIT_CONSOLE_TOKEN` is required and must be non-blank. Unset, blank or whitespace-bearing tokens are a startup failure with instructions, not a warning or a generated default. Nothing starts before the token is validated. |
| Default deny for data | Bearer auth is one middleware layer on the whole router: every `/api/*` route, including an unknown one (401 before 404, so the difference cannot enumerate the API). Two exemptions, both carrying no session data: `GET /api/health` (a constant) and the page shell (`/`, `/app.js`). |
| The shell is public on purpose | A browser cannot load a page that demands a header before any of its code exists to send one. The shell is the same bytes for every viewer; every piece of session data is under `/api/*` and still needs the token. The page asks for the token once and keeps it in `sessionStorage`. |
| Constant-time comparison | The token comparison does not return early on the first mismatching byte (`auth::constant_time_eq`). The token is also redacted from `Config`'s `Debug` output. |
| Loopback by default | `ORBIT_CONSOLE_LISTEN` defaults to `127.0.0.1:18991`. Binding a non-loopback address prints a warning: the console has one shared token and no TLS — put it behind a proxy that terminates TLS. |
| Ids cannot escape | A session id must be one ordinary path component: not empty or blank, at most 128 bytes, no `/` or `\`, no `..`, no leading dot, no control characters. Validation happens before any filesystem call, and the resolved directory is canonicalized and must still be under `$ORBIT_HOME/sessions` (so a symlinked session directory cannot escape either). A launcher validates the id it generated with the same rules. |
| Static paths cannot escape | The asset resolver rejects dot segments, hidden segments, separators after percent-decoding and empty segments, then canonicalizes and requires the result to be inside `ui/dist`. |
| Read-mostly | Session writes are still only `Session::send_human` (append one line to `human/inbox.jsonl`) and `Session::request_stop` (touch `stop`). `meta.json` and `transcript.json` are never written. The console's one own file is `$ORBIT_HOME/launches.jsonl`, opened append-only in `src/launcher.rs`; `tests/security.rs` fails if any other module opens a file for writing or removes/renames state. |
| Starting is opt-in | `ORBIT_LAUNCHER` defaults to `none`. In that mode `POST /api/sessions` and `DELETE /api/sessions/{id}` are 501 and no process is executed — a read-only deployment keeps working, and the API says so instead of pretending. `local` and `k8s` are the two opt-in backends; each validates its own command (`podman` / `kubectl`) at startup. |
| Stop only what it started | `DELETE /api/sessions/{id}` requires the session to appear in the console's own append-only `launches.jsonl`; a session started by hand or by another console is a 409. The object names (containers or a Pod) are rebuilt from the validated id and the **recorded backend**, not read out of the record, so a tampered record cannot redirect a stop. The Kubernetes backend additionally reads the Pod back and refuses to delete it unless it carries all three ownership labels. |
| The key stays out of the agent | The launcher assembles the gateway's environment separately from the agent's. For `local`, the key is set in the **runtime child's environment** and passed as `-e ORBIT_API_KEY` (name only, no `=value`), so it is not on a command line or in `ps`; the agent invocation explicitly removes it from its environment. For `k8s`, the key value is in the gateway container's `env` of the Pod spec (inlined at launch) or a `secretKeyRef` (never read by the console), and it is sent to `kubectl` on **stdin**, never on an argv. `tests/launcher.rs` asserts the agent container's `env` has no key variable for both backends. |
| A Pod must be provably ours | Kubernetes object names are cluster-wide in effect, so the backend derives the Pod name and the `freeorbit/session` label from the validated session id, and both `status` and `stop` read the Pod back and require `app.kubernetes.io/name=freeorbit`, `freeorbit/managed-by=console` and the session label before acting. `create` (not `apply`) is used so a derived name cannot adopt an existing Pod. Tests cover a Pod without the labels: both status and stop refuse and nothing is deleted. |
| The launch record is not model-writable | `$ORBIT_HOME/launches.jsonl` is written by the console only. A launched agent mounts the console home at `/state` **read-only**, with just its own session directory writable — so it can read its record but cannot forge one, and cannot rewrite a sibling session. |
| One message = one line | A message body with `\n` or `\r` is a 400: the inbox is line-oriented and one request must not become several messages. |
| Untrusted content stays content | `meta.json` and the transcript are model-influenced. The API displays them; liveness is the host's `.lock` (`running`), never `status`. Spend shown is `meta.json`'s convenience value — the authoritative ledger is the gateway's `usage.jsonl`. |

The token is never printed, logged or written to disk. Generate one with:

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
```

## Environment

| variable | default | meaning |
|---|---|---|
| `ORBIT_CONSOLE_TOKEN` | **required** | Bearer token; every request except `GET /api/health` must send it. Missing or blank refuses startup. |
| `ORBIT_CONSOLE_LISTEN` | `127.0.0.1:18991` | Socket address to bind (`host:port`, literal IP; not a hostname). |
| `ORBIT_HOME` | `./.orbit` | Sessions live at `$ORBIT_HOME/sessions/<id>`, the same rule the host and the TUI use. The launch record is `$ORBIT_HOME/launches.jsonl`. |
| `ORBIT_UI_DIST` | `ui/dist` | Where the built static UI lives, if it exists. |
| `ORBIT_LAUNCHER` | `none` | `none` (read-only: start/stop answer 501), `local` (one container pair per session via a runtime) or `k8s` (one Pod per session via `kubectl`). An unknown value refuses startup. |
| `ORBIT_LAUNCHER_CMD` | `podman` (`kubectl` for `k8s`) | The command the backend executes: a container runtime for `local`, `kubectl` for `k8s`. An absolute path or a name on `PATH`; a wrapper script works. `k8s` fails startup if it is not executable. |
| `ORBIT_LAUNCHER_IMAGE` | `freeorbit:dev` | The image a launched session's agent and gateway containers run. |
| `ORBIT_PROVIDER_KEY_FILE` | **required when `ORBIT_LAUNCHER=local`; one of this or `ORBIT_LAUNCHER_KEY_SECRET` for `k8s`** | File holding the provider key for a launched session's gateway. Read at launch time; never printed, logged or written. With `k8s` it is inlined into the Pod spec on stdin; with `local` it is inherited by the runtime child process. |
| `ORBIT_LAUNCHER_KEY_SECRET` | unset | `k8s` only. Name of an existing Secret (data key `provider-key`) whose value the session Pod references with `secretKeyRef`. Takes precedence over `ORBIT_PROVIDER_KEY_FILE`; the console then never reads the key. |
| `ORBIT_LAUNCHER_NAMESPACE` | the current context's | `k8s` only. Namespace every session Pod operation uses (`kubectl --namespace`). |
| `ORBIT_LAUNCHER_PULL_POLICY` | `IfNotPresent` | `k8s` only. The session Pod's `imagePullPolicy`: `Always`, `IfNotPresent` or `Never`. |
| `ORBIT_LAUNCHER_CPU_REQUEST` / `_CPU_LIMIT` / `_MEMORY_REQUEST` / `_MEMORY_LIMIT` | `250m` / `2` / `256Mi` / `2Gi` | `k8s` only. Resource requests/limits for a session Pod's **agent** container (the gateway's small fixed pair is in the manifest). |
| `ORBIT_LAUNCHER_SKILLS_CONFIGMAP` / `_MCP_CONFIGMAP` | unset | `k8s` only. ConfigMaps mounted read-only at `/skills` / `/mcp` in a session Pod; unset means an empty `emptyDir` (no catalog). |

## Running

Read-only (the default; start/stop answer 501):

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
export ORBIT_HOME="$PWD/.orbit"
cargo run --release            # from console/
# orbitd-console listening on http://127.0.0.1:18991
#   sessions: /path/to/.orbit/sessions
#   ui:       ui/dist (not built; / says how)
#   auth:     bearer token required for everything except /api/health
#   launcher: none (read-only; POST /api/sessions answers 501)
```

Starting sessions needs a container runtime and the key file the gateway will receive:

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
export ORBIT_HOME="$PWD/.orbit"
export ORBIT_LAUNCHER=local
export ORBIT_LAUNCHER_CMD=podman            # default
export ORBIT_LAUNCHER_IMAGE=freeorbit:dev   # default
export ORBIT_PROVIDER_KEY_FILE=/run/secrets/orbit-provider-key
cargo run --release
#   launcher: local (podman; image freeorbit:dev)
```

Starting sessions on Kubernetes is the same shape, with `kubectl` as the command:

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
export ORBIT_HOME="$PWD/.orbit"
export ORBIT_LAUNCHER=k8s
export ORBIT_LAUNCHER_CMD=kubectl                  # default; must be on PATH
export ORBIT_LAUNCHER_NAMESPACE=freeorbit
export ORBIT_LAUNCHER_KEY_SECRET=freeorbit-credentials   # or ORBIT_PROVIDER_KEY_FILE
export ORBIT_LAUNCHER_IMAGE=freeorbit:dev
cargo run --release
#   launcher: k8s (kubectl; image freeorbit:dev; namespace freeorbit; key from a Secret reference)
```

`deploy/console.yaml` is the in-cluster version: a Deployment with a ServiceAccount whose
Role grants only `create`/`get`/`delete` on Pods in its own namespace, plus the token Secret,
a Service and notes on building a console image that contains `kubectl`.

The console runs next to the runtime (or cluster credentials) it drives: `ORBIT_LAUNCHER_CMD`
is executed as the console's own user, so the console needs the same access an operator has.
It does not need a runtime socket library, a Kubernetes client library, a daemon, or TLS to
one — only the command.

`ORBIT_CONSOLE_LISTEN=127.0.0.1:0` binds a kernel-assigned port and the first stdout line
reports the address actually used (the tests use this).

SIGTERM and Ctrl-C drain in-flight requests before exit. Sessions already started keep
running — stopping them is an explicit `DELETE` (or `podman rm -f`), not a side effect of the
console restarting.

## Starting a session

### The local backend

`LocalLauncher` reproduces the shape of [`container/run.sh`](../container/run.sh) with
`run -d` instead of `run` + `wait`. One session is two containers that share a network
namespace:

| container | what it is | what it gets |
|---|---|---|
| `freeorbit-<id>` | the agent (`<image> run --session <id> <task>`) | `/work` = a workspace, `/state` = the session record, no credential |
| `freeorbit-<id>-gateway` | the credential sidecar (`--entrypoint /usr/local/bin/orbit-llm-gateway`, `--network=container:freeorbit-<id>`) | the provider key, and nothing the model can reach |

Both are hardened like `run.sh`: `--userns=keep-id`, all capabilities dropped,
`no-new-privileges`, a read-only root filesystem, `/tmp` as a small tmpfs, and
`--pids-limit=256 --memory=1g --cpus=1`.

The mounts are the part worth reading twice:

- `/work` is the workspace the model writes. When the API does not name one (it cannot —
  a browser must not choose a host path to mount), the launcher creates
  `$ORBIT_HOME/workspaces/<id>`.
- `/state` is the agent's `ORBIT_HOME`, mounted **read-only** from the console's `$ORBIT_HOME`,
  with only `$ORBIT_HOME/sessions/<id>` mounted writable on top of it. The agent therefore
  writes exactly the session directory the console reads, and nothing else in `$ORBIT_HOME`:
  it can read `launches.jsonl` but cannot forge it, and it cannot rewrite a sibling session.

The id is `{unix-seconds}-{6 lowercase hex}` when the caller does not supply one, and it is
validated with `ids::validate_session_id` in both cases. Container names derive from it, so
`podman ps --filter name=freeorbit-<id>` finds the pair.

### Where the key goes

The key is the gateway's, never the console's and never the agent's:

1. `ORBIT_LAUNCHER=local` requires `ORBIT_PROVIDER_KEY_FILE`; without the variable the
   console refuses to start. A file that is missing or empty fails the launch before any
   container is started (the error names it, and no half-session is left behind).
2. At launch, `LocalLauncher` reads the file and sets `ORBIT_API_KEY` in the **runtime child
   process's environment**. The gateway argv contains `-e ORBIT_API_KEY` with no `=value`, so
   podman inherits it — the key is never on a command line, in `ps`, in a log or in
   `launches.jsonl`.
3. The agent's argv is assembled from a separate environment list that has no key, and the
   agent invocation explicitly removes `ORBIT_API_KEY` from the runtime's environment too.
4. The runtime child also has `ORBIT_CONSOLE_TOKEN` removed: the console's own token is not
   part of what a container runtime needs.

`tests/launcher.rs` asserts all four points with a fake `podman` that records argv and
whether the key was in its environment.

### The launch record

Every successful start appends one JSON line to `$ORBIT_HOME/launches.jsonl`:

```json
{"ts":1796971891,"session":"1796971891-a37583","backend":"local","task":"build the e2e artifact","containers":["freeorbit-1796971891-a37583","freeorbit-1796971891-a37583-gateway"]}
```

Both backends share this file; `backend` is `local` or `k8s`, and a Kubernetes record names
the Pod:

```json
{"ts":1796971891,"session":"1796971891-a37583","backend":"k8s","task":"build the e2e artifact","containers":["freeorbit-1796971891-a37583"]}
```

The file is append-only and is the console's answer to "who started this session" (ADR 0006:
evidence is the console's launch records plus the gateway ledger, never a model-writable
file). If the append fails, the containers/Pod are removed and the start fails — a running
session with no record is an orphan. `DELETE` requires a record, and the object it removes is
rebuilt from the validated session id and the recorded backend rather than read out of the
file.

## The Kubernetes backend

`K8sLauncher` implements the same three methods and is selected with `ORBIT_LAUNCHER=k8s`.
One session is one **Pod** with the same two containers; the Pod's network namespace is shared
by construction, so the agent reaches the gateway on `127.0.0.1:18990` and has no address of
its own. The manifest is built as JSON with `serde_json` and the shape follows
[`deploy/kubernetes.yaml`](../deploy/kubernetes.yaml).

### Why `kubectl` and not a client library

The backend is a child process (`ORBIT_LAUNCHER_CMD`, default `kubectl`), not a library:

- **The dependency rule.** This crate is pure Rust by design: no TLS stack, no container SDK,
  no socket client, and the musl build has no C dependency. `kube`/`k8s-openapi` would pull a
  large tree in for three subcommands.
- **Operations already solved it.** An operator configures a ServiceAccount, a Role and a
  kubeconfig; `kubectl` uses them, including in-cluster credentials. The console needs no
  second way to authenticate.
- **The cost, stated honestly.** There is no watch stream: `status` polls
  `kubectl get pod -o json`, one process per call, so it is not a low-latency event feed, and
  a caller must poll it. That is acceptable for the console's current `/events?since=N`
  polling UI and is the documented next step for a real dashboard.

`start` runs `kubectl create -f -` and pipes the manifest to its **stdin**. `create` rather
than `apply` is deliberate: Pod names are derived from session ids, and `apply` would adopt
and rewrite a Pod this console did not create. `stop` runs
`kubectl delete pod <name> --grace-period=5`.

### The Pod

| container | command | what it gets |
|---|---|---|
| `agent` | `["orbitd","run","--session","<id>","<task>"]` | `/work` (workspace), `/state` (session record), `/session` (handshake), `/skills` and `/mcp` read-only; **no credential** |
| `gateway` | `["/usr/local/bin/orbit-llm-gateway"]` | `ORBIT_API_KEY` from the Secret or inlined at launch, `/audit` for the usage ledger, `/session` for the exit handshake |

Pod-level and per-container hardening: `runAsNonRoot`, `runAsUser: 1000`, `runAsGroup:
1000`, `fsGroup: 1000` (so the uid-1000 containers can write the `emptyDir` volumes),
`allowPrivilegeEscalation: false`, `readOnlyRootFilesystem: true`, `capabilities.drop:
["ALL"]`, `seccompProfile: RuntimeDefault`; `restartPolicy: Never`,
`shareProcessNamespace: false`, `automountServiceAccountToken: false`. The workspace, the
state, `/tmp`, the handshake dir and the audit ledger are separate `emptyDir` volumes;
`/skills` and `/mcp` come from ConfigMaps when `ORBIT_LAUNCHER_SKILLS_CONFIGMAP` /
`ORBIT_LAUNCHER_MCP_CONFIGMAP` are set, else empty ones. Image pull policy and the agent's
requests/limits are configuration (`ORBIT_LAUNCHER_PULL_POLICY`, `ORBIT_LAUNCHER_*_REQUEST|LIMIT`).

One deliberate deviation from `deploy/kubernetes.yaml`: the backend sets `command` (the
explicit `orbitd run ...` argv) rather than the image's `args`, so no shell or entrypoint sits
between the console and the runtime. The consequence is that the image's entrypoint is
bypassed: the gateway-port wait and the `ORBIT_DONE_FILE` → gateway-exit handshake do not run.
That is listed under "Deliberately not here yet".

### Where the key goes

Two modes, in priority order:

1. **A Secret reference (recommended).** `ORBIT_LAUNCHER_KEY_SECRET` names an existing
   Secret with data key `provider-key`. The Pod spec gets
   `env: [{name: ORBIT_API_KEY, valueFrom: {secretKeyRef: {...}}}]`; the console never reads
   the key, never has it in memory, and the kubelet delivers it to the gateway container only.
   The console's Role needs no access to Secrets.
2. **The key file, inlined at launch.** With `ORBIT_PROVIDER_KEY_FILE` (and no Secret name),
   the console reads the file at launch time, puts the value in the **gateway container's
   `env`** of the Pod spec, and sends the spec on `kubectl`'s stdin. The console writes no
   Secret and no temp file, so it creates no artifact of its own; because the Pod object is
   what the API server stores, the value lives in that Pod object for exactly the Pod's
   lifetime (deleting the Pod removes it) — unlike `kubectl create secret`, which leaves a
   separate long-lived Secret behind. Avoid creating the Secret from the command line if you
   care about shell history and on-disk kubeconfigs; the Secret-reference mode is better
   whenever one already exists.

Either way the agent container's `env` has no key variable, and `tests/launcher.rs` asserts
that from the actual manifest `kubectl` received.

### Names, labels, and not deleting someone else's Pod

- Pod name: `freeorbit-<session>`. A session id only has to be one path component, so the
  name is lowercased and every non-DNS character becomes `-`; an over-long id keeps a prefix
  plus a stable 8-hex hash of the full id (never a bare truncation, which could collide).
  Names are always rebuilt from the id, so a stop can only address a Pod this scheme named.
- Labels on every Pod: `app.kubernetes.io/name=freeorbit`, `freeorbit/managed-by=console`,
  `freeorbit/session=<id>` (same DNS-safe form).
- `status` and `stop` both `get` the Pod first and refuse unless **all three labels match the
  session**. A Pod created by another controller is refused and never touched; the tests
  cover that for both methods.
- `create`, never `apply`: a name collision is an error instead of an adoption.

This label check is defense in depth, not a security boundary — anyone allowed to create
Pods in the namespace can forge labels. What it prevents is the realistic accident: a console
bug, a stale record or a mistyped namespace deleting a Pod some other controller owns.

### Status mapping

`status` reads `kubectl get pod <name> -o json` and maps phase to the console's vocabulary:

| Pod phase | `SessionStatus` | why |
|---|---|---|
| `Running` | `Running` | the session is alive |
| `Pending` | `Running` | accepted, not finished (the image may still be pulling); mapping it to `Unknown` would make every fresh session look unknown |
| `Succeeded` | `Exited { code }` | the agent container's terminated exit code, `0` if the API server reported none |
| `Failed` | `Exited { code }` | the agent container's terminated exit code, `1` if none |
| anything else | `Unknown` | never guess |
| Pod not found | `Unknown` | there is nothing left to report |
| `kubectl` cannot run/answer | `Unknown` | the backend cannot answer; it does not invent a state |

`status` is also where the ownership labels are enforced, so a foreign Pod is an error, not a
status. This method is not yet exposed over HTTP; the API's `running` field is still the
host's lock (see "Deliberately not here yet").

### The Kubernetes key is the gateway's only

`tests/launcher.rs` drives the whole backend through a fake `kubectl` shell script that
records every argv, every stdin and whether the key was in its environment. The assertions
are: the manifest has exactly two containers; the agent's `env` has no key under either mode;
the gateway has the inline value or the `secretKeyRef`; both security contexts are complete;
the labels are exact; `stop` deletes only after the label check; and no `kubectl` invocation
ever carries the key on argv or in its environment.


## API

All endpoints are under `/api` and return JSON. Every one requires
`Authorization: Bearer $ORBIT_CONSOLE_TOKEN`, except `GET /api/health`. Errors have one shape:
`{"error": "..."}` with 400 (bad input), 401 (auth), 404 (no such session), 409 (a stop of a
session this console did not start), 413 (message/task too long), 500 (the filesystem, the
container runtime or `kubectl` refused) or 501 (the deployment has no launcher). An unknown path under
`/api` is a JSON `{"error": "no such endpoint"}` 404 — after authentication, so paths cannot
be enumerated without the token.

### `GET /api/health` — public

```json
{"ok": true}
```

### `GET /api/sessions`

The sessions directory, newest first, as `orbit_session::Session::list` orders it. A row is
exactly these five fields; directories with no `meta.json` (or no session id) are not sessions
and are skipped. An unreadable root is `[]`, not an error.

```json
[
  {"session": "s1765400000-1234", "status": "running", "turns": 3, "cost_usd": 0.25, "task": "tidy the build"},
  {"session": "bench", "status": "done", "turns": 7, "cost_usd": 0.5, "task": "benchmark it"}
]
```

`status` is what `meta.json` claims. `running` on the detail endpoint is the honest liveness
signal (the host's lock).

### `POST /api/sessions`

Start a session through the configured launcher. Body:

```json
{"task": "build the release artifact", "session": "nightly-1a2b3c", "model": "gpt-4o-mini"}
```

Only `task` is required; `session` and `model` are optional. A supplied `session` must pass
the same id rules as a URL id and is used verbatim; otherwise the launcher generates
`{unix-seconds}-{6 hex}`. The workspace is not caller-controlled — the launcher uses
`$ORBIT_HOME/workspaces/<id>` (a browser naming a host path would mount the operator's
filesystem into a container the model can write).

201 returns the handle the other endpoints and `DELETE` use:

```json
{
  "session": "1796971891-a37583",
  "backend": "local",
  "containers": ["freeorbit-1796971891-a37583", "freeorbit-1796971891-a37583-gateway"]
}
```

The `backend` field is `local` or `k8s`; for `k8s`, `containers` holds the one Pod name
(`freeorbit-<id>`). A blank task, a malformed body or an invalid id is a 400 and starts
nothing. A deployment with no launcher (`ORBIT_LAUNCHER=none`) is a 501 with an explicit
message. A runtime (or `kubectl`) that refuses to start is a 500 with its stderr; half a
session is cleaned up before the error is returned, and a failed Kubernetes launch is never
recorded.

### `DELETE /api/sessions/{id}`

Stop a session **this console started**. "Started by this console" is answered by the console's
own `launches.jsonl`, so a session started by hand with `container/run.sh` (or by another
console) is a 409 — the console has no handle it can honestly stop. For `local`, containers are
removed with `<runtime> rm -f <agent> <gateway>`; for `k8s`, the Pod is deleted only after its
ownership labels are verified. The names are rebuilt from the validated id and the recorded
backend, never read out of the record.

```json
{"ok": true, "session": "1796971891-a37583", "backend": "local",
 "stopped": ["freeorbit-1796971891-a37583", "freeorbit-1796971891-a37583-gateway"]}
```

This removes the containers/Pod; it does not delete the session directory (or the Pod's own
volumes) or the launch record — the record of what happened stays. `POST /api/sessions/{id}/stop` is the softer action that
asks the running agent to stop its current command.

### `GET /api/sessions/{id}`

`meta.json` plus the model's summary, and whether the host holds the lock right now. Missing
fields take the session crate's defaults rather than failing, so a half-written session still
answers.

```json
{
  "session": "demo", "task": "tidy the build", "status": "done", "turns": 5,
  "in_tokens": 100, "out_tokens": 20, "cached_tokens": 7, "cost_usd": 0.125,
  "started": "epoch:200", "finished": "epoch:300", "summary": "all clean",
  "running": false
}
```

### `GET /api/sessions/{id}/events?since=N`

The merged timeline: transcript events in transcript order, then the task ledger in ledger
order. `seq` is absolute and 0-based, so paging composes. `since` is the last `seq` already
seen (events with a greater `seq` are returned); a missing or empty `since` means everything,
and a malformed one is a 400. `kind` is one of `system`, `model`, `tool`, `human`, `status`,
`task`, `done`, `unknown`. Read-only.

```json
[
  {"seq": 0, "kind": "system", "detail": "you are an agent"},
  {"seq": 4, "kind": "human", "detail": "use make -j4"},
  {"seq": 6, "kind": "task", "detail": "shell task 1 started"},
  {"seq": 7, "kind": "done", "detail": "shell task 1 done (exit 0)", "at": "epoch:1796842565"}
]
```

`at` appears only when the source recorded a time (`epoch:<secs>`); today the transcript does
not and the ledger only sometimes does.

### `POST /api/sessions/{id}/messages`

Body `{"text": "..."}`. Appends one line to `<session>/human/inbox.jsonl` through
`Session::send_human`, creating `human/` if needed. That is the console → agent direction by
design: the agent may only read the inbox. A blank `text`, an embedded newline, a body over
64 KiB or malformed JSON is a 400/413 and writes nothing.

```json
{"ok": true}
```

### `POST /api/sessions/{id}/stop`

Touches `<session>/stop`. It asks the host to stop the command running now; it does not kill a
session or a container, and the host removes the file when it acts on it. `{"ok": true}`.

### Static UI

`GET /` serves `$ORBIT_UI_DIST/index.html` (default `ui/dist`), and any other path serves the
matching file from that directory. With no build present, `GET /` returns 200 with one line
saying how to build it (`make ui`) and every other asset path is a 404. Static files sit
behind the same bearer token as the API.

One integration detail today: `make ui` writes the compiled module to `ui/dist/app.js`, while
the page that loads it is `ui/site/index.html` (and `ui/site/app.js`). So the service can be
pointed at either — `ORBIT_UI_DIST=ui/site` serves the working pair today, and
`ORBIT_UI_DIST=ui/dist` (the default) will serve the page once the UI build copies
`index.html` next to `app.js`. The console does not guess: a missing `index.html` is a 404
with the file name in it.

## Building and testing

The independent target directory keeps this crate out of `host/`'s and `tui/`'s builds:

```sh
cd console
CARGO_TARGET_DIR=/tmp/tgt-console cargo test          # 69 tests: unit, HTTP, launcher, security, startup
CARGO_TARGET_DIR=/tmp/tgt-console cargo build --release
# or from the repository root:
make console-test
make console
```

`tests/launcher.rs` drives both real backends through fakes: `LocalLauncher` gets a shell
script on `ORBIT_LAUNCHER_CMD` that records every argv and whether the gateway key was in its
environment and answers `run`/`rm`/`inspect`; `K8sLauncher` gets a fake `kubectl` that records
every argv and every stdin and answers `create`/`get`/`delete` from marker files. No container
runtime and no cluster are needed to run the suite, and the tests prove the argv shape, the
Pod manifest, the key isolation, the label check, the phase mapping and the launch record
rather than trusting them.

The static Linux build (what a container image would copy):

```sh
rustup target add x86_64-unknown-linux-musl
CARGO_TARGET_DIR=/tmp/tgt-console-musl \
  cargo build --release --target x86_64-unknown-linux-musl
# /tmp/tgt-console-musl/x86_64-unknown-linux-musl/release/orbitd-console (~1.2 MB, statically linked)
```

`make console-musl` does the same. The dependency tree is pure Rust (axum → hyper/tower/
matchit, tokio, serde), so nothing needs OpenSSL, OpenSSL headers or a C library beyond the
linker.

## Dependencies and why

- **axum 0.8 + tokio** — the server itself. axum's router, extractors and middleware give a
  small, typed surface (including the catch-all route and the `from_fn_with_state` auth
  layer) without a framework's config system. Both cross-compile to musl with no C
  dependencies, which a TLS-based stack would not. tokio's `process` feature is enabled for
  exactly one thing: the launcher executes the operator's container runtime or `kubectl` as a
  child process. `io-util` is enabled for exactly one write: the Kubernetes backend pipes the
  Pod manifest to `kubectl`'s stdin. There is no container SDK, no Kubernetes client library,
  no runtime socket client and no new crate.
- **orbit-session (path)** — the shared session reader. Depending on it, rather than parsing
  again, is the point: the TUI and the console cannot drift. No UI or runtime dependency comes
  with it.
- **serde / serde_json** — request bodies and JSON responses, and the launch record.
- **anyhow** — startup errors with the instructions attached.
- **No test dependencies.** The tests speak HTTP/1.1 over `std::net::TcpStream` by hand,
  because a high-level client normalizes `..` and `%2f` — exactly the bytes the traversal
  tests must deliver unchanged — and because an HTTP client would be the only test-only
  dependency in the crate. The launcher tests use a shell script as the runtime and the tokio
  the crate already depends on.

## Deliberately not here yet

- **A watch stream for Kubernetes.** `status` polls `kubectl get pod -o json` (and is not
  wired to an HTTP route yet). `kubectl get --watch` would give a much better dashboard, and
  a long-running process or an in-cluster informer is the next step if latency matters. The
  command-based backend was chosen for its dependency cost; that is the price paid here.
- **Shared session state for Kubernetes.** Each session Pod keeps its record in its own
  `emptyDir`, so the console cannot read a Pod's session directory, and `POST
  /api/sessions/{id}/messages` / the soft `POST .../stop` write the console's local
  `$ORBIT_HOME`, not the Pod's. Until an RWX volume (or an inbox the console owns and the Pod
  reads) is added, `k8s` sessions can be started, inspected as a Pod and deleted, but not
  conversed with through the file-based human channel. The launch record and `DELETE` are
  unaffected. This is the main piece of the Kubernetes backend still missing.
- **Kubernetes network isolation and tenancy.** Session Pods share a flat cluster network:
  there is no `NetworkPolicy` restricting egress, no Multus/secondary network and no per-user
  namespace in the shipped manifests. `deploy/console.yaml` gives the console the minimum
  RBAC it needs (pods: create/get/delete in one namespace) but the sessions are not yet
  isolated from each other or from the cluster's other workloads.
- **Cost attribution per Kubernetes session.** The gateway's `usage.jsonl` is per Pod and its
  `emptyDir` disappears with the Pod, so the authoritative spend record is lost when a session
  ends unless the operator ships it elsewhere. A PVC for `/audit`, or a collector that reads
  each Pod's ledger before deletion, is needed before spend can be charged back.
- **The Kubernetes entrypoint handshake.** The Pod sets `command` (the `orbitd run ...` argv)
  rather than the image's `args`, so `container/entry.sh` does not run: the gateway-port wait
  and the `ORBIT_DONE_FILE` → gateway-exit handshake are bypassed, and a Pod with a finished
  agent keeps its gateway running until it is deleted. Switching the manifest to
  `command: ["/usr/local/bin/orbit-entrypoint"]` + `args: ["run","--session",...]` (the shape
  `deploy/kubernetes.yaml` already uses) restores both and makes `Succeeded`/`Failed`
  observable with `restartPolicy: Never`.
- **A workspace picker.** The launcher always uses `$ORBIT_HOME/workspaces/<id>`. Letting a
  caller name a host path would turn the API into a way to mount the operator's filesystem
  into a model-writable container; a real picker needs an allow-list decision, not a parameter.
- **Multi-user.** The token is one shared secret; there is no SSO, no per-user namespace and
  no quota. ADR 0006 assigns those to the console later. One consequence today: a launched
  agent can *read* its siblings' record directories (read-only) because `/state` is the whole
  `$ORBIT_HOME` mounted read-only. It cannot write them; per-user isolation belongs with the
  multi-user work.
- **TLS.** The console is built to listen on loopback or behind a proxy. A public listener is
  a warning, not a supported deployment.
- **A browser token bootstrap.** Because every route but the health probe requires the bearer
  header, a browser cannot load `index.html` unauthenticated. That is intentional for now;
  the luna UI's fetch wiring (P1-5) needs a deliberate decision about how the page gets the
  token (same-origin proxy, a short-lived cookie exchanged for a token, or query-token
  bootstrap restricted to `/` and assets). Nothing weaker is worth guessing at here.
- **Streaming / SSE.** `/events?since=N` is polling. A long-poll or SSE endpoint would be a
  small, additive change once the UI's loop is real.
- **Caching the timeline.** `/events` re-parses the transcript and ledger per request
  (`TimelineCache` exists in the session crate but is not wired in, because the console is
  stateless across requests). Fine for a polling UI on small sessions; revisit when a
  transcript is large and polled often. File reads are synchronous inside handlers for the
  same reason: the files are small and the code is easier to audit; moving them to
  `spawn_blocking` is the next step if latency ever shows.
