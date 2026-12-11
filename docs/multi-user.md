# The multi-user console: identity, ownership, quotas, retention

Status: implemented (Phase 1) — `ORBIT_CONSOLE_AUTH`, ownership, per-owner quotas, retention,
console audit
Date: 2026-12-11
Related: [ADR 0006](adr/0006-console-control-plane.md), [the audit ledger](audit.md),
[operations](operations.md), [the console README](../console/README.md)

The console began as a single-user control plane: one shared bearer token, one operator, every
session visible. A team needs more from it: **who started this session, who may see it, how
much may each person spend, and what gets cleaned up over time.** This document is the contract
for that phase.

The boundary has not moved. The runtime still runs one process for one session; the console is
still outside the sandbox, holds no provider key, and still derives no authority from a file
the model can write. Multi-user is a *console* concern (ADR 0006 said so), and it is solved in
the console's own state: an identity is resolved from a request, ownership from the console's
append-only launch record, spend from the gateway's ledger, and cleanup only from the
disposable workspace copies.

```
request ──► identity ──► ownership ──► handler ──► console-audit.jsonl
             (token | header | jwt)   (launches.jsonl)            │
                                                                  ▼
                       gateway usage.jsonl (owner field) ──► spend quota
```

## Identity: three modes, one object

`ORBIT_CONSOLE_AUTH` picks where the caller's identity comes from. Every mode produces the same
`Identity { user, admin }` and every API handler is written against that object, not against
the mode — a new mode cannot grow a second authorization path.

| mode | identity source | admin | fail-closed rule |
|---|---|---|---|
| `token` (default) | `Authorization: Bearer $ORBIT_CONSOLE_TOKEN` | always: the single-user deployment's identity | the token is required at startup and must match |
| `header` | `ORBIT_CONSOLE_USER_HEADER` (`X-Forwarded-User`) set by a trusted proxy | `ORBIT_CONSOLE_ADMIN_USER`, if set | **loopback listener only**; an optional proxy secret must match |
| `jwt` | an HS256 JWT from an SSO issuer: `sub` is the user, `roles` decide admin | `roles` contains `ORBIT_CONSOLE_ADMIN_ROLE` (default `admin`) | signature, `exp`, `nbf`, `iss`, `aud` are verified; one HS256 secret is required |

### `token` — the default, unchanged

`ORBIT_CONSOLE_TOKEN` is still required, every request is still one administrator, and the
identity is `ORBIT_CONSOLE_TOKEN_USER` (default `operator`). Nothing about a single-user
deployment changes: existing clients, existing tests, existing deployments keep working. What
is new is that the identity is *recorded*: sessions started in token mode are owned by
`operator`, appear as such in `launches.jsonl`, and are audited under that name.

This is not per-person authentication. A deployment that needs to know which person asked for
a session uses `header` or `jwt`.

### `header` — trust the proxy, on loopback only

The console reads the user name from one header (default `X-Forwarded-User`) set by a proxy
that has already authenticated the person. That is only authentication if **nothing but the
proxy can set the header**, so the mode is refused on a non-loopback listener at startup:

```
ORBIT_CONSOLE_AUTH=header is only allowed on a loopback listener, but ORBIT_CONSOLE_LISTEN is
0.0.0.0:18991.
A header is authentication only when nothing but the trusted proxy can set it. On a reachable
socket, any client that can connect could send `X-Forwarded-User: alice` and become alice; the
console would be an open control plane with extra steps.
```

Typical deployments:

- a proxy on the same host (Caddy/nginx/oauth2-proxy) listening on the network and forwarding
  to `127.0.0.1:18991`, setting `X-Forwarded-User` after SSO;
- a sidecar in the same Pod: the console binds `127.0.0.1:18991`, the proxy binds the Pod port.

Optional settings:

| variable | default | meaning |
|---|---|---|
| `ORBIT_CONSOLE_USER_HEADER` | `X-Forwarded-User` | the header carrying the user name |
| `ORBIT_CONSOLE_PROXY_SECRET` | unset | when set, the proxy must also send the secret header; a process on the same host that is not the proxy then cannot impersonate a user by setting only the user header |
| `ORBIT_CONSOLE_PROXY_SECRET_HEADER` | `X-Proxy-Secret` | the header carrying that secret |
| `ORBIT_CONSOLE_ADMIN_USER` | unset | the one user who is an administrator. Header mode trusts the proxy for authentication, **not for roles**: the proxy cannot promote anyone, and unset means no administrator at all |

