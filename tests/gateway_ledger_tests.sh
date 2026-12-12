#!/bin/sh
# The usage ledger: the gateway is the only process that sees every model response, so the
# numbers it appends to $LIMES_AUDIT_FILE are the authoritative record of what was spent.
# These checks are about that file: one line per forwarded model call, in both provider
# shapes, correct fields, no line for a discovery or a health check, failure lines with the
# provider's status and error, and no interleaving under concurrent requests.
#
# Everything runs on loopback against mock providers: no key, no network, no container.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
GATEWAY=${GATEWAY:-$ROOT/gateway/limes-llm-gateway}
MOCK=$ROOT/tests/mock_llm.py
TMP=$(mktemp -d)

# Ports come from the OS, not from a fixed block: a literal range is safe only until another
# script's dynamic range grows into it, which is exactly how this suite once failed on a CI
# run ("port 18772 did not open") when gateway_tests happened to pick 18760 as its base.
. "$ROOT/tests/ports.sh"
set -- $(alloc_ports 21)
MOCK_PORT=$1
MOCK_OFF_PORT=$2
MOCK_FAIL_PORT=$3
MOCK_ANTHROPIC_PORT=$4
MOCK_MANY_PORT=$5
PRICED_PORT=$6
MOCK_BROKEN_PORT=$7
GW_PORT=$8
GW_QUIET_PORT=$9
GW_OFF_PORT=${10}
GW_FAIL_PORT=${11}
GW_ANTHROPIC_PORT=${12}
GW_MANY_PORT=${13}
GW_PRICED_PORT=${14}
GW_BROKEN_PORT=${15}
GW_DOWN_PORT=${16}
MOCK_OWNER_PORT=${17}
GW_OWNER_PORT=${18}
GW_OWNER_FAIL_PORT=${19}
MOCK_STRICT_PORT=${20}
GW_STRICT_PORT=${21}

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

fails=0
ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

command -v python3 >/dev/null 2>&1 || { echo "python3 needed for the mock provider; skipping"; exit 0; }
[ -x "$GATEWAY" ] || { echo "gateway missing: $GATEWAY (run make gateway)" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "jq needed to read the ledger; skipping"; exit 0; }

# Wait until a port accepts a connection, so no test races a server's start.
#
# The budget is generous (30 s) because a shared CI runner can be slow to start Python, and
# on failure the server's own log is printed: "port did not open" with no reason is a test
# that has to be re-run to be understood, which is worth avoiding.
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
  if [ -n "${2:-}" ] && [ -f "$2" ]; then
    echo "--- $2 ---" >&2
    tail -20 "$2" >&2
  fi
  exit 1
}

# start_mock <port> <replies.jsonl>; the gateway under test forwards to it.
start_mock() { # port, replies
  port=$1; replies=$2
  (cd "$TMP" && exec python3 "$MOCK" "$port" "$replies" "120,30,7") \
    > "$TMP/mock.$port.log" 2>&1 &
  track $!
  wait_port "$port" "$TMP/mock.$port.log"
}

# start_gateway <listen-port> <upstream-base> <audit-file> [extra env assignments...]
start_gateway() {
  listen=$1; upstream=$2; ledger=$3; shift 3
  (cd "$TMP" && env LIMES_GATEWAY_LISTEN="127.0.0.1:$listen" LIMES_API_BASE="$upstream" \
    LIMES_API_KEY=sk-test-secret LIMES_AUDIT_FILE="$ledger" "$@" "$GATEWAY" \
    > "$TMP/gw.$listen.out" 2> "$TMP/gw.$listen.err") &
  track $!
  wait_port "$listen" "$TMP/gw.$listen.err"
}

# request <method> <port> <path> [body]; prints the response body, status into $TMP/status
request() {
  if [ -n "${4:-}" ]; then
    curl -s -o "$TMP/resp" -w '%{http_code}' -X "$1" -H 'content-type: application/json' \
      --data-binary "$4" "http://127.0.0.1:$2$3" > "$TMP/status"
  else
    curl -s -o "$TMP/resp" -w '%{http_code}' -X "$1" "http://127.0.0.1:$2$3" > "$TMP/status"
  fi
  cat "$TMP/resp"
}
status() { cat "$TMP/status"; }

# line_count <file>: 0 when the gateway wrote nothing at all.
line_count() { if [ -f "$1" ]; then wc -l < "$1" | tr -d ' '; else echo 0; fi; }

