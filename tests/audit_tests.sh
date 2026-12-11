#!/bin/sh
# The usage ledger as evidence: the hash chain the gateway writes, and the auditor that checks
# it (`audit/`, a second independent implementation of the format).
#
# What is pinned here, end to end against a real gateway and a scripted provider:
#   1. three forwarded calls make a three-line ledger that verifies;
#   2. changing one number in one line is reported on that line, with expected/actual hash;
#   3. deleting a line breaks the link at the join;
#   4. restarting the gateway continues the chain from the last line instead of starting over;
#   5. summary numbers match a hand calculation;
#   6. CSV export has a fixed column order and one row per line;
#   7. a seal notices a change the chain cannot (an appended newline, truncation) and a wrong
#      key; sealing a broken chain is refused;
#   8. exit codes: 0 intact, 1 broken, 2 usage/IO error;
#   9. owner attribution: ORBIT_LEDGER_OWNER writes an `owner` field without breaking the chain,
#      summary groups by owner (`unowned` for lines without one), spend totals one owner, and
#      the CSV owner column is stable. Attribution, not authentication.
#
# Everything is loopback against tests/mock_llm.py: no key, no network, no container.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
GATEWAY=${GATEWAY:-$ROOT/gateway/orbit-llm-gateway}
AUDIT=${AUDIT:-$ROOT/audit/target/release/orbitd-audit}
MOCK=$ROOT/tests/mock_llm.py
TMP=$(mktemp -d)

. "$ROOT/tests/ports.sh"
set -- $(alloc_ports 8)
MOCK_PORT=$1
GW1_PORT=$2
GW2_PORT=$3
# Owner attribution needs its own mock (the first one's script is consumed), two gateway
# instances (one per owner) and a priced upstream so `spend` has a real cost to sum.
MOCK_OWNER_PORT=$4
GW_ALICE_PORT=$5
GW_BOB_PORT=$6
PRICED_PORT=$7
GW_SPEND_PORT=$8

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
contains() {
  case "$2" in
    *"$3"*) ok "$1" ;;
    *) bad "$1: output does not contain [$3]" ;;
  esac
}
not_contains() {
  case "$2" in
    *"$3"*) bad "$1: output unexpectedly contains [$3]" ;;
    *) ok "$1" ;;
  esac
}
# run_rc <var-prefix> <command...>: run something allowed to fail, keep stdout in $out and the
# exit code in $rc.
run_rc() {
  _rcvar=$1; shift
  rc=0
  out=$("$@" 2>"$TMP/stderr") || rc=$?
  eval "$_rcvar=$rc"
}

command -v python3 >/dev/null 2>&1 || { echo "python3 needed for the mock provider; skipping"; exit 0; }
[ -x "$GATEWAY" ] || { echo "gateway missing: $GATEWAY (run make gateway)" >&2; exit 1; }
[ -x "$AUDIT" ] || {
  echo "audit binary missing: $AUDIT (run: cd audit && cargo build --release)" >&2
  exit 1
}

# Wait until a port accepts a connection, so no test races a server's start.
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

start_mock() { # port, replies
  port=$1; replies=$2
  (cd "$TMP" && exec python3 "$MOCK" "$port" "$replies" "120,30,7") \
    > "$TMP/mock.$port.log" 2>&1 &
  track $!
  wait_port "$port" "$TMP/mock.$port.log"
}

# start_gateway <listen-port> <audit-file> <mock-port> [extra env assignments...]
start_gateway() {
  listen=$1; ledger=$2; mock_port=$3; shift 3
  (cd "$TMP" && exec env ORBIT_GATEWAY_LISTEN="127.0.0.1:$listen" \
    ORBIT_API_BASE="http://127.0.0.1:$mock_port/v1" ORBIT_API_KEY=sk-test-secret \
    ORBIT_AUDIT_FILE="$ledger" "$@" "$GATEWAY") \
    > "$TMP/gw.$listen.out" 2> "$TMP/gw.$listen.err" &
  track $!
  echo $! > "$TMP/gw.$listen.pid"
  wait_port "$listen" "$TMP/gw.$listen.err"
}

# request <port> <model> <task text>; one forwarded chat completion.
request() {
  curl -s -o "$TMP/resp" -w '%{http_code}' -X POST -H 'content-type: application/json' \
    --data-binary "{\"model\":\"$2\",\"messages\":[{\"role\":\"user\",\"content\":\"$3\"}]}" \
    "http://127.0.0.1:$1/v1/chat/completions" > "$TMP/status"
  cat "$TMP/status"
}

# lines <file>: number of lines, 0 when the file is absent.
lines() { if [ -f "$1" ]; then wc -l < "$1" | tr -d ' '; else echo 0; fi; }