The user name is validated before use (non-empty, at most 128 bytes, no control characters):
it becomes a file's content, an environment value and an audit-record field downstream, and a
newline would forge a line in an append-only file.

### `jwt` — an HS256 token from an SSO issuer

`ORBIT_CONSOLE_JWT_SECRET` is the shared HMAC secret the issuer signs with. The console only
verifies; it never mints a token. Claims:

| claim | rule |
|---|---|
| `alg` (header) | exactly `HS256`; `none` and asymmetric algorithms are refused, so algorithm confusion has no branch |
| signature | HMAC-SHA256 over `header.payload`, compared in constant time |
| `exp` | **required**; `now >= exp` is refused (a token with no expiry never expires) |
| `nbf` | optional; `now < nbf` is "not valid yet" |
| `iss` | checked only when `ORBIT_CONSOLE_JWT_ISSUER` is set; missing or different is refused |
| `aud` | checked only when `ORBIT_CONSOLE_JWT_AUDIENCE` is set; string or array form |
| `sub` | required, non-empty; becomes the user name |
| `roles` | optional array of strings; containing `ORBIT_CONSOLE_ADMIN_ROLE` (default `admin`) makes the identity an administrator |

The secret must be at least 16 bytes; RFC 7518 recommends 32 (the SHA-256 output size).
Generate it with `openssl rand -hex 32` and share it with the issuer over a secret channel.
There is no clock-skew allowance and no token revocation: a token is valid until `exp`.

**RS256 is not implemented in this build.** `ORBIT_CONSOLE_JWT_JWKS_FILE` is recognised as a
configuration name and refused at startup with a message saying so, rather than silently
ignored. Why: RS256 needs a verifier the crate does not carry (the console is deliberately
pure Rust with no TLS/asymmetric-crypto implementation), and a half-built verifier is worse
than none. It is listed under "Not here yet" below.

## Ownership

**The authoritative owner is the `owner` field of the console's own append-only launch
record**, `$ORBIT_HOME/launches.jsonl`. It is written by the console, lives outside every
directory a launched agent can write, and is never rewritten — the same evidence rule as
"who started this session" in ADR 0006.

`POST /api/sessions` also writes `<session>/owner` (one line, never overwritten) as a
convenience for an operator or another tool looking at a session directory. It is **not**
used for authorization: the launched agent's own session directory is the one writable mount
under `/state`, so a file there can be model-written.

| session | regular user | administrator |
|---|---|---|
| started by the caller | read/write | read/write |
| started by someone else | **404** — the same answer a nonexistent id gets | read/write |
| no owner: started by the CLI, another console, or recorded before multi-user existed | **404** | read/write, with `owner: null` in the list and detail |

"404, not 403" is deliberate. A 403 would confirm that a session with that id exists and
belongs to someone else, which is an existence oracle over other people's session names. The
refusal is byte-for-byte the answer `GET /api/sessions/<nonexistent>` gets.

The same rule covers every session-scoped route: `GET /sessions/{id}`, `/events`,
`POST /messages`, `POST /stop` and `DELETE`. `DELETE` checks ownership before it reads the
launch record, and it does not need a local session directory: a Kubernetes session's record
lives in its Pod.

A supplied `session` id on `POST /api/sessions` is never reused or adopted. An existing launch
record, an existing `meta.json` (a CLI session), or an existing `owner` file makes the start a
409 — for the owner — or a 404 — for anyone else. A directory left behind by a failed launch
has neither, so the documented retry with the id the UI was shown keeps working.

## Quotas

Two per-owner limits, both defaulting to 0 ("no limit"):

| variable | default | refusal |
|---|---|---|
| `ORBIT_MAX_SESSIONS_PER_OWNER` | 0 | **409** with the limit and the current count |
| `ORBIT_MAX_SPEND_USD_PER_OWNER` | 0 | **403** with the spend it read and the limit |

### Sessions per owner

"Active" is what the launcher's backend can honestly report for each launch record the owner
has: a session whose containers/Pod are still running. A state the backend cannot answer
(`Unknown`: runtime not executable, inspect failed) counts as **active**, so a broken runtime
cannot be used to bypass the quota; a session that has exited does not count, because it no
longer consumes a slot.

