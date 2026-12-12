#!/bin/sh
# Offline tests: the component against stock wasmtime, and the full loop against a
# scripted model. No network, no model API, no container needed.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
KERNEL=${LIMES_KERNEL:-$ROOT/tests/fixtures/limes-kernel.component.wasm}
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
LIMES=$LIMES_BIN
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -f "$KERNEL" ] || { echo "kernel fixture missing: $KERNEL (run make kernel)"; exit 1; }
[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)"; exit 1; }
k() { "$LIMES" kernel "$@"; }
step() { k step "$1" "$2" "$3" "$4"; }

# ---- the kernel is a component that imports nothing (pure) ---------------------------
if command -v wasm-tools >/dev/null 2>&1; then
  wit=$(wasm-tools component wit "$KERNEL")
  case $wit in
    *'world root {'*) ok "kernel is a WebAssembly component" ;;
    *) bad "kernel is not a component" ;;
  esac
  case $wit in
    *'limes:kernel/api@0.1.0'*) ok "the component exports the typed limes interface" ;;
    *) bad "the component does not export limes:kernel/api" ;;
  esac
  case $wit in
    *'import '*)
      case $(printf '%s' "$wit" | sed -n 's/^  import \(.*\);/\1/p' | grep -v '^wasi:' | head -1) in
        '') ok "the component imports no non-WASI interface" ;;
        *) bad "the component imports a non-WASI interface" ;;
      esac
      ;;
    *) ok "the component imports nothing at all (pure)" ;;
  esac
fi

# ---- prompt and version --------------------------------------------------------------
prompt=$(k prompt)
case $prompt in
  *'"action":"exec"'*) ok "prompt states the wire protocol" ;;
  *) bad "prompt does not state the wire protocol" ;;
esac
case $(k version) in
  *component*) ok "version names the runtime contract" ;;
  *) bad "version line unexpected" ;;
esac

# ---- typed action compilation --------------------------------------------------------
out=$(step 1 100 1000 '{"action":"exec","shell":"ls -la","timeout_s":30}')
check "exec compiles" "exec" "$(printf '%s' "$out" | jq -r .action)"
check "exec keeps timeout" "30" "$(printf '%s' "$out" | jq -r .timeout_s)"
check "no memory hint on a small context" "null" "$(printf '%s' "$out" | jq -r '.memory // null')"

# There is deliberately no threshold compaction: a full context produces no "keep" hint,
# because what to remember is the model's decision, made by editing the transcript.
out=$(step 9 950 1000 '{"action":"exec","shell":"echo hi"}')
check "a full context does not trigger harness pruning" "null" "$(printf '%s' "$out" | jq -r '.memory // null')"
check "missing timeout defaults" "120" "$(printf '%s' "$out" | jq -r .timeout_s)"

out=$(step 1 1 10 '{"action":"exec","shell":"x","timeout_s":999999}')
check "timeout is clamped to the maximum" "86400" "$(printf '%s' "$out" | jq -r .timeout_s)"

out=$(step 1 1 10 'Sure, I will run ls now.')
check "prose reply is rejected, not guessed at" "retry" "$(printf '%s' "$out" | jq -r .action)"
check "rejection is typed" "not-json" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step 1 1 10 '{"action":"exec","shell":""}')
check "empty shell is rejected" "empty-shell" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step 1 1 10 '{"action":"exec"}')
check "missing shell is rejected" "missing-shell" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step 1 1 10 '{"action":"done","summary":"finished"}')
check "done compiles" "done" "$(printf '%s' "$out" | jq -r .action)"

# ---- the batch form: several commands in one turn -----------------------------------
batch='{"action":"exec","commands":[{"shell":"echo a","timeout_s":5},{"shell":"echo b","timeout_s":500000}]}'
out=$(step 1 10 1000 "$batch")
check "a batch compiles" "2" "$(printf '%s' "$out" | jq -r '.commands | length')"
check "batch keeps the first timeout" "5" "$(printf '%s' "$out" | jq -r '.commands[0].timeout_s')"
check "batch clamps every timeout" "86400" "$(printf '%s' "$out" | jq -r '.commands[1].timeout_s')"

out=$(step 1 10 1000 '{"action":"exec","commands":[]}')
check "an empty batch is rejected" "empty-batch" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

