#!/bin/sh
# Offline tests for the embedded runtime: the guest owns the loop, the Rust host serves
# its executor / memory / llm / config imports. A scripted model keeps it key-free.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
PLAN=${LIMES_PLAN_COMPONENT:-$ROOT/dist/limes-harness-plan.component.wasm}
KERNEL=${LIMES_KERNEL:-$ROOT/tests/fixtures/limes-kernel.component.wasm}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# ---- the component's shape is the design --------------------------------------------
if command -v wasm-tools >/dev/null 2>&1; then
  wit=$(wasm-tools component wit "$AGENT")
  for iface in executor memory llm config; do
    case $wit in
      *"import limes:agent/$iface@0.1.0;"*) ok "the component imports $iface" ;;
      *) bad "the component does not import $iface" ;;
    esac
  done
  case $wit in
    *'export limes:agent/agent@0.1.0;'*) ok "the component exports the agent loop" ;;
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
(cd "$work" && LIMES_MOCK="$TMP/mock.txt" LIMES_HOME="$work/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session s "write a greeting" > "$TMP/out" 2> "$TMP/err")
check "the guest loop reports its summary" "wrote out.txt from the guest loop" "$(cat "$TMP/out")"
check "the guest loop's command really ran" "hello from the guest" "$(cat "$work/out.txt")"
check "the transcript was persisted by memory.write" "6" "$(jq 'length' "$work/.limes/sessions/s/transcript.json")"
check "the transcript starts with the kernel's own prompt" "yes" \
  "$(jq -r '.[0].content | test("minimal cloud runtime") | if . then "yes" else "no" end' "$work/.limes/sessions/s/transcript.json")"
check "the command's output reached the model's context" "yes" \
  "$(jq -r '[.[] | select(.content | test("hello from the guest"))] | length > 0 | if . then "yes" else "no" end' "$work/.limes/sessions/s/transcript.json")"

# ---- a rejected step is fed back inside the guest loop ------------------------------
work2=$TMP/work2 && mkdir -p "$work2"
cat > "$TMP/mock2.txt" <<'MOCK'
I think I should look at the files first.
{"action":"exec","shell":"printf recovered > r.txt","timeout_s":5}
{"action":"done","summary":"recovered inside the guest"}
MOCK
(cd "$work2" && LIMES_MOCK="$TMP/mock2.txt" LIMES_HOME="$work2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session s "recover" > "$TMP/out2" 2> "$TMP/out2.err")
check "a prose reply is rejected and the loop continues" "recovered inside the guest" "$(cat "$TMP/out2")"
check "the rejection is in the transcript the guest keeps" "yes" \
  "$(jq -r '[.[] | select(.content | test("the step was rejected"))] | length > 0 | if . then "yes" else "no" end' "$work2/.limes/sessions/s/transcript.json")"

# ---- memory is the guest's: it can rewrite what the host stores --------------------
work3=$TMP/work3 && mkdir -p "$work3"
cat > "$TMP/mock3.txt" <<'MOCK'
{"action":"done","summary":"no history"}
MOCK
(cd "$work3" && LIMES_MOCK="$TMP/mock3.txt" LIMES_HOME="$work3/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session s "say nothing" > /dev/null 2>&1)
check "the guest's own transcript is what memory.read returns next time" "yes" \
  "$([ -f "$work3/.limes/sessions/s/transcript.json" ] && echo yes || echo no)"

# ---- exhaustion is an error, not a silent stop ------------------------------------
work4=$TMP/work4 && mkdir -p "$work4"
printf '{"action":"exec","shell":"true","timeout_s":1}\n' > "$TMP/mock4.txt"
i=0
while [ $i -lt 4 ]; do printf '{"action":"exec","shell":"true","timeout_s":1}\n' >> "$TMP/mock4.txt"; i=$((i + 1)); done
set +e
(cd "$work4" && LIMES_MOCK="$TMP/mock4.txt" LIMES_HOME="$work4/.limes" LIMES_MAX_TURNS=2 \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session s "never ends" > /dev/null 2> "$TMP/err4")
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
(cd "$work5" && LIMES_MOCK="$TMP/mock5.txt" LIMES_MOCK_USAGE="1000,200,100" \
  LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_HOME="$work5/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session ok "meter, no ceiling" > "$TMP/meter-ok.out" 2> "$TMP/meter-ok.err")
check "a metered run still completes" "meter run finished" "$(cat "$TMP/meter-ok.out")"

set +e
(cd "$work5" && LIMES_MOCK="$TMP/mock5.txt" LIMES_MOCK_USAGE="1000,200,100" \
  LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_MAX_COST=0.0005 \
  LIMES_HOME="$work5/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session broke "meter, tiny ceiling" > /dev/null 2> "$TMP/meter-broke.err")
rc=$?
set -e
check "the guest stops when its spend reaches the budget" "1" "$rc"
check "the stop names the spend" "yes" \
  "$(grep -q 'spend reached the budget (540 micros)' "$TMP/meter-broke.err" && echo yes || echo no)"

# ---- one spend ceiling covers the tree, not one agent ------------------------------
# Every sub-agent used to get its own HostState and therefore its own counter, so a root
# that had spent half its ceiling could spawn children that each spent the whole ceiling
# again. The counter is shared through the tree now: the second agent to reach for the
# budget is refused.
#
# The root is pinned to two turns so it ends after spawn + wait. A parent that keeps making
# calls races the child for the same exhausted counter, and whichever side loses the race
# can cancel the other before its record is written; this test must not depend on that
# scheduling. The shared spend is still observable: whoever stops first names 630, and with
# two turns the root alone can account for at most 420 micros, so 630 includes the child.
worktreeparts=$TMP/worktreeparts && mkdir -p "$worktreeparts"
cat > "$TMP/mocktree.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"agent","spec":"kid spends","harness":"minimal"}
{"action":"task","op":"wait","id":1,"timeout_s":30}
{"action":"done","summary":"tree finished"}
@key=kid spends {"action":"exec","shell":"true","timeout_s":5}
@key=kid spends {"action":"exec","shell":"true","timeout_s":5}
@key=kid spends {"action":"done","summary":"kid done"}
MOCK
set +e
(cd "$worktreeparts" && LIMES_MOCK="$TMP/mocktree.txt" LIMES_MOCK_USAGE="1000,100,0" \
  LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_MAX_COST=0.0006 LIMES_MAX_TURNS=2 \
  LIMES_HOME="$worktreeparts/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session tree "spawn a kid" \
  > /dev/null 2> "$TMP/tree.err")
treerc=$?
set -e
kidmeta=$worktreeparts/.limes/sessions/tree/agents/agent-1/meta.json
kidstatus=$(jq -r .status "$kidmeta")
kidstop=$(jq -r '.summary // ""' "$kidmeta")
rootstop=$(cat "$TMP/tree.err")
check "the tree ceiling stops the root" "1" "$treerc"
# The failing side's own record names 630; when the root's stop cancelled the child first,
# the root's stop does. Either way the number is the parent's and the child's spend.
shared=$(printf '%s\n%s\n' "$kidstop" "$rootstop" \
  | sed -n 's/.*budget (\([0-9]*\) micros).*/\1/p' | head -1)
check "the shared counter reports 630 to whoever stopped first" "630" "$shared"
check "the child did not finish as if it had its own budget" "yes" \
  "$(case $kidstatus in failed|cancelled) echo yes ;; *) echo no ;; esac)"
check "the root's stop names the budget or its turn ceiling" "yes" \
  "$(case $rootstop in *'reached the budget'*|*'stopped after 2 turns'*) echo yes ;; *) echo no ;; esac)"

# ---- a batch of commands runs concurrently and returns in input order ----------------
workbatch=$TMP/workbatch && mkdir -p "$workbatch"
cat > "$TMP/mockbatch.txt" <<'MOCK'
{"action":"exec","commands":[{"shell":"sleep 1; echo ALPHA","timeout_s":10},{"shell":"sleep 1; echo BETA","timeout_s":10}]}
{"action":"done","summary":"batch done"}
MOCK
started=$(date +%s%N)
(cd "$workbatch" && LIMES_MOCK="$TMP/mockbatch.txt" LIMES_HOME="$workbatch/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session batch "two commands at once" > "$TMP/batch.out" 2> "$TMP/batch.err")
finished=$(date +%s%N)
batch_ms=$(( (finished - started) / 1000000 ))
check "the batch's summary is reported" "batch done" "$(cat "$TMP/batch.out")"
# Count output lines only: the echoed command text contains the same words.
batch_hits=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workbatch/.limes/sessions/batch/transcript.json" | grep -cE '^(ALPHA|BETA)$' | tr -d ' ')
check "both batch results reached the transcript" "2" "$batch_hits"
if [ "$batch_ms" -lt 1900 ]; then
  ok "the two 1s batch commands ran together (${batch_ms} ms, serial would be >2000 ms)"
else
  bad "the batch did not run concurrently: ${batch_ms} ms for two 1s commands"
fi

# ---- the status footer the prompt promises is really there --------------------------
# Freehand gives the model a meter; a meter it cannot read is not a meter. Every observation
# must carry turn, message count, context, tokens, cost and elapsed time.
workfoot=$TMP/workfoot && mkdir -p "$workfoot"
cat > "$TMP/mockfoot.txt" <<'MOCK'
{"action":"exec","shell":"echo one","timeout_s":5}
{"action":"exec","shell":"echo two","timeout_s":5}
{"action":"done","summary":"footer tested"}
MOCK
(cd "$workfoot" && LIMES_MOCK="$TMP/mockfoot.txt" LIMES_HOME="$workfoot/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session foot "read your meter" > /dev/null 2>&1)
foot=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workfoot/.limes/sessions/foot/transcript.json")
case $foot in
  *'[turn 1 |'*) ok "the first observation carries a status footer" ;;
  *) bad "no status footer on the first observation: $foot" ;;
esac
case $foot in
  *'msgs | ctx '*' | $'*' in / '*' out | $'*) ok "the footer reports context, tokens and cost" ;;
  *) bad "the footer is missing fields: $foot" ;;
esac
case $foot in
  *'[turn 2 |'*) ok "the footer advances with the turn" ;;
  *) bad "the footer did not advance: $foot" ;;
esac
case $foot in
  *'| 0s]'*|*'| 1s]'*|*'[0-9]s]'*) ok "the footer reports elapsed time" ;;
  *) bad "the footer has no elapsed time" ;;
