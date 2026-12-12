# orbitd-console — the FreeOrbit control plane

The console is the service the browser UI talks to. It reads a FreeOrbit session directory
and exposes it as JSON, serves the static UI `make ui` builds, appends a line to the human's
inbox, touches the stop file, and — **when the deployment opts in** — starts and stops whole
sessions. It is the implementation of
[ADR 0006](../docs/adr/0006-console-control-plane.md): **a control plane outside the
runtime, with its own network, no authority derived from anything the model can write, and
scheduling in the console rather than in the runtime.**

It is multi-user since P2-4: `ORBIT_CONSOLE_AUTH` selects the identity mode (`token`,
`header` or `jwt`), sessions are owned by the person who started them, per-owner session and
spend quotas are enforced on start, disposable workspace copies are pruned on a retention
schedule, and every control action is appended to the console's own audit file. The full
contract is [docs/multi-user.md](../docs/multi-user.md); this README is the operator's view.

```
console/
  src/lib.rs          the router, AppState, serve() / serve_with_shutdown()
  src/config.rs       environment parsing; the fail-closed auth, launcher, quota and retention rules
  src/auth.rs         identity middleware (token / header / jwt) for every route but /api/health
  src/jwt.rs          HS256 verification: base64url + HMAC-SHA256, exp/nbf/iss/aud
  src/ids.rs          session id validation (one path component, never escapes the root)
  src/api.rs          the /api handlers, ownership, quotas and their JSON
  src/launcher.rs     the Launcher seam, launches.jsonl and the per-session owner file
  src/console_audit.rs the console's own append-only action audit
  src/quota.rs        reading the gateway's ledger for the per-owner spend quota
  src/retention.rs    pruning disposable ephemeral/ workspace copies, never session records
  src/assets.rs       static files from ui/dist, with a traversal-proof resolver
  src/main.rs         the binary: config, bind, print, serve, retention timer
  tests/common/       fixture home, ephemeral server, hand-written HTTP/1.1 client
  tests/http.rs       the HTTP contract and the security cases
  tests/multiuser.rs  identity modes, ownership, quotas, retention, console audit
  tests/launcher.rs   the launcher contract, with a fake `podman` and a fake `kubectl` shell script
  tests/security.rs   source checks for the ADR 0006 promises
  tests/startup.rs    the process: fail closed, then serve for real
```

## Security model

Everything below is enforced by code and by tests in `tests/`.

