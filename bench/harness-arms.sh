#!/bin/sh
# Three arms over the same tasks and the same model: is a harness the model picks when it
# delegates better than a fixed one?
#
#   minimal — the run's own loop, no delegation (`minimal` everywhere)
#   plan    — the plan policy as the root loop, no delegation
#   chosen  — the minimal root loop with sub-agents enabled and the `plan` harness offered,
#             told in one line that delegating to it is allowed. The model decides; the
#             record (`meta.json`, `tasks/index.jsonl`) says what it decided.
#
# This needs a real endpoint: it is the one experiment here that cannot be scripted, because
# the thing under test is the model's choice. Without ORBIT_API_KEY/ORBIT_MODEL it prints the
# command and exits 0, so `make check` never needs a key.
#
#   ORBIT_API_KEY=... ORBIT_MODEL=... bench/harness-arms.sh > bench/arms.jsonl
#   BENCH_TASKS="bugfix fizzbuzz" BENCH_ROUNDS=3 bench/harness-arms.sh
#
# enventory: BENCH_BIN, BENCH_COMPONENT (minimal), BENCH_PLAN_COMPONENT, BENCH_ROUNDS,
#           BENCH_TASKS, BENCH_WORK, BENCH_GAP_S, ORBIT_*
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/.." && pwd)
BENCH_BIN=${BENCH_BIN:-$ROOT/host/target/release/orbitd}
MINIMAL=${BENCH_COMPONENT:-$ROOT/dist/orbit-agent.component.wasm}
PLAN=${BENCH_PLAN_COMPONENT:-$ROOT/dist/orbit-harness-plan.component.wasm}
BENCH_ROUNDS=${BENCH_ROUNDS:-3}
BENCH_GAP_S=${BENCH_GAP_S:-3}
export BENCH_WORK=${BENCH_WORK:-$HERE/work-arms}

if [ ! -x "$BENCH_BIN" ] || [ ! -f "$MINIMAL" ]; then
  echo "build first: make host kernel (missing orbitd or the minimal component)" >&2
  exit 1
fi
if [ -z "${ORBIT_API_KEY:-}" ] && [ "${ORBIT_LLM_PROXY:-}" != "1" ]; then
  echo "skip harness arms: no ORBIT_API_KEY (or ORBIT_LLM_PROXY=1); this experiment needs a model" >&2
  exit 0
fi
if [ -z "${ORBIT_MODEL:-}" ]; then
  echo "skip harness arms: set ORBIT_MODEL as well" >&2
  exit 0
fi
if [ ! -f "$PLAN" ]; then
  echo "skip harness arms: the plan harness is not built ($PLAN; run make kernel)" >&2
  exit 0
fi

if [ -z "${BENCH_TASKS:-}" ]; then
  BENCH_TASKS=$(ls "$HERE/tasks")
fi

echo "# harness arms on $(hostname), $(date -u +%Y-%m-%dT%H:%M:%SZ), model ${ORBIT_MODEL:-?}, rounds $BENCH_ROUNDS" >&2

arm_minimal() {
  BENCH_COMPONENT="$MINIMAL" ORBIT_HARNESS_NAME=minimal "$@"
}
arm_plan() {
  BENCH_COMPONENT="$PLAN" ORBIT_HARNESS_NAME=plan "$@"
}
arm_chosen() {
  BENCH_COMPONENT="$MINIMAL" ORBIT_HARNESS_NAME=minimal \
    ORBIT_HARNESSES="plan=$PLAN" \
    BENCH_RUN_ARGS="--allow-subagents" \
    BENCH_PROMPT_PREFIX='For work that splits into independent subtasks you may spawn agent tasks with {"action":"task","op":"spawn","kind":"agent","harness":"plan","spec":"..."}; whoever you delegate to runs a planning loop. Delegation costs tokens on every turn, so use it only when splitting the work pays for itself.' "$@"
}

run_arm() { # arm-name, then the env assignment function
  arm=$1
  shift
  for task in $BENCH_TASKS; do
    round=1
    while [ "$round" -le "$BENCH_ROUNDS" ]; do
      "$@" sh "$HERE/run.sh" "$arm" "$task" "$round" /dev/stdout
      sleep "$BENCH_GAP_S"
      round=$((round + 1))
    done
  done
}

run_arm minimal arm_minimal
run_arm plan arm_plan
run_arm chosen arm_chosen
