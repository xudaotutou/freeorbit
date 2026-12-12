# MCP — external tools through the credential gateway (Phase 1)

Status: Phase 1 implemented (HTTP transport, gateway relay). The host does **not** speak MCP;
the model reaches external tools the same way it reaches a compiler: with a command.

The design goal is the one from ADR 0003, applied to a second credential class. An MCP server
needs a token. If that token were in the sandbox's environment, a model command could read it.
So the token lives in the gateway — the process that already holds the provider key and never
runs a command — and the sandbox gets a client that knows only a name.

```
agent container (uid 1000, no key)                gateway container (--network=container:agent)
  bash -lc "limes-mcp call github search_code ..."
       |
       | POST 127.0.0.1:18990/mcp/github/search_code      (no credential)
       | body {"jsonrpc":"2.0",...,"params":{"name","arguments"}}
       v
  limes-llm-gateway  --- reads LIMES_MCP_GITHUB_URL / _KEY(_FILE) from its own env
       |              --- wraps/validates one JSON-RPC tools/call
       |              --- adds Authorization: Bearer <key>
       |              --- appends one ledger line (model = mcp:github/search_code)
       v
  https://api.githubcopilot.com/mcp/        (upstream MCP server, Streamable HTTP / JSON)
```

Two surfaces exist:

| surface | who reads it | where |
|---|---|---|
| the catalog | the model (`cat`/`limes-mcp list`) | `/mcp/catalog.json`, read-only, `$LIMES_MCP_CATALOG` |
| the credentials | the gateway only | gateway environment, `LIMES_MCP_<SERVER>_*` |

## The catalog

One JSON file, mounted read-only, named by `$LIMES_MCP_CATALOG` (default `/mcp/catalog.json`):

```json
{
  "servers": [
    {
      "name": "github",
      "url": "https://api.githubcopilot.com/mcp/",
      "tools": [
        {"name": "search_code", "description": "Search code across repositories"},
        {"name": "get_file_contents", "description": "Read one file"}
      ]
    }
  ]
}
```

- `name` is the key for everything else: the gateway's variables and the ledger both derive
  from it. `LIMES_MCP_` + name uppercased with every non-alphanumeric character folded to
  `_` (`my-server.v2` → `LIMES_MCP_MY_SERVER_V2_URL`).
- `url` is informational for the model. The gateway forwards to the URL in its own
  environment; keep the two in step, but only the gateway's copy is trusted.
- `tools` is discovery only in Phase 1: names plus descriptions, no JSON Schema yet (Phase 2).
- A missing or unreadable catalog is not fatal: `limes-mcp` exits non-zero with a message that
  names the variable to fix, and a run that never uses tools is unchanged.
- `deploy/mcp/catalog.json` ships with `{"servers": []}`. An empty catalog means "no external
  tools", which is the safe default.

## `limes-mcp`

A small static Rust binary (`mcp/`, `make mcp-musl`) that runs **inside the sandbox**. It
holds no credential and has no network route except loopback.

```sh
limes-mcp list              # servers and tools, human readable
limes-mcp list --json       # the catalog document, machine readable
limes-mcp call github search_code '{"query": "fn main"}'
limes-mcp call public ping  # arguments default to {}
```

- It first checks the catalog: an unknown server or tool is a local error listing what does
  exist, before any HTTP happens.
- Then it POSTs to `http://127.0.0.1:$LIMES_GATEWAY_PORT/mcp/<server>/<tool>` (default port
  18990; if the port is not set, the host:port of `$LIMES_API_BASE` is used). No
  `Authorization` header is sent — there is nothing to send.
- The response body is printed byte for byte. A JSON-RPC `error` object is reported as an
  error (non-zero exit) instead of being printed as if it were tool output.
- A failed or slow call is a clear sentence: the gateway's own error message, "cannot reach
  the MCP gateway ... (is the credential gateway running?)", or "timed out ... raise
  LIMES_MCP_TIMEOUT_MS".

Environment it understands:

| variable | default | meaning |
|---|---|---|
| `LIMES_MCP_CATALOG` | `/mcp/catalog.json` | catalog path |
| `LIMES_GATEWAY_PORT` | `18990` | gateway port on 127.0.0.1 |
| `LIMES_API_BASE` | — | used for host:port when `LIMES_GATEWAY_PORT` is unset |
| `LIMES_MCP_TIMEOUT_MS` | `60000` | per-call timeout |