| promise | how |
|---|---|
| No credential of its own | The console never uses a provider key for a model call and has no code path that could. Two narrow exceptions are deliberate and tested: `LocalLauncher` reads `ORBIT_PROVIDER_KEY_FILE` at launch time to hand the value to a session's **gateway** container's environment (never an argv); `K8sLauncher` either reads the same file and inlines it into the Pod spec sent to `kubectl` on **stdin**, or — preferred — writes a `secretKeyRef` and never reads the key at all. `tests/security.rs` fails if any module other than `src/launcher.rs` names a provider credential, and `tests/launcher.rs` proves the value is in the gateway's environment only — never an argv, never the agent container, never a log or the launch record. |
| No open control plane | Every mode fails closed on its own terms: `token` requires a non-blank `ORBIT_CONSOLE_TOKEN` (unset, blank or whitespace-bearing is a startup failure with instructions); `header` is refused unless the listener is loopback, because trusting a header on a reachable socket delegates authentication to the network; `jwt` requires an HS256 secret and verifies the token. Nothing starts before the mode's rule is satisfied. `ORBIT_CONSOLE_AUTH` itself defaults to `token`, so an existing deployment is unchanged. |
| One identity object, three modes | `token` (one shared token → `ORBIT_CONSOLE_TOKEN_USER`, administrator), `header` (a trusted loopback proxy's `ORBIT_CONSOLE_USER_HEADER`, with an optional `ORBIT_CONSOLE_PROXY_SECRET` and one `ORBIT_CONSOLE_ADMIN_USER`), `jwt` (an HS256 token from an SSO issuer: `sub` is the user, `roles` decide admin; signature/`exp`/`nbf`/`iss`/`aud` are verified). Every mode yields the same `Identity { user, admin }`, so handlers never branch on the mode. The user name is bounded and control-character-free because it becomes a file's content and an environment value. |
| Ownership is evidence, not content | The authoritative owner is the `owner` field of the console's own append-only `launches.jsonl` (written outside every directory a launched agent can write). `<session>/owner` is a convenience copy, never consulted for authorization. A regular user sees exactly their own sessions; anything else — another user's session, a CLI session, a record from before multi-user — is a **404** identical to a nonexistent id (no existence oracle), and an administrator sees everything, with `owner: null` where there is none. A supplied session id is never adopted: an existing record, `meta.json` or owner file is a 409 for the owner and a 404 for anyone else. |
| Quotas fail closed | `ORBIT_MAX_SESSIONS_PER_OWNER` (0 = unlimited) counts the owner's launch records the backend still reports as running, and counts an unanswerable state as active rather than letting a broken runtime bypass it; over the limit is a 409 naming the limit and the count. `ORBIT_MAX_SPEND_USD_PER_OWNER` (0 = unlimited) sums only the gateway-ledger lines that carry the optional `owner` field and refuses a start with 403 when the total is over; unattributed lines are skipped, never guessed. |
| Retention cannot touch the record | `ORBIT_RETENTION_DAYS` prunes only `$ORBIT_HOME/ephemeral/<session>` disposable workspace copies whose newest modification is older than the threshold, once at startup and every six hours, and at the administrator endpoints. `sessions/` is not in scope: the prune code builds every path below `ephemeral/`, and `tests/security.rs` fails if a module outside the three console-owned writers gains the capability. |
| Every control action is audited | `launch`, `message` and `stop` append one `{ts,user,action,session,ok}` line to `$ORBIT_HOME/console-audit.jsonl`. It is complementary to the gateway's hash-chained usage ledger (which says what a call cost), not a replacement: the two join on the owner the launcher passes to the gateway as `ORBIT_LEDGER_OWNER`. |
| Default deny for data | Identity is one middleware layer on the whole router: every `/api/*` route, including an unknown one (401 before 404, so the difference cannot enumerate the API). Two exemptions, both carrying no session data: `GET /api/health` (a constant) and the page shell (`/`, `/app.js`). |
| The shell is public on purpose | A browser cannot load a page that demands a header before any of its code exists to send one. The shell is the same bytes for every viewer; every piece of session data is under `/api/*` and still needs a valid identity. In `token`/`jwt` mode the page asks for the token once and keeps it in `sessionStorage`; in `header` mode the proxy has already authenticated the person. |
| Constant-time comparison | The token comparison does not return early on the first mismatching byte (`auth::constant_time_eq`). The token is also redacted from `Config`'s `Debug` output. |
| Loopback by default | `ORBIT_CONSOLE_LISTEN` defaults to `127.0.0.1:18991`. Binding a non-loopback address prints a warning: the console has no TLS, so put it behind a proxy that terminates TLS or on a private network. `header` mode refuses a non-loopback listener outright. |
| Ids cannot escape | A session id must be one ordinary path component: not empty or blank, at most 128 bytes, no `/` or `\`, no `..`, no leading dot, no control characters. Validation happens before any filesystem call, and the resolved directory is canonicalized and must still be under `$ORBIT_HOME/sessions` (so a symlinked session directory cannot escape either). A launcher validates the id it generated with the same rules. |
| Static paths cannot escape | The asset resolver rejects dot segments, hidden segments, separators after percent-decoding and empty segments, then canonicalizes and requires the result to be inside `ui/dist`. |
| Read-mostly | Session writes are still only `orbit_session::send_human` (append one line to the session's human channel) and touching `stop`. `meta.json` and `transcript.json` are never written. The console's one own file is `$ORBIT_HOME/launches.jsonl`, opened append-only in `src/launcher.rs`; `tests/security.rs` fails if any other module opens a file for writing or removes/renames state. |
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
| `ORBIT_CONSOLE_AUTH` | `token` | Identity mode: `token` (one shared bearer token, one administrator), `header` (a trusted proxy's user header, **loopback listeners only**) or `jwt` (an HS256 JWT from an SSO issuer). An unknown value refuses startup. |
| `ORBIT_CONSOLE_TOKEN` | **required in `token` mode** | Bearer token; every request except `GET /api/health` must send it. Missing, blank or whitespace-bearing refuses startup. Ignored in `header`/`jwt` mode. |
| `ORBIT_CONSOLE_TOKEN_USER` | `operator` | `token` mode's identity: the name sessions are owned by and actions are audited under. It is always an administrator. |
| `ORBIT_CONSOLE_USER_HEADER` | `X-Forwarded-User` | `header` mode: the header a trusted proxy sets to the authenticated user. |
| `ORBIT_CONSOLE_PROXY_SECRET` / `_PROXY_SECRET_HEADER` | unset / `X-Proxy-Secret` | `header` mode: when set, the proxy must also send this shared secret (in this header). |
| `ORBIT_CONSOLE_ADMIN_USER` | unset | `header` mode: the one user who is an administrator. Unset means no administrator in this mode (the proxy authenticates, it cannot promote). |
| `ORBIT_CONSOLE_JWT_SECRET` | **required in `jwt` mode** | The HS256 shared secret the issuer signs with (at least 16 bytes; 32 recommended). The console verifies, it never mints. |
| `ORBIT_CONSOLE_JWT_ISSUER` / `_AUDIENCE` | unset | `jwt` mode: when set, `iss` must equal this / `aud` must contain this. |
| `ORBIT_CONSOLE_ADMIN_ROLE` | `admin` | `jwt` mode: the `roles` entry that makes an identity an administrator. |
| `ORBIT_CONSOLE_JWT_JWKS_FILE` | unset | RS256/JWKS is **not implemented in this build**: setting this is a startup refusal that says so. Use `ORBIT_CONSOLE_JWT_SECRET`. |
| `ORBIT_MAX_SESSIONS_PER_OWNER` | `0` (unlimited) | Refuse a start with 409 when the owner already has this many sessions the backend reports running. |
| `ORBIT_MAX_SPEND_USD_PER_OWNER` | `0` (unlimited) | Refuse a start with 403 when the gateway ledger attributes more than this to the owner. |
| `ORBIT_AUDIT_FILE` | `$ORBIT_HOME/audit/usage.jsonl` | The gateway's usage ledger the spend quota reads. Lines without an `owner` field are skipped. |
| `ORBIT_RETENTION_DAYS` | `0` (never prune) | Prune disposable `$ORBIT_HOME/ephemeral/<session>` workspace copies whose newest modification is older than this, once at startup and every 6 hours. Session records are never pruned. |
| `ORBIT_CONSOLE_LISTEN` | `127.0.0.1:18991` | Socket address to bind (`host:port`, literal IP; not a hostname). `header` mode requires a loopback address. |
| `ORBIT_HOME` | `./.orbit` | Sessions live at `$ORBIT_HOME/sessions/<id>`, the same rule the host and `orbitd watch` use. The launch record is `$ORBIT_HOME/launches.jsonl`. |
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

Multi-user deployments pick the identity mode. `header` mode is only allowed on loopback, so
the proxy lives on the same host (or in the same Pod as a sidecar):

```sh
export ORBIT_CONSOLE_AUTH=header
export ORBIT_CONSOLE_LISTEN=127.0.0.1:18991        # required: a header off loopback is refused
export ORBIT_CONSOLE_USER_HEADER=X-Forwarded-User  # default
# export ORBIT_CONSOLE_PROXY_SECRET="$(openssl rand -hex 32)"   # optional, but recommended
# export ORBIT_CONSOLE_ADMIN_USER=ops                          # optional
cargo run --release
#   auth:     user from the "X-Forwarded-User" header on the loopback listener
```

`jwt` mode verifies HS256 tokens an SSO issuer mints (the console never signs):

```sh
export ORBIT_CONSOLE_AUTH=jwt
export ORBIT_CONSOLE_JWT_SECRET="$(openssl rand -hex 32)"   # share it with the issuer
export ORBIT_CONSOLE_JWT_ISSUER=https://sso.example          # optional, checked when set
export ORBIT_CONSOLE_JWT_AUDIENCE=freeorbit-console          # optional, checked when set
```

Quotas and retention are opt-in numbers:

```sh
export ORBIT_MAX_SESSIONS_PER_OWNER=4
export ORBIT_MAX_SPEND_USD_PER_OWNER=25
export ORBIT_AUDIT_FILE=/state/audit/usage.jsonl   # the gateway ledger, when it is not $ORBIT_HOME/audit/usage.jsonl
export ORBIT_RETENTION_DAYS=30
```

See [docs/multi-user.md](../docs/multi-user.md) for the mode matrix, the ownership rules, how
each quota is counted, and what the spend quota can and cannot prove.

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

### When the runtime binary is busy

Linux refuses to `exec` a file that any process holds open for writing (`ETXTBSY`),
which happens when an operator upgrades `podman` or `kubectl` in place, and which the test suite
reproduces under load (one test writes a fake runtime while another thread's `fork` still holds
the write descriptor). A launch waits it out — six attempts, 10 ms apart — and only then reports
the runtime as unrunnable. `console/tests/launcher.rs` holds the binary open for 35 ms to prove
the wait, and fails if the retry is removed.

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
{"ts":1796971891,"session":"1796971891-a37583","backend":"local","task":"build the e2e artifact","containers":["freeorbit-1796971891-a37583","freeorbit-1796971891-a37583-gateway"],"owner":"alice"}
```

Both backends share this file; `backend` is `local` or `k8s`, and a Kubernetes record names
the Pod:

```json
{"ts":1796971891,"session":"1796971891-a37583","backend":"k8s","task":"build the e2e artifact","containers":["freeorbit-1796971891-a37583"],"owner":"alice"}
```

The file is append-only and is the console's answer to "who started this session" (ADR 0006:
evidence is the console's launch records plus the gateway ledger, never a model-writable
file). Its `owner` field (P2-4) is also the **authoritative owner** every API route uses; a
record from before multi-user has no owner field and reads as "no owner" (administrator-only).
`owner` is omitted when the launcher was called with no authenticated caller (a unit test, not
the API). If the append fails, the containers/Pod are removed and the start fails — a running
session with no record is an orphan. `DELETE` requires a record, and the object it removes is
rebuilt from the validated session id and the recorded backend rather than read out of the
file.

