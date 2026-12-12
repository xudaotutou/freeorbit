#!/bin/sh
# Real-model smoke test: the end-to-end path the scripted mock cannot give.
#
# It is skipped (exit 0) unless LIMES_API_KEY is set, so it never blocks the offline loop
# or CI. Point it at any OpenAI-compatible endpoint:
#
#   export LIMES_API_KEY=...
#   export LIMES_MODEL=...                     # a model you may use
#   export LIMES_API_BASE=https://...          # optional, defaults to OpenAI
#   export LIMES_API_TAGS="user=me"            # optional, for gateways that require tags
#   make smoke-model
#
# The task is deliberately small and self-checking: the agent must write a file, so the test
# proves the whole path (transcript, tool call, model loop) rather than just connectivity.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}

if [ -z "${LIMES_API_KEY:-}" ]; then
  echo "skipped: set LIMES_API_KEY (and LIMES_MODEL) to run the real-model smoke test"
  exit 0
fi
if [ -z "${LIMES_MODEL:-}" ]; then
  echo "LIMES_MODEL is required when LIMES_API_KEY is set" >&2
  exit 1
fi
[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

task='Create a file named hello.txt in the current working directory whose content is exactly the word hi, then finish. Do not do anything else.'

echo "model: ${LIMES_MODEL}"
echo "endpoint: ${LIMES_API_BASE:-https://api.openai.com/v1}"
started=$(date +%s)

set +e
(cd "$work" && \
  LIMES_API_KEY="$LIMES_API_KEY" \
  LIMES_MODEL="$LIMES_MODEL" \
  LIMES_HOME="$work/.limes" \
  LIMES_WORKDIR="$work" \
  LIMES_AGENT_COMPONENT="$AGENT" \
  LIMES_PRICE_IN="${LIMES_PRICE_IN:-0}" \
  LIMES_PRICE_OUT="${LIMES_PRICE_OUT:-0}" \
  LIMES_MAX_TURNS="${LIMES_MAX_TURNS:-8}" \
  LIMES_MAX_COST="${LIMES_MAX_COST:-0.05}" \
  "$LIMES_BIN" run --session smoke "$task" > "$work/stdout" 2> "$work/stderr")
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

meta="$work/.limes/sessions/smoke/meta.json"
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