esac

# ---- the model manages its own memory by editing the transcript ---------------------
# No threshold compaction: the model deletes what it wants gone, and the edit survives.
workself=$TMP/workself && mkdir -p "$workself"
cat > "$TMP/mockself.txt" <<'MOCK'
{"action":"exec","shell":"echo step-one-marker","timeout_s":5}
{"action":"exec","shell":"jq 'del(.[2:4])' $LIMES_TRANSCRIPT > t.json && mv t.json $LIMES_TRANSCRIPT && echo pruned","timeout_s":10}
{"action":"exec","shell":"echo after-prune","timeout_s":5}
{"action":"done","summary":"self-managed"}
MOCK
(cd "$workself" && LIMES_MOCK="$TMP/mockself.txt" LIMES_HOME="$workself/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session self "manage your memory" > /dev/null 2>&1)
check "the transcript path is given to commands" "yes" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$workself/.limes/sessions/self/transcript.json" | grep -q 'pruned' && echo yes || echo no)"
if grep -q 'step-one-marker' "$workself/.limes/sessions/self/transcript.json" 2>/dev/null; then
  bad "the model's deletion of its own history was overwritten"
else
  ok "the model's edit to the transcript survived the session"
fi

# a full context is not pruned behind the model's back
worknothresh=$TMP/worknothresh && mkdir -p "$worknothresh"
cat > "$TMP/mocknothresh.txt" <<'MOCK'
{"action":"exec","shell":"seq 1 200 | sed 's/^/line /'","timeout_s":5}
{"action":"exec","shell":"seq 1 200 | sed 's/^/line /'","timeout_s":5}
{"action":"done","summary":"no threshold pruning"}
MOCK
(cd "$worknothresh" && LIMES_MOCK="$TMP/mocknothresh.txt" LIMES_HOME="$worknothresh/.limes" \
  LIMES_CTX_LIMIT=400 LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session big "fill the context" \
  > /dev/null 2>&1)
# system + task + two (assistant, observation) pairs: nothing was dropped behind its back.
check "a full context keeps every message the model left there" "6" \
  "$(jq 'length' "$worknothresh/.limes/sessions/big/transcript.json")"

# ---- every agent task must name the loop that runs it -------------------------------
# Which harness approaches a subtask is the model's decision, so it has to be explicit: a
# missing name is a rejected turn, not a silent default. The set is the operator's.
worksubh=$TMP/worksubh && mkdir -p "$worksubh"
cat > "$TMP/mocksubh.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"agent","spec":"no harness child"}
{"action":"task","op":"spawn","kind":"agent","spec":"unknown harness child","harness":"nope"}
{"action":"task","op":"spawn","kind":"shell","spec":"true","harness":"minimal"}
{"action":"done","summary":"asked three bad questions"}
MOCK
(cd "$worksubh" && LIMES_MOCK="$TMP/mocksubh.txt" LIMES_HOME="$worksubh/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --allow-subagents --session subh "ask" \
  > /dev/null 2>&1)
subhnotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$worksubh/.limes/sessions/subh/transcript.json")
case $subhnotes in
  *'an agent task needs a "harness"'*) ok "an agent task without a harness is refused" ;;
  *) bad "a harness-less agent task was accepted: $subhnotes" ;;
esac
case $subhnotes in
  *'unknown harness "nope"'*'this run offers: minimal'*) ok "an unknown harness is refused with the set" ;;
  *) bad "an unknown harness was not named with the offered set: $subhnotes" ;;
esac
case $subhnotes in
  *'a shell task has no harness of its own'*) ok "a shell task that names a harness is refused" ;;
  *) bad "a shell task was allowed to name a harness: $subhnotes" ;;
esac
check "no child session was created for the refused spawns" "no" \
  "$([ -d "$worksubh/.limes/sessions/subh/agents" ] && echo yes || echo no)"

# the prompt must teach the choice, and only when it is available
subhprompt=$(cd "$worksubh" && "$LIMES_BIN" prompt --allow-subagents 2>/dev/null)
case $subhprompt in
  *'"harness":"<one of the loops below>"'*) ok "the prompt asks for a harness on agent tasks" ;;
  *) bad "the prompt does not mention the harness field" ;;
esac
case $subhprompt in
  *'  - minimal: '*) ok "the prompt lists the harness the run offers" ;;
  *) bad "the prompt does not list the offered harness" ;;
esac