# field <file> <0-based line> <jq path>: the value as JSON text, or __missing__.
field() {
  if [ ! -f "$1" ]; then echo __missing__; return; fi
  sed -n "$(($2 + 1))p" "$1" | jq -c "$3" 2>/dev/null || echo __out_of_range__
}

body='{"model":"mock-ledger","messages":[{"role":"user","content":"ledger-one"}]}'

# ---- one line per successful model call, with every documented field ------------------
cat > "$TMP/replies-one.jsonl" <<'MOCK'
{"action":"done","summary":"one"}
MOCK
start_mock $MOCK_PORT "$TMP/replies-one.jsonl"
LEDGER=$TMP/usage.jsonl
start_gateway $GW_PORT "http://127.0.0.1:$MOCK_PORT/v1" "$LEDGER"

request POST $GW_PORT /v1/chat/completions "$body" > /dev/null
check "a chat completion is forwarded with 200" "200" "$(status)"
check "a success appends exactly one ledger line" "1" "$(line_count "$LEDGER")"
check "the line names the model from the request" '"mock-ledger"' "$(field "$LEDGER" 0 .model)"
check "prompt tokens are recorded" "120" "$(field "$LEDGER" 0 .input_tokens)"
check "completion tokens are recorded" "30" "$(field "$LEDGER" 0 .output_tokens)"
check "cached tokens come from prompt_tokens_details" "7" "$(field "$LEDGER" 0 .cached_tokens)"
check "status is the upstream status" "200" "$(field "$LEDGER" 0 .status)"
check "a provider that reports no cost leaves cost_usd null" "null" "$(field "$LEDGER" 0 .cost_usd)"
# The eight usage fields plus the two chain fields (`prev`, `hash`) is ten. `LIMES_LEDGER_OWNER`
# is optional, so this no-owner gateway must still write ten fields; a gateway started WITH an
# owner adds exactly one (`owner`, between `model` and `input_tokens`) and writes eleven (see
# the LIMES_LEDGER_OWNER section below). Order and exact bytes are part of the format because
# the hash covers them; `tests/audit_tests.sh` re-derives it.
check "a success line has exactly the documented fields" \
  "10" "$(field "$LEDGER" 0 'keys | length')"
check "a line written without LIMES_LEDGER_OWNER has no owner field" \
  "false" "$(field "$LEDGER" 0 'has("owner")')"
check "the line carries a unix-seconds timestamp" "true" \
  "$(field "$LEDGER" 0 '(.ts | type == "number") and (.ts > 1700000000) and (.ts < 4102444800)')"
check "the line carries a non-negative duration" "true" \
  "$(field "$LEDGER" 0 '(.duration_ms | type == "number") and .duration_ms >= 0')"

# ---- LIMES_LEDGER_OWNER adds one attribution field in a fixed position ----------------
# The contract: `owner` is optional and sits between `model` and `input_tokens`; when the
# variable is empty the field is omitted and the line keeps the ten-field shape above. Field
# position matters because the chain hashes the line text, not a reparse of it.
cat > "$TMP/replies-owner.jsonl" <<'MOCK'
{"action":"done","summary":"owner"}
MOCK
start_mock $MOCK_OWNER_PORT "$TMP/replies-owner.jsonl"
LEDGER_OWNER=$TMP/owner.jsonl
start_gateway $GW_OWNER_PORT "http://127.0.0.1:$MOCK_OWNER_PORT/v1" "$LEDGER_OWNER" \
  LIMES_LEDGER_OWNER=alice
request POST $GW_OWNER_PORT /v1/chat/completions "$body" > /dev/null
check "an owner-configured gateway still forwards with 200" "200" "$(status)"
check "an owner-configured gateway appends one line" "1" "$(line_count "$LEDGER_OWNER")"
# Ten fields without an owner + one `owner` field = eleven.
check "an owner line has exactly one more field" "11" "$(field "$LEDGER_OWNER" 0 'keys | length')"
check "the line carries the configured owner" '"alice"' "$(field "$LEDGER_OWNER" 0 .owner)"
check "the owner is the third field, after model" "true" \
  "$(field "$LEDGER_OWNER" 0 'keys_unsorted == ["ts","model","owner","input_tokens","output_tokens","cached_tokens","cost_usd","status","duration_ms","prev","hash"]')"
