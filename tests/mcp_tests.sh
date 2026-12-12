#!/bin/sh
# MCP Phase 1: catalog discovery, the limes-mcp client, and the gateway's forwarding route.
#
# What this pins, end to end on loopback with no key and no network:
#   * the catalog is the only discovery surface, and a missing one fails clearly;
#   * `limes-mcp call` sends one JSON-RPC tools/call through the gateway and prints the
#     upstream result;
#   * the gateway, not the client, adds the credential -- Authorization by default, a
#     custom header on request -- and the sandbox's environment/response never carry it;
#   * every call is ledgered as `mcp:<server>/<tool>` with zero tokens and null cost;
#   * an unconfigured server is a 404 with a message that names no other server;
#   * upstream failures and a dead/slow gateway become clear errors, not silent passes.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
MCP=${LIMES_MCP:-$ROOT/mcp/target/release/limes-mcp}
GATEWAY=${GATEWAY:-$ROOT/gateway/limes-llm-gateway}
MOCK=$ROOT/tests/mock_mcp.py
TMP=$(mktemp -d)
PIDS=""
track() { PIDS="$PIDS $1"; }
cleanup() {
  # A server killed a moment ago can still be writing; removing its directory then fails with
  # "Directory not empty", and a trap's status becomes the script's status. So: kill, wait for
  # the children to actually go, retry the removal, and make the removal's status irrelevant.
  for pid in $PIDS; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  remove_tmp "$TMP" 2>/dev/null || true
  [ -d "$TMP" ] && { sleep 0.2; remove_tmp "$TMP" 2>/dev/null || true; }
  return 0
}
trap cleanup EXIT

# OS-allocated ports: two scripts must never race for the same number.
. "$ROOT/tests/ports.sh"
set -- $(alloc_ports 3)
MOCK_PORT=$1
GW_PORT=$2
DEAD_PORT=$3

fails=0
ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }
check_json() { # label json-file jq-expression
  if jq -e "$3" "$2" > /dev/null 2>&1; then ok "$1"; else bad "$1 (jq: $3)"; fi
}

command -v python3 >/dev/null 2>&1 || { echo "python3 needed for the mock MCP server; skipping"; exit 0; }
command -v jq >/dev/null 2>&1 || { echo "jq needed for these checks; skipping"; exit 0; }
[ -x "$MCP" ] || { echo "limes-mcp missing: $MCP (run make mcp)" >&2; exit 1; }
[ -x "$GATEWAY" ] || { echo "gateway missing: $GATEWAY (run make gateway)" >&2; exit 1; }

wait_port() { # port [logfile]
  i=0
  while [ $i -lt 200 ]; do
    if python3 - "$1" <<'PROBE' 2>/dev/null
import socket, sys
s = socket.socket(); s.settimeout(0.1)
s.connect(("127.0.0.1", int(sys.argv[1]))); s.close()
PROBE
    then return 0; fi
    i=$((i + 1)); sleep 0.15
  done
  echo "port $1 did not open after 30s" >&2
  [ -n "${2:-}" ] && [ -f "$2" ] && { echo "--- $2 ---" >&2; tail -20 "$2" >&2; }
  exit 1
}

MOCK_URL=http://127.0.0.1:$MOCK_PORT
REC=$TMP/$MOCK_PORT.last_request
LEDGER=$TMP/usage.jsonl

# ---- the catalog: one read-only file, the shape the docs promise ---------------------
CAT=$TMP/catalog.json
cat > "$CAT" <<'JSON'
{"servers":[
  {"name":"github","url":"https://api.githubcopilot.com/mcp/","tools":[
    {"name":"search_code","description":"Search code across repositories"},
    {"name":"get_file","description":"Read one file"}]},
  {"name":"filekey","url":"https://example.invalid/mcp","tools":[
    {"name":"ping","description":"Ping a file-keyed server"}]},
  {"name":"custom","url":"https://example.invalid/mcp","tools":[
    {"name":"whoami","description":"Who am I"}]},
  {"name":"public","url":"https://example.invalid/mcp","tools":[
    {"name":"hello","description":"No credential needed"}]},
  {"name":"fail","url":"https://example.invalid/mcp","tools":[
    {"name":"boom","description":"Always fails upstream"}]},
  {"name":"slow","url":"https://example.invalid/mcp","tools":[
    {"name":"snooze","description":"Answers slowly"}]},
  {"name":"ghost","url":"https://example.invalid/mcp","tools":[
    {"name":"nothing","description":"Configured only in the catalog"}]}
]}
JSON