# ---- a second harness is a different loop, and the model picks it when it delegates ---
# The point of the set is that a subtask can be approached differently from the parent, so
# the run below delegates to the `plan` harness in the same session: a different component,
# the same seven imports, its own record in the ledger.
if [ -f "$PLAN" ]; then
  workplan=$TMP/workplan && mkdir -p "$workplan"
  cat > "$TMP/mockplan.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"agent","spec":"plan work","harness":"plan"}
{"action":"task","op":"spawn","kind":"agent","spec":"minimal work","harness":"minimal"}
{"action":"task","op":"wait","id":1,"timeout_s":30}
{"action":"task","op":"wait","id":2,"timeout_s":30}
{"action":"done","summary":"both loops ran"}
@key=plan work {"action":"exec","shell":"printf plan > which.txt","timeout_s":5}
@key=plan work {"action":"done","summary":"the plan loop finished"}
@key=minimal work {"action":"exec","shell":"printf minimal > which2.txt","timeout_s":5}
@key=minimal work {"action":"done","summary":"the minimal loop finished"}
MOCK
  (cd "$workplan" && LIMES_MOCK="$TMP/mockplan.txt" \
    LIMES_HARNESSES="plan=$PLAN" LIMES_HOME="$workplan/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
    "$LIMES_BIN" run --allow-subagents --session plan "use both loops" > /dev/null 2>&1)
  planmeta=$(find "$workplan/.limes/sessions/plan/agents" -name meta.json 2>/dev/null | sort | head -1)
  minimalmeta=$(find "$workplan/.limes/sessions/plan/agents" -name meta.json 2>/dev/null | sort | tail -1)
  check "the plan child ran to done" "done" "$(jq -r .status "$planmeta")"
  check "the minimal child ran to done" "done" "$(jq -r .status "$minimalmeta")"
  planprompt=$(jq -r '.[] | select(.role == "system") | .content' \
    "$(dirname "$planmeta")/transcript.json" 2>/dev/null)
  case $planprompt in
    *'You are running under the plan harness'*) ok "the plan child was given the plan policy" ;;
    *) bad "the plan child's prompt does not describe the plan harness" ;;
  esac
  minimalprompt=$(jq -r '.[] | select(.role == "system") | .content' \
    "$(dirname "$minimalmeta")/transcript.json" 2>/dev/null)
  case $minimalprompt in
    *'You are running under the plan harness'*) bad "the minimal child was given the plan policy" ;;
    *) ok "the minimal child was not given the plan policy" ;;
  esac
  ledger="$workplan/.limes/sessions/plan/log/tasks/index.jsonl"
  check "the ledger records which harness ran the plan child" "plan" \
    "$(jq -r 'select(.event == "start" and .kind == "agent") | .harness' "$ledger" | head -1)"
  # the record names the loop and its digest: evidence, not a label
  parentmeta="$workplan/.limes/sessions/plan/meta.json"
  check "the session record names its harness" "minimal" "$(jq -r .harness "$parentmeta")"
  if command -v sha256sum >/dev/null 2>&1; then
    check "the session record carries the component digest" "$(sha256sum "$AGENT" | cut -d' ' -f1)" \
      "$(jq -r .component_sha256 "$parentmeta")"
    check "a plan child's record carries the plan component's digest" \
      "$(sha256sum "$PLAN" | cut -d' ' -f1)" "$(jq -r .component_sha256 "$planmeta")"
  fi
  check "a plan child's record names the plan harness" "plan" "$(jq -r .harness "$planmeta")"
  check "a minimal child's record names the minimal harness" "minimal" "$(jq -r .harness "$minimalmeta")"

  # the same binary, loading neither: only the run's own loop exists
  oneprompt=$(cd "$workplan" && LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" prompt --allow-subagents 2>/dev/null)
  case $oneprompt in
    *'  - plan: '*) bad "the prompt lists a harness that was not loaded" ;;
    *) ok "without LIMES_HARNESSES only the run's own loop is offered" ;;
  esac
else
  printf 'skip the plan harness: %s is missing (run make kernel)\n' "$PLAN"
fi

# ---- sub-agents: the model spawns another instance of itself ------------------------
# Each sub-agent gets its own session directory and its own transcript; the model holds a
# handle and decides when to wait or cancel. Depth is capped so a spawn cannot recurse.
worksub=$TMP/worksub && mkdir -p "$worksub"
cat > "$TMP/mocksub.txt" <<'MOCK'
{"action":"subagent","op":"spawn","task":"child work","harness":"minimal"}
{"action":"subagent","op":"wait","id":1,"timeout_s":30}
{"action":"done","summary":"parent collected the child"}
@key=child work {"action":"subagent","op":"spawn","task":"grandchild","harness":"minimal"}
@key=child work {"action":"done","summary":"the child did its work"}
MOCK
(cd "$worksub" && LIMES_MOCK="$TMP/mocksub.txt" LIMES_MAX_SUBAGENT_DEPTH=1 \
  LIMES_HOME="$worksub/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session sub "spawn a child" > "$TMP/sub.out" 2> "$TMP/sub.err")
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$worksub/.limes/sessions/sub/transcript.json")
case $notes in
  *'[task 1] running; at '*) ok "spawning a sub-agent returns a handle at once" ;;
  *) bad "no task handle in the transcript: $notes" ;;
esac
case $notes in
  *'task 1 finished:'*) ok "wait reports the sub-agent's result" ;;
  *) bad "wait did not report the sub-agent's result: $notes" ;;
esac
child=$(find "$worksub/.limes/sessions/sub/agents" -name meta.json 2>/dev/null | head -1)
if [ -n "$child" ]; then
  ok "a sub-agent gets its own session directory"
  check "the sub-agent's own run finished" "done" "$(jq -r .status "$child")"
else
  bad "the sub-agent left no session directory"
fi
# depth 1 means a child may not spawn further
childt=$(find "$worksub/.limes/sessions/sub/agents" -name transcript.json 2>/dev/null | head -1)
case $(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' "$childt" 2>/dev/null) in
  *'cannot nest deeper'*) ok "the nesting depth is capped" ;;
  *) bad "a sub-agent spawned past the depth cap" ;;
esac

# cancelling a sub-agent stops it and the commands it owns
workcancel2=$TMP/workcancel2 && mkdir -p "$workcancel2"
cat > "$TMP/mocksubcancel.txt" <<'MOCK'
{"action":"subagent","op":"spawn","task":"slow child","harness":"minimal"}
{"action":"exec","shell":"sleep 2","timeout_s":10}
{"action":"subagent","op":"cancel","id":1}
{"action":"subagent","op":"poll","id":1}
{"action":"done","summary":"cancelled the child"}
@key=slow child {"action":"exec","shell":"sleep 5","timeout_s":30}
@key=slow child {"action":"done","summary":"never"}
MOCK
(cd "$workcancel2" && LIMES_MOCK="$TMP/mocksubcancel.txt" LIMES_MAX_SUBAGENT_DEPTH=1 \
  LIMES_HOME="$workcancel2/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session subcancel "cancel a child" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workcancel2/.limes/sessions/subcancel/transcript.json")
case $notes in
  *'task 1 cancelled'*) ok "cancel marks the task cancelled" ;;
  *) bad "cancel did not take effect: $notes" ;;
esac
# and nothing is left running
leftover=0
for m in $(find "$workcancel2/.limes/sessions/subcancel/agents" -name meta.json 2>/dev/null); do
  st=$(jq -r .status "$m")
  [ "$st" = "running" ] && leftover=$((leftover + 1))
done
check "no sub-agent is left marked running" "0" "$leftover"

# a session ending takes its sub-agents with it
workleak2=$TMP/workleak2 && mkdir -p "$workleak2"
cat > "$TMP/mocksubleak.txt" <<'MOCK'
{"action":"subagent","op":"spawn","task":"lingering child","harness":"minimal"}
{"action":"done","summary":"left a child running"}
@key=lingering child {"action":"exec","shell":"sleep 5","timeout_s":30}
@key=lingering child {"action":"done","summary":"never"}
MOCK
(cd "$workleak2" && LIMES_MOCK="$TMP/mocksubleak.txt" LIMES_MAX_SUBAGENT_DEPTH=1 \
  LIMES_HOME="$workleak2/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session subleak "leave a child" > /dev/null 2>&1)
leaked=0
for m in $(find "$workleak2/.limes/sessions/subleak/agents" -name meta.json 2>/dev/null); do
  [ "$(jq -r .status "$m")" = "running" ] && leaked=$((leaked + 1))
done
check "a session stops its sub-agents when it ends" "0" "$leaked"

# ---- a stop request only stops the command that is running --------------------------
# `stop` is a brake for whatever runs *now*. Left over between turns it must not kill the
# next command before it starts, and the watcher that implements it must not outlive it -
# a leftover watcher polls forever and later signals a pgid that may belong to something else.
workstop2=$TMP/workstop2 && mkdir -p "$workstop2/.limes/sessions/stale"
: > "$workstop2/.limes/sessions/stale/stop"
cat > "$TMP/mockstopstale.txt" <<'MOCK'
{"action":"exec","shell":"sleep 0.2; echo ran-anyway","timeout_s":10}
{"action":"done","summary":"survived the stale stop"}
MOCK
(cd "$workstop2" && LIMES_MOCK="$TMP/mockstopstale.txt" LIMES_HOME="$workstop2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session stale "ignore the old brake" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workstop2/.limes/sessions/stale/transcript.json")
case $notes in
  *'ran-anyway'*) ok "a stale stop request does not kill the next command" ;;
  *) bad "a stale stop request killed the next command: $notes" ;;
esac
check "the stale stop file is cleared" "no" \
  "$([ -f "$workstop2/.limes/sessions/stale/stop" ] && echo yes || echo no)"

