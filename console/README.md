# orbitd-console — the FreeOrbit control plane

The console is the service the browser UI talks to. It reads a FreeOrbit session directory
and exposes it as JSON, serves the static UI `make ui` builds, and offers exactly two write
actions: append a line to the human's inbox, and touch the stop file. It is the implementation
of [ADR 0006](../docs/adr/0006-console-control-plane.md): **a control plane outside the
runtime, with its own network, no credential, and no authority derived from anything the
model can write.**

```
console/
  src/lib.rs        the router, AppState, serve() / serve_with_shutdown()
  src/config.rs     environment parsing; no token means no process
  src/auth.rs       bearer-token middleware for every route but /api/health
  src/ids.rs        session id validation (one path component, never escapes the root)
  src/api.rs        the /api handlers and their JSON
  src/assets.rs     static files from ui/dist, with a traversal-proof resolver
  src/main.rs       the binary: config, bind, print, serve
  tests/common/     fixture home, ephemeral server, hand-written HTTP/1.1 client
  tests/http.rs     the HTTP contract and the security cases
  tests/security.rs source checks for the ADR 0006 promises
  tests/startup.rs  the process: fail closed, then serve for real
```

## Security model

Everything below is enforced by code and by tests in `tests/`.

| promise | how |
|---|---|
| No provider credential | The crate never reads, names or forwards a key. `tests/security.rs` fails if `src/` grows a reference to one. The gateway stays the only holder. |
| No open control plane | `ORBIT_CONSOLE_TOKEN` is required and must be non-blank. Unset, blank or whitespace-bearing tokens are a startup failure with instructions, not a warning or a generated default. Nothing starts before the token is validated. |
| Default deny for data | Bearer auth is one middleware layer on the whole router: every `/api/*` route, including an unknown one (401 before 404, so the difference cannot enumerate the API). Two exemptions, both carrying no session data: `GET /api/health` (a constant) and the page shell (`/`, `/app.js`). |
| The shell is public on purpose | A browser cannot load a page that demands a header before any of its code exists to send one. The shell is the same bytes for every viewer; every piece of session data is under `/api/*` and still needs the token. The page asks for the token once and keeps it in `sessionStorage`. |
| Constant-time comparison | The token comparison does not return early on the first mismatching byte (`auth::constant_time_eq`). |
| Loopback by default | `ORBIT_CONSOLE_LISTEN` defaults to `127.0.0.1:18991`. Binding a non-loopback address prints a warning: the console has one shared token and no TLS — put it behind a proxy that terminates TLS. |
| Ids cannot escape | A session id must be one ordinary path component: not empty or blank, at most 128 bytes, no `/` or `\`, no `..`, no leading dot, no control characters. Validation happens before any filesystem call, and the resolved directory is canonicalized and must still be under `$ORBIT_HOME/sessions` (so a symlinked session directory cannot escape either). |
| Static paths cannot escape | The asset resolver rejects dot segments, hidden segments, separators after percent-decoding and empty segments, then canonicalizes and requires the result to be inside `ui/dist`. |
| Read-mostly | The only writes are `Session::send_human` (append one line to `human/inbox.jsonl`) and `Session::request_stop` (touch `stop`). `meta.json` and `transcript.json` are never written; `tests/security.rs` fails if `src/` opens a file for writing outside those two calls. |
| One message = one line | A message body with `\n` or `\r` is a 400: the inbox is line-oriented and one request must not become several messages. |
| Untrusted content stays content | `meta.json` and the transcript are model-influenced. The API displays them; liveness is the host's `.lock` (`running`), never `status`. Spend shown is `meta.json`'s convenience value — the authoritative ledger is the gateway's `usage.jsonl`. |
| No launcher | This crate does not exec into an agent, start a container or talk to Kubernetes. Starting sessions is the later `Launcher` task; a test asserts no process-spawning code has crept in. |

The token is never printed, logged or written to disk. Generate one with:

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
```

## Environment

| variable | default | meaning |
|---|---|---|
| `ORBIT_CONSOLE_TOKEN` | **required** | Bearer token; every request except `GET /api/health` must send it. Missing or blank refuses startup. |
| `ORBIT_CONSOLE_LISTEN` | `127.0.0.1:18991` | Socket address to bind (`host:port`, literal IP; not a hostname). |
| `ORBIT_HOME` | `./.orbit` | Sessions live at `$ORBIT_HOME/sessions/<id>`, the same rule the host and the TUI use. |
| `ORBIT_UI_DIST` | `ui/dist` | Where the built static UI lives, if it exists. |

## Running

```sh
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
export ORBIT_HOME="$PWD/.orbit"
cargo run --release            # from console/
# orbitd-console listening on http://127.0.0.1:18991
#   sessions: /path/to/.orbit/sessions
#   ui:       ui/dist (not built; / says how)
#   auth:     bearer token required for everything except /api/health
```

`ORBIT_CONSOLE_LISTEN=127.0.0.1:0` binds a kernel-assigned port and the first stdout line
reports the address actually used (the tests use this).

SIGTERM and Ctrl-C drain in-flight requests before exit.

## API

All endpoints are under `/api` and return JSON. Every one requires
`Authorization: Bearer $ORBIT_CONSOLE_TOKEN`, except `GET /api/health`. Errors have one shape:
`{"error": "..."}` with 400 (bad input), 401 (auth), 404 (no such session), 413 (message too
long) or 500 (the filesystem refused a write). An unknown path under `/api` is a JSON
`{"error": "no such endpoint"}` 404 — after authentication, so paths cannot be enumerated
without the token.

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
CARGO_TARGET_DIR=/tmp/tgt-console cargo test          # 36 tests: unit, HTTP, security, startup
CARGO_TARGET_DIR=/tmp/tgt-console cargo build --release
# or from the repository root:
make console-test
make console
```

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
  dependencies, which a TLS-based stack would not.
- **orbit-session (path)** — the shared session reader. Depending on it, rather than parsing
  again, is the point: the TUI and the console cannot drift. No UI or runtime dependency comes
  with it.
- **serde / serde_json** — request bodies and JSON responses.
- **anyhow** — startup errors with the instructions attached.
- **No test dependencies.** The tests speak HTTP/1.1 over `std::net::TcpStream` by hand,
  because a high-level client normalizes `..` and `%2f` — exactly the bytes the traversal
  tests must deliver unchanged — and because an HTTP client would be the only test-only
  dependency in the crate.

## Deliberately not here yet

- **A launcher.** Starting sessions (`LocalLauncher`, `K8sLauncher`, `NoopLauncher`) is its
  own task; nothing in the runtime depends on this service existing.
- **Multi-user.** The token is one shared secret; there is no SSO, no per-user namespace and
  no quota. ADR 0006 assigns those to the console later.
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