many='{"action":"exec","commands":[{"shell":"a"},{"shell":"b"},{"shell":"c"},{"shell":"d"},{"shell":"e"},{"shell":"f"},{"shell":"g"},{"shell":"h"},{"shell":"i"}]}'
out=$(step 1 10 1000 "$many")
check "more than eight commands is rejected" "too-many-commands" \
  "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step 1 10 1000 '{"action":"exec","commands":[{"shell":"a"},{"timeout_s":5}]}')
check "a command without a shell is rejected" "missing-shell" \
  "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

# ---- background jobs and the job action ---------------------------------------------
# `background: true` is sugared into the canonical task spawn, so the guest sees one action.
out=$(step 1 10 1000 '{"action":"exec","shell":"cargo build","background":true,"timeout_s":600}')
check "a single exec with background becomes a task" "task" "$(printf '%s' "$out" | jq -r .action)"
check "the sugared task is a shell task" "shell" "$(printf '%s' "$out" | jq -r .kind)"
check "the sugared task keeps the command" "cargo build" "$(printf '%s' "$out" | jq -r .spec)"
check "the sugared task keeps the timeout" "600" "$(printf '%s' "$out" | jq -r .timeout_s)"

out=$(step 1 10 1000 '{"action":"exec","commands":[{"shell":"a","background":true},{"shell":"b","background":true}]}')
check "every command in a background batch carries the flag" "true,true" \
  "$(printf '%s' "$out" | jq -r '[.commands[].background] | join(",")')"

out=$(step 1 10 1000 '{"action":"exec","shell":"make","stop_on":"error:","timeout_s":600}')
check "a stop_on pattern compiles" "error:" "$(printf '%s' "$out" | jq -r .stop_on)"
out=$(step 1 10 1000 '{"action":"exec","shell":"make","stop_on":"","timeout_s":600}')
check "an empty stop_on is dropped" "null" "$(printf '%s' "$out" | jq -r '.stop_on // null')"
long=$(printf 'x%.0s' $(seq 1 300))
out=$(step 1 10 1000 "{\"action\":\"exec\",\"shell\":\"make\",\"stop_on\":\"$long\"}")
check "an over-long stop_on is rejected" "stop-on-too-long" \
  "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"
out=$(step 1 10 1000 '{"action":"exec","commands":[{"shell":"a","stop_on":"x"}]}')
check "a batch does not carry stop_on" "null" "$(printf '%s' "$out" | jq -r '.commands[0].stop_on // null')"

out=$(step 1 10 1000 '{"action":"job","op":"poll","id":3}')
check "a job poll compiles" "3" "$(printf '%s' "$out" | jq -r .id)"
check "a job poll names its op" "poll" "$(printf '%s' "$out" | jq -r .op)"
out=$(step 1 10 1000 '{"action":"job","op":"wait","id":3,"timeout_s":999999}')
check "a job wait clamps its timeout" "86400" "$(printf '%s' "$out" | jq -r .timeout_s)"
out=$(step 1 10 1000 '{"action":"job","op":"all"}')
check "a job listing needs no id" "null" "$(printf '%s' "$out" | jq -r '.id // null')"
out=$(step 1 10 1000 '{"action":"job","op":"explode","id":1}')
check "an unknown job op is rejected" "bad-op" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"
out=$(step 1 10 1000 '{"action":"job","op":"poll"}')
check "a job poll without an id is rejected" "missing-task-id" \
  "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

# ---- the typed boundary survives awkward bytes ---------------------------------------
quote_reply=$(jq -nc --arg sh "echo \"it's fine\" > q.txt" '{action: "exec", shell: $sh, timeout_s: 5}')
out=$(step 7 10 1000 "$quote_reply")
check "quotes in a shell survive the component ABI" "exec" "$(printf '%s' "$out" | jq -r .action)"
check "the shell came back byte for byte" "echo \"it's fine\" > q.txt" \
  "$(printf '%s' "$out" | jq -r .shell)"
out=$(step 7 10 1000 '{"action":"done","summary":"写入了中文文件"}')
check "utf-8 crosses the boundary intact" "写入了中文文件" "$(printf '%s' "$out" | jq -r .summary)"