Two more owner artifacts:

- `<session>/owner` — one line, written once and never overwritten, as a convenience for an
  operator looking at a session directory. **Not** consulted for authorization: the launched
  agent's session directory is writable, `launches.jsonl` is not.
- `ORBIT_LEDGER_OWNER` — passed to the session's **gateway** container (`local`: an `-e
  ORBIT_LEDGER_OWNER=<owner>` argument; `k8s`: an `env` entry in the Pod's gateway container),
  never to the agent. The gateway's ledger writer records it as the optional `owner` field, so
  the spend quota can attribute cost.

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

All endpoints are under `/api` and return JSON. Every one requires a valid identity — a
bearer token in `token`/`jwt` mode, the proxy's user header in `header` mode — except
`GET /api/health`. Errors have one shape: `{"error": "..."}` with 400 (bad input), 401
(missing/invalid identity), **403** (not an administrator; spend quota reached), 404 (no such
session **or a session the caller may not see**), 409 (session quota, an existing session id,
or a stop of a session this console did not start), 413 (message/task too long), 500 (the
filesystem, the container runtime or `kubectl` refused) or 501 (the deployment has no
launcher). An unknown path under `/api` is a JSON `{"error": "no such endpoint"}` 404 — after
authentication, so paths cannot be enumerated without an identity.

**Visibility.** A regular user sees and can act on exactly the sessions they own; another
user's session and a session with no owner both answer 404 with the same body as a nonexistent
id (no existence oracle). An administrator sees every session. See
[docs/multi-user.md](../docs/multi-user.md).

### `GET /api/health` — public

```json
{"ok": true}
```

### `GET /api/sessions`

The sessions the caller may see, newest first, as `orbit_session::Session::list` orders it. A
row is exactly these six fields; directories with no `meta.json` (or no session id) are not
sessions and are skipped. An unreadable root is `[]`, not an error.

```json
[
  {"session": "s1765400000-1234", "status": "running", "turns": 3, "cost_usd": 0.25, "task": "tidy the build", "owner": "alice"},
  {"session": "bench", "status": "done", "turns": 7, "cost_usd": 0.5, "task": "benchmark it", "owner": null}
]
```

`owner` is the launch record's owner, or `null` when there is none (a CLI session: visible to
administrators only). A regular user's list contains only their own sessions. `status` is what
`meta.json` claims. `running` on the detail endpoint is the honest liveness signal (the host's
lock).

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

The caller becomes the session's owner (recorded in `launches.jsonl`, `<session>/owner`, and
passed to the gateway as `ORBIT_LEDGER_OWNER`). Two quotas can refuse the start before
anything runs:

- **409** — `ORBIT_MAX_SESSIONS_PER_OWNER` reached. The message names the owner, the number of
  active sessions, the limit and the variable. "Active" is what the backend reports as
  running; a session it cannot describe counts as active.
- **403** — `ORBIT_MAX_SPEND_USD_PER_OWNER` reached, read from the gateway's ledger. The
  message names the spend it read, the limit and the file; ledger lines without an `owner`
  field are not counted.

An explicitly supplied `session` id is never reused or adopted: an existing launch record,
`meta.json` or owner file is a 409 for its owner and a 404 for anyone else.

### `DELETE /api/sessions/{id}`

Stop a session **this console started**. Ownership comes first: a session belonging to
another user is a 404 (indistinguishable from a nonexistent id) and the caller's own session
proceeds. "Started by this console" is then answered by the console's own `launches.jsonl`, so
a session started by hand with `container/run.sh` (or by another console) is a 409 for an
administrator — the console has no handle it can honestly stop. For `local`, containers are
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
  "running": false, "owner": "alice",
  "harness": "minimal", "component_sha256": "bdf3545a…",
  "subtasks": [
    {"id": 1, "kind": "agent", "harness": "plan", "at": "agents/agent-1",
     "state": "done", "output": "planned it"},
    {"id": 2, "kind": "shell", "harness": null, "at": "log/tasks/2.out",
     "state": "done", "output": "log/tasks/2.out"}
  ]
}
```