# A failure is attributed too: the owner is about who caused the call, not whether it worked.
start_gateway $GW_OWNER_FAIL_PORT "http://127.0.0.1:1/v1" "$TMP/owner-fail.jsonl" \
  LIMES_LEDGER_OWNER=alice
request POST $GW_OWNER_FAIL_PORT /v1/chat/completions "$body" > /dev/null
check "an owner-attributed failure appends one line" "1" "$(line_count "$TMP/owner-fail.jsonl")"
check "a failure line carries the owner too" '"alice"' \
  "$(field "$TMP/owner-fail.jsonl" 0 .owner)"
# The failure line carries the extra `error` field the success line does not, so it is
# twelve fields with an owner (eleven without the owner).
check "a failure owner line has twelve fields" "12" \
  "$(field "$TMP/owner-fail.jsonl" 0 'keys | length')"

# ---- a discovery or a health check spends nothing, so it is not ledgered -------------
LEDGER_QUIET=$TMP/quiet.jsonl
start_gateway $GW_QUIET_PORT "http://127.0.0.1:$MOCK_PORT/v1" "$LEDGER_QUIET"
models=$(request GET $GW_QUIET_PORT /v1/models)
check "GET /v1/models is still forwarded" "200" "$(status)"
case $models in
  *mock-model*) ok "the models answer reaches the caller" ;;
  *) bad "models were not forwarded: $models" ;;
esac
request GET $GW_QUIET_PORT /health > /dev/null
check "GET /health is still answered" "200" "$(status)"
check "a models call and a health check append no ledger line" "0" "$(line_count "$LEDGER_QUIET")"
if [ -e "$LEDGER_QUIET" ]; then bad "the gateway created the ledger for non-model calls"; else
  ok "no ledger file is created by non-model calls"
fi

# ---- a failed call is recorded with its status and error, and zero tokens -------------
cat > "$TMP/replies-fail.jsonl" <<'MOCK'
@status=429
MOCK
start_mock $MOCK_FAIL_PORT "$TMP/replies-fail.jsonl"
LEDGER_FAIL=$TMP/fail.jsonl
start_gateway $GW_FAIL_PORT "http://127.0.0.1:$MOCK_FAIL_PORT/v1" "$LEDGER_FAIL"
request POST $GW_FAIL_PORT /v1/chat/completions "$body" > /dev/null
check "the provider's 429 is passed through unchanged" "429" "$(status)"
check "a failed call still appends one line" "1" "$(line_count "$LEDGER_FAIL")"
check "the failure line keeps the provider's status" "429" "$(field "$LEDGER_FAIL" 0 .status)"
check "a failure records no input tokens" "0" "$(field "$LEDGER_FAIL" 0 .input_tokens)"
check "a failure records no output tokens" "0" "$(field "$LEDGER_FAIL" 0 .output_tokens)"
check "a failure records no cached tokens" "0" "$(field "$LEDGER_FAIL" 0 .cached_tokens)"
check "a failure names the provider's error" '"scripted failure"' "$(field "$LEDGER_FAIL" 0 .error)"
check "a failure records no cost" "null" "$(field "$LEDGER_FAIL" 0 .cost_usd)"

# ---- a provider that never answers is a 502, ledgered with its own error -------------
LEDGER_DOWN=$TMP/down.jsonl
start_gateway $GW_DOWN_PORT "http://127.0.0.1:1/v1" "$LEDGER_DOWN"
request POST $GW_DOWN_PORT /v1/chat/completions "$body" > /dev/null
check "an unreachable provider is a 502" "502" "$(status)"
check "an unreachable provider still appends one line" "1" "$(line_count "$LEDGER_DOWN")"
check "the unreachable line records the 502 the caller saw" "502" "$(field "$LEDGER_DOWN" 0 .status)"
check "the unreachable line records no tokens" "0" "$(field "$LEDGER_DOWN" 0 .input_tokens)"
check "the unreachable line says why" '"upstream unreachable"' "$(field "$LEDGER_DOWN" 0 .error)"

# ---- the Anthropic shape is read too --------------------------------------------------
cat > "$TMP/replies-anthropic.jsonl" <<'MOCK'
{"action":"done","summary":"anthropic"}
MOCK
start_mock $MOCK_ANTHROPIC_PORT "$TMP/replies-anthropic.jsonl"
LEDGER_ANTHROPIC=$TMP/anthropic.jsonl
start_gateway $GW_ANTHROPIC_PORT "http://127.0.0.1:$MOCK_ANTHROPIC_PORT/v1" \
  "$LEDGER_ANTHROPIC" LIMES_API_STYLE=anthropic
