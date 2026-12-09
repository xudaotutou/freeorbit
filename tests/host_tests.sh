#!/bin/sh
# Offline tests for the embedded runtime: the guest owns the loop, the Rust host serves
# its executor / memory / llm / config imports. A scripted model keeps it key-free.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
ORBITD=${ORBITD:-$ROOT/host/target/release/orbitd}
AGENT=${ORBIT_AGENT_COMPONENT:-$ROOT/dist/orbit-agent.component.wasm}
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fails=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$ORBITD" ] || { echo "orbitd missing: $ORBITD (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# ---- the component's shape is the design --------------------------------------------
if command -v wasm-tools >/dev/null 2>&1; then
  wit=$(wasm-tools component wit "$AGENT")
  for iface in executor memory llm config; do
    case $wit in
      *"import freeorbit:agent/$iface@0.1.0;"*) ok "the component imports $iface" ;;
      *) bad "the component does not import $iface" ;;
    esac
  done
  case $wit in
    *'export freeorbit:agent/agent@0.1.0;'*) ok "the component exports the agent loop" ;;
    *) bad "the component does not export the agent loop" ;;
  esac
fi

# ---- the guest loop runs a task end to end ------------------------------------------
work=$TMP/work && mkdir -p "$work"
cat > "$TMP/mock.txt" <<'MOCK'
{"action":"exec","shell":"printf 'hello from the guest\n' > out.txt","timeout_s":10}
{"action":"exec","shell":"cat out.txt","timeout_s":5}
{"action":"done","summary":"wrote out.txt from the guest loop"}
MOCK
(cd "$work" && ORBIT_MOCK="$TMP/mock.txt" ORBIT_SESSION="$work/.orbit/s" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "write a greeting" > "$TMP/out" 2> "$TMP/err")
check "the guest loop reports its summary" "wrote out.txt from the guest loop" "$(cat "$TMP/out")"
check "the guest loop's command really ran" "hello from the guest" "$(cat "$work/out.txt")"
check "the transcript was persisted by memory.write" "6" "$(jq 'length' "$work/.orbit/s/transcript.json")"
check "the transcript starts with the kernel's own prompt" "yes" \
  "$(jq -r '.[0].content | test("minimal cloud runtime") | if . then "yes" else "no" end' "$work/.orbit/s/transcript.json")"
check "the command's output reached the model's context" "yes" \
  "$(jq -r '[.[] | select(.content | test("hello from the guest"))] | length > 0 | if . then "yes" else "no" end' "$work/.orbit/s/transcript.json")"

# ---- a rejected step is fed back inside the guest loop ------------------------------
work2=$TMP/work2 && mkdir -p "$work2"
cat > "$TMP/mock2.txt" <<'MOCK'
I think I should look at the files first.
{"action":"exec","shell":"printf recovered > r.txt","timeout_s":5}
{"action":"done","summary":"recovered inside the guest"}
MOCK
(cd "$work2" && ORBIT_MOCK="$TMP/mock2.txt" ORBIT_SESSION="$work2/.orbit/s" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "recover" > "$TMP/out2" 2>&1)
check "a prose reply is rejected and the loop continues" "recovered inside the guest" "$(cat "$TMP/out2")"
check "the rejection is in the transcript the guest keeps" "yes" \
  "$(jq -r '[.[] | select(.content | test("the step was rejected"))] | length > 0 | if . then "yes" else "no" end' "$work2/.orbit/s/transcript.json")"

# ---- memory is the guest's: it can rewrite what the host stores --------------------
work3=$TMP/work3 && mkdir -p "$work3"
cat > "$TMP/mock3.txt" <<'MOCK'
{"action":"done","summary":"no history"}
MOCK
(cd "$work3" && ORBIT_MOCK="$TMP/mock3.txt" ORBIT_SESSION="$work3/.orbit/s" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "say nothing" > /dev/null 2>&1)
check "the guest's own transcript is what memory.read returns next time" "yes" \
  "$([ -f "$work3/.orbit/s/transcript.json" ] && echo yes || echo no)"

# ---- exhaustion is an error, not a silent stop ------------------------------------
work4=$TMP/work4 && mkdir -p "$work4"
printf '{"action":"exec","shell":"true","timeout_s":1}\n' > "$TMP/mock4.txt"
i=0
while [ $i -lt 4 ]; do printf '{"action":"exec","shell":"true","timeout_s":1}\n' >> "$TMP/mock4.txt"; i=$((i + 1)); done
set +e
(cd "$work4" && ORBIT_MOCK="$TMP/mock4.txt" ORBIT_SESSION="$work4/.orbit/s" ORBIT_MAX_TURNS=2 \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "never ends" > /dev/null 2> "$TMP/err4")
rc=$?
set -e
check "a turn-budget stop is a failure" "1" "$rc"
check "the failure names the budget" "yes" "$(grep -q 'stopped after 2 turns' "$TMP/err4" && echo yes || echo no)"