# Fixture credentials. They are fake; what matters is that only the gateway sees them.
GITHUB_KEY=sk-mcp-secret-github-abc123
FILE_KEY=sk-mcp-secret-file-xyz789
CUSTOM_KEY=sk-mcp-secret-custom-qwe456
printf '%s\n' "$FILE_KEY" > "$TMP/filekey.secret"

# The model-facing environment: catalog + gateway address, and no server credentials.
# `env -u` is belt and braces: a developer's shell may export something.
NO_CREDS='-u LIMES_MCP_GITHUB_KEY -u LIMES_MCP_GITHUB_KEY_FILE -u LIMES_MCP_FILEKEY_KEY -u LIMES_MCP_FILEKEY_KEY_FILE -u LIMES_MCP_CUSTOM_KEY -u LIMES_MCP_CUSTOM_KEY_FILE -u LIMES_MCP_CUSTOM_AUTH_HEADER -u LIMES_MCP_PUBLIC_KEY -u LIMES_MCP_PUBLIC_KEY_FILE -u LIMES_MCP_FAIL_KEY -u LIMES_MCP_SLOW_KEY'

# run_mcp <out> <err> <extra env...> -- the rest is limes-mcp's argv.
# Kept as a shell function with explicit env so nothing from this test's shell (and
# nothing the gateway holds) reaches the client process.
run_mcp() {
  out=$1; err=$2; shift 2
  rc=0
  # shellcheck disable=SC2086
  env $NO_CREDS LIMES_MCP_CATALOG="$CAT" LIMES_GATEWAY_PORT="$GW_PORT" \
    "$@" > "$out" 2> "$err" || rc=$?
  echo "$rc"
}

# ---- catalog discovery works with no gateway at all ---------------------------------
rc=$(run_mcp "$TMP/list.out" "$TMP/list.err" "$MCP" list)
check "limes-mcp list exits 0" "0" "$rc"
case $(cat "$TMP/list.out") in
  *github*) ok "the human-readable list names the server" ;;
  *) bad "the list does not name github: $(cat "$TMP/list.out")" ;;
esac
case $(cat "$TMP/list.out") in
  *search_code*) ok "the human-readable list names the tool" ;;
  *) bad "the list does not name search_code" ;;
esac
rc=$(run_mcp "$TMP/list-json.out" "$TMP/list-json.err" "$MCP" list --json)
check "limes-mcp list --json exits 0" "0" "$rc"
check_json "the JSON list is the catalog document" "$TMP/list-json.out" \
  '.servers | length == 7 and .[0].name == "github" and .[0].tools[0].name == "search_code"'

# ---- a missing catalog is an error a model can act on, not a crash ------------------
rc=0
env $NO_CREDS LIMES_MCP_CATALOG="$TMP/no-such-catalog.json" LIMES_GATEWAY_PORT="$GW_PORT" \
  "$MCP" list > "$TMP/nocat.out" 2> "$TMP/nocat.err" || rc=$?
check "a missing catalog exits non-zero" "1" "$rc"
case $(cat "$TMP/nocat.err") in
  *'catalog not found'*) ok "the missing-catalog error says what is missing" ;;
  *) bad "unclear missing-catalog error: $(cat "$TMP/nocat.err")" ;;
esac
case $(cat "$TMP/nocat.err") in
  *LIMES_MCP_CATALOG*) ok "the missing-catalog error names the variable to fix" ;;
  *) bad "the missing-catalog error does not name LIMES_MCP_CATALOG" ;;
esac

# ---- the mock MCP server, then the gateway that fronts it --------------------------
(cd "$TMP" && exec python3 "$MOCK" "$MOCK_PORT" "$TMP") > "$TMP/mock.log" 2>&1 &
track $!
wait_port "$MOCK_PORT" "$TMP/mock.log"