The cost, stated honestly: counting opens one status call per recorded session of that owner
per start (`podman inspect` / `kubectl get pod`). That is fine for a team-sized deployment and
is the first thing to replace if it shows up in latency. For Kubernetes, the count is also
limited by what the console can see: its launch record is local and single-replica.

The refusal is explicit, because a quota is an operational fact people act on:

```
session quota reached for "alice": 3 active session(s), limit 2
(ORBIT_MAX_SESSIONS_PER_OWNER). Stop or delete one, or set
ORBIT_MAX_SESSIONS_PER_OWNER=0 for no limit.
```

### Spend per owner

Spend comes from the gateway's authoritative ledger (`docs/audit.md`), never from `meta.json`:
`ORBIT_AUDIT_FILE`, or `$ORBIT_HOME/audit/usage.jsonl` when that variable is unset — the same
variable the gateway writes with.

The contract with the ledger is deliberately minimal: a line counts toward a user only when it
carries `"owner": "<user>"`. The field is optional; older ledgers and unattributed deployments
do not have it, and a line without it is **skipped, never guessed**. Consequences:

- a fully attributed ledger makes the quota exact;
- a partially attributed ledger under-counts (and the 403 reports the number it used, so an
  operator can see which way it is wrong);
- an unattributed ledger reads 0 and enforces nothing.

The console does not assume a field position: it parses each line as JSON and reads `owner`
wherever it is. A malformed line is skipped (an audit problem must not become an outage), and
a negative `cost_usd` (a provider correction) is clamped to zero so one bad line cannot buy
unlimited quota.

**How much to trust it:** it is a platform guardrail, not forensic accounting. It can only be
as complete as the ledger is: per-session Kubernetes ledgers live in Pod `emptyDir`s and
disappear with the Pod, so a deployment that wants this quota to mean anything must ship those
ledgers into the one file the console reads. The console does not collect them itself.

## Retention

`ORBIT_RETENTION_DAYS` (0 = never prune, the default) bounds how long a disposable workspace
copy is kept. `orbitd run --ephemeral` copies a project into
`$ORBIT_HOME/ephemeral/<session>/` (the host's `workspace.rs` writes `work/` and, with
`--apply`, `workspace.diff`); those copies are seeds, not evidence, and they are what fills a
long-lived volume.

- **Only `ephemeral/` is in scope.** `sessions/` holds the record — transcript, meta, logs, the
  evidence the audit talks about — and is never read, changed or removed by retention. The
  prune code builds every path below `$ORBIT_HOME/ephemeral` and has no way to name a session
  record (a source check in `console/tests/security.rs` fails if that changes).
- **Age is the newest modification under the entry**, not the directory's own mtime: a
  workspace is written through nested directories, so a file touched a minute ago keeps its
  whole entry alive.
- A symlinked entry is unlinked, never traversed, so retention cannot be aimed at another
  directory.
- The console prunes once **at startup** and then **every six hours**, and logs each sweep.
- Administrators can inspect and trigger the same work over HTTP:
  - `GET /api/retention` → `{days, enabled, cutoff, root, candidates: [{session, path,
    last_modified, age_days, bytes}]}` — what the next sweep would remove;
  - `POST /api/retention/prune` → `{days, cutoff, removed, bytes_freed, errors}` — run it now.

In Kubernetes the session records live in Pod `emptyDir`s, so the console's `ephemeral/` is
normally empty there; retention is mostly a local-deployment feature today.

## The console's audit trail

Every control action appends one line to `$ORBIT_HOME/console-audit.jsonl`:

```json
{"ts":1796971891,"user":"alice","action":"launch","session":"1796971891-a37583","ok":true}
```

- `action` is `launch` (`POST /api/sessions`), `message` (`POST .../messages`) or `stop`
  (`DELETE /api/sessions/{id}` and the soft `POST .../stop` are the same intent from a person).
- `ok` records whether the action succeeded; the append itself is best-effort. A failure to
  append is a loud warning on stderr, not a failed request: the action already happened, and
  refusing to answer after doing the work would be worse than a missing line. The warning is
  the signal that the volume is full or read-only.
- Values are validated upstream and written as JSON strings, so a newline cannot forge a
  record.

