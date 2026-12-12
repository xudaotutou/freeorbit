#!/bin/sh
# Cancelling a sub-agent must always leave a readable, terminal record.
#
# The agent driver thread runs one sub-agent at a time (`run_agent` awaits its runner), so a
# second agent task waits in the queue while the first runs. Cancelling the queued one used
# to write nothing at all: `cancel` only rewrote an existing `agents/agent-N/meta.json`, the
# driver later aborted the queued runner before its first step (so it never created one), and
# the finish guard had no file to rewrite either. The task table said "cancelled", the ledger
# had a start line, and the record a person reads was missing.
#
# This exercises that window directly: no machine load is needed to hit it, which is what
# makes it a regression test rather than a flake. Every iteration also cancels the first
# sub-agent the moment it is spawned, so both halves of the race are covered in one run.
#
# Usage: LIMES_BIN=... LIMES_AGENT_COMPONENT=... sh tests/cancel_race_tests.sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
ITERATIONS=${CANCEL_RACE_ITERATIONS:-20}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# A status a person can act on: the task is over, or at least the record says it is unknown.
# "running" is the answer that must never be left behind by a cancel; a missing file is
# worse than "unknown", because the ledger says the task existed.
terminal() {
  case $1 in
    cancelled|done|failed|interrupted|unknown) return 0 ;;
    *) return 1 ;;
  esac
}

i=1
while [ "$i" -le "$ITERATIONS" ]; do
  work=$TMP/w$i && mkdir -p "$work"
  cat > "$TMP/mock$i.txt" <<'MOCK'
@key=slow {"action":"exec","shell":"sleep 2; echo slow-step","timeout_s":10}
@key=slow {"action":"done","summary":"slow child done"}
@key=quick {"action":"exec","shell":"echo quick-step","timeout_s":10}
@key=quick {"action":"done","summary":"quick child done"}
@key=parent {"action":"task","op":"spawn","kind":"agent","spec":"slow","workdir":null,"harness":"minimal"}
@key=parent {"action":"task","op":"spawn","kind":"agent","spec":"quick","workdir":null,"harness":"minimal"}
@key=parent {"action":"task","op":"cancel","id":2}
@key=parent {"action":"task","op":"cancel","id":1}
@key=parent {"action":"done","summary":"cancelled both"}
MOCK
  (cd "$work" && LIMES_MOCK="$TMP/mock$i.txt" LIMES_HOME="$work/.limes" \
    LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --allow-subagents --session c$i parent \
    > "$TMP/out$i" 2> "$TMP/err$i") || {
      bad "iteration $i: the parent run failed (exit $?)"
      i=$((i + 1)); continue
    }
  sess=$work/.limes/sessions/c$i
  ledger=$sess/log/tasks/index.jsonl
  # Read the records immediately after the run exits: no grace period, no retry.
  if [ ! -f "$ledger" ]; then
    bad "iteration $i: no task ledger at $ledger"
    i=$((i + 1)); continue
  fi

  # The ledger is the document of record: every agent task it started must have a readable
  # meta.json, and that record must state a terminal outcome.
  agents=$(jq -r 'select(.event == "start" and .kind == "agent") | .at' "$ledger" | sort -u | wc -l | tr -d ' ')
  check "iteration $i: the ledger records both agent tasks" "2" "$agents"
  for at in $(jq -r 'select(.event == "start" and .kind == "agent") | .at' "$ledger" | sort -u); do
    meta=$sess/$at/meta.json
    if [ ! -f "$meta" ]; then
      bad "iteration $i: $at is in the ledger but has no meta.json"
      continue
    fi
    status=$(jq -r '.status // "none"' "$meta" 2>/dev/null || echo unreadable)
    if ! terminal "$status"; then
      bad "iteration $i: $at says [$status] after being cancelled"
    fi
  done

  # The queued agent never ran a step, so its one true answer is "cancelled". The agent
  # cancelled while it was starting may legitimately have finished first.
  queued=$(jq -r '.status // "none"' "$sess/agents/agent-2/meta.json" 2>/dev/null || echo missing)
  check "iteration $i: the queued agent records that it was cancelled" "cancelled" "$queued"

  # The table and the transcript agree that the cancel took effect.
  notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
    "$sess/transcript.json" 2>/dev/null || echo "")
  case $notes in
    *'task 1 cancelled'*'task 2 cancelled'*|*'task 2 cancelled'*'task 1 cancelled'*) : ;;
    *) bad "iteration $i: the transcript does not report both cancels" ;;
  esac

  i=$((i + 1))
done

# A process killed between the cancel and the runner's own wake-up must still have left the
# record, because cancel writes it synchronously before returning: nothing to wait for.
if [ "$fails" -eq 0 ]; then
  ok "$ITERATIONS cancel iterations all left a readable terminal record for every agent task"
else
  echo "$fails cancel-race check(s) failed"
fi
[ "$fails" -eq 0 ]