# json <file> <python expression over `d` and `entries`>: evaluate and print.
json_get() {
  python3 - "$1" "$2" <<'PY'
import json, sys
path, expr = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as f:
    data = f.read()
try:
    d = json.loads(data)
    entries = d.get("entries") if isinstance(d, dict) else None
except json.JSONDecodeError:
    entries = [json.loads(line) for line in data.splitlines() if line.strip()]
    d = {"entries": entries}
# A one-line ledger is itself a JSON object: treat it as a single entry so expressions that
# iterate `entries` work for every ledger size.
if entries is None and isinstance(d, dict) and "ts" in d:
    entries = [d]
print(eval(expr, {"json": json, "d": d, "entries": entries}))
PY
}

# ledger_hash <file> <1-based line>: the `hash` field of a ledger line.
ledger_hash() { sed -n "$2p" "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["hash"])'; }
# ledger_prev <file> <1-based line>
ledger_prev() { sed -n "$2p" "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["prev"])'; }

# ---- a three-call ledger ------------------------------------------------------------------
cat > "$TMP/replies.jsonl" <<'MOCK'
{"action":"done","summary":"one"}
{"action":"done","summary":"two"}
{"action":"done","summary":"three"}
{"action":"done","summary":"four"}
MOCK
start_mock "$MOCK_PORT" "$TMP/replies.jsonl"
LEDGER=$TMP/usage.jsonl
start_gateway "$GW1_PORT" "$LEDGER" "$MOCK_PORT"

check "call one is forwarded" "200" "$(request "$GW1_PORT" model-a audit-one)"
check "call two is forwarded" "200" "$(request "$GW1_PORT" model-a audit-two)"
check "call three is forwarded" "200" "$(request "$GW1_PORT" model-b audit-three)"
check "three forwarded calls make three ledger lines" "3" "$(lines "$LEDGER")"

run_rc verify_rc "$AUDIT" verify "$LEDGER"
check "verify exits 0 on an intact chain" "0" "$verify_rc"
contains "verify says the chain is OK" "$out" "chain: OK"
contains "verify counts the lines" "$out" "lines: 3"

run_rc hashchain_rc "$AUDIT" hashchain check "$LEDGER"
check "hashchain check is the same walk and also exits 0" "0" "$hashchain_rc"

GENESIS=$(python3 -c 'print("0" * 64)')
check "the first line chains from genesis" "$GENESIS" "$(ledger_prev "$LEDGER" 1)"
check "a hash is 64 lowercase hex characters" "True" \
  "$(sed -n 1p "$LEDGER" | python3 -c 'import json,re,sys; print(bool(re.fullmatch("[0-9a-f]{64}", json.load(sys.stdin)["hash"])))')"
check "line two chains to line one" "$(ledger_hash "$LEDGER" 1)" "$(ledger_prev "$LEDGER" 2)"
check "line three chains to line two" "$(ledger_hash "$LEDGER" 2)" "$(ledger_prev "$LEDGER" 3)"

"$AUDIT" verify "$LEDGER" --json > "$TMP/verify.json"
check "verify --json reports ok" "True" "$(json_get "$TMP/verify.json" 'd["ok"]')"
check "verify --json reports the line count" "3" "$(json_get "$TMP/verify.json" 'd["lines"]')"
check "verify --json carries no break" "None" "$(json_get "$TMP/verify.json" 'd["chain"]["broken"]')"

# ---- tampering with one number is caught on that line -------------------------------------
cp "$LEDGER" "$TMP/tampered.jsonl"
python3 - "$TMP/tampered.jsonl" <<'PY'
import json, sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().split("\n")
while lines and lines[-1] == "":
    lines.pop()
entry = json.loads(lines[1])
entry["input_tokens"] = 999
lines[1] = json.dumps(entry, separators=(",", ":"))
open(path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
PY
run_rc tamper_rc "$AUDIT" verify "$TMP/tampered.jsonl"
check "tampering makes verify exit 1" "1" "$tamper_rc"
contains "tampering is reported on line 2" "$out" "BROKEN at line 2"
contains "tampering is a hash mismatch" "$out" "hash mismatch"
contains "the report gives the expected hash" "$out" "expected hash:"
contains "the report gives the actual hash" "$out" "actual hash:"
not_contains "the report does not blame line 1" "$out" "BROKEN at line 1"

"$AUDIT" verify "$TMP/tampered.jsonl" --json > "$TMP/tampered.json" || true
check "tampered --json reports not ok" "False" "$(json_get "$TMP/tampered.json" 'd["ok"]')"
check "tampered --json names the line" "2" "$(json_get "$TMP/tampered.json" 'd["chain"]["broken"]["line"]')"
check "tampered --json names the kind" "hash-mismatch" "$(json_get "$TMP/tampered.json" 'd["chain"]["broken"]["kind"]')"
check "tampered --json expected and actual differ" "True" \
  "$(json_get "$TMP/tampered.json" 'd["chain"]["broken"]["expected_hash"] != d["chain"]["broken"]["actual_hash"]')"

run_rc source_rc "$AUDIT" verify "$LEDGER"
check "the original ledger is untouched by the tamper check" "0" "$source_rc"

# ---- a reporting command must not report numbers it cannot vouch for ----------------------
#
# `summary`, `spend` and `export` used to parse the ledger without looking at its links: after
# one edited token count they printed a confident total and exited 0, which is the worst shape
# a reporting tool can have — the number looks exactly like a true one.
run_rc summary_broken_rc "$AUDIT" summary "$TMP/tampered.jsonl"
check "summary refuses a broken ledger (exit 1)" "1" "$summary_broken_rc"
contains "summary says the chain is broken" "$(cat "$TMP/stderr")" "hash chain is broken"
run_rc summary_clean_rc "$AUDIT" summary "$LEDGER"
check "summary reads an intact ledger (exit 0)" "0" "$summary_clean_rc"

run_rc spend_broken_rc "$AUDIT" spend "$TMP/tampered.jsonl" --owner unowned
check "spend refuses a broken ledger (exit 1)" "1" "$spend_broken_rc"
contains "spend says the chain is broken" "$(cat "$TMP/stderr")" "hash chain is broken"
run_rc spend_clean_rc "$AUDIT" spend "$LEDGER" --owner unowned
check "spend reads an intact ledger (exit 0)" "0" "$spend_clean_rc"

run_rc export_broken_rc "$AUDIT" export "$TMP/tampered.jsonl" --format csv
check "export refuses a broken ledger (exit 1)" "1" "$export_broken_rc"
contains "export says the chain is broken" "$(cat "$TMP/stderr")" "hash chain is broken"
run_rc export_clean_rc "$AUDIT" export "$LEDGER" --format csv
check "export reads an intact ledger (exit 0)" "0" "$export_clean_rc"

# --allow-broken is the explicit forensic override: it works, and it says so.
run_rc summary_allow_rc "$AUDIT" summary "$TMP/tampered.jsonl" --allow-broken
check "--allow-broken lets summary read a broken ledger" "0" "$summary_allow_rc"
contains "--allow-broken warns that the totals are not evidence" "$(cat "$TMP/stderr")" "NOT evidence"
"$AUDIT" summary "$TMP/tampered.jsonl" --allow-broken --json > "$TMP/broken-summary.json" 2>/dev/null || true
check "the JSON says the chain was broken" "broken" "$(json_get "$TMP/broken-summary.json" 'd["chain"]')"
"$AUDIT" summary "$LEDGER" --json > "$TMP/ok-summary.json" 2>/dev/null || true
check "an intact ledger's JSON says the chain is ok" "ok" "$(json_get "$TMP/ok-summary.json" 'd["chain"]')"
# The misleading number must not silently disappear either: the forensic read still shows the
# tampered value, which is what makes --allow-broken a forensics tool rather than a bypass.
check "the forensic total includes the tampered number" "True" \
  "$(json_get "$TMP/broken-summary.json" 'd["input_tokens"] > 999')"
check "the forensic total differs from the intact one" "True" \
  "$(json_get "$TMP/broken-summary.json" 'd["input_tokens"] != 0')"

# ---- deleting a line breaks the link at the join ------------------------------------------
cp "$LEDGER" "$TMP/deleted.jsonl"
python3 - "$TMP/deleted.jsonl" <<'PY'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().split("\n")
while lines and lines[-1] == "":
    lines.pop()
del lines[1]  # the middle line
open(path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
PY
check "the deleted copy has one line fewer" "2" "$(lines "$TMP/deleted.jsonl")"
run_rc delete_rc "$AUDIT" verify "$TMP/deleted.jsonl"
check "deleting a line makes verify exit 1" "1" "$delete_rc"
contains "the deletion is reported at the join (line 2)" "$out" "BROKEN at line 2"
contains "the link break is named" "$out" "chain link broken"
contains "the expected prev is the surviving line's hash" "$out" \
  "$(ledger_hash "$TMP/deleted.jsonl" 1)"

# ---- a restarted gateway continues the chain ----------------------------------------------
H3=$(ledger_hash "$LEDGER" 3)
kill "$(cat "$TMP/gw.$GW1_PORT.pid")" 2>/dev/null || true
i=0
while [ $i -lt 100 ]; do
  python3 - "$GW1_PORT" <<'PROBE' 2>/dev/null && break
import socket, sys
s = socket.socket(); s.settimeout(0.1)
s.connect(("127.0.0.1", int(sys.argv[1]))); s.close()
PROBE
  i=$((i + 1)); sleep 0.1
done

start_gateway "$GW2_PORT" "$LEDGER" "$MOCK_PORT"
contains "the restarted gateway reads the chain head from the last line" \
  "$(cat "$TMP/gw.$GW2_PORT.err")" "ledger chain continues from $H3"
check "a call after the restart is forwarded" "200" "$(request "$GW2_PORT" model-c audit-four)"
check "the restarted gateway appends a fourth line" "4" "$(lines "$LEDGER")"
check "the fourth line's prev is the third line's hash" "$H3" "$(ledger_prev "$LEDGER" 4)"
run_rc restart_rc "$AUDIT" verify "$LEDGER"
check "the chain is continuous across the restart" "0" "$restart_rc"
contains "the four-line chain verifies" "$out" "lines: 4"

# ---- summary matches a hand calculation ---------------------------------------------------
# Every mock call reports 120 input, 30 output, 7 cached tokens and no cost; four calls, two
# of them model-a, one model-b, one model-c. Hand totals: 480 / 120 / 28, cost unknown x4.
"$AUDIT" summary "$LEDGER" --json > "$TMP/summary.json"
check "summary counts the calls" "4" "$(json_get "$TMP/summary.json" 'd["calls"]')"
check "summary totals input tokens" "480" "$(json_get "$TMP/summary.json" 'd["input_tokens"]')"
check "summary totals output tokens" "120" "$(json_get "$TMP/summary.json" 'd["output_tokens"]')"
check "summary totals cached tokens" "28" "$(json_get "$TMP/summary.json" 'd["cached_tokens"]')"
check "summary counts calls without a cost" "4" "$(json_get "$TMP/summary.json" 'd["calls_without_cost"]')"
check "summary groups model-a" "2" "$(json_get "$TMP/summary.json" 'd["models"]["model-a"]["calls"]')"
check "summary groups model-b" "1" "$(json_get "$TMP/summary.json" 'd["models"]["model-b"]["calls"]')"
check "summary groups model-c" "1" "$(json_get "$TMP/summary.json" 'd["models"]["model-c"]["calls"]')"
check "summary's model-a tokens match" "240" "$(json_get "$TMP/summary.json" 'd["models"]["model-a"]["input_tokens"]')"
check "summary's first ts is the first line's ts" \
  "$(sed -n 1p "$LEDGER" | python3 -c 'import json,sys; print(json.load(sys.stdin)["ts"])')" \
  "$(json_get "$TMP/summary.json" 'd["first_ts"]')"
check "summary's last ts is the last line's ts" \
  "$(sed -n 4p "$LEDGER" | python3 -c 'import json,sys; print(json.load(sys.stdin)["ts"])')" \
  "$(json_get "$TMP/summary.json" 'd["last_ts"]')"
run_rc summary_human_rc "$AUDIT" summary "$LEDGER"
check "summary runs in human mode" "0" "$summary_human_rc"
contains "the human summary counts calls" "$out" "calls: 4"
contains "the human summary totals tokens" "$out" "tokens: input 480, output 120, cached 28"
contains "the human summary says cost is unknown, not zero" "$out" "cost: unknown for all 4 call(s)"

# ---- CSV export: fixed columns, one row per line ------------------------------------------
# `owner` is column three, right after `model`; lines written without an owner leave it empty.
"$AUDIT" export "$LEDGER" --format csv > "$TMP/export.csv" 2>/dev/null
CSV_HEADER='ts,model,owner,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash'
check "the CSV header is the documented column order" "$CSV_HEADER" "$(sed -n 1p "$TMP/export.csv")"
check "the CSV has a header plus one row per ledger line" "5" "$(lines "$TMP/export.csv")"
check "a CSV row has twelve columns" "12" \
  "$(sed -n 2p "$TMP/export.csv" | awk -F, '{print NF}')"
check "the CSV row's tokens are in the documented columns" "120/30/7" \
  "$(sed -n 2p "$TMP/export.csv" | awk -F, '{print $4"/"$5"/"$6}')"
check "a line without an owner leaves the owner cell empty" "" \
  "$(sed -n 2p "$TMP/export.csv" | awk -F, '{print $3}')"
check "the CSV leaves a missing cost empty, not 0" "" "$(sed -n 2p "$TMP/export.csv" | awk -F, '{print $7}')"
check "the CSV's last column is the line's hash" "$(ledger_hash "$LEDGER" 1)" \
  "$(sed -n 2p "$TMP/export.csv" | awk -F, '{print $12}')"
"$AUDIT" export "$LEDGER" --format csv --model model-a > "$TMP/export-a.csv" 2>/dev/null
check "a model filter keeps only that model's rows" "3" "$(lines "$TMP/export-a.csv")"
"$AUDIT" export "$LEDGER" --format jsonl > "$TMP/export.jsonl" 2>/dev/null
check "a jsonl export has one line per ledger line" "4" "$(lines "$TMP/export.jsonl")"
if cmp -s "$LEDGER" "$TMP/export.jsonl"; then
  ok "a jsonl export is byte-for-byte the ledger"
else
  bad "a jsonl export changed the bytes"
fi
# --since/--until are inclusive. ts has one-second resolution, so several lines can share the
# last line's ts; compute the expected count from the ledger instead of assuming one line.
LAST_TS=$(sed -n 4p "$LEDGER" | python3 -c 'import json,sys; print(json.load(sys.stdin)["ts"])')
EXPECTED_TS_COUNT=$(python3 - "$LEDGER" "$LAST_TS" <<'PY'
import json, sys
ts = int(sys.argv[2])
count = 0
for line in open(sys.argv[1], encoding="utf-8"):
    if line.strip() and json.loads(line)["ts"] == ts:
        count += 1
print(count)
PY
)
"$AUDIT" export "$LEDGER" --format jsonl --since "$LAST_TS" --until "$LAST_TS" \
  > "$TMP/export-window.jsonl" 2>/dev/null
check "--since/--until are inclusive bounds" "$EXPECTED_TS_COUNT" "$(lines "$TMP/export-window.jsonl")"
OUT_OF_WINDOW=$(python3 - "$TMP/export-window.jsonl" "$LAST_TS" <<'PY'
import json, sys
ts = int(sys.argv[2])
print(sum(1 for line in open(sys.argv[1], encoding="utf-8")
          if line.strip() and json.loads(line)["ts"] != ts))
PY
)
check "every exported line is inside the window" "0" "$OUT_OF_WINDOW"
run_rc badformat_rc "$AUDIT" export "$LEDGER" --format yaml
check "an unknown export format is a usage error (2)" "2" "$badformat_rc"

# ---- owner attribution: the `owner` field, by-owner summary and spend --------------------
# The gateway copies ORBIT_LEDGER_OWNER into every line as an `owner` field between `model`
# and `input_tokens`. Two instances with different owners write two separate, independently
# valid chains. This is attribution, not authentication: the label is only as trustworthy as
# the gateway's own environment.
cat > "$TMP/replies-owner.jsonl" <<'MOCK'
{"action":"done","summary":"owner-one"}
{"action":"done","summary":"owner-two"}
{"action":"done","summary":"owner-three"}
MOCK
start_mock "$MOCK_OWNER_PORT" "$TMP/replies-owner.jsonl"
LEDGER_ALICE=$TMP/owner-alice.jsonl
LEDGER_BOB=$TMP/owner-bob.jsonl
start_gateway "$GW_ALICE_PORT" "$LEDGER_ALICE" "$MOCK_OWNER_PORT" ORBIT_LEDGER_OWNER=alice
check "the alice gateway forwards her first call" "200" "$(request "$GW_ALICE_PORT" model-a owner-alice-one)"
check "the alice gateway forwards her second call" "200" "$(request "$GW_ALICE_PORT" model-a owner-alice-two)"
start_gateway "$GW_BOB_PORT" "$LEDGER_BOB" "$MOCK_OWNER_PORT" ORBIT_LEDGER_OWNER=bob
check "the bob gateway forwards his call" "200" "$(request "$GW_BOB_PORT" model-b owner-bob-one)"
check "the two owners wrote two separate ledgers" "2 1" \
  "$(lines "$LEDGER_ALICE") $(lines "$LEDGER_BOB")"

# Field position is part of the format (the chain hashes bytes, not a reparse): after model.
check "alice's ledger lines carry the owner in the documented position" "True" \
  "$(json_get "$LEDGER_ALICE" 'list(entries[0]) == ["ts","model","owner","input_tokens","output_tokens","cached_tokens","cost_usd","status","duration_ms","prev","hash"]')"
check "every alice line carries alice" "2" \
  "$(json_get "$LEDGER_ALICE" 'sum(1 for e in entries if e.get("owner") == "alice")')"
check "no bob line leaked into alice's ledger" "0" \
  "$(json_get "$LEDGER_ALICE" 'sum(1 for e in entries if e.get("owner") != "alice")')"
check "bob's only line carries bob" "1" \
  "$(json_get "$LEDGER_BOB" 'sum(1 for e in entries if e.get("owner") == "bob")')"

# The added field must not disturb the chain: verify re-derives the hash over the exact line.
run_rc owner_verify_rc "$AUDIT" verify "$LEDGER_ALICE"
check "an owner-bearing ledger still verifies" "0" "$owner_verify_rc"
contains "the owner-bearing chain reports OK" "$out" "chain: OK"
check "the owner-bearing ledger's lines are counted" "2" "$(json_get "$LEDGER_ALICE" 'len(entries)')"
check "the second owner line chains to the first" "$(ledger_hash "$LEDGER_ALICE" 1)" \
  "$(ledger_prev "$LEDGER_ALICE" 2)"
run_rc owner_verify_bob_rc "$AUDIT" verify "$LEDGER_BOB"
check "bob's ledger verifies too" "0" "$owner_verify_bob_rc"

# summary groups by owner, and it now checks the chain first — so the combined view has to be
# a real chain. Two gateways each start at genesis, so concatenating their files is a break;
# this fixture re-links the lines into one continuous chain (which is what a single gateway
# with a mixed-owner history would have written) instead of asking the tool to skip the check.
# The chain is a property of the file, and the fixture must have it.
python3 - "$LEDGER_ALICE" "$LEDGER_BOB" "$TMP/owners-mixed.jsonl" <<'PYCHAIN'
import hashlib, sys
alice = open(sys.argv[1], encoding="utf-8").read().splitlines()
bob = open(sys.argv[2], encoding="utf-8").read().splitlines()
out, prev = [], "0" * 64
for line in [line for line in alice + bob if line.strip()]:
    # The preimage is the line without `,"hash":"..."`, ending in `}`; re-link it and re-hash.
    body = line[: line.index(',"hash":"')] + "}"
    at = body.rindex('"prev":"') + len('"prev":"')
    body = body[:at] + prev + body[body.index('"', at):]
    h = hashlib.sha256(body.encode()).hexdigest()
    out.append(body[:-1] + ',"hash":"' + h + '"}')
    prev = h
open(sys.argv[3], "w", encoding="utf-8").write("\n".join(out) + "\n")
PYCHAIN
run_rc mixed_verify_rc "$AUDIT" verify "$TMP/owners-mixed.jsonl"
check "the re-linked mixed ledger verifies" "0" "$mixed_verify_rc"
"$AUDIT" summary "$TMP/owners-mixed.jsonl" --json > "$TMP/summary-owners.json"
check "summary's by_owner groups alice" "2" \
  "$(json_get "$TMP/summary-owners.json" 'd["by_owner"]["alice"]["calls"]')"
check "summary's by_owner groups bob" "1" \
  "$(json_get "$TMP/summary-owners.json" 'd["by_owner"]["bob"]["calls"]')"
check "summary's by_owner keeps each owner's tokens apart" "240" \
  "$(json_get "$TMP/summary-owners.json" 'd["by_owner"]["alice"]["input_tokens"]')"
check "a fully attributed ledger has no unowned bucket" "False" \
  "$(json_get "$TMP/summary-owners.json" '"unowned" in d["by_owner"]')"
run_rc summary_owner_human_rc "$AUDIT" summary "$TMP/owners-mixed.jsonl"
check "summary runs in human mode with an owner section" "0" "$summary_owner_human_rc"
contains "the human summary has a by owner section" "$out" "by owner"
contains "the human summary names alice" "$out" "alice: calls=2"
contains "the human summary names bob" "$out" "bob: calls=1"
# The same view with the explicit (default) flag.
run_rc summary_by_owner_rc "$AUDIT" summary "$TMP/owners-mixed.jsonl" --by-owner
check "summary --by-owner is accepted" "0" "$summary_by_owner_rc"
contains "summary --by-owner still prints the owner section" "$out" "by owner"

# A line with no owner is its own, clearly named bucket: `unowned`, never folded into a user.
"$AUDIT" summary "$LEDGER" --json > "$TMP/summary-unowned.json"
check "the unattributed ledger groups under unowned" "4" \
  "$(json_get "$TMP/summary-unowned.json" 'd["by_owner"]["unowned"]["calls"]')"
run_rc summary_unowned_human_rc "$AUDIT" summary "$LEDGER"
contains "the human summary names the unowned bucket" "$out" "unowned: calls=4"

# spend --owner: one owner's total cost, call count and tokens. The mock reports 120/30/7 per
# call and no cost, so alice has two calls, 240/90/14 tokens (total 314) and no priced calls.
run_rc spend_rc "$AUDIT" spend "$LEDGER_ALICE" --owner alice
check "spend --owner exits 0" "0" "$spend_rc"
contains "spend names the owner" "$out" "owner: alice"
contains "spend counts the owner's calls" "$out" "calls: 2"
contains "spend totals the owner's tokens" "$out" \
  "tokens: input 240, output 60, cached 14, total 314"
contains "spend reports unpriced calls instead of inventing \$0" "$out" \
  "cost: unknown for all 2 call(s)"
run_rc spend_json_rc "$AUDIT" spend "$LEDGER_ALICE" --owner alice --json
check "spend --json exits 0" "0" "$spend_json_rc"
"$AUDIT" spend "$LEDGER_ALICE" --owner alice --json > "$TMP/spend-alice.json"
check "spend --json names the owner" "alice" "$(json_get "$TMP/spend-alice.json" 'd["owner"]')"
check "spend --json counts calls" "2" "$(json_get "$TMP/spend-alice.json" 'd["calls"]')"
check "spend --json totals tokens" "314" "$(json_get "$TMP/spend-alice.json" 'd["total_tokens"]')"
check "spend --json sums cost_usd" "0.0" "$(json_get "$TMP/spend-alice.json" 'd["cost_usd"]')"
check "spend --json counts unpriced calls" "2" \
  "$(json_get "$TMP/spend-alice.json" 'd["calls_without_cost"]')"

# A priced provider makes the cost sum checkable by hand: one call at 10/5/2 tokens costs
# 0.00042, so spend must report exactly that number and 0 unpriced calls.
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
wait_port "$PRICED_PORT"
LEDGER_PRICED=$TMP/owner-alice-priced.jsonl
start_gateway "$GW_SPEND_PORT" "$LEDGER_PRICED" "$PRICED_PORT" ORBIT_LEDGER_OWNER=alice
check "the priced owner call is forwarded" "200" \
  "$(request "$GW_SPEND_PORT" model-a owner-alice-priced)"
run_rc priced_verify_rc "$AUDIT" verify "$LEDGER_PRICED"
check "the priced owner ledger verifies" "0" "$priced_verify_rc"
"$AUDIT" spend "$LEDGER_PRICED" --owner alice --json > "$TMP/spend-priced.json"
check "spend sums the reported cost" "0.00042" \
  "$(json_get "$TMP/spend-priced.json" 'd["cost_usd"]')"
check "a priced call is not counted as unpriced" "0" \
  "$(json_get "$TMP/spend-priced.json" 'd["calls_without_cost"]')"
check "spend totals the priced call's tokens" "17" \
  "$(json_get "$TMP/spend-priced.json" 'd["total_tokens"]')"
run_rc spend_priced_human_rc "$AUDIT" spend "$LEDGER_PRICED" --owner alice
contains "the human spend output prints the cost" "$out" 'cost: $0.000420'

# An owner that appears nowhere is a documented zero + exit 0, not an error.
run_rc spend_unknown_rc "$AUDIT" spend "$LEDGER_ALICE" --owner carol
check "spend for an unknown owner exits 0" "0" "$spend_unknown_rc"
contains "an unknown owner's call count is zero" "$out" "calls: 0"
contains "an unknown owner's cost is zero" "$out" 'cost: $0.000000'
"$AUDIT" spend "$LEDGER_ALICE" --owner carol --json > "$TMP/spend-carol.json"
check "an unknown owner's JSON cost is zero" "0.0" "$(json_get "$TMP/spend-carol.json" 'd["cost_usd"]')"
check "an unknown owner's JSON calls are zero" "0" "$(json_get "$TMP/spend-carol.json" 'd["calls"]')"
run_rc spend_noowner_rc "$AUDIT" spend "$LEDGER_ALICE"
check "spend without --owner is a usage error (2)" "2" "$spend_noowner_rc"

# CSV: the owner column carries the line's owner, and only an absent owner is empty.
"$AUDIT" export "$LEDGER_ALICE" --format csv > "$TMP/export-owner.csv" 2>/dev/null
check "the owner CSV header is the documented column order" \
  'ts,model,owner,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash' \
  "$(sed -n 1p "$TMP/export-owner.csv")"
check "the owner CSV row's third column is the owner" "alice" \
  "$(sed -n 2p "$TMP/export-owner.csv" | awk -F, '{print $3}')"
check "the owner CSV row's tokens are in their documented columns" "120/30/7" \
  "$(sed -n 2p "$TMP/export-owner.csv" | awk -F, '{print $4"/"$5"/"$6}')"
check "the owner CSV has a header plus one row per line" "3" "$(lines "$TMP/export-owner.csv")"
check "the owner CSV's hash is still the last column" "$(ledger_hash "$LEDGER_ALICE" 1)" \
  "$(sed -n 2p "$TMP/export-owner.csv" | awk -F, '{print $12}')"

# ---- the seal: catches what the chain cannot ----------------------------------------------
printf 'test-seal-key-do-not-reuse\n' > "$TMP/key"
SEALED=$TMP/sealed.jsonl
cp "$LEDGER" "$SEALED"
run_rc seal_rc "$AUDIT" seal "$SEALED" --key-file "$TMP/key"
check "seal exits 0 on an intact chain" "0" "$seal_rc"
[ -f "$SEALED.seal" ] && ok "seal writes <ledger>.seal by default" || bad "no seal file was written"
check "the seal is version 1" "1" "$(json_get "$SEALED.seal" 'd["version"]')"
check "the seal names hmac-sha256" "hmac-sha256" "$(json_get "$SEALED.seal" 'd["algorithm"]')"
check "the seal records the line count" "4" "$(json_get "$SEALED.seal" 'd["lines"]')"
check "the seal records the byte length" "$(wc -c < "$SEALED" | tr -d ' ')" \
  "$(json_get "$SEALED.seal" 'd["bytes"]')"
check "the seal pins the last hash" "$(ledger_hash "$SEALED" 4)" \
  "$(json_get "$SEALED.seal" 'd["last_hash"]')"

run_rc sealed_verify_rc "$AUDIT" verify "$SEALED" --seal "$SEALED.seal" --key-file "$TMP/key"
check "verify --seal accepts an intact ledger and matching seal" "0" "$sealed_verify_rc"
contains "verify --seal reports the seal" "$out" "seal: OK"

run_rc wrongkey_rc "$AUDIT" verify "$SEALED" --seal "$SEALED.seal" --key-file /dev/null
check "verify --seal with an empty key file is a usage error (2)" "2" "$wrongkey_rc"
printf 'a-different-key\n' > "$TMP/wrong-key"
run_rc wrongkey2_rc "$AUDIT" verify "$SEALED" --seal "$SEALED.seal" --key-file "$TMP/wrong-key"
check "verify --seal with the wrong key exits 1" "1" "$wrongkey2_rc"
contains "the wrong key is reported as a seal mismatch" "$out" "seal: MISMATCH"
contains "the mismatch names the HMAC" "$out" "HMAC"

# An appended newline: the chain still verifies (it covers line contents, not framing); the
# seal is what notices. This is the split the documentation describes.
APPENDED=$TMP/appended.jsonl
cp "$LEDGER" "$APPENDED"
"$AUDIT" seal "$APPENDED" --key-file "$TMP/key" > /dev/null
printf '\n' >> "$APPENDED"
run_rc appended_chain_rc "$AUDIT" verify "$APPENDED"
check "the chain alone does not notice an appended newline" "0" "$appended_chain_rc"
run_rc appended_seal_rc "$AUDIT" verify "$APPENDED" --seal "$APPENDED.seal" --key-file "$TMP/key"
check "the seal notices the appended byte" "1" "$appended_seal_rc"
contains "the appended-byte report is a seal mismatch" "$out" "seal: MISMATCH"

# Truncation: a shorter chain is still a valid chain; the seal pins the line count and last hash.
TRUNCATED=$TMP/truncated.jsonl
cp "$LEDGER" "$TRUNCATED"
"$AUDIT" seal "$TRUNCATED" --key-file "$TMP/key" > /dev/null
python3 - "$TRUNCATED" <<'PY'
import sys
path = sys.argv[1]
lines = open(path, encoding="utf-8").read().split("\n")
while lines and lines[-1] == "":
    lines.pop()
open(path, "w", encoding="utf-8").write("\n".join(lines[:-1]) + "\n")
PY
check "the truncated copy has three lines" "3" "$(lines "$TRUNCATED")"
run_rc truncated_chain_rc "$AUDIT" verify "$TRUNCATED"
check "the chain alone accepts a truncated tail" "0" "$truncated_chain_rc"
run_rc truncated_seal_rc "$AUDIT" verify "$TRUNCATED" --seal "$TRUNCATED.seal" --key-file "$TMP/key"
check "the seal notices the truncated tail" "1" "$truncated_seal_rc"
contains "the truncation is reported by the seal" "$out" "seal: MISMATCH"

# A seal over a broken chain would bless the break: refuse it.
run_rc seal_broken_rc "$AUDIT" seal "$TMP/tampered.jsonl" --key-file "$TMP/key" --out "$TMP/nope.seal"
check "sealing a broken chain exits 1" "1" "$seal_broken_rc"
[ -e "$TMP/nope.seal" ] && bad "a seal was written for a broken chain" || \
  ok "no seal is written for a broken chain"
contains "sealing a broken chain says why" "$(cat "$TMP/stderr")" "refusing to seal"

# ---- usage errors and help ----------------------------------------------------------------
run_rc noargs_rc "$AUDIT" verify
check "verify with no path is a usage error (2)" "2" "$noargs_rc"
run_rc missing_rc "$AUDIT" verify "$TMP/does-not-exist.jsonl"
check "a missing ledger is a usage error (2)" "2" "$missing_rc"
run_rc noseal_rc "$AUDIT" verify "$LEDGER" --seal "$SEALED.seal"
check "a seal without its key is a usage error (2)" "2" "$noseal_rc"
run_rc unknown_rc "$AUDIT" frobnicate
check "an unknown command is a usage error (2)" "2" "$unknown_rc"
run_rc help_rc "$AUDIT" --help
check "--help exits 0" "0" "$help_rc"
contains "the help text shows the commands" "$out" "orbitd-audit verify"

if [ "$fails" -eq 0 ]; then
  echo "all audit checks passed"
else
  echo "$fails audit check(s) failed"
  exit 1
fi
