#!/bin/sh
# Cross-harness comparison: the same tasks, the same model, the same verifier.
#
#   CMD_API_KEY=... BENCH_BIN=... BENCH_COMPONENT=... sh bench/compare.sh
#
# Each harness runs non-interactively in its own fresh workdir:
#   limes  limes run
#   opencode   opencode run --auto --format json
#   pi         pi -p --mode json
#   cmd        cmd -p --yolo --output-format json      (Command Code)
#
# Every harness points at the Command Code Provider API with the same model, so differences
# are the harness, not the model. Output: JSON lines on stdout.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROUNDS=${ROUNDS:-3}
GAP=${GAP:-2}
CAP=${CAP:-900}
MODEL=${MODEL:-deepseek/deepseek-v4-flash}
WORK=${WORK:-/tmp/limes-compare}
BIN=${BENCH_BIN:?set BENCH_BIN}
COMPONENT=${BENCH_COMPONENT:?set BENCH_COMPONENT}
KEY=${CMD_API_KEY:?set CMD_API_KEY}
HARNESSES=${HARNESSES:-limes opencode pi cmd}
if [ -z "${TASKS:-}" ]; then TASKS=$(ls "$HERE/tasks"); fi
BASE=https://api.commandcode.ai/provider/v1

echo "# compare on $(hostname), $(date -u +%Y-%m-%dT%H:%M:%SZ), model $MODEL, rounds $ROUNDS" >&2

# Interleave the harnesses so a slow window of API latency lands on all of them rather than
# on whichever ran first. Within each (task, round) the order rotates.
rotate() { # list, round -> rotated list
  printf '%s\n' $1 | python3 -c '
import sys
items = [l.strip() for l in sys.stdin if l.strip()]
n = int(sys.argv[1]) % max(len(items), 1)
print(" ".join(items[n:] + items[:n]))
' "$2"
}

for task in $TASKS; do
  round=1
  while [ "$round" -le "$ROUNDS" ]; do
    for harness in $(rotate "$HARNESSES" $((round - 1))); do
      # `freeorbit` was the harness name before the rename: accept it so a saved v0.7.0
      # command still runs, but record the current name.
      case "$harness" in freeorbit) harness=limes ;; esac
      dir="$WORK/$harness/$task/r$round"
      rm -rf "$dir"; mkdir -p "$dir"
      cd "$dir"
      sh "$HERE/tasks/$task/setup.sh" >/dev/null 2>&1
      prompt=$(cat "$HERE/tasks/$task/task.txt")

      started=$(date +%s%N)
      rc=0
      case "$harness" in
        limes)
          timeout "$CAP" env LIMES_AGENT_COMPONENT="$COMPONENT" LIMES_HOME="$dir/.limes" \
            LIMES_WORKDIR="$dir" LIMES_API_BASE="$BASE" LIMES_API_KEY="$KEY" \
            LIMES_MODEL="$MODEL" LIMES_MAX_TURNS=20 LIMES_LLM_RETRIES=2 \
            "$BIN" run --session bench "$prompt" < /dev/null > agent.stdout 2> agent.stderr || rc=$?
          ;;
        opencode)
          timeout "$CAP" env CMD_API_KEY="$KEY" \
            opencode run --auto --format json --model "commandcode/$MODEL" "$prompt" \
            < /dev/null > out.jsonl 2> err.txt || rc=$?
          ;;
        pi)
          timeout "$CAP" env CMD_API_KEY="$KEY" \
            pi -p --provider commandcode --model "$MODEL" --mode json "$prompt" \
            < /dev/null > out.jsonl 2> err.txt || rc=$?
          ;;
        cmd)
          timeout "$CAP" env CMD_API_KEY="$KEY" \
            cmd -p --yolo -m "$MODEL" --output-format json "$prompt" \
            < /dev/null > out.jsonl 2> err.txt || rc=$?
          ;;
        *)
          echo "unknown harness: $harness" >&2; exit 1 ;;
      esac
      finished=$(date +%s%N)
      wall_ms=$(( (finished - started) / 1000000 ))

      ok=0
      sh "$HERE/tasks/$task/verify.sh" >/dev/null 2>&1 && ok=1
      metrics=$(python3 "$HERE/harness_metrics.py" "$harness" "$dir")

      python3 - "$harness" "$task" "$round" "$ok" "$rc" "$wall_ms" "$metrics" "$started" <<'PY'
import json, sys
harness, task, round_, ok, rc, wall_ms, metrics, started = sys.argv[1:9]
m = json.loads(metrics)
print(json.dumps({
    "harness": harness, "task": task, "round": int(round_),
    "ok": int(ok), "exit": int(rc), "wall_ms": int(wall_ms),
    "started_ns": int(started),
    "turns": m.get("turns", 0),
    "in_tokens": m.get("in_tokens", 0),
    "out_tokens": m.get("out_tokens", 0),
    "cache_read": m.get("cache_read", 0),
}))
PY
      printf '%s/%s r%s ok=%s turns=%s wall=%sms\n' "$harness" "$task" "$round" "$ok" \
        "$(python3 -c "import json,sys;print(json.loads(sys.argv[1]).get('turns',0))" "$metrics")" \
        "$wall_ms" >&2
      sleep "$GAP"
    done
    round=$((round + 1))
  done
done