This is **not** the gateway's usage ledger and does not replace it. They answer different
questions:

| file | written by | answers | tamper evidence |
|---|---|---|---|
| `console-audit.jsonl` | the console | who asked the control plane to do what, when, against which session, and whether it worked | append-only, outside the agent's write reach; no hash chain |
| the gateway's `usage.jsonl` | the gateway | what a model call cost, hash-chained and independently verifiable | SHA-256 hash chain, optional HMAC seal (`docs/audit.md`) |

"Who spent this dollar" needs both. The launcher passes the owner to the gateway container/Pod
as `ORBIT_LEDGER_OWNER` (never to the agent container), and the ledger writer copies it into
the line's optional `owner` field. Together: the ledger says a spend happened for `alice`; the
console audit says `alice` asked for the session that spent it.

## Deploying it

- **Kubernetes defaults stay token mode.** `deploy/console.yaml` explains the three modes and
  keeps `ORBIT_CONSOLE_AUTH=token` (one shared token, a single administrator). Header mode in
  a Pod needs the proxy-sidecar pattern (console on loopback); JWT mode needs the HS256 secret
  mounted from a Secret. Quotas and retention are commented-out env examples.
- **The state volume** holds `launches.jsonl`, `console-audit.jsonl`, an optional
  `audit/usage.jsonl` for the spend quota, and `ephemeral/` for retention. One replica: the
  launch record is a local append-only file, so two consoles would each believe they own
  different sessions.
- **Everything is opt-in and backwards compatible.** A deployment that sets none of the new
  variables behaves exactly as before: token mode, one administrator, no quotas, no pruning.

## Tests

`console/tests/multiuser.rs` (16 tests) drives the real router over a real socket:

- token mode: unchanged 401/200 behaviour, the one identity sees a CLI session with
  `owner: null`;
- header mode: the forwarded user becomes the identity, a missing header is 401, a configured
  proxy secret is required and checked, and a non-loopback listener refuses startup (both the
  library rule and the real binary);
- JWT mode: a valid HS256 token is accepted; expired, mis-signed, `alg: none` and missing
  tokens are 401; `roles` decides who is an administrator;
- ownership: another user's session answers 404 for list/detail/events/messages/stop/delete
  and nothing is written; an ownerless session is administrator-only;
- quotas: 409 with the limit and count for sessions, 403 from attributed ledger lines only
  (an unattributed $100 is not charged to anyone);
- attribution: `owner` in `launches.jsonl`, `<session>/owner`, and `ORBIT_LEDGER_OWNER` in the
  fake `podman` gateway argv and the fake `kubectl` Pod's gateway `env` — never the agent's;
- the console audit trail: one row per action, with user/session/ok;
- retention: a 60-day `ephemeral/` copy is pruned while `sessions/` survives, the endpoints
  are administrator-only, and the report names the candidates first.

## Not here yet (and why)

- **RS256 / JWKS and key rotation.** One HS256 secret, no `kid`, no key set: rotating it
  invalidates every live token at once. An asymmetric verifier (plus a PEM/JWKS reader and a
  rotation story) is real work and was deliberately not half-built.
- **JWT revocation.** No `jti` denylist; a token is valid until `exp`. Revocation is the
  issuer's problem today.
- **Per-user namespaces and runtime isolation.** The console scopes *what it shows and lets
  you do*; it does not partition the runtime. A locally launched agent still mounts
  `$ORBIT_HOME` read-only and can read its siblings' records (not write them), as the console
  README says. Kubernetes sessions get one Pod each, but a flat cluster network: no
  `NetworkPolicy`, no per-user namespace, no per-user quota on the cluster itself (the console
  quota is a console-level guardrail).
- **Per-user storage accounting.** Retention is time-based, not per-owner quota-based; there
  is no "alice may use 5 GB of workspace".
- **High availability.** Single replica because the launch record is a local file. A shared
  record (or moving it into the cluster) is the prerequisite for scaling out, and it is also
  the prerequisite for a real cross-replica session quota.
- **Read auditing.** The console audit records write actions. Who *looked at* a session is not
  recorded (an access log or a proxy log covers that today).
- **Identity-provider logout / session management.** The console issues no sessions: it
  verifies a proxy header or a JWT per request. Logout is the proxy's or the issuer's job.
