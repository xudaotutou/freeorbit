#!/bin/sh
# Command-level process isolation: a command must not be able to see or signal the runtime.
#
# The runtime puts each command in its own user+PID namespace when the host allows it
# (`busybox unshare`, or util-linux `unshare`). Two things follow, and both are checked
# here: the command cannot reach this process, and when the host forbids nested namespaces
# the run degrades to the shared namespace instead of failing.
#
# The strong assertion (a process outside is invisible) only runs where nested namespaces
# are permitted — a container or a host with unprivileged user namespaces. Where they are
# not, the same check runs in the other direction: the fallback must be visible and
# reported, which is what proves the degradation is honest rather than accidental.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# One session that runs a single command and reports what it saw. A process started here,
# in this shell, is the thing the command must (or must not) be able to reach. The command
# writes its answer to a file: grepping the transcript would also match the command text.
run_probe() { # isolation ("auto"/"0"), name
  work=$TMP/$2 && mkdir -p "$work"
  cat > "$TMP/$2.mock" <<MOCK
{"action":"exec","shell":"if kill -0 $OUTSIDER 2>/dev/null; then echo VISIBLE > probe.txt; else echo HIDDEN > probe.txt; fi","timeout_s":10}
{"action":"done","summary":"probe done"}
MOCK
  (cd "$work" && LIMES_ISOLATE_COMMANDS="$1" LIMES_MOCK="$TMP/$2.mock" \
    LIMES_HOME="$work/.limes" LIMES_AGENT_COMPONENT="$AGENT" \
    "$LIMES_BIN" run --session probe "probe isolation" > "$work/out" 2> "$work/err")
  cat "$work/probe.txt" 2>/dev/null || echo "(no probe result)"
}

mode=$("$LIMES_BIN" doctor 2>/dev/null | sed -n 's/^commands:  //p')
case $mode in
  "own PID namespace"|"shared PID namespace") ok "doctor reports the command isolation mode ($mode)" ;;
  *) bad "doctor has no command-isolation line (got: $mode)" ;;
esac

# A process that exists outside the command's namespace. `sleep` is used because it is in
# every image and stays put without holding any of our pipes.
sleep 120 &
OUTSIDER=$!
trap 'kill $OUTSIDER 2>/dev/null || true; remove_tmp "$TMP"' EXIT

saw=$(run_probe auto visible)
if [ "$mode" = "own PID namespace" ]; then
  check "an isolated command cannot see the runtime's process tree" "HIDDEN" "$saw"
else
  check "without nested namespaces the fallback is honest (shared, visible)" "VISIBLE" "$saw"
fi

# Forcing it off must give the shared namespace regardless of what the host permits.
forced=$(LIMES_ISOLATE_COMMANDS=0 "$LIMES_BIN" doctor 2>/dev/null | sed -n 's/^commands:  //p')
check "LIMES_ISOLATE_COMMANDS=0 forces the shared namespace" "shared PID namespace" "$forced"
saw_off=$(run_probe 0 forced)
check "a forced-off command sees the shared process tree" "VISIBLE" "$saw_off"

# Isolation must not soften the deadline: the whole group still dies, including a child
# that tried to leave the group.
work=$TMP/group && mkdir -p "$work"
cat > "$TMP/group.mock" <<'MOCK'
{"action":"exec","shell":"bash -c 'setsid sleep 31111 & sleep 31112'","timeout_s":1}
{"action":"done","summary":"deadline tested"}
MOCK
(cd "$work" && LIMES_MOCK="$TMP/group.mock" LIMES_HOME="$work/.limes" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session probe "deadline" \
  > /dev/null 2>&1) || true
left=$(ps -eo cmd --no-headers | awk '$1=="sleep" && ($2=="31111" || $2=="31112")' | wc -l | tr -d ' ')
check "the deadline still kills the whole group under isolation" "0" "$left"

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all isolation checks passed"; else echo "$fails isolation check(s) failed"; exit 1; fi