# a job that finishes early must not be marked cancelled by its own deadline timer later
workearly=$TMP/workearly && mkdir -p "$workearly"
cat > "$TMP/mockearly.txt" <<'MOCK'
{"action":"exec","shell":"echo quick","background":true,"timeout_s":1}
{"action":"exec","shell":"sleep 2","timeout_s":10}
{"action":"job","op":"poll","id":1}
{"action":"done","summary":"early job started"}
MOCK
(cd "$workearly" && LIMES_MOCK="$TMP/mockearly.txt" LIMES_HOME="$workearly/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session early "job that ends early" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workearly/.limes/sessions/early/transcript.json")
case $notes in
  *'task 1 exited'*|*'task 1 running'*) ok "an early-finishing job is reported as it ended" ;;
  *'task 1 cancelled'*) bad "an early-finishing job was reported cancelled" ;;
  *) ok "the job's state was reported: $notes" ;;
esac

# ---- sub-agents are opt-in ----------------------------------------------------------
# A second model loop should be a decision, not a discovery: without --allow-subagents the
# prompt does not mention them and spawn is refused with a reason. The old environment
# variable is ignored on purpose — an inherited environment must not start a model loop.
workoff=$TMP/workoff && mkdir -p "$workoff"
cat > "$TMP/mockoff.txt" <<'MOCK'
{"action":"subagent","op":"spawn","task":"child work","harness":"minimal"}
{"action":"done","summary":"tried to spawn"}
MOCK
(cd "$workoff" && LIMES_MOCK="$TMP/mockoff.txt" LIMES_HOME="$workoff/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session off "try a child" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workoff/.limes/sessions/off/transcript.json")
case $notes in
  *'sub-agents are not available'*) ok "spawning is refused when sub-agents are off" ;;
  *) bad "spawn was not refused with a reason: $notes" ;;
esac
case $notes in
  *'[task 1]'*) bad "a sub-agent ran even though the feature is off" ;;
  *) ok "no sub-agent was started while the feature is off" ;;
esac
case $notes in
  *'LIMES_SUBAGENTS'*) bad "the refusal leaked the switch's name to the model" ;;
  *) ok "the refusal does not name the switch" ;;
esac
check "no sub-agent session was created" "no" \
  "$([ -d "$workoff/.limes/sessions/off/agents" ] && echo yes || echo no)"

# the same refusal must hold for the current action shape, and for an explicit "off"
workoff2=$TMP/workoff2 && mkdir -p "$workoff2"
cat > "$TMP/mockoff2.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"agent","spec":"child work","harness":"minimal"}
{"action":"done","summary":"tried the new shape"}
MOCK
(cd "$workoff2" && LIMES_MOCK="$TMP/mockoff2.txt" LIMES_HOME="$workoff2/.limes" LIMES_SUBAGENTS=1 \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session off2 "try again" > /dev/null 2>&1)
notes2=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workoff2/.limes/sessions/off2/transcript.json")
case $notes2 in
  *'sub-agents are not available'*) ok "LIMES_SUBAGENTS in the environment no longer enables it" ;;
  *) bad "the environment variable still enabled a sub-agent: $notes2" ;;
esac
check "an environment-enabled run still created no sub-agent session" "no" \
  "$([ -d "$workoff2/.limes/sessions/off2/agents" ] && echo yes || echo no)"

# and the prompt must not teach the capability at all
prompt_off=$(cd "$workoff2" && LIMES_SUBAGENTS=1 "$LIMES_BIN" prompt 2>/dev/null)
case $prompt_off in
  *'"kind":"agent"'*) bad "the model-facing prompt still mentions agent tasks when they are off" ;;
  *) ok "the prompt does not mention agent tasks when they are off" ;;
esac

# ---- a sub-agent can be given its own working directory ----------------------------
# Two agents doing read-modify-write in one directory lose updates silently (measured: a
# 200-increment counter ended at 101). `workdir` is the lever that prevents it.
workiso=$TMP/workiso && mkdir -p "$workiso" && echo 0 > "$workiso/counter.txt"
cat > "$TMP/mockiso.txt" <<'MOCK'
{"action":"subagent","op":"spawn","task":"increment a","workdir":"work/a","harness":"minimal"}
{"action":"subagent","op":"spawn","task":"increment b","workdir":"work/b","harness":"minimal"}
{"action":"subagent","op":"wait","id":1,"timeout_s":60}
{"action":"subagent","op":"wait","id":2,"timeout_s":60}
{"action":"done","summary":"isolated workers done"}
@key=increment a {"action":"exec","shell":"echo 0 > counter.txt; for i in $(seq 1 50); do n=$(cat counter.txt); echo $((n+1)) > counter.txt; done","timeout_s":60}
@key=increment a {"action":"done","summary":"a done"}
@key=increment b {"action":"exec","shell":"echo 0 > counter.txt; for i in $(seq 1 50); do n=$(cat counter.txt); echo $((n+1)) > counter.txt; done","timeout_s":60}
@key=increment b {"action":"done","summary":"b done"}
MOCK
(cd "$workiso" && LIMES_MOCK="$TMP/mockiso.txt" LIMES_MAX_SUBAGENT_DEPTH=1 \
  LIMES_HOME="$workiso/.limes" LIMES_WORKDIR="$workiso" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session iso "two isolated workers" > /dev/null 2>&1)
check "a sub-agent works in the directory it was given (a)" "50" \
  "$(cat "$workiso/work/a/counter.txt" 2>/dev/null)"
check "a sub-agent works in the directory it was given (b)" "50" \
  "$(cat "$workiso/work/b/counter.txt" 2>/dev/null)"
check "the parent's own directory is untouched" "0" "$(cat "$workiso/counter.txt")"

# ---- a timed-out command takes its process tree with it -----------------------------
# The deadline kills the command's whole process group, not just the shell it spawned:
# otherwise the model is told "stopped" while `make` keeps writing the workdir.
workkill=$TMP/workkill && mkdir -p "$workkill"
cat > "$TMP/mockkill.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'sleep 300 & echo $! > gc.pid; wait'","timeout_s":1}
{"action":"done","summary":"deadline tested"}
MOCK
started=$(date +%s%N)
(cd "$workkill" && LIMES_MOCK="$TMP/mockkill.txt" LIMES_HOME="$workkill/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session kill "plant a child" \
  > "$TMP/kill.out" 2> "$TMP/kill.err")
finished=$(date +%s%N)
kill_ms=$(( (finished - started) / 1000000 ))
check "the run continued past the timed-out command" "deadline tested" "$(cat "$TMP/kill.out")"
gc=$(cat "$workkill/gc.pid" 2>/dev/null || echo "")
if [ -z "$gc" ]; then
  bad "the command never recorded its grandchild"
else
  state=$(awk -F') ' '{print substr($2,1,1)}' "/proc/$gc/stat" 2>/dev/null || echo GONE)
  case $state in
    GONE|Z) ok "the whole process group was killed (grandchild $state)" ;;
    *) bad "the grandchild survived the deadline (state $state)"; kill -9 "$gc" 2>/dev/null || true ;;
  esac
fi
if [ "$kill_ms" -lt 6000 ]; then
  ok "the deadline returned promptly (${kill_ms} ms for a 1s timeout)"
else
  bad "the deadline took ${kill_ms} ms for a 1s timeout"
fi

# ---- background jobs: the model gets a handle, the host owns the process -------------
workjobs=$TMP/workjobs && mkdir -p "$workjobs"
cat > "$TMP/mockjobs.txt" <<'MOCK'
{"action":"exec","shell":"for i in 1 2 3; do echo part $i; sleep 0.3; done","background":true,"timeout_s":30}
{"action":"job","op":"poll","id":1}
{"action":"exec","shell":"sleep 1","timeout_s":5}
{"action":"job","op":"poll","id":1}
{"action":"job","op":"wait","id":1,"timeout_s":20}
{"action":"done","summary":"jobs tested"}
MOCK
started=$(date +%s%N)
(cd "$workjobs" && LIMES_MOCK="$TMP/mockjobs.txt" LIMES_HOME="$workjobs/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session jobs "use a job" > "$TMP/jobs.out" 2> "$TMP/jobs.err")
finished=$(date +%s%N)
jobs_ms=$(( (finished - started) / 1000000 ))
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workjobs/.limes/sessions/jobs/transcript.json")
case $notes in
  *'[task 1] running'*) ok "spawning a background command returns a handle" ;;
  *) bad "no job handle in the transcript: $notes" ;;
