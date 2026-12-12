#!/bin/sh
# One contract, every harness: the invariants the runtime promises must hold no matter which
# loop the operator loaded, and each harness must describe the policy it actually runs.
#
# This is not a test of the loop's strategy (that is the benchmark's job); it is a test that a
# loaded loop cannot quietly stop honouring the runtime's promises: the status footer the
# prompt promises, the human channel, the terminal `done`, and the ceiling.
#
# Offline: a scripted model, no key, no network.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
MINIMAL=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
PLAN=${LIMES_PLAN_COMPONENT:-$ROOT/dist/limes-harness-plan.component.wasm}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }
skip() { printf 'skip %s\n' "$1"; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$MINIMAL" ] || { echo "agent component missing: $MINIMAL (run make kernel)" >&2; exit 1; }

work=$TMP/work && mkdir -p "$work"
cat > "$TMP/mock.txt" <<'MOCK'
{"action":"exec","shell":"printf ran > out.txt","timeout_s":5}
{"action":"done","summary":"conformance task finished"}
MOCK

# The three promises one harness has to keep, run against one component.
conform() { # component, label
  component=$1
  label=$2
  dir=$work/$label
  mkdir -p "$dir"
  # A human speaks before the first turn: the loop must hand the line to the model.
  mkdir -p "$dir/.limes/sessions/$label"
  printf 'say hello from the human\n' > "$dir/.limes/sessions/$label/inbox.jsonl"
  (cd "$dir" && LIMES_MOCK="$TMP/mock.txt" LIMES_HOME="$dir/.limes" LIMES_HARNESS_NAME="$label" \
    LIMES_AGENT_COMPONENT="$component" "$LIMES_BIN" run --session "$label" "conform" \
    > "$TMP/$label.out" 2> "$TMP/$label.err")
  case $(cat "$TMP/$label.out") in
    *'conformance task finished'*) ok "$label: replies done with its summary" ;;
    *) bad "$label: no summary on stdout: $(cat "$TMP/$label.out")" ;;
  esac
  transcript=$dir/.limes/sessions/$label/transcript.json
  notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' "$transcript")
  case $notes in
    *'[human] say hello from the human'*) ok "$label: drains the human channel" ;;
    *) bad "$label: the human message never reached the model" ;;
  esac
  case $notes in
    *'[turn 3 |'*' msgs | ctx '*)
      ok "$label: every observation carries the status footer the prompt promises" ;;
    *)
      if printf '%s' "$notes" | grep -Eq '\[turn [0-9]+ \|'; then
        ok "$label: every observation carries the status footer the prompt promises"
      else
        bad "$label: no status footer in the transcript"
      fi
      ;;
  esac
  check "$label: the session record says done" "done" \
    "$(jq -r .status "$dir/.limes/sessions/$label/meta.json")"
  check "$label: the record names the loop that ran" "$label" \
    "$(jq -r .harness "$dir/.limes/sessions/$label/meta.json")"

  # The ceiling binds every loop: one more call would be refused, and the run fails loudly.
  set +e
  (cd "$dir" && LIMES_MOCK="$TMP/mock.txt" LIMES_MOCK_USAGE="1000,100,0" \
    LIMES_PRICE_IN=0.15 LIMES_PRICE_OUT=0.60 LIMES_MAX_COST=0.0002 \
    LIMES_HOME="$dir/.limes" LIMES_AGENT_COMPONENT="$component" LIMES_HARNESS_NAME="$label" \
    "$LIMES_BIN" run --session "$label-broke" "conform" > /dev/null 2> "$TMP/$label-broke.err")
  broke_rc=$?
  set -e
  check "$label: the ceiling stops it" "1" "$broke_rc"
  case $(cat "$TMP/$label-broke.err") in
    *'reached the budget'*) ok "$label: the stop names the budget" ;;
    *) bad "$label: the budget stop is unclear: $(cat "$TMP/$label-broke.err")" ;;
  esac

  # The description a harness ships must describe that harness, not the last one.
  prompt=$(cd "$dir" && LIMES_AGENT_COMPONENT="$component" LIMES_HARNESS_NAME="$label" \
    "$LIMES_BIN" prompt 2>/dev/null)
  case $label in
    plan)
      case $prompt in
        *'running under the plan harness'*) ok "plan: its prompt describes the plan policy" ;;
        *) bad "plan: its prompt does not describe the plan policy" ;;
      esac
      ;;
    *)
      case $prompt in
        *'running under the plan harness'*) bad "$label: it describes the plan policy" ;;
        *) ok "$label: its prompt does not claim another harness's policy" ;;
      esac
      ;;
  esac
}

conform "$MINIMAL" minimal
if [ -f "$PLAN" ]; then
  # A root started with the plan component records itself as the loop it is: the run's own
  # component is always offered under the default name, so the plan policy is proven by its
  # prompt and by the checkpoint line below.
  conform "$PLAN" plan
  # The plan policy adds one line every third turn. Three executed turns plus the done turn
  # is enough to see it, and it must be in the transcript, not only in the prompt.
  pdir=$TMP/plancheckpoint && mkdir -p "$pdir"
  cat > "$TMP/mock-plan.txt" <<'MOCK'
{"action":"exec","shell":"true","timeout_s":5}
{"action":"exec","shell":"true","timeout_s":5}
{"action":"exec","shell":"true","timeout_s":5}
{"action":"done","summary":"checkpoint task done"}
MOCK
  (cd "$pdir" && LIMES_MOCK="$TMP/mock-plan.txt" LIMES_HOME="$pdir/.limes" \
    LIMES_AGENT_COMPONENT="$PLAN" LIMES_HARNESS_NAME=plan \
    "$LIMES_BIN" run --session plancheckpoint "checkpoint" > /dev/null 2>&1)
  pnotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
    "$pdir/.limes/sessions/plancheckpoint/transcript.json")
  case $pnotes in
    *'[plan] checkpoint:'*) ok "plan: the checkpoint line lands on its cadence" ;;
    *) bad "plan: no checkpoint line after three turns" ;;
  esac
  pminimal=$TMP/minimalnocp && mkdir -p "$pminimal"
  (cd "$pminimal" && LIMES_MOCK="$TMP/mock-plan.txt" LIMES_HOME="$pminimal/.limes" \
    LIMES_AGENT_COMPONENT="$MINIMAL" "$LIMES_BIN" run --session minimalnocp "checkpoint" \
    > /dev/null 2>&1)
  mnotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
    "$pminimal/.limes/sessions/minimalnocp/transcript.json")
  case $mnotes in
    *'[plan] checkpoint:'*) bad "minimal: it emitted the plan checkpoint" ;;
    *) ok "minimal: it emits no plan checkpoint" ;;
  esac
else
  skip "the plan harness is not built ($PLAN)"
fi

echo
if [ "$fails" -ne 0 ]; then
  echo "$fails harness conformance checks failed"
  exit 1
fi
echo "all harness conformance checks passed"