`owner` is `null` for a session with no launch record (administrator-only; a regular user
gets a 404 first).

`harness` and `component_sha256` are what the host recorded about the loop that ran the
session: the name and the digest of the component bytes. They are **recorded, not pinned** —
the API shows what ran, it does not vouch for it. `subtasks` is the session's append-only task
ledger (`log/tasks/index.jsonl`) merged by id: one row per background task, and for a delegated
`agent` task the harness the model chose. A `shell` task has `harness: null` because it has no
loop of its own. Older records answer `null` for both fields and an empty `subtasks` list.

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

Body `{"text": "..."}`. Appends one line to the session's human channel through
`orbit_session::send_human`, creating the directory if needed. That function picks the channel
for every door: `ORBIT_HUMAN_DIR` when the deployment moved it, else `<home>/human/<id>/` when a
launcher created it, else `<session>/human/`. It rejected one class of bug: the console wrote
one place and the terminal wrote another, so a message to a launched session vanished. That is the console → agent direction by
design: the agent may only read the inbox. A blank `text`, an embedded newline, a body over
64 KiB or malformed JSON is a 400/413 and writes nothing.

```json
{"ok": true}
```

### `POST /api/sessions/{id}/stop`

Touches `<session>/stop`. It asks the host to stop the command running now; it does not kill a
session or a container, and the host removes the file when it acts on it. `{"ok": true}`.