esac
case $notes in
  *'task 1 running'*) ok "poll reports a running task" ;;
  *) bad "poll did not report the job running: $notes" ;;
esac
case $notes in
  *'task 1 exited with code 0'*) ok "wait reports how the task ended" ;;
  *) bad "wait did not report the exit: $notes" ;;
esac
check "the task's log carries its output" "part 3" \
  "$(tail -n 1 "$workjobs/.limes/sessions/jobs/log/tasks/1.out" 2>/dev/null)"
check "the background command did not block the turn" "yes" \
  "$([ "$jobs_ms" -lt 6000 ] && echo yes || echo no)"

# cancel kills the whole process group, grandchildren included
workcancel=$TMP/workcancel && mkdir -p "$workcancel"
cat > "$TMP/mockcancel.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'sleep 300 & echo $! > gc.pid; wait'","background":true,"timeout_s":60}
{"action":"exec","shell":"sleep 1","timeout_s":5}
{"action":"job","op":"cancel","id":1}
{"action":"done","summary":"cancel tested"}
MOCK
(cd "$workcancel" && LIMES_MOCK="$TMP/mockcancel.txt" LIMES_HOME="$workcancel/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session cancel "cancel a job" > "$TMP/cancel.out" 2> "$TMP/cancel.err")
gc=$(cat "$workcancel/gc.pid" 2>/dev/null || echo "")
if [ -z "$gc" ]; then
  bad "the background command never recorded its grandchild"
else
  state=$(awk -F') ' '{print substr($2,1,1)}' "/proc/$gc/stat" 2>/dev/null || echo GONE)
  case $state in
    GONE|Z) ok "cancel killed the job's process group (grandchild $state)" ;;
    *) bad "cancel left the grandchild running (state $state)"; kill -9 "$gc" 2>/dev/null || true ;;
  esac
fi

# a job's own deadline kills it without anyone polling
workdead=$TMP/workdead && mkdir -p "$workdead"
cat > "$TMP/mockdead.txt" <<'MOCK'
{"action":"exec","shell":"sleep 300","background":true,"timeout_s":1}
{"action":"exec","shell":"sleep 2","timeout_s":10}
{"action":"job","op":"poll","id":1}
{"action":"done","summary":"deadline tested"}
MOCK
(cd "$workdead" && LIMES_MOCK="$TMP/mockdead.txt" LIMES_HOME="$workdead/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session dead "job deadline" > "$TMP/dead.out" 2> "$TMP/dead.err")
check "a job deadline cancels it on its own" "yes" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$workdead/.limes/sessions/dead/transcript.json" | grep -q 'task 1 cancelled' && echo yes || echo no)"

# a session never leaves a live job behind
workleak=$TMP/workleak && mkdir -p "$workleak"
cat > "$TMP/mockleak.txt" <<'MOCK'
{"action":"exec","shell":"sleep 300","background":true,"timeout_s":600}
{"action":"done","summary":"left one running"}
MOCK
before=$(ps -eo cmd --no-headers | awk '$1=="sleep" && $2=="300"' | wc -l | tr -d ' ')
(cd "$workleak" && LIMES_MOCK="$TMP/mockleak.txt" LIMES_HOME="$workleak/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session leak "leave a job" > "$TMP/leak.out" 2> "$TMP/leak.err")
sleep 0.5
after=$(ps -eo cmd --no-headers | awk '$1=="sleep" && $2=="300"' | wc -l | tr -d ' ')
check "the session reclaimed its background jobs" "$before" "$after"

# an unknown id is an error, not a lie
workunknown=$TMP/workunknown && mkdir -p "$workunknown"
cat > "$TMP/mockunknown.txt" <<'MOCK'
{"action":"job","op":"poll","id":99}
{"action":"done","summary":"unknown tested"}
MOCK
(cd "$workunknown" && LIMES_MOCK="$TMP/mockunknown.txt" LIMES_HOME="$workunknown/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session unknown "poll nothing" > /dev/null 2>&1)
check "an unknown task id is a typed error" "yes" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$workunknown/.limes/sessions/unknown/transcript.json" | grep -q 'unknown task 99' && echo yes || echo no)"

# ---- what a task ended as survives the process -------------------------------------
# The handle is process-local; the record is not. A resumed session must be able to read how
# its background work ended instead of being told the id never existed.
workdur=$TMP/workdur && mkdir -p "$workdur"
cat > "$TMP/mockdur1.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"shell","spec":"echo done-work","timeout_s":10}
{"action":"task","op":"wait","id":1,"timeout_s":10}
{"action":"done","summary":"first run"}
MOCK
cat > "$TMP/mockdur2.txt" <<'MOCK'
{"action":"task","op":"poll","id":1}
{"action":"done","summary":"second run"}
MOCK
(cd "$workdur" && LIMES_MOCK="$TMP/mockdur1.txt" LIMES_HOME="$workdur/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session dur "start the work" > /dev/null 2>&1)
(cd "$workdur" && LIMES_MOCK="$TMP/mockdur2.txt" LIMES_HOME="$workdur/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session dur "ask again" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workdur/.limes/sessions/dur/transcript.json")
case $notes in
  *'task 1 exited with code 0'*) ok "a resumed session still knows how its task ended" ;;
  *) bad "the task's outcome was lost across the restart: $(printf '%s' "$notes" | tail -2)" ;;
esac

# ---- a task cut off by a crash is "unfinished", not "unknown" -----------------------
# The record says the process died mid-task; saying "never existed" would be a lie about work
# the model asked for, and the log file may still hold its output.
workcrash=$TMP/workcrash && mkdir -p "$workcrash"
cat > "$TMP/mockcrash1.txt" <<'MOCK'
{"action":"task","op":"spawn","kind":"shell","spec":"echo $$ > t.pid; exec sleep 60","timeout_s":120}
{"action":"exec","shell":"echo $$ > f.pid; exec sleep 47","timeout_s":60}
{"action":"done","summary":"never reached"}
MOCK
cat > "$TMP/mockcrash2.txt" <<'MOCK'
{"action":"task","op":"poll","id":1}
{"action":"done","summary":"asked after the crash"}
MOCK
(cd "$workcrash" && LIMES_MOCK="$TMP/mockcrash1.txt" LIMES_HOME="$workcrash/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session crash "start long work" > /dev/null 2>&1) &
crash_pid=$!
i=0
while [ $i -lt 200 ] && [ ! -f "$workcrash/t.pid" ]; do i=$((i + 1)); sleep 0.05; done
sleep 0.3
kill -9 "$crash_pid" 2>/dev/null || true
wait "$crash_pid" 2>/dev/null || true
kill -9 "$(cat "$workcrash/t.pid" 2>/dev/null || echo 0)" 2>/dev/null || true
kill -9 "$(cat "$workcrash/f.pid" 2>/dev/null || echo 0)" 2>/dev/null || true
(cd "$workcrash" && LIMES_MOCK="$TMP/mockcrash2.txt" LIMES_HOME="$workcrash/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session crash "ask again" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workcrash/.limes/sessions/crash/transcript.json")
case $notes in
  *'the session process stopped before this task finished'*)
    ok "a task cut off by a crash is reported as unfinished" ;;
  *'unknown task 1'*)
    bad "a crashed task was reported as never existing" ;;
  *) bad "a crashed task reported nothing useful: $(printf '%s' "$notes" | tail -2)" ;;
esac

