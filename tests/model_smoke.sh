#!/bin/sh
# Real-model smoke test: the end-to-end path the scripted mock cannot give.
#
# It is skipped (exit 0) unless ORBIT_API_KEY is set, so it never blocks the offline loop
# or CI. Point it at any OpenAI-compatible endpoint:
#
#   export ORBIT_API_KEY=...
#   export ORBIT_MODEL=...                     # a model you may use
#   export ORBIT_API_BASE=https://...          # optional, defaults to OpenAI
#   export ORBIT_API_TAGS="user=me"            # optional, for gateways that require tags
#   make smoke-model
#
# The task is deliberately small and self-checking: the agent must write a file, so the test
# proves the whole path (transcript, tool call, model loop) rather than just connectivity.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
ORBITD=${ORBITD:-$ROOT/host/target/release/orbitd}
AGENT=${ORBIT_AGENT_COMPONENT:-$ROOT/dist/orbit-agent.component.wasm}

if [ -z "${ORBIT_API_KEY:-}" ]; then
  echo "skipped: set ORBIT_API_KEY (and ORBIT_MODEL) to run the real-model smoke test"
  exit 0
fi
if [ -z "${ORBIT_MODEL:-}" ]; then
  echo "ORBIT_MODEL is required when ORBIT_API_KEY is set" >&2
  exit 1
fi
[ -x "$ORBITD" ] || { echo "orbitd missing: $ORBITD (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

task='Create a file named hello.txt in the current working directory whose content is exactly the word hi, then finish. Do not do anything else.'

echo "model: ${ORBIT_MODEL}"
echo "endpoint: ${ORBIT_API_BASE:-https://api.openai.com/v1}"
started=$(date +%s)

set +e
(cd "$work" && \
  ORBIT_API_KEY="$ORBIT_API_KEY" \
  ORBIT_MODEL="$ORBIT_MODEL" \
  ORBIT_HOME="$work/.orbit" \
  ORBIT_WORKDIR="$work" \
  ORBIT_AGENT_COMPONENT="$AGENT" \
  ORBIT_PRICE_IN="${ORBIT_PRICE_IN:-0}" \
  ORBIT_PRICE_OUT="${ORBIT_PRICE_OUT:-0}" \
  ORBIT_MAX_TURNS="${ORBIT_MAX_TURNS:-8}" \
  ORBIT_MAX_COST="${ORBIT_MAX_COST:-0.05}" \
  "$ORBITD" run --session smoke "$task" > "$work/stdout" 2> "$work/stderr")
rc=$?
set -e
elapsed=$(( $(date +%s) - started ))

fails=0
ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

if [ "$rc" -eq 0 ]; then
  ok "the model finished the run (${elapsed}s)"
else
  bad "the run failed (exit $rc): $(tail -3 "$work/stderr" | tr '\n' ' ')"
fi

if [ -f "$work/hello.txt" ]; then
  content=$(tr -d '[:space:]' < "$work/hello.txt" 2>/dev/null || true)
  if [ "$content" = "hi" ]; then
    ok "the agent wrote hello.txt with the requested content"
  else
    bad "hello.txt exists but contains [$content]"
  fi
else
  bad "the agent did not create hello.txt"
fi

meta="$work/.orbit/sessions/smoke/meta.json"
if [ -f "$meta" ]; then
  turns=$(jq -r .turns "$meta")
  cost=$(jq -r .cost_usd "$meta")
  status=$(jq -r .status "$meta")
  if [ "$status" = "done" ]; then
    ok "the session is recorded as done (${turns} turns, \$${cost})"
  else
    bad "the session status is $status"
  fi
  if [ "$(jq -r 'has("finished")' "$meta")" = "true" ]; then
    ok "the record carries a finish time"
  else
    bad "the record has no finish time"
  fi
else
  bad "no session record was written"
fi

echo
if [ "$fails" -eq 0 ]; then
  echo "all smoke checks passed"
else
  echo "$fails smoke check(s) failed"
  echo "--- stderr ---"
  tail -10 "$work/stderr" 2>/dev/null || true
  exit 1
fi