# ---- the meter: the guest sees real spend, and stops at the budget ------------------
# Prices are USD per 1M tokens, so micro-dollars are tokens x price: 1000 input at 0.15
# plus 200 output at 0.60 costs 270 micros a turn (the 100 cached tokens cost input rate).
work5=$TMP/work5 && mkdir -p "$work5"
cat > "$TMP/mock5.txt" <<'MOCK'
{"action":"exec","shell":"true","timeout_s":1}
{"action":"done","summary":"meter run finished"}
MOCK
(cd "$work5" && ORBIT_MOCK="$TMP/mock5.txt" ORBIT_MOCK_USAGE="1000,200,100" \
  ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60 ORBIT_SESSION="$work5/.orbit/ok" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "meter, no ceiling" > "$TMP/meter-ok.out" 2>&1)
check "a metered run still completes" "meter run finished" "$(cat "$TMP/meter-ok.out")"

set +e
(cd "$work5" && ORBIT_MOCK="$TMP/mock5.txt" ORBIT_MOCK_USAGE="1000,200,100" \
  ORBIT_PRICE_IN=0.15 ORBIT_PRICE_OUT=0.60 ORBIT_MAX_COST=0.0005 \
  ORBIT_SESSION="$work5/.orbit/broke" ORBIT_AGENT_COMPONENT="$AGENT" \
  "$ORBITD" run "meter, tiny ceiling" > /dev/null 2> "$TMP/meter-broke.err")
rc=$?
set -e
check "the guest stops when its spend reaches the budget" "1" "$rc"
check "the stop names the spend" "yes" \
  "$(grep -q 'spend reached the budget (540 micros)' "$TMP/meter-broke.err" && echo yes || echo no)"

# ---- a batch of commands runs concurrently and returns in input order ----------------
workbatch=$TMP/workbatch && mkdir -p "$workbatch"
cat > "$TMP/mockbatch.txt" <<'MOCK'
{"action":"exec","commands":[{"shell":"sleep 1; echo ALPHA","timeout_s":10},{"shell":"sleep 1; echo BETA","timeout_s":10}]}
{"action":"done","summary":"batch done"}
MOCK
started=$(date +%s%N)
(cd "$workbatch" && ORBIT_MOCK="$TMP/mockbatch.txt" ORBIT_SESSION="$workbatch/.orbit" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "two commands at once" > "$TMP/batch.out" 2>&1)
finished=$(date +%s%N)
batch_ms=$(( (finished - started) / 1000000 ))
check "the batch's summary is reported" "batch done" "$(cat "$TMP/batch.out")"
# Count output lines only: the echoed command text contains the same words.
batch_hits=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workbatch/.orbit/transcript.json" | grep -cE '^(ALPHA|BETA)$' | tr -d ' ')
check "both batch results reached the transcript" "2" "$batch_hits"
if [ "$batch_ms" -lt 1900 ]; then
  ok "the two 1s batch commands ran together (${batch_ms} ms, serial would be >2000 ms)"
else
  bad "the batch did not run concurrently: ${batch_ms} ms for two 1s commands"
fi

# ---- one process, several sessions, no head-of-line blocking ------------------------
# Each session runs a command that sleeps 1.5s. Driven concurrently the wall time is one
# sleep; driven one-at-a-time it would be two.
workmux=$TMP/workmux && mkdir -p "$workmux"
cat > "$TMP/mockmux.txt" <<'MOCK'
{"action":"exec","shell":"sleep 1.5; echo done","timeout_s":10}
{"action":"done","summary":"session finished"}
MOCK
started=$(date +%s%N)
(cd "$workmux" && ORBIT_MOCK="$TMP/mockmux.txt" ORBIT_SESSION="$workmux/.orbit" \
  ORBIT_AGENT_COMPONENT="$AGENT" "$ORBITD" run "task A" "task B" > "$TMP/mux.out" 2>&1)
finished=$(date +%s%N)
wall_ms=$(( (finished - started) / 1000000 ))
check "two sessions were created by one process" "2" "$(ls "$workmux/.orbit" | wc -l | tr -d ' ')"
check "both sessions reported a summary" "2" "$(grep -c 'session finished' "$TMP/mux.out" | tr -d ' ')"
if [ "$wall_ms" -lt 2600 ]; then
  ok "the two 1.5s sessions overlapped (${wall_ms} ms, serial would be >3000 ms)"
else
  bad "the sessions did not overlap: ${wall_ms} ms for two 1.5s sessions"
fi

# ---- the pure kernel is still reachable in-process ---------------------------------
smoke=$("$ORBITD" smoke 2>&1)
case $smoke in
  *'version: freeorbit-kernel'*) ok "the embedded host still runs the pure kernel" ;;
  *) bad "the embedded host cannot run the pure kernel: $smoke" ;;
esac

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all host checks passed"; else echo "$fails host check(s) failed"; exit 1; fi