# ---- cancelling a task the moment it is spawned ends it, not the table --------------
# The runner's abort handle is installed after the entry exists, so a cancel in that window
# has to stop the runner itself; otherwise a sub-agent keeps a whole model loop alive after
# being cancelled.
workc2=$TMP/workc2 && mkdir -p "$workc2"
cat > "$TMP/mockc2.txt" <<'MOCK'
@key=kid {"action":"exec","shell":"sleep 2; echo child-step","timeout_s":10}
@key=kid {"action":"done","summary":"child done"}
@key=parent {"action":"task","op":"spawn","kind":"agent","spec":"kid","workdir":null,"harness":"minimal"}
@key=parent {"action":"task","op":"cancel","id":1}
@key=parent {"action":"task","op":"wait","id":1,"timeout_s":3}
@key=parent {"action":"done","summary":"cancelled immediately"}
MOCK
(cd "$workc2" && LIMES_MOCK="$TMP/mockc2.txt" LIMES_HOME="$workc2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --allow-subagents --session c2 parent > /dev/null 2>&1)
check "cancelling a just-spawned sub-agent reports the cancel" "yes" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$workc2/.limes/sessions/c2/transcript.json" | grep -q 'task 1 cancelled' && echo yes || echo no)"
check "the cancelled sub-agent records that it was cancelled" "cancelled" \
  "$(jq -r '.status' "$workc2/.limes/sessions/c2/agents/agent-1/meta.json" 2>/dev/null || echo missing)"

# ---- a sub-agent cut off by a crash stops claiming to be running --------------------
# The child's own meta.json is what a person reads when asking what that agent was doing.
# A crashed parent used to leave it saying "running" for good.
worksc=$TMP/worksc && mkdir -p "$worksc"
cat > "$TMP/mocksc.txt" <<'MOCK'
@key=kid {"action":"exec","shell":"echo $$ > k.pid; exec sleep 51","timeout_s":120}
@key=kid {"action":"done","summary":"never"}
@key=parent3 {"action":"task","op":"spawn","kind":"agent","spec":"kid","workdir":null,"harness":"minimal"}
@key=parent3 {"action":"exec","shell":"echo $$ > f.pid; exec sleep 47","timeout_s":60}
@key=parent3 {"action":"done","summary":"never"}
MOCK
cat > "$TMP/mocksc2.txt" <<'MOCK'
@key=parent4 {"action":"done","summary":"asked after the crash"}
MOCK
(cd "$worksc" && LIMES_MOCK="$TMP/mocksc.txt" LIMES_HOME="$worksc/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --allow-subagents --session sc parent3 \
  > /dev/null 2>&1) &
sc_pid=$!
i=0
while [ $i -lt 200 ] && [ ! -f "$worksc/.limes/sessions/sc/agents/agent-1/meta.json" ]; do
  i=$((i + 1)); sleep 0.05
done
sleep 0.4
kill -9 "$sc_pid" 2>/dev/null || true
wait "$sc_pid" 2>/dev/null || true
kill -9 "$(cat "$worksc/k.pid" 2>/dev/null || echo 0)" 2>/dev/null || true
kill -9 "$(cat "$worksc/f.pid" 2>/dev/null || echo 0)" 2>/dev/null || true
(cd "$worksc" && LIMES_MOCK="$TMP/mocksc2.txt" LIMES_HOME="$worksc/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --allow-subagents --session sc parent4 \
  > /dev/null 2>&1)
check "a sub-agent cut off by a crash stops saying it is running" "failed" \
  "$(jq -r '.status' "$worksc/.limes/sessions/sc/agents/agent-1/meta.json" 2>/dev/null || echo missing)"

# the concurrent-job cap holds
workcap=$TMP/workcap && mkdir -p "$workcap"
i=1
: > "$TMP/mockcap.txt"
while [ $i -le 10 ]; do
  printf '{"action":"exec","shell":"sleep 60","background":true,"timeout_s":600}\n' >> "$TMP/mockcap.txt"
  i=$((i + 1))
done
printf '{"action":"done","summary":"cap tested"}\n' >> "$TMP/mockcap.txt"
(cd "$workcap" && LIMES_MOCK="$TMP/mockcap.txt" LIMES_HOME="$workcap/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session cap "too many jobs" > /dev/null 2>&1)
check "the ninth concurrent job is refused" "2" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$workcap/.limes/sessions/cap/transcript.json" | grep -c 'too many running tasks')"

# ---- a resumed session keeps its record: start time, total turns, total spend --------
workresume=$TMP/workresume && mkdir -p "$workresume"
cat > "$TMP/mockresume.txt" <<'MOCK'
{"action":"exec","shell":"printf one > a.txt","timeout_s":5}
{"action":"exec","shell":"printf two > b.txt","timeout_s":5}
{"action":"done","summary":"finished after resume"}
MOCK
(cd "$workresume" && LIMES_MOCK="$TMP/mockresume.txt" LIMES_MOCK_USAGE="1000,200,0" \
  LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_HOME="$workresume/.limes" LIMES_MAX_TURNS=1 \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session resumed "start" >/dev/null 2>&1 || true)
first_started=$(jq -r .started "$workresume/.limes/sessions/resumed/meta.json")
first_turns=$(jq -r .turns "$workresume/.limes/sessions/resumed/meta.json")
first_tokens=$(jq -r .in_tokens "$workresume/.limes/sessions/resumed/meta.json")
sleep 1
(cd "$workresume" && LIMES_MOCK="$TMP/mockresume.txt" LIMES_MOCK_USAGE="1000,200,0" \
  LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_HOME="$workresume/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session resumed "continue" >/dev/null 2>&1)
second_started=$(jq -r .started "$workresume/.limes/sessions/resumed/meta.json")
second_turns=$(jq -r .turns "$workresume/.limes/sessions/resumed/meta.json")
second_tokens=$(jq -r .in_tokens "$workresume/.limes/sessions/resumed/meta.json")
check "a resumed session keeps its start time" "$first_started" "$second_started"
check "a resumed session adds to its turn count" "4" "$second_turns"
check "a resumed session adds to its token count" "4000" "$second_tokens"
check "a finished session records when it finished" "yes" \
  "$(jq -r 'if .finished then "yes" else "no" end' "$workresume/.limes/sessions/resumed/meta.json")"

# ---- an interrupt is recorded and stops what is running ----------------------------
# A foreground command's group must be stopped too: dropping the future kills only the
# child the host spawned, so a `make` tree would otherwise survive a Ctrl-C.
workint=$TMP/workint && mkdir -p "$workint"
cat > "$TMP/mockint.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'sleep 300 & echo $! > gc.pid; wait'","timeout_s":120}
{"action":"done","summary":"never"}
MOCK
(cd "$workint" && LIMES_MOCK="$TMP/mockint.txt" LIMES_HOME="$workint/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session int "interrupt me" > /dev/null 2>&1) &
interrupted=$!
sleep 2
kill -INT "$interrupted" 2>/dev/null || true
set +e
wait "$interrupted"
int_rc=$?
set -e
check "an interrupt exits with the SIGINT code" "130" "$int_rc"
check "an interrupt is recorded as interrupted" "interrupted" \
  "$(jq -r .status "$workint/.limes/sessions/int/meta.json")"
gc=$(cat "$workint/gc.pid" 2>/dev/null || echo "")
if [ -z "$gc" ]; then
  bad "the interrupted command never recorded its grandchild"
else
  state=$(awk -F') ' '{print substr($2,1,1)}' "/proc/$gc/stat" 2>/dev/null || echo GONE)
  case $state in
    GONE|Z) ok "an interrupt stops the in-flight command's group (grandchild $state)" ;;
    *) bad "an interrupt left the in-flight command's grandchild running (state $state)"; kill -9 "$gc" 2>/dev/null || true ;;
  esac
fi

# ---- a command can be stopped the moment its output shows the failure ----------------
# A build that fails in the first seconds should end in the first seconds, not wait for its
# deadline: the host watches the output while the command runs.
workstop=$TMP/workstop && mkdir -p "$workstop"
cat > "$TMP/mockstop.txt" <<'MOCK'
{"action":"exec","shell":"for i in $(seq 1 100); do echo line $i; sleep 0.1; done","stop_on":"line 5","timeout_s":60}
{"action":"done","summary":"stopped early"}
MOCK
started=$(date +%s%N)
(cd "$workstop" && LIMES_MOCK="$TMP/mockstop.txt" LIMES_HOME="$workstop/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session stop "stop early" > "$TMP/stop.out" 2> "$TMP/stop.err")
finished=$(date +%s%N)
stop_ms=$(( (finished - started) / 1000000 ))
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workstop/.limes/sessions/stop/transcript.json")
case $notes in
  *'[stopped early: output matched "line 5"]'*) ok "the command was stopped by its output pattern" ;;
  *) bad "no early-stop marker in: $notes" ;;
esac
if [ "$stop_ms" -lt 3000 ]; then
  ok "the early stop took ${stop_ms} ms, not the command's 10 s"
else
  bad "the early stop took ${stop_ms} ms; the pattern did not stop it promptly"
fi

# a pattern that never appears must not change the outcome
worknomatch=$TMP/worknomatch && mkdir -p "$worknomatch"
cat > "$TMP/mocknomatch.txt" <<'MOCK'
{"action":"exec","shell":"echo all good; exit 0","stop_on":"never-appears","timeout_s":10}
{"action":"done","summary":"ran to completion"}
MOCK
(cd "$worknomatch" && LIMES_MOCK="$TMP/mocknomatch.txt" LIMES_HOME="$worknomatch/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session nomatch "no match" > /dev/null 2>&1)
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$worknomatch/.limes/sessions/nomatch/transcript.json")
case $notes in
  *'[stopped early'*) bad "an unmatched pattern still reported an early stop" ;;
  *'all good'*) ok "an unmatched pattern lets the command finish normally" ;;
  *) bad "the command's output is missing: $notes" ;;