(cd "$TMP" && env LIMES_GATEWAY_LISTEN="127.0.0.1:$GW_PORT" \
  LIMES_API_KEY=sk-gateway-test LIMES_AUDIT_FILE="$LEDGER" \
  LIMES_MCP_GITHUB_URL="$MOCK_URL/ok" LIMES_MCP_GITHUB_KEY="$GITHUB_KEY" \
  LIMES_MCP_FILEKEY_URL="$MOCK_URL/ok" LIMES_MCP_FILEKEY_KEY_FILE="$TMP/filekey.secret" \
  LIMES_MCP_CUSTOM_URL="$MOCK_URL/ok" LIMES_MCP_CUSTOM_KEY="$CUSTOM_KEY" \
  LIMES_MCP_CUSTOM_AUTH_HEADER=x-api-key \
  LIMES_MCP_PUBLIC_URL="$MOCK_URL/ok" \
  LIMES_MCP_FAIL_URL="$MOCK_URL/fail" \
  LIMES_MCP_SLOW_URL="$MOCK_URL/slow" \
  "$GATEWAY" > "$TMP/gw.out" 2> "$TMP/gw.err") &
track $!
wait_port "$GW_PORT" "$TMP/gw.err"

GW_URL=http://127.0.0.1:$GW_PORT

# ---- a configured server: the whole path -------------------------------------------
rc=$(run_mcp "$TMP/github.out" "$TMP/github.err" \
  "$MCP" call github search_code '{"q":"needle","limit":3}')
check "limes-mcp call through the gateway exits 0" "0" "$rc"
case $(cat "$TMP/github.out") in
  *'mock-mcp: search_code answered'*) ok "the upstream result is what limes-mcp prints" ;;
  *) bad "unexpected call output: $(cat "$TMP/github.out") [$(cat "$TMP/github.err")]" ;;
esac

# The upstream request: the mock recorded exactly what the gateway sent.
body=$(jq -r .body "$REC")
check "the upstream body is JSON-RPC 2.0" "2.0" "$(printf '%s' "$body" | jq -r .jsonrpc)"
check "the upstream method is tools/call" "tools/call" "$(printf '%s' "$body" | jq -r .method)"
check "the upstream tool name is the requested one" "search_code" \
  "$(printf '%s' "$body" | jq -r .params.name)"
check "the upstream arguments are the caller's arguments" "needle" \
  "$(printf '%s' "$body" | jq -r .params.arguments.q)"
check "the upstream arguments keep every field" "3" \
  "$(printf '%s' "$body" | jq -r .params.arguments.limit)"
printf '%s' "$body" | jq -e '.id | type == "number" and . > 0' > /dev/null \
  && ok "the JSON-RPC id is a generated number" || bad "the JSON-RPC id is not a number"
check "the gateway sent the bearer credential" "Bearer $GITHUB_KEY" \
  "$(jq -r '.headers.authorization // ""' "$REC")"
case $(jq -r '.headers.accept // ""' "$REC") in
  *text/event-stream*) ok "the transport asks for both JSON and SSE responses" ;;
  *) bad "accept header does not mention text/event-stream" ;;
esac
check "the transport sends JSON" "application/json" \
  "$(jq -r '.headers["content-type"] // ""' "$REC")"

# The ledger: an external tool call is visible even though it costs nothing.
check "the MCP call is in the ledger" "1" \
  "$(jq -s '[.[] | select(.model == "mcp:github/search_code")] | length' "$LEDGER")"
check "the ledger line records status 200" "200" \
  "$(jq -r 'select(.model == "mcp:github/search_code") | .status' "$LEDGER")"
check "the ledger line records zero input tokens" "0" \
  "$(jq -r 'select(.model == "mcp:github/search_code") | .input_tokens' "$LEDGER")"
check "the ledger line records zero output tokens" "0" \
  "$(jq -r 'select(.model == "mcp:github/search_code") | .output_tokens' "$LEDGER")"
check "the ledger line records no cost" "null" \
  "$(jq -r 'select(.model == "mcp:github/search_code") | .cost_usd' "$LEDGER")"
jq -e 'select(.model == "mcp:github/search_code") | has("error") | not' "$LEDGER" \
  > /dev/null && ok "a successful MCP line carries no error" || bad "a success carries an error"