# ---- the full loop against a scripted model ------------------------------------------
work=$TMP/work && mkdir -p "$work"
cat > "$TMP/mock.txt" <<'MOCK'
{"action":"exec","shell":"printf 'hello from the kernel\n' > out.txt","timeout_s":10}
{"action":"exec","shell":"cat out.txt","timeout_s":5}
{"action":"done","summary":"wrote out.txt with a greeting"}
MOCK
(cd "$work" && LIMES_MOCK="$TMP/mock.txt" LIMES_HOME="$work/.limes" "$LIMES" run "write a greeting" \
  > "$TMP/stdout" 2> "$TMP/stderr")
check "loop wrote the file the model asked for" "hello from the kernel" "$(cat "$work/out.txt")"
check "loop reports the summary on stdout" "wrote out.txt with a greeting" "$(cat "$TMP/stdout")"
check "loop recorded the turn count" "3" "$(jq -r .turns "$work/.limes/sessions"/*/meta.json)"
check "the session is marked done" "done" "$(jq -r .status "$work/.limes/sessions"/*/meta.json)"

# ---- a rejected step is fed back, and the loop recovers ------------------------------
work2=$TMP/work2 && mkdir -p "$work2"
cat > "$TMP/mock2.txt" <<'MOCK'
I think I should look at the files first.
{"action":"exec","shell":"printf recovered > r.txt","timeout_s":5}
{"action":"done","summary":"recovered after a rejected step"}
MOCK
(cd "$work2" && LIMES_MOCK="$TMP/mock2.txt" LIMES_HOME="$work2/.limes" "$LIMES" run "recover" \
  > /dev/null 2> "$TMP/stderr2")
t=$(ls "$work2"/.limes/sessions/*/transcript.json | head -1)
check "the prose reply was fed back as a typed rejection" "yes" \
  "$(jq -r '[.[] | select(.content | test("the step was rejected"))] | length > 0 | if . then "yes" else "no" end' "$t")"
check "the loop recovered after the rejection" "recovered" "$(cat "$work2/r.txt")"

# ---- cost and budget ----------------------------------------------------------------
work3=$TMP/work3 && mkdir -p "$work3"
cat > "$TMP/mock3.txt" <<'MOCK'
{"action":"exec","shell":"true","timeout_s":1}
{"action":"exec","shell":"true","timeout_s":1}
{"action":"done","summary":"should not get here"}
MOCK
set +e
(cd "$work3" && LIMES_MOCK="$TMP/mock3.txt" LIMES_HOME="$work3/.limes" \
  LIMES_PRICE_IN=1000 LIMES_PRICE_OUT=1000 LIMES_MAX_COST=0.000001 \
  "$LIMES" run "never finishes" > /dev/null 2> "$TMP/stderr3")
rc=$?
set -e
check "a budget stop fails the run" "1" "$rc"
check "the budget stop names the spend" "yes" \
  "$(grep -q 'reached the budget' "$TMP/stderr3" && echo yes || echo no)"

# ---- sessions resume after a stop ----------------------------------------------------
work4=$TMP/work4 && mkdir -p "$work4"
# The mock is indexed by global turn, so one script spans the stop and the resume.
cat > "$TMP/mock4.txt" <<'MOCK'
{"action":"exec","shell":"printf one > a.txt","timeout_s":5}
{"action":"exec","shell":"printf two > b.txt","timeout_s":5}
{"action":"done","summary":"resumed and finished"}
MOCK
(cd "$work4" && LIMES_MOCK="$TMP/mock4.txt" LIMES_HOME="$work4/.limes" LIMES_MAX_TURNS=1 \
  "$LIMES" run --session resume-me "start" >/dev/null 2>&1 || true)
(cd "$work4" && LIMES_MOCK="$TMP/mock4.txt" LIMES_HOME="$work4/.limes" \
  "$LIMES" run --session resume-me "continue" > "$TMP/stdout4" 2>/dev/null)
# Turns are cumulative across runs: 1 from the stopped run + 3 from the resume.
check "a resumed session counts its turns cumulatively" "4" "$(jq -r .turns "$work4/.limes/sessions/resume-me/meta.json")"
check "a resumed session finishes the work" "resumed and finished" "$(cat "$TMP/stdout4")"
check "the resumed session kept both files" "true" \
  "$([ -f "$work4/a.txt" ] && [ -f "$work4/b.txt" ] && echo true || echo false)"

# ---- several sessions are several processes (no fleet command) ----------------------
# One process runs one session; a "fleet" is several of them, which is also how they get
# separate budgets, separate logs and independent restarts.
cat > "$TMP/mockfleet.txt" <<'MOCK'
{"action":"exec","shell":"printf ok > done.txt","timeout_s":5}
{"action":"done","summary":"parallel task finished"}
MOCK
work5=$TMP/work5 && mkdir -p "$work5"
i=1
pids=""
while [ $i -le 4 ]; do
  (cd "$work5" && LIMES_MOCK="$TMP/mockfleet.txt" LIMES_HOME="$work5/.limes" \
    "$LIMES_BIN" run --session "par$i" "task $i" > /dev/null 2>&1) &
  pids="$pids $!"
  i=$((i + 1))
done
for pid in $pids; do wait "$pid" || true; done
check "four processes made four sessions" "4" "$(ls "$work5/.limes/sessions" | wc -l | tr -d ' ')"
check "every parallel session finished" "4" \
  "$(jq -r .status "$work5"/.limes/sessions/*/meta.json | grep -c done)"

