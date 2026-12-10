#!/bin/sh
# Model-independent harness overhead: startup to the first call, per-command cost, resident
# memory of a session. Everything uses the mock model, so this measures the runtime.
#
# usage: BENCH_BIN=... BENCH_COMPONENT=... bench/overhead.sh
set -eu
BENCH_BIN=${BENCH_BIN:?set BENCH_BIN}
BENCH_COMPONENT=${BENCH_COMPONENT:?set BENCH_COMPONENT}
BIN=$BENCH_BIN
COMPONENT=$BENCH_COMPONENT
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT

now() { date +%s%N; }

run_script() { # dir, mock, task
  (cd "$1" && ORBIT_MOCK="$2" ORBIT_HOME="$1/.orbit" ORBIT_WORKDIR="$1" \
    ORBIT_AGENT_COMPONENT="$COMPONENT" "$BIN" run --session s "$3" >/dev/null 2>&1)
}

# ---- startup: process start, engine + component instantiation, one scripted call ------
printf '{"action":"done","summary":"ok"}\n' > "$W/one.jsonl"
i=0
times=""
while [ $i -lt 10 ]; do
  d="$W/start$i"; mkdir -p "$d"
  t0=$(now); run_script "$d" "$W/one.jsonl" startup; t1=$(now)
  times="$times $(( (t1 - t0) / 1000000 ))"
  i=$((i + 1))
done
median=$(printf '%s\n' $times | sort -n | sed -n '5p')
echo "startup_ms_median=$median   (10 runs, mock model, includes engine + component init)"

# ---- per-command overhead: 20 trivial commands in one session -------------------------
python3 - "$W/cmds.jsonl" <<'PY'
import json, sys
with open(sys.argv[1], "w") as f:
    for _ in range(20):
        f.write(json.dumps({"action": "exec", "shell": "true", "timeout_s": 5}) + "\n")
    f.write(json.dumps({"action": "done", "summary": "ok"}) + "\n")
PY
d="$W/percmd"; mkdir -p "$d"
t0=$(now); run_script "$d" "$W/cmds.jsonl" "twenty commands"; t1=$(now)
total=$(( (t1 - t0) / 1000000 ))
per=$(( (total - median) / 20 ))
echo "per_command_ms=$per   (20 commands: total ${total}ms minus startup ${median}ms)"

# ---- resident memory of one session waiting on a command -----------------------------
printf '{"action":"exec","shell":"sleep 1","timeout_s":5}\n{"action":"done","summary":"ok"}\n' > "$W/slow.jsonl"
d="$W/rss"; mkdir -p "$d"
# `exec` so the background pid *is* orbitd (a subshell would only report its own RSS).
(
  cd "$d"
  exec env ORBIT_MOCK="$W/slow.jsonl" ORBIT_HOME="$d/.orbit" ORBIT_WORKDIR="$d" \
    ORBIT_AGENT_COMPONENT="$COMPONENT" "$BIN" run --session s wait
) >/dev/null 2>&1 &
pid=$!
sleep 0.8
if [ -r "/proc/$pid/status" ]; then
  rss=$(awk '/VmHWM/{print $2}' "/proc/$pid/status")
  echo "session_peak_rss_kb=${rss:-?}"
else
  echo "session_peak_rss_kb=?"
fi
wait "$pid" 2>/dev/null || true

echo "component_bytes=$(wc -c < "$COMPONENT" | tr -d ' ')"
echo "binary_bytes=$(wc -c < "$BIN" | tr -d ' ')"

# ---- container, when this host has one ------------------------------------------------
if command -v podman >/dev/null 2>&1; then
  img=${BENCH_IMAGE:-freeorbit:dev}
  size=$(podman images --format '{{.Size}}' "$img" 2>/dev/null | head -1 || true)
  [ -n "$size" ] && echo "container_size=$size"
  if [ -n "$size" ]; then
    podman image exists "$img" 2>/dev/null && {
      t0=$(now)
      podman run --rm "$img" version >/dev/null 2>&1 || true
      t1=$(now)
      echo "container_start_ms=$(( (t1 - t0) / 1000000 ))   (podman run version, warm cache)"
    }
  fi
fi