If `LIMES_MCP_<SERVER>_KEY`/`_KEY_FILE` is somehow visible in the client's own environment, it
prints a warning (the variable's **name** only, never its value): that is a deployment bug the
gateway design exists to prevent.

## The gateway route

`POST /mcp/<server>/<tool>`, added to `gateway/gateway.mbtx`:

- A server is configured when `LIMES_MCP_<SERVER>_URL` is set. With no key variable it is
  called unauthenticated (a public MCP endpoint). Unset URL → **404**
  `{"error":{"message":"gateway: MCP server '<name>' is not configured"}}`; the message never
  mentions another server's configuration or key.
- `LIMES_MCP_<SERVER>_KEY` or `LIMES_MCP_<SERVER>_KEY_FILE` (file contents, trailing newline
  trimmed) is the credential. It is added as `Authorization: Bearer <key>` by default;
  `LIMES_MCP_<SERVER>_AUTH_HEADER=x-api-key` sends the key verbatim under that header instead.
- The body is accepted in two shapes, and the JSON-RPC envelope is always rebuilt here so the
  gateway is the single place that speaks the protocol:
  - `{"jsonrpc":"2.0","id":...,"method":"tools/call","params":{"name":"<tool>","arguments":{...}}}`
    (what `limes-mcp` sends; `params.name` must match the path),
  - `{"arguments": {...}}` — a shorthand for `curl` and other hand-written callers.
- Headers to the upstream: `Content-Type: application/json`,
  `Accept: application/json, text/event-stream`, plus the credential.
- **2xx is passed through unchanged** (status, content-type, body). **Non-2xx becomes this
  gateway's error JSON** with the upstream's own message when it sent one; 502 when the
  upstream is unreachable.
- No timeout is imposed on the upstream call in Phase 1; the client's timeout bounds how long
  the model waits, and the ledger line is written when the upstream finishes (see Phase 2).

What the gateway actually forwards, captured from `tests/mock_mcp.py`:

```
POST /mcp/github/search_code        (gateway receives)
{"jsonrpc":"2.0","id":1796971937124,"method":"tools/call","params":{"name":"search_code","arguments":{"q":"needle"}}}

POST http://127.0.0.1:<mock>/ok    (gateway sends upstream)
authorization: Bearer sk-mcp-secret-demo
accept: application/json, text/event-stream
content-type: application/json
{"jsonrpc":"2.0","id":1796971937124,"method":"tools/call","params":{"name":"search_code","arguments":{"q":"needle"}}}
```

## The ledger

MCP calls append to the same `$LIMES_AUDIT_FILE` as model calls, because the ledger's job is to
show everything the model caused. Tokens are 0 and cost is null: the spend happened at a
provider this gateway is not billing. A real line (with the audit chain's `prev`/`hash`):

```json
{"ts":1796971937,"model":"mcp:github/search_code","input_tokens":0,"output_tokens":0,"cached_tokens":0,"cost_usd":null,"status":200,"duration_ms":2,"prev":"0000…0000","hash":"a435e144…377b"}
```

A failed call records the upstream status and its message in `error`; a call to an
unconfigured server is refused before any upstream request and is not ledgered (there was no
tool call to record). `jq -c 'select(.model|startswith("mcp:"))' usage.jsonl` is the audit
query for "the model also called external tools".

## Deployment

The catalog is read-only in the agent; the credentials are in the gateway.

- `deploy/compose.yaml`: agent gets `LIMES_MCP_CATALOG=/mcp/catalog.json` and mounts
  `${MCP_CATALOG_DIR:-./deploy/mcp}:/mcp:ro`. The gateway has commented examples
  (`LIMES_MCP_GITHUB_URL`, `LIMES_MCP_GITHUB_KEY_FILE`) and mounts
  `${MCP_SECRETS_DIR:-./deploy/mcp-secrets}:/mcp-secrets:ro` for file-form secrets.
  `deploy/mcp/README.md` has the details.
- `deploy/kubernetes.yaml`: agent mounts an `emptyDir` named `mcp` at `/mcp:ro` (replace with
  a ConfigMap/PVC for a real catalog); the gateway's MCP variables are commented examples,
  including a `secretKeyRef` for the key.
- The `limes-mcp` binary must be in the **agent** image on `PATH`: `make mcp-musl` then
  `COPY mcp/target/x86_64-unknown-linux-musl/release/limes-mcp /usr/local/bin/limes-mcp` in
  `container/Containerfile`. That file belongs to `container/`, which Phase 1 does not touch;
  until it is added, mount the static binary into the agent with a read-only volume. The
  gateway image does not need it.

Static-build check:

```sh
$ make mcp-musl
built mcp/target/x86_64-unknown-linux-musl/release/limes-mcp (844496 bytes, static)
```

## Tests

`tests/mcp_tests.sh` (run by `make mcp-test`) starts a real gateway and a mock MCP server on
loopback, and checks: catalog discovery and a missing catalog; the upstream body is correct
JSON-RPC with the caller's arguments; the gateway adds the credential (inline key, key file
with trailing newline trimmed, custom header, no key for a public server); the credential
appears in neither `limes-mcp` output nor the gateway log; the ledger line is
`mcp:<server>/<tool>` with zero tokens and null cost; an unconfigured server is 404 and not
ledgered; an upstream failure maps to a clear error and a ledger line; unknown server/tool,
bad arguments, a dead gateway and a timeout all fail clearly. `mcp/` also carries unit tests
for catalog parsing, server-name normalization, JSON-RPC construction, timeout parsing and
error mapping.

## Phase 2 (what is deliberately missing)

- **SSE / full Streamable HTTP.** A server that answers `text/event-stream` is passed through
  verbatim today (honest but unparsed). Phase 2 parses event streams, handles
  `initialize`/`tools/list` negotiation, and supports server notifications.
- **Tool schemas.** The catalog lists name + description only. Phase 2 adds `inputSchema` (and
  an optional generator that turns a live server's `tools/list` into the catalog), so the model
  can see argument shapes without guessing.
- **Host-native import.** Phase 1 keeps MCP at the command layer on purpose: no new host code,
  no new boundary. Phase 2 can expose tools as a typed host import for the guest, at the cost
  of a protocol implementation inside the runtime and a review of what new authority that
  grants.
- **Cancellation and gateway-side timeouts.** A client that times out leaves the gateway's
  upstream request running; the ledger line arrives late. Phase 2 ties upstream cancellation
  to the client connection and adds `LIMES_MCP_UPSTREAM_TIMEOUT_MS`.
- **OAuth-capable servers.** Only static bearer/key headers are supported. Servers that need
  OAuth (or refresh) need a token store in the gateway; not in Phase 1.
- **Big responses.** The whole tool result is buffered in memory and printed; there is no
  streaming to the model and no size cap beyond the transport's.
- **Directory catalogs.** One file, `$LIMES_MCP_CATALOG`. A directory of `*.json` files is a
  small Phase 2 convenience.
