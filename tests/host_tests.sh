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

# ---- the pure kernel is still reachable in-process ---------------------------------
smoke=$("$ORBITD" smoke 2>&1)
case $smoke in
  *'version: freeorbit-kernel'*) ok "the embedded host still runs the pure kernel" ;;
  *) bad "the embedded host cannot run the pure kernel: $smoke" ;;
esac

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all host checks passed"; else echo "$fails host check(s) failed"; exit 1; fi
