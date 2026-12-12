#!/bin/sh
# One benchmark run: setup a task in a fresh directory, let the agent work, verify, record.
#
# usage: run.sh <config> <task> <round> <out.jsonl>
#   config: default | fixed30
# env: BENCH_BIN, BENCH_COMPONENT, BENCH_WORK, BENCH_ROUNDS(not here), ORBIT_API_*
set -eu

config=${1:?config}
task=${2:?task}
round=${3:?round}
out=${4:?out jsonl}

BENCH_BIN=${BENCH_BIN:?set BENCH_BIN to the orbitd binary}
BENCH_COMPONENT=${BENCH_COMPONENT:?set BENCH_COMPONENT to the agent component}
BENCH_WORK=${BENCH_WORK:-$(pwd)/bench/work}
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
TASK_DIR="$HERE/tasks/$task"
[ -d "$TASK_DIR" ] || { echo "no such task: $task" >&2; exit 1; }

work="$BENCH_WORK/$config/$task/r$round"
rm -rf "$work"
mkdir -p "$work"
cd "$work"
sh "$TASK_DIR/setup.sh" >/dev/null 2>&1

prompt=$(cat "$TASK_DIR/task.txt")
max_turns=20
[ -f "$TASK_DIR/max_turns" ] && max_turns=$(cat "$TASK_DIR/max_turns")

# The fixed-cutoff arm: a real, enforced 30 s ceiling plus the instruction a harness with a
# hardcoded timeout would give. The default arm gets neither.
if [ "$config" = "fixed30" ]; then
  export ORBIT_MAX_COMMAND_TIMEOUT=30
  prompt="Every command you run must use timeout_s=30. If a command has not finished when it returns, poll with short commands until the work is complete.

$prompt"
fi

# An arm may prepend instructions of its own (the harness-selection arms do: one arm tells
# the model that delegating to another loop is allowed). The task text stays last.
if [ -n "${BENCH_PROMPT_PREFIX:-}" ]; then
  prompt="$BENCH_PROMPT_PREFIX

$prompt"
fi

started=$(date +%s%N)
rc=0
ORBIT_HOME="$work/.orbit" \
ORBIT_WORKDIR="$work" \
ORBIT_AGENT_COMPONENT="$BENCH_COMPONENT" \
ORBIT_MAX_TURNS="$max_turns" \
ORBIT_LLM_RETRIES="${ORBIT_LLM_RETRIES:-2}" \
  "$BENCH_BIN" run --session bench ${BENCH_RUN_ARGS:-} "$prompt" \
    > "$work/agent.out" 2> "$work/agent.err" || rc=$?
finished=$(date +%s%N)
wall_ms=$(( (finished - started) / 1000000 ))

ok=0
sh "$TASK_DIR/verify.sh" >/dev/null 2>&1 && ok=1

meta="$work/.orbit/sessions/bench/meta.json"
turns=0; in_tokens=0; out_tokens=0; cost=0; status="missing"
if [ -f "$meta" ]; then
  stats=$(python3 -c '
import json, sys
try:
    m = json.load(open(sys.argv[1]))
except Exception:
    m = {}
print(m.get("turns", 0), m.get("in_tokens", 0), m.get("out_tokens", 0),
      m.get("cost_usd", 0), m.get("status", "missing"),
      m.get("harness", ""), m.get("component_sha256", ""))
' "$meta")
  set -- $stats
  turns=$1; in_tokens=$2; out_tokens=$3; cost=$4; status=$5; harness=$6; component_sha=$7
fi

delegated=$(find "$work/.orbit/sessions/bench/agents" -name meta.json 2>/dev/null | wc -l | tr -d ' ')
child_harnesses=$(find "$work/.orbit/sessions/bench/agents" -name meta.json 2>/dev/null -exec   python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("harness","?"))' {} \; 2>/dev/null   | sort | uniq -c | tr '\n' ';')

python3 - "$config" "$task" "$round" "$ok" "$rc" "$wall_ms" "$turns" "$in_tokens" "$out_tokens" "$cost" "$status" "$harness" "$component_sha" "$delegated" "$child_harnesses" >> "$out" <<'PY'
import json, sys
(config, task, round_, ok, rc, wall_ms, turns, in_tok, out_tok, cost, status,
 harness, component_sha, delegated, child_harnesses) = sys.argv[1:16]
print(json.dumps({
    "config": config,
    "task": task,
    "round": int(round_),
    "ok": int(ok),
    "exit": int(rc),
    "wall_ms": int(wall_ms),
    "turns": int(turns),
    "in_tokens": int(in_tok),
    "out_tokens": int(out_tok),
    "cost_usd_reported": float(cost),
    "status": status,
    "harness": harness,
    "component_sha256": component_sha,
    "delegated": int(delegated),
    "child_harnesses": child_harnesses,
}))
PY

# progress goes to stderr: stdout is the JSONL of results
printf '%s/%s r%s ok=%s turns=%s wall=%sms\n' "$config" "$task" "$round" "$ok" "$turns" "$wall_ms" >&2