anthropic_body='{"model":"claude-ledger","max_tokens":10,"messages":[{"role":"user","content":"ledger-anthropic"}]}'
request POST $GW_ANTHROPIC_PORT /v1/messages "$anthropic_body" > /dev/null
check "a /v1/messages call is forwarded with 200" "200" "$(status)"
check "the Anthropic shape appends one line" "1" "$(line_count "$LEDGER_ANTHROPIC")"
check "Anthropic input_tokens map to input_tokens" "120" "$(field "$LEDGER_ANTHROPIC" 0 .input_tokens)"
check "Anthropic output_tokens map to output_tokens" "30" "$(field "$LEDGER_ANTHROPIC" 0 .output_tokens)"
check "Anthropic cache_read_input_tokens map to cached_tokens" "7" \
  "$(field "$LEDGER_ANTHROPIC" 0 .cached_tokens)"
check "the Anthropic line names its model" '"claude-ledger"' "$(field "$LEDGER_ANTHROPIC" 0 .model)"

# ---- a cost the provider reports is recorded as a number ------------------------------
# mock_llm.py does not price anything, so this upstream sends the OpenAI usage shape with a
# cost, which is what an OpenAI-compatible router that prices calls answers with.
python3 - "$PRICED_PORT" <<'PY' > "$TMP/priced.log" 2>&1 &
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
port = int(sys.argv[1])

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def read_body(self):
        if self.headers.get("transfer-encoding", "").lower() == "chunked":
            while True:
                line = self.rfile.readline().strip()
                if not line:
                    continue
                size = int(line.split(b";")[0], 16)
                if size == 0:
                    self.rfile.readline()
                    return
                self.rfile.read(size)
                self.rfile.read(2)
        self.rfile.read(int(self.headers.get("content-length") or 0))

    def do_POST(self):
        self.read_body()
        data = json.dumps({
            "id": "chatcmpl-priced",
            "model": "priced-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                         "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "prompt_tokens_details": {"cached_tokens": 2},
                "cost": 0.00042,
            },
        }).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

server = HTTPServer(("127.0.0.1", port), Handler)
while True:
    server.handle_request()
PY
track $!
wait_port $PRICED_PORT
LEDGER_PRICED=$TMP/priced.jsonl
start_gateway $GW_PRICED_PORT "http://127.0.0.1:$PRICED_PORT/v1" "$LEDGER_PRICED"
request POST $GW_PRICED_PORT /v1/chat/completions "$body" > /dev/null
check "the priced upstream answers 200" "200" "$(status)"
check "a priced call appends one line" "1" "$(line_count "$LEDGER_PRICED")"
check "the response's model is preferred over the request's" '"priced-model"' \
  "$(field "$LEDGER_PRICED" 0 .model)"
check "a reported cost is recorded as a number" "0.00042" "$(field "$LEDGER_PRICED" 0 .cost_usd)"

# ---- LIMES_AUDIT_FILE="" turns the ledger off, and the call still goes through --------
cat > "$TMP/replies-off.jsonl" <<'MOCK'
{"action":"done","summary":"off"}
MOCK
start_mock $MOCK_OFF_PORT "$TMP/replies-off.jsonl"
LEDGER_OFF=$TMP/off.jsonl
start_gateway $GW_OFF_PORT "http://127.0.0.1:$MOCK_OFF_PORT/v1" ""
request POST $GW_OFF_PORT /v1/chat/completions "$body" > /dev/null
check "with the ledger off the call still answers 200" "200" "$(status)"
if [ -e "$LEDGER_OFF" ]; then bad "the ledger was written while disabled"; else
  ok "no ledger file is written while disabled"
fi

# ---- a ledger that cannot be written never breaks the call ----------------------------
# The parent directory does not exist, so every append fails. That must be a stderr line
# and nothing else: the caller still gets the provider's own answer.
cat > "$TMP/replies-broken.jsonl" <<'MOCK'
{"action":"done","summary":"broken"}
MOCK
start_mock $MOCK_BROKEN_PORT "$TMP/replies-broken.jsonl"
start_gateway $GW_BROKEN_PORT "http://127.0.0.1:$MOCK_BROKEN_PORT/v1" \
  "$TMP/no-such-dir/usage.jsonl"