### `GET /api/retention` and `POST /api/retention/prune` — administrators only

The retention sweep, exposed. A regular user gets a 403. `GET` reports what the next sweep
would remove without removing it:

```json
{
  "days": 30, "enabled": true, "cutoff": 1794384000, "root": "/state/ephemeral",
  "candidates": [
    {"session": "1793000000-a1b2c3", "path": "ephemeral/1793000000-a1b2c3",
     "last_modified": 1793000000, "age_days": 61, "bytes": 1048576}
  ]
}
```

`POST` runs the same sweep now and reports what it did:

```json
{"days": 30, "cutoff": 1794384000, "removed": ["1793000000-a1b2c3"],
 "bytes_freed": 1048576, "errors": []}
```

Only `$ORBIT_HOME/ephemeral/<session>` entries are removed. `sessions/` is never in scope. With
`ORBIT_RETENTION_DAYS=0` the sweep is disabled: `GET` returns no candidates and `POST` removes
nothing.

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

The target directory lives on the persistent disk (`$HOME/.cache/freeorbit/target-console`,
overridable with `CONSOLE_TARGET`), not in `/tmp`: a `/tmp` target is lost on a restart, and
the next build is a cold one. The release profile carries LTO and `codegen-units = 1`, so a
one-line change costs a ~40 s relink — which is why the inner loop is `cargo check`:

```sh
make console-check   # type-check only, sub-second once warm
make console-dev     # a debug binary, when one is needed by hand
make console-test    # 115 tests: unit, HTTP, launcher, multi-user, security, startup
make console         # the release build that ships
```