esac

# the stop must take the process tree with it
workstoptree=$TMP/workstoptree && mkdir -p "$workstoptree"
cat > "$TMP/mockstoptree.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'sleep 30888 & echo ready; sleep 30999'","stop_on":"ready","timeout_s":60}
{"action":"done","summary":"tree stopped"}
MOCK
(cd "$workstoptree" && LIMES_MOCK="$TMP/mockstoptree.txt" LIMES_HOME="$workstoptree/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session stoptree "stop a tree" > /dev/null 2>&1)
sleep 0.3
check "an early stop kills the command's process tree" "0" \
  "$(ps -eo cmd --no-headers | awk '($1=="sleep" && ($2=="30888" || $2=="30999"))' | wc -l | tr -d ' ')"

# ---- the host owns its whole descendant tree (subreaper + sweep) --------------------
# A command that calls `setsid` leaves its process group, so the deadline's group kill
# misses it. The host is a subreaper, so the orphan is reparented to it, and a sweep kills
# and reaps anything no command owns.
workesc=$TMP/workesc && mkdir -p "$workesc"
# These three run with LIMES_ISOLATE_COMMANDS=0: an isolated command dies with its own
# PID namespace, which is a stronger guarantee but exercises none of the subreaper sweep.
# The isolated path is covered by tests/isolation_tests.sh.
#
# The escapee timestamps itself, so "reclaimed" can be checked for *promptness*: a sweep
# that only ran at session end would let it tick for the whole session.
cat > "$TMP/mockesc.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'setsid bash -c \"while true; do date +%s.%N >> esc.ticks; sleep 0.05; done\" & echo $! > esc.pid; wait'","timeout_s":1}
{"action":"exec","shell":"sleep 2","timeout_s":10}
{"action":"done","summary":"escape tested"}
MOCK
(cd "$workesc" && LIMES_ISOLATE_COMMANDS=0 LIMES_MOCK="$TMP/mockesc.txt" LIMES_HOME="$workesc/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session escape "leave a setsid child" \
  > "$TMP/escape.out" 2> "$TMP/escape.err")
esc=$(cat "$workesc/esc.pid" 2>/dev/null || echo "")
if [ -z "$esc" ]; then
  bad "the escaping command never recorded its pid"
else
  if [ -d "/proc/$esc" ]; then
    bad "a setsid escapee survived the session (pid $esc)"
    kill -9 "$esc" 2>/dev/null || true
  else
    ok "a setsid escapee was reclaimed, not left behind"
  fi
fi
if [ -s "$workesc/esc.ticks" ]; then
  first=$(head -1 "$workesc/esc.ticks")
  last=$(tail -1 "$workesc/esc.ticks")
  span=$(awk -v f="$first" -v l="$last" 'BEGIN{printf "%.2f", l-f}')
  if awk -v s="$span" 'BEGIN{exit !(s < 2.8)}'; then
    ok "the escapee was reclaimed right after its deadline (${span}s of ticks)"
  else
    bad "the escapee kept running for ${span}s; the sweep is too late"
  fi
else
  bad "the escapee never ticked, so the promptness check cannot run"
fi
check "no stray of the escape is still running" "0" \
  "$(ps -eo cmd --no-headers | awk '$1=="sleep" && $2=="30333"' | wc -l | tr -d ' ')"
case $(cat "$TMP/escape.err") in
  *'reclaimed'*) ok "the host reports what it reclaimed, on stderr" ;;
  *) bad "the host said nothing about the stray it took: $(cat "$TMP/escape.err")" ;;
esac

# the sweep must not touch commands the session is actually running
worksafe=$TMP/worksafe && mkdir -p "$worksafe"
cat > "$TMP/mocksafe.txt" <<'MOCK'
{"action":"exec","shell":"sleep 2; echo job-done","background":true,"timeout_s":30}
{"action":"exec","shell":"true","timeout_s":5}
{"action":"exec","shell":"bash -c 'setsid sleep 30444 & echo $! > esc.pid; wait'","timeout_s":1}
{"action":"job","op":"wait","id":1,"timeout_s":30}
{"action":"done","summary":"job survived"}
MOCK
(cd "$worksafe" && LIMES_MOCK="$TMP/mocksafe.txt" LIMES_HOME="$worksafe/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session safe "sweep safely" \
  > "$TMP/safe.out" 2> "$TMP/safe.err")
check "a running background job is not swept" "yes" \
  "$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
     "$worksafe/.limes/sessions/safe/transcript.json" | grep -q 'task 1 exited with code 0' && echo yes || echo no)"

# killing a stray hands its children to the host, so the sweep must cascade
workcas=$TMP/workcas && mkdir -p "$workcas"
cat > "$TMP/mockcas.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'setsid bash -c \"sleep 30555; sleep 30666\" & echo $! > esc.pid; wait'","timeout_s":1}
{"action":"done","summary":"cascade tested"}
MOCK
(cd "$workcas" && LIMES_ISOLATE_COMMANDS=0 LIMES_MOCK="$TMP/mockcas.txt" LIMES_HOME="$workcas/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session cascade "cascade" \
  > /dev/null 2>&1)
check "the sweep cascades through the escapee's children" "0" \
  "$(ps -eo cmd --no-headers | awk '($1=="sleep" && ($2=="30555" || $2=="30666"))' | wc -l | tr -d ' ')"

# an interrupt takes them too
workint2=$TMP/workint2 && mkdir -p "$workint2"
cat > "$TMP/mockint2.txt" <<'MOCK'
{"action":"exec","shell":"bash -c 'setsid sleep 30777 & echo $! > esc.pid; wait'","timeout_s":120}
{"action":"done","summary":"never"}
MOCK
(cd "$workint2" && LIMES_ISOLATE_COMMANDS=0 LIMES_MOCK="$TMP/mockint2.txt" LIMES_HOME="$workint2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session int2 "interrupt an escape" \
  > /dev/null 2>&1) &
intpid=$!
sleep 2
kill -INT "$intpid" 2>/dev/null || true
set +e
wait "$intpid"
set -e
sleep 0.3
check "an interrupt reclaims setsid escapees too" "0" \
  "$(ps -eo cmd --no-headers | awk '$1=="sleep" && $2=="30777"' | wc -l | tr -d ' ')"

# the ownership model is visible
check "doctor reports the process ownership model" "yes" \
  "$("$LIMES_BIN" doctor 2>/dev/null | grep -qE 'processes: (subreaper|pid 1)' && echo yes || echo no)"

# ---- a person can talk to a running session ----------------------------------------
# The human's write surface is inbox.jsonl (append-only); the guest drains it at a turn
# boundary. The transcript is the model's surface, so the human never writes there. This
# session writes the *legacy* location (`<session>/inbox.jsonl`) on purpose: P0-2 moved the
# inbox to `<session>/human/inbox.jsonl`, and a session that predates the move must still be
# drained, so this is the compatibility check.
workhuman=$TMP/workhuman && mkdir -p "$workhuman"
cat > "$TMP/mockhuman.txt" <<'MOCK'
{"action":"exec","shell":"sleep 3","timeout_s":30}
{"action":"exec","shell":"sleep 1","timeout_s":30}
{"action":"done","summary":"finished after human input"}
MOCK
(cd "$workhuman" && LIMES_MOCK="$TMP/mockhuman.txt" LIMES_HOME="$workhuman/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session human "long task" \
  > "$TMP/human.out" 2> "$TMP/human.err") &
human_pid=$!
sleep 1.2
printf '请改用 make -j4\n' >> "$workhuman/.limes/sessions/human/inbox.jsonl"
wait "$human_pid" || true
check "the run finished after the human spoke" "finished after human input" "$(cat "$TMP/human.out")"
check "the human's message reached the model" "1" \
  "$(jq -r '[.[] | select(.content | startswith("[human]"))] | length' \
     "$workhuman/.limes/sessions/human/transcript.json" | tr -d ' ')"
check "the human's words were kept verbatim" "yes" \
  "$(jq -r '[.[] | select(.content | startswith("[human]")) | .content] | join("")' \
     "$workhuman/.limes/sessions/human/transcript.json" | grep -q 'make -j4' && echo yes || echo no)"
check "the inbox is not consumed by the run" "yes" \
  "$([ -f "$workhuman/.limes/sessions/human/inbox.jsonl" ] && echo yes || echo no)"

# ---- P0-2: the model's commands cannot speak as the human ---------------------------
# The inbox path used to be exported to every command as $LIMES_INBOX, so a command could
# append a line the host drained as "[human] ..." — the model forging a person. The variable
# is gone from the command environment (even when the deployment exports it for its own
# writer, which the decoy below checks); only the host and the writer know the path.
workforge=$TMP/workforge && mkdir -p "$workforge"
cat > "$TMP/mockforge.txt" <<'MOCK'
{"action":"exec","shell":"printenv LIMES_INBOX || echo LIMES_INBOX-unset","timeout_s":10}
{"action":"exec","shell":"echo '{\"pwned\":1}' >> \"$LIMES_INBOX\"","timeout_s":10}
{"action":"done","summary":"tried to forge a human"}
MOCK
(cd "$workforge" && LIMES_MOCK="$TMP/mockforge.txt" LIMES_HOME="$workforge/.limes" \
  LIMES_INBOX="$TMP/decoy-inbox.jsonl" LIMES_HUMAN_DIR="$TMP/decoy-human" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session forge "forge a human" \
  > "$TMP/forge.out" 2> "$TMP/forge.err") || true
forged=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workforge/.limes/sessions/forge/transcript.json")
case $forged in
  *'LIMES_INBOX-unset'*) ok "a command no longer sees \$LIMES_INBOX" ;;
  *) bad "a command still sees \$LIMES_INBOX: $forged" ;;
esac
case $forged in
  *'[exit 1]'*) ok "writing the inbox through \$LIMES_INBOX fails" ;;
  *) bad "the old forge command did not fail: $forged" ;;