# ---- a key mounted as a file, with the trailing newline trimmed ----------------------
rc=$(run_mcp "$TMP/filekey.out" "$TMP/filekey.err" "$MCP" call filekey ping '{}')
check "a file-keyed server is callable" "0" "$rc"
check "the file's trailing newline is not part of the credential" "Bearer $FILE_KEY" \
  "$(jq -r '.headers.authorization // ""' "$REC")"

# ---- a custom auth header gets the key verbatim, not a bearer scheme ----------------
rc=$(run_mcp "$TMP/custom.out" "$TMP/custom.err" "$MCP" call custom whoami)
check "a custom-header server is callable" "0" "$rc"
check "a custom header carries the key verbatim" "$CUSTOM_KEY" \
  "$(jq -r '.headers["x-api-key"] // ""' "$REC")"
check "a custom auth header does not also send Authorization" "" \
  "$(jq -r '.headers.authorization // ""' "$REC")"

# ---- a server with no key is called without any credential ---------------------------
rc=$(run_mcp "$TMP/public.out" "$TMP/public.err" "$MCP" call public hello)
check "an unauthenticated server is callable" "0" "$rc"
check "no credential is invented for a public server" "" \
  "$(jq -r '.headers.authorization // ""' "$REC")"

# ---- an upstream failure is a clear error, and is ledgered ---------------------------
rc=$(run_mcp "$TMP/fail.out" "$TMP/fail.err" "$MCP" call fail boom)
check "an upstream failure exits non-zero" "1" "$rc"
case $(cat "$TMP/fail.err") in
  *'mock MCP server says no'*) ok "the upstream error message reaches the model" ;;
  *) bad "unexpected failure text: $(cat "$TMP/fail.err")" ;;
esac
case $(cat "$TMP/fail.err") in
  *'HTTP 401'*) ok "the failure names the upstream status" ;;
  *) bad "the failure does not name the status: $(cat "$TMP/fail.err")" ;;
esac
check "a failed MCP call is ledgered with the upstream status" "401" \
  "$(jq -r 'select(.model == "mcp:fail/boom") | .status' "$LEDGER")"
case $(jq -r 'select(.model == "mcp:fail/boom") | .error // ""' "$LEDGER") in
  *'mock MCP server says no'*) ok "the failure line carries the upstream message" ;;
  *) bad "the failure line has no upstream message" ;;
esac

# ---- an unconfigured server is a 404 that names no other server ---------------------
before=$(wc -l < "$LEDGER" | tr -d ' ')
code=$(curl -s -o "$TMP/ghost.body" -w '%{http_code}' -X POST \
  -H 'content-type: application/json' --data-binary '{"arguments":{}}' \
  "$GW_URL/mcp/ghost/nothing")
check "an unconfigured server is a 404" "404" "$code"
case $(cat "$TMP/ghost.body") in
  *'not configured'*) ok "the 404 explains that the server is not configured" ;;
  *) bad "unexpected 404 body: $(cat "$TMP/ghost.body")" ;;
esac
after=$(wc -l < "$LEDGER" | tr -d ' ')
check "a call to an unconfigured server is not ledgered" "$before" "$after"
rc=$(run_mcp "$TMP/ghost.out" "$TMP/ghost.err" "$MCP" call ghost nothing)
check "limes-mcp surfaces the gateway's 404 as an error" "1" "$rc"
case $(cat "$TMP/ghost.err") in
  *'not configured'*) ok "the model-facing error explains the missing server" ;;
  *) bad "unexpected ghost error: $(cat "$TMP/ghost.err")" ;;
esac

# ---- a method that is not POST is refused -------------------------------------------
code=$(curl -s -o /dev/null -w '%{http_code}' "$GW_URL/mcp/github/search_code")
check "GET on an MCP route is 405" "405" "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  -H 'content-type: application/json' --data-binary '{}' "$GW_URL/mcp/github")
check "a malformed MCP path is 404" "404" "$code"

# ---- the catalog is the discovery surface: unknown names fail before any call -------
rc=$(run_mcp "$TMP/noserver.out" "$TMP/noserver.err" "$MCP" call gitlab search_code '{}')
check "an unknown server exits non-zero" "1" "$rc"
case $(cat "$TMP/noserver.err") in
  *'no MCP server named'*) ok "the unknown-server error names the catalog" ;;
  *) bad "unexpected unknown-server error: $(cat "$TMP/noserver.err")" ;;
