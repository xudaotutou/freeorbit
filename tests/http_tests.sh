#!/bin/sh
# The transport path, for real: the host talks HTTP to an OpenAI-compatible endpoint
# (a local one), decodes the reply, and charges the usage it reports. No key, no network.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
TMP=$(mktemp -d)
SERVER_PID=""
cleanup() {
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  remove_tmp "$TMP"
}
trap cleanup EXIT
fails=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

command -v python3 >/dev/null 2>&1 || { echo "python3 needed for the mock endpoint; skipping"; exit 0; }
[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }

start_server() { # port, replies file, [usage]
  python3 "$ROOT/tests/mock_llm.py" "$1" "$2" ${3:-} &
  SERVER_PID=$!
  i=0
  while [ $i -lt 200 ]; do
    if python3 - "$1" <<'PY' 2>/dev/null
import socket, sys
s = socket.socket()
s.settimeout(0.1)
s.connect(("127.0.0.1", int(sys.argv[1])))
s.close()
PY
    then return 0; fi
    i=$((i + 1)); sleep 0.15
  done
  echo "the mock endpoint did not start within 30s" >&2; exit 1
}

# The mock may already have exited on its own (it stops after its scripted replies), and
# `kill` on a dead pid returns non-zero — under `set -e` that would abort the suite.
stop_server() {
  if [ -n "$SERVER_PID" ]; then kill "$SERVER_PID" 2>/dev/null || true; fi
  SERVER_PID=""
}

# ---- a full turn over real HTTP -----------------------------------------------------
port=18471
cat > "$TMP/replies1.jsonl" <<'MOCK'
{"action":"exec","shell":"printf 'over http' > net.txt","timeout_s":5}
{"action":"done","summary":"finished over real HTTP"}
MOCK
work=$TMP/work && mkdir -p "$work"
start_server "$port" "$TMP/replies1.jsonl" "120,30,0"
(cd "$work" && LIMES_API_BASE="http://127.0.0.1:$port/v1" LIMES_API_KEY=test-key \
  LIMES_PRICE_IN=1.0 LIMES_PRICE_OUT=2.0 \
  LIMES_HOME="$work/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session s "work over http" > "$TMP/out1" 2> "$TMP/err1")
stop_server
check "the loop completes over real HTTP" "finished over real HTTP" "$(cat "$TMP/out1")"
check "the command the model asked for ran" "over http" "$(cat "$work/net.txt")"
# The guest must send the growing transcript: turn 2 carries the tool result from turn 1.
check "the guest made two model calls over HTTP" "2" "$(wc -l < "$TMP/replies1.jsonl.requests" | tr -d ' ')"
check "the second call carried the first turn's result" "yes" \
  "$([ "$(sed -n '2p' "$TMP/replies1.jsonl.requests" | cut -f1)" -gt "$(sed -n '1p' "$TMP/replies1.jsonl.requests" | cut -f1)" ] \
    && echo yes || echo no)"
check "the transcript the guest persisted has the tool turn" "4" "$(jq 'length' "$work/.limes/sessions/s/transcript.json")"

# ---- the spend is real: same run, a ceiling below the second turn's cost -------------
port=18472
cat > "$TMP/replies2.jsonl" <<'MOCK'
{"action":"exec","shell":"true","timeout_s":1}
{"action":"done","summary":"never reached"}
MOCK
work2=$TMP/work2 && mkdir -p "$work2"
start_server "$port" "$TMP/replies2.jsonl" "1000,200,0"
set +e
(cd "$work2" && LIMES_API_BASE="http://127.0.0.1:$port/v1" LIMES_API_KEY=test-key \
  LIMES_PRICE_IN=1.0 LIMES_PRICE_OUT=1.0 LIMES_MAX_COST=0.001 \
  LIMES_HOME="$work2/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session s "spend it" > /dev/null 2> "$TMP/err2")
rc=$?
set -e
stop_server
check "HTTP usage drives the budget stop" "1" "$rc"
check "the stop reports the metered spend" "yes" \
  "$(grep -q 'spend reached the budget (1200 micros)' "$TMP/err2" && echo yes || echo no)"

# ---- an HTTP error surfaces as a typed failure, not a hang --------------------------
port=18473
cat > "$TMP/replies3.jsonl" <<'MOCK'
@status=429 rate limited
MOCK
work3=$TMP/work3 && mkdir -p "$work3"
start_server "$port" "$TMP/replies3.jsonl"
set +e
(cd "$work3" && LIMES_API_BASE="http://127.0.0.1:$port/v1" LIMES_API_KEY=test-key \
  LIMES_HOME="$work3/.limes" LIMES_AGENT_COMPONENT="$AGENT" LIMES_LLM_RETRIES=0 \
  "$LIMES_BIN" run --session s "fail cleanly" > /dev/null 2> "$TMP/err3")
rc=$?
set -e
stop_server
check "an HTTP error fails the run" "1" "$rc"
check "the HTTP status is reported" "yes" "$(grep -q 'HTTP 429' "$TMP/err3" && echo yes || echo no)"

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all http checks passed"; else echo "$fails http check(s) failed"; exit 1; fi