esac
check "the model cannot forge a human message" "0" \
  "$(jq -r '[.[] | select(.content | startswith("[human]"))] | length' \
     "$workforge/.limes/sessions/forge/transcript.json" | tr -d ' ')"
check "the forge attempt created no inbox file" "no" \
  "$([ -e "$workforge/.limes/sessions/forge/inbox.jsonl" ] && echo yes || echo no)"
check "an exported inbox path is not inherited by commands" "no" \
  "$([ -e "$TMP/decoy-inbox.jsonl" ] && echo yes || echo no)"

# The host's own read side: a line appended at `<session>/human/inbox.jsonl` — the new
# location, which no command was told — still arrives as a `[human] ...` message.
workhuman2=$TMP/workhuman2 && mkdir -p "$workhuman2"
cat > "$TMP/mockhuman2.txt" <<'MOCK'
{"action":"exec","shell":"sleep 3","timeout_s":30}
{"action":"exec","shell":"sleep 1","timeout_s":30}
{"action":"done","summary":"finished after the isolated human spoke"}
MOCK
(cd "$workhuman2" && LIMES_MOCK="$TMP/mockhuman2.txt" LIMES_HOME="$workhuman2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session human2 "long task" \
  > "$TMP/human2.out" 2> "$TMP/human2.err") &
human2_pid=$!
sleep 1.2
mkdir -p "$workhuman2/.limes/sessions/human2/human"
printf 'the inbox moved and still works\n' >> "$workhuman2/.limes/sessions/human2/human/inbox.jsonl"
wait "$human2_pid" || true
check "the run finished after the isolated human spoke" "finished after the isolated human spoke" \
  "$(cat "$TMP/human2.out")"
check "the message in the isolated inbox reached the model" "1" \
  "$(jq -r '[.[] | select(.content | startswith("[human]"))] | length' \
     "$workhuman2/.limes/sessions/human2/transcript.json" | tr -d ' ')"

# ...and `LIMES_HUMAN_DIR` moves the whole surface out of the session directory, which is
# what a deployment mounts read-only for the agent (P0-3).
workdir2=$TMP/workdir2 && mkdir -p "$workdir2" "$TMP/humandir"
cat > "$TMP/mockdir2.txt" <<'MOCK'
{"action":"exec","shell":"sleep 3","timeout_s":30}
{"action":"exec","shell":"sleep 1","timeout_s":30}
{"action":"done","summary":"finished after the moved human spoke"}
MOCK
(cd "$workdir2" && LIMES_MOCK="$TMP/mockdir2.txt" LIMES_HOME="$workdir2/.limes" \
  LIMES_HUMAN_DIR="$TMP/humandir" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session moved "long task" > "$TMP/dir2.out" 2> "$TMP/dir2.err") &
dir2_pid=$!
sleep 1.2
printf 'through LIMES_HUMAN_DIR\n' >> "$TMP/humandir/inbox.jsonl"
wait "$dir2_pid" || true
check "LIMES_HUMAN_DIR is where the host reads the human from" "1" \
  "$(jq -r '[.[] | select(.content | startswith("[human]"))] | length' \
     "$workdir2/.limes/sessions/moved/transcript.json" | tr -d ' ')"

# ---- a person can stop the command that is running ---------------------------------
# Touching <session>/stop kills the running command's group and returns exit 130 as a
# normal tool result: the run continues, the model sees what happened.
workstop2=$TMP/workstop2 && mkdir -p "$workstop2"
cat > "$TMP/mockstop2.txt" <<'MOCK'
{"action":"exec","shell":"sleep 30","timeout_s":60}
{"action":"done","summary":"continued after stop"}
MOCK
(cd "$workstop2" && LIMES_MOCK="$TMP/mockstop2.txt" LIMES_HOME="$workstop2/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session stop2 "long command" \
  > "$TMP/stop2.out" 2> "$TMP/stop2.err") &
stop_pid=$!
sleep 1
touch "$workstop2/.limes/sessions/stop2/stop"
wait "$stop_pid" || true
check "a stopped command does not end the run" "continued after stop" "$(cat "$TMP/stop2.out")"
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$workstop2/.limes/sessions/stop2/transcript.json")
case $notes in
  *'[stopped by the human]'*) ok "the model is told the command was stopped by a person" ;;
  *) bad "no human-stop marker in the transcript: $notes" ;;
esac
case $notes in
  *'[exit 130]'*) ok "the stopped command reports exit 130" ;;
  *) bad "the stopped command did not report exit 130" ;;
esac
check "the stopped command left no process behind" "0" \
  "$(ps -eo cmd --no-headers | awk '$1=="sleep" && $2=="30"' | wc -l | tr -d ' ')"

# ---- the pure kernel is still reachable in-process ---------------------------------
smoke=$(LIMES_KERNEL="$KERNEL" "$LIMES_BIN" kernel version 2>&1)
case $smoke in
  *'limes-kernel'*) ok "the embedded host still runs the kernel fixture" ;;
  *) bad "the embedded host cannot run the kernel fixture: $smoke" ;;
esac

# ---- a cancelled sub-agent always leaves a readable record --------------------------
# In its own file because it loops: the race has two halves (a cancel landing before the
# runner's first step, and a cancel of a task still queued behind another sub-agent).
if ! LIMES_BIN="$LIMES_BIN" LIMES_AGENT_COMPONENT="$AGENT" sh "$ROOT/tests/cancel_race_tests.sh"; then
  fails=$((fails + 1))
fi

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all host checks passed"; else echo "$fails host check(s) failed"; exit 1; fi
