#!/bin/sh
# Run the whole matrix: configs x tasks x rounds. Writes JSON lines to stdout.
#
#   BENCH_BIN=... BENCH_COMPONENT=... bench/run-all.sh > bench/results.jsonl
#
# env: BENCH_ROUNDS (default 3), BENCH_CONFIGS (default "default fixed30"),
#      BENCH_TASKS (default: every directory under bench/tasks), BENCH_WORK, LIMES_*
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
BENCH_ROUNDS=${BENCH_ROUNDS:-3}
BENCH_CONFIGS=${BENCH_CONFIGS:-default fixed30}
BENCH_WORK=${BENCH_WORK:-$HERE/work}
export BENCH_WORK

if [ -z "${BENCH_TASKS:-}" ]; then
  BENCH_TASKS=$(ls "$HERE/tasks")
fi

echo "# bench on $(hostname), $(date -u +%Y-%m-%dT%H:%M:%SZ), model ${LIMES_MODEL:-?}, rounds $BENCH_ROUNDS" >&2

for config in $BENCH_CONFIGS; do
  for task in $BENCH_TASKS; do
    round=1
    while [ "$round" -le "$BENCH_ROUNDS" ]; do
      sh "$HERE/run.sh" "$config" "$task" "$round" /dev/stdout
      # Space runs apart too: the per-process pacing resets when a run ends.
      sleep "${BENCH_GAP_S:-3}"
      round=$((round + 1))
    done
  done
done