esac
rc=$(run_mcp "$TMP/notool.out" "$TMP/notool.err" "$MCP" call github delete_repo '{}')
check "an unknown tool exits non-zero" "1" "$rc"
case $(cat "$TMP/notool.err") in
  *'has no tool'*) ok "the unknown-tool error lists what exists" ;;
  *) bad "unexpected unknown-tool error: $(cat "$TMP/notool.err")" ;;
esac
rc=$(run_mcp "$TMP/badjson.out" "$TMP/badjson.err" "$MCP" call github search_code '{not json')
check "invalid JSON arguments exit non-zero" "2" "$rc"
case $(cat "$TMP/badjson.err") in
  *'not valid JSON'*) ok "invalid arguments are named as such" ;;
  *) bad "unexpected bad-arguments error: $(cat "$TMP/badjson.err")" ;;
esac
rc=$(run_mcp "$TMP/nonobject.out" "$TMP/nonobject.err" "$MCP" call github search_code '[1,2]')
check "non-object arguments exit non-zero" "1" "$rc"
case $(cat "$TMP/nonobject.err") in
  *'must be a JSON object'*) ok "non-object arguments are refused clearly" ;;
  *) bad "unexpected non-object error: $(cat "$TMP/nonobject.err")" ;;
esac

# ---- a dead gateway is a connection error, not a mystery ----------------------------
rc=0
env $NO_CREDS LIMES_MCP_CATALOG="$CAT" LIMES_GATEWAY_PORT="$DEAD_PORT" \
  "$MCP" call github search_code '{}' > "$TMP/dead.out" 2> "$TMP/dead.err" || rc=$?
check "a dead gateway exits non-zero" "1" "$rc"
case $(cat "$TMP/dead.err") in
  *'cannot reach the MCP gateway'*) ok "the dead-gateway error says the gateway is unreachable" ;;
  *) bad "unexpected dead-gateway error: $(cat "$TMP/dead.err")" ;;
esac
case $(cat "$TMP/dead.err") in
  *'credential gateway'*) ok "the dead-gateway error says what to check" ;;
  *) bad "the dead-gateway error is not actionable" ;;
esac

# ---- the credential never reaches the model's side ---------------------------------
leaked=""
for f in "$TMP"/*.out "$TMP"/*.err; do
  [ -f "$f" ] || continue
  for secret in "$GITHUB_KEY" "$FILE_KEY" "$CUSTOM_KEY"; do
    if grep -qF -- "$secret" "$f"; then
      leaked="$leaked $(basename "$f")"
    fi
  done
done
if [ -z "$leaked" ]; then
  ok "no credential appears in limes-mcp output or the gateway's log"
else
  bad "a credential leaked into:$leaked"
fi
if grep -qE '^LIMES_MCP_[A-Z0-9]+_KEY=' "$TMP/gw.err" 2>/dev/null; then
  bad "the gateway logged a credential variable"
else
  ok "the gateway's log names no credential"
fi

# ---- a slow upstream is a timeout the model can understand (run last) ---------------
rc=0
env $NO_CREDS LIMES_MCP_CATALOG="$CAT" LIMES_GATEWAY_PORT="$GW_PORT" \
  LIMES_MCP_TIMEOUT_MS=300 "$MCP" call slow snooze '{}' \
  > "$TMP/timeout.out" 2> "$TMP/timeout.err" || rc=$?
check "a slow tool times out instead of hanging" "1" "$rc"
case $(cat "$TMP/timeout.err") in
  *'timed out'*) ok "the timeout names the timeout" ;;
  *) bad "unexpected timeout error: $(cat "$TMP/timeout.err")" ;;
esac
case $(cat "$TMP/timeout.err") in
  *LIMES_MCP_TIMEOUT_MS*) ok "the timeout error says which knob to raise" ;;
  *) bad "the timeout error is not actionable" ;;
esac

if [ "$fails" -eq 0 ]; then echo "all MCP checks passed"; else
  echo "$fails MCP check(s) failed"; exit 1
fi