request POST $GW_BROKEN_PORT /v1/chat/completions "$body" > /dev/null
check "an unwritable ledger path still answers 200" "200" "$(status)"
case "$(cat "$TMP/gw.$GW_BROKEN_PORT.err" 2>/dev/null)" in
  *'could not append to the usage ledger'*) ok "the append failure is reported on stderr" ;;
  *) bad "the append failure was not reported: $(cat "$TMP/gw.$GW_BROKEN_PORT.err" 2>/dev/null)" ;;
esac
if [ -e "$TMP/no-such-dir" ]; then bad "the gateway created a directory for the ledger"; else
  ok "the gateway invents no directory for the ledger"
fi

# ---- strict mode: a call that cannot be recorded is refused ---------------------------
# The default keeps serving (a full disk is not a reason to stop a session), but a deployment
# whose record is the point can ask for the opposite: no silent unrecorded spend. The money
# has already gone either way; strict mode stops the *next* call from being invisible.
cat > "$TMP/replies-strict.jsonl" <<'MOCK'
{"action":"done","summary":"strict"}
MOCK
start_mock $MOCK_STRICT_PORT "$TMP/replies-strict.jsonl"
start_gateway $GW_STRICT_PORT "http://127.0.0.1:$MOCK_STRICT_PORT/v1" \
  "$TMP/no-such-dir-strict/usage.jsonl" LIMES_AUDIT_STRICT=1
request POST $GW_STRICT_PORT /v1/chat/completions "$body" > "$TMP/strict-body"
check "with LIMES_AUDIT_STRICT=1 an unrecordable call is refused (500)" "500" "$(status)"
case "$(cat "$TMP/strict-body" 2>/dev/null)" in
  *'LIMES_AUDIT_STRICT=1'*) ok "the refusal says which setting refused it" ;;
  *) bad "the refusal does not name the setting: $(cat "$TMP/strict-body" 2>/dev/null)" ;;
esac
case "$(cat "$TMP/gw.$GW_STRICT_PORT.err" 2>/dev/null)" in
  *'could not append to the usage ledger'*) ok "strict mode still says why on stderr" ;;
  *) bad "strict mode did not report the append failure" ;;
esac

# ---- concurrent calls: one whole line each, never interleaved -------------------------
: > "$TMP/replies-many.jsonl"
i=0
while [ $i -lt 10 ]; do
  echo '{"action":"done","summary":"many"}' >> "$TMP/replies-many.jsonl"
  i=$((i + 1))
done
start_mock $MOCK_MANY_PORT "$TMP/replies-many.jsonl"
LEDGER_MANY=$TMP/many.jsonl
start_gateway $GW_MANY_PORT "http://127.0.0.1:$MOCK_MANY_PORT/v1" "$LEDGER_MANY"
many_body='{"model":"mock-ledger","messages":[{"role":"user","content":"ledger-many"}]}'
pids=""
i=0
while [ $i -lt 10 ]; do
  curl -s -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' \
    --data-binary "$many_body" "http://127.0.0.1:$GW_MANY_PORT/v1/chat/completions" \
    > "$TMP/conc.$i" &
  pids="$pids $!"
  i=$((i + 1))
done
for pid in $pids; do wait "$pid" || true; done
bad_status=""
i=0
while [ $i -lt 10 ]; do
  code=$(cat "$TMP/conc.$i")
  [ "$code" = "200" ] || bad_status="$bad_status $code"
  i=$((i + 1))
done
check "all ten concurrent calls answer 200" "" "$bad_status"
check "ten concurrent calls append ten lines" "10" "$(line_count "$LEDGER_MANY")"
if jq -e . "$LEDGER_MANY" > /dev/null 2>&1; then
  ok "every ledger line is valid JSON"
else
  bad "an interleaved or truncated line is not valid JSON"
fi
check "ten whole JSON documents are in the file" "10" "$(jq -s 'length' "$LEDGER_MANY")"
check "every concurrent line carries the usage" "120" \
  "$(jq -r '[.[] | .input_tokens] | unique | join(",")' -s "$LEDGER_MANY")"
check "every concurrent line is one provider call" \
  "true" "$(jq -e 'all(.[]; (.model == "mock-ledger") and (.status == 200))' -s "$LEDGER_MANY")"

if [ "$fails" -eq 0 ]; then echo "all gateway ledger checks passed"; else
  echo "$fails gateway ledger check(s) failed"; exit 1
fi