# ---- a session moves between nodes: ship, adopt, resume ------------------------------
# Two "nodes" are two LIMES_HOME roots with nothing shared but the bundle.
nodeA=$TMP/nodeA && nodeB=$TMP/nodeB && work=$TMP/nodes && mkdir -p "$nodeA" "$nodeB" "$work"
cat > "$TMP/moves1.txt" <<'MOCK'
{"action":"exec","shell":"printf stage1 > a.txt","timeout_s":5}
MOCK
# The mock is indexed by global turn, so the second node's script starts at line 2.
cat > "$TMP/moves2.txt" <<'MOCK'
{"action":"exec","shell":"true","timeout_s":1}
{"action":"exec","shell":"printf stage2 > b.txt","timeout_s":5}
{"action":"done","summary":"finished on the second node"}
MOCK
(cd "$work" && LIMES_MOCK="$TMP/moves1.txt" LIMES_HOME="$nodeA/.limes" LIMES_MAX_TURNS=1 \
  "$LIMES" run --session job-7 "start" >/dev/null 2>&1 || true)
(cd "$work" && LIMES_HOME="$nodeA/.limes" "$LIMES" ship job-7 "$TMP/job-7.limespack" > "$TMP/ship.out")
check "ship bundles the session's transcript" "yes" \
  "$(tar -tzf "$TMP/job-7.limespack" | grep -q transcript.json && echo yes || echo no)"
(cd "$work" && LIMES_HOME="$nodeB/.limes" "$LIMES" adopt "$TMP/job-7.limespack" > "$TMP/adopt.out")
check "adopt lands the session on the other node" "job-7" "$(cat "$TMP/adopt.out" | sed 's/^adopted //')"
(cd "$work" && LIMES_MOCK="$TMP/moves2.txt" LIMES_HOME="$nodeB/.limes" \
  "$LIMES" run --session job-7 "continue" > "$TMP/moves.out" 2>/dev/null)
check "the moved session continues where it stopped" "4" "$(jq -r .turns "$nodeB/.limes/sessions/job-7/meta.json")"
check "the moved session finishes its work" "finished on the second node" "$(cat "$TMP/moves.out")"
check "the first node's turn is still in the moved transcript" "yes" \
  "$(jq -r '[.[] | select(.content | test("stage1"))] | length > 0 | if . then "yes" else "no" end' "$nodeB/.limes/sessions/job-7/transcript.json")"

# ---- a turn-budget stop is reported, not silently swallowed -------------------------
work6=$TMP/work6 && mkdir -p "$work6"
printf '{"action":"exec","shell":"true","timeout_s":1}\n' > "$TMP/mock6.txt"
for i in 1 2 3 4; do printf '{"action":"exec","shell":"true","timeout_s":1}\n' >> "$TMP/mock6.txt"; done
set +e
(cd "$work6" && LIMES_MOCK="$TMP/mock6.txt" LIMES_HOME="$work6/.limes" LIMES_MAX_TURNS=2 \
  "$LIMES" run "never ends" > /dev/null 2>&1)
rc=$?
set -e
check "exhausting the turn budget is a failure exit" "1" "$rc"

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then
  echo "all checks passed"
else
  echo "$fails check(s) failed"
  exit 1
fi