`tests/launcher.rs` drives both real backends through fakes: `LocalLauncher` gets a shell
script on `ORBIT_LAUNCHER_CMD` that records every argv and whether the gateway key was in its
environment and answers `run`/`rm`/`inspect`; `K8sLauncher` gets a fake `kubectl` that records
every argv and every stdin and answers `create`/`get`/`delete` from marker files. No container
runtime and no cluster are needed to run the suite, and the tests prove the argv shape, the
Pod manifest, the key isolation, the label check, the phase mapping and the launch record
rather than trusting them.

`tests/multiuser.rs` drives the real router with the three identity modes, the same fake
runtime and a real fixture home: ownership (another user's session is a 404 with the same body
as a nonexistent id), the two quotas, the owner propagation into the gateway argv/Pod `env`,
the console audit trail, and a retention sweep over a 60-day-old `ephemeral/` copy. It signs
its own HS256 tokens with the public building blocks in `src/jwt.rs` (`base64url_encode`,
`hmac_sha256`), so no JOSE crate is needed anywhere.

The static Linux build (what a container image would copy):

```sh
make console-musl
# $HOME/.cache/freeorbit/target-console-musl/x86_64-unknown-linux-musl/release/orbitd-console
# (~1.2 MB, statically linked; CONSOLE_MUSL_TARGET moves it)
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
  again, is the point: the console and the host's terminal commands cannot drift. No UI or
  runtime dependency comes with it.
- **serde / serde_json** — request bodies and JSON responses, the launch record, the console
  audit and the JWT claims.
- **sha2** — SHA-256 for HS256 verification in `src/jwt.rs`. It is the same pure-Rust
  RustCrypto crate `host/` and `audit/` already use, so it adds no C dependency and the musl
  build stays static. HMAC (RFC 2104) and base64url are twenty lines on top of it, which is
  why there is no `hmac`, `jsonwebtoken` or other JOSE crate.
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
- **Talking to a Kubernetes session.** A Pod's human channel and `stop` file are volumes only
  the Pod sees, so the console cannot write them. Rather than touch a file on the wrong host
  and report success, `POST /api/sessions/{id}/messages` and the soft `POST .../stop` answer
  **501** and name the operation that does work (`DELETE /api/sessions/{id}`). Making the file
  channel reach a Pod needs an inbox the console owns and the Pod reads — an RWX claim, or an
  API-mediated inbox — and is the next Kubernetes piece. The launch record, `GET` reads and
  `DELETE` are unaffected.
- **The record and the ledger need a claim to outlive the Pod.** `ORBIT_LAUNCHER_STATE_PVC`
  and `ORBIT_LAUNCHER_AUDIT_PVC` switch `/state` and `/audit` from `emptyDir` to a
  `persistentVolumeClaim`; without them the session record dies with the Pod and the
  "authoritative" usage ledger dies with the session it describes. The defaults stay
  `emptyDir` because a cluster may have no default StorageClass, and a manifest that fails to
  schedule is worse than one that keeps nothing.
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
- **A workspace picker.** The API does not accept a host path: the launcher uses
  `$ORBIT_HOME/workspaces/<id>` unless a caller of the library names one. A path from HTTP
  would turn the API into a way to mount the operator's filesystem into a container, so a real
  picker needs an allow-list decision, not a parameter. When a path *is* named by an embedding
  caller it is mounted **read-only as a seed** and the session works on a copy (`ORBIT_EPHEMERAL`).
- **Runtime multi-tenancy.** The console now has identities, ownership, quotas and retention
  (P2-4), but it does not partition the runtime: a locally launched agent still mounts
  `$ORBIT_HOME` read-only and can *read* its siblings' record directories (not write them),
  and Kubernetes session Pods still share a flat cluster network with no per-user namespace
  or `NetworkPolicy`. Per-user isolation is a runtime/platform concern that this phase did
  not decide. See [docs/multi-user.md](../docs/multi-user.md), "Not here yet".
- **RS256 and key rotation.** `jwt` mode verifies one HS256 secret: no JWKS, no `kid`, no
  rotation. Rotating invalidates every live token; RS256 is a documented future step, not a
  half-built verifier.
- **Per-user storage and cluster quotas.** Retention is time-based, not per-owner; the console
  quotas are console-level guardrails, not Kubernetes `ResourceQuota`s.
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
