#!/bin/sh
# Offline tests for the CLI surface: sessions, show, ship/adopt, the session lock, and the
# kernel fixture. Everything is scripted; no key, no network, no container.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
KERNEL=${LIMES_KERNEL:-$ROOT/tests/fixtures/limes-kernel.component.wasm}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

# check <name> <expected> <actual>
check() {
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi
}

[ -f "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }
export LIMES_AGENT_COMPONENT="$AGENT" LIMES_KERNEL="$KERNEL"

cat > "$TMP/mock.txt" <<'MOCK'
{"action":"exec","shell":"printf 'artifact\n' > out.txt","timeout_s":10}
{"action":"done","summary":"wrote out.txt"}
MOCK

# ---- the component is the brain: a pinned hash must match ----------------------------
# Unset means "accept what is here" (the local loop needs that). Set means the file the
# process is about to trust must be the one the operator meant.
right=$(sha256sum "$AGENT" 2>/dev/null | cut -d' ' -f1)
pin=$TMP/pin && mkdir -p "$pin"
rc=0
(cd "$pin" && LIMES_AGENT_SHA256=deadbeef LIMES_HOME="$pin/.limes" LIMES_MOCK="$TMP/mock.txt" \
  "$LIMES_BIN" run --session wrong "x" > "$pin/out" 2> "$pin/err") || rc=$?
check "a wrong pinned hash refuses to start" "1" "$rc"
case "$(cat "$pin/err" 2>/dev/null)" in
  *LIMES_AGENT_SHA256*) ok "the refusal names the pin" ;;
  *) bad "the refusal does not name the pin: $(cat "$pin/err" 2>/dev/null)" ;;
esac
("$LIMES_BIN" doctor 2>&1 | grep -q "sha256:" && echo yes) > "$TMP/doc" 2>/dev/null || true
check "doctor prints the component hash" "yes" "$(cat "$TMP/doc")"
rc=0
(cd "$pin" && LIMES_AGENT_SHA256="$right" LIMES_HOME="$pin/.limes2" LIMES_MOCK="$TMP/mock.txt" \
  "$LIMES_BIN" run --session ok "x" > "$pin/out2" 2> "$pin/err2") || rc=$?
check "the right hash runs" "0" "$rc"

# ---- one run, one session ------------------------------------------------------------
node1=$TMP/node1 && mkdir -p "$node1"
(cd "$node1" && LIMES_HOME="$node1/.limes" LIMES_MOCK="$TMP/mock.txt" \
  "$LIMES_BIN" run --session demo "write a file" > "$TMP/run.out" 2> "$TMP/run.err")
check "one run reports its summary" "wrote out.txt" "$(cat "$TMP/run.out")"
check "the session landed under sessions/<id>" "yes" \
  "$([ -f "$node1/.limes/sessions/demo/transcript.json" ] && echo yes || echo no)"
check "meta.json records the outcome" "done" \
  "$(jq -r .status "$node1/.limes/sessions/demo/meta.json")"
check "meta.json counts the turns" "2" "$(jq -r .turns "$node1/.limes/sessions/demo/meta.json")"

# ---- sessions and show ---------------------------------------------------------------
list=$(cd "$node1" && LIMES_HOME="$node1/.limes" "$LIMES_BIN" sessions)
case $list in
  demo*done*) ok "sessions lists the session with its status" ;;
  *) bad "sessions did not list the session: $list" ;;
esac
shown=$(cd "$node1" && LIMES_HOME="$node1/.limes" "$LIMES_BIN" show demo)
check "show prints the task" "write a file" "$(printf '%s' "$shown" | jq -r .task)"

# ---- stdout is the summary; stderr is progress --------------------------------------
# A person reading a terminal and a script reading a pipe want different things, so the run
# keeps them apart and both are checked here.
check "the summary is the whole of stdout" "wrote out.txt" "$(cat "$TMP/run.out")"
case $(cat "$TMP/run.err") in
  *"limes: turn 1"*) ok "progress goes to stderr, one line per turn" ;;
  *) bad "no turn progress on stderr: $(head -2 "$TMP/run.err")" ;;
esac
case $(cat "$TMP/run.err") in
  *'limes: $ '*"out.txt"*) ok "progress names the command that is running" ;;
  *) bad "progress does not show the command: $(head -3 "$TMP/run.err")" ;;
esac
quiet=$TMP/quiet && mkdir -p "$quiet"
(cd "$quiet" && LIMES_MOCK="$TMP/mock.txt" LIMES_HOME="$quiet/.limes" LIMES_QUIET=1 \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session q "x" > /dev/null 2> "$quiet/err")
check "LIMES_QUIET=1 leaves stderr empty" "0" "$(wc -l < "$quiet/err" | tr -d ' ')"

# ---- a session id is one path component, not a path ---------------------------------
# `adopt` takes its id from the bundle's own manifest, i.e. from another machine, and it
# deletes the destination before writing: an unchecked id is an arbitrary write and a delete.
esc=$TMP/escape && mkdir -p "$esc"
outside=$TMP/outside-target && mkdir -p "$outside" && echo keep > "$outside/keep.txt"
for bad in "" ".." "../x" "a/b" ".hidden"; do
  set +e
  (cd "$esc" && LIMES_HOME="$esc/.limes" LIMES_MOCK=/dev/null \
    "$LIMES_BIN" run --session "$bad" "x" > /dev/null 2> "$TMP/bad.err")
  rc=$?
  set -e
  check "a session id of \"$bad\" is refused" "1" "$rc"
done
case $(cat "$TMP/bad.err") in
  *"session id"*) ok "the refusal names the session id" ;;
  *) bad "the refusal is unclear: $(cat "$TMP/bad.err")" ;;
esac
check "nothing was created outside the sessions directory" "no" \
  "$([ -e "$TMP/x" ] && echo yes || echo no)"

# a bundle that names a traversal must not land, and must not delete the target
mkdir -p "$TMP/evilbundle"
printf '{"session":"../../%s","files":{}}' "$(basename "$outside")" > "$TMP/evilbundle/manifest.json"
tar czf "$TMP/evil.limespack" -C "$TMP/evilbundle" manifest.json
set +e
(cd "$TMP" && LIMES_HOME="$TMP/node/.limes" "$LIMES_BIN" adopt "$TMP/evil.limespack" > /dev/null 2> "$TMP/evil.err")
evil_rc=$?
set -e
check "a bundle naming a traversal is refused" "1" "$evil_rc"
check "the traversal target was not deleted" "keep" "$(cat "$outside/keep.txt" 2>/dev/null)"

# ---- errors carry their cause -------------------------------------------------------
set +e
(cd "$TMP" && "$LIMES_BIN" adopt "$TMP/does-not-exist.limespack" > /dev/null 2> "$TMP/cause.err")
set -e
case $(cat "$TMP/cause.err") in
  *"No such file or directory"*) ok "an error names the underlying cause, not just the action" ;;
  *) bad "the cause is missing from: $(cat "$TMP/cause.err")" ;;
esac

# ---- show renders time for a person ---------------------------------------------------
started=$(cd "$node1" && LIMES_HOME="$node1/.limes" "$LIMES_BIN" show demo | jq -r .started)
case $started in
  *epoch:*) bad "show prints a raw epoch: $started" ;;
  [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T*) ok "show prints a readable timestamp" ;;
  *) bad "show printed an unexpected time: $started" ;;
esac

# ---- machine-readable session listing ----------------------------------------------
json=$(cd "$node1" && LIMES_HOME="$node1/.limes" "$LIMES_BIN" sessions --json)
check "sessions --json is valid JSON" "demo" "$(printf '%s' "$json" | jq -r '.[0].session')"
check "sessions --json carries the status" "done" "$(printf '%s' "$json" | jq -r '.[0].status')"

# ---- a second task is refused, not silently run as a fleet ---------------------------
set +e
(cd "$node1" && LIMES_HOME="$node1/.limes" LIMES_MOCK="$TMP/mock.txt" \
  "$LIMES_BIN" run "task A" "task B" > "$TMP/two.out" 2> "$TMP/two.err")
two_rc=$?
set -e
check "two positional tasks are refused" "1" "$two_rc"
case $(cat "$TMP/two.err") in
  *"one session"*|*"one task"*) ok "the refusal explains the one-session rule" ;;
  *) bad "the refusal is unclear: $(cat "$TMP/two.err")" ;;
esac

# ---- ship and adopt move a session between nodes --------------------------------------
(cd "$node1" && LIMES_HOME="$node1/.limes" "$LIMES_BIN" ship demo "$TMP/demo.limespack" > /dev/null)
check "ship writes a bundle" "yes" "$([ -s "$TMP/demo.limespack" ] && echo yes || echo no)"
node2=$TMP/node2 && mkdir -p "$node2"
(cd "$node2" && LIMES_HOME="$node2/.limes" "$LIMES_BIN" adopt "$TMP/demo.limespack" > "$TMP/adopt.out")
check "adopt unpacks the session" "demo" "$(cd "$node2" && LIMES_HOME="$node2/.limes" "$LIMES_BIN" sessions | cut -f1)"
check "the adopted transcript is intact" "yes" \
  "$([ -s "$node2/.limes/sessions/demo/transcript.json" ] && echo yes || echo no)"
# The record travels with the bundle, so the node that receives it can still answer which
# loop ran the session and which bytes that was.
check "the adopted record keeps the harness that ran it" "minimal" \
  "$(cd "$node2" && LIMES_HOME="$node2/.limes" "$LIMES_BIN" show demo | jq -r .harness)"
check "the adopted record keeps the component digest" "$(sha256sum "$AGENT" | cut -d' ' -f1)" \
  "$(cd "$node2" && LIMES_HOME="$node2/.limes" "$LIMES_BIN" show demo | jq -r .component_sha256)"

# a damaged bundle must be refused, not half-unpacked
head -c 40 "$TMP/demo.limespack" > "$TMP/bad.limespack"
set +e
(cd "$node2" && LIMES_HOME="$node2/.limes" "$LIMES_BIN" adopt "$TMP/bad.limespack" > /dev/null 2>&1)
bad_rc=$?
set -e
check "a truncated bundle is refused" "1" "$bad_rc"
check "the refused bundle left no session behind" "yes" \
  "$([ -d "$node2/.limes/sessions/bad" ] && echo no || echo yes)"

# ---- one session has one owner --------------------------------------------------------
cat > "$TMP/slow.txt" <<'MOCK'
{"action":"exec","shell":"sleep 2; echo slow","timeout_s":10}
{"action":"done","summary":"slow done"}
MOCK
(cd "$node1" && LIMES_HOME="$node1/.limes" LIMES_MOCK="$TMP/slow.txt" \
  "$LIMES_BIN" run --session busy "hold the lock" > "$TMP/lock.out" 2> "$TMP/lock.err") &
holder=$!
sleep 0.5
set +e
(cd "$node1" && LIMES_HOME="$node1/.limes" LIMES_MOCK="$TMP/slow.txt" \
  "$LIMES_BIN" run --session busy "second owner" > "$TMP/lock2.out" 2> "$TMP/lock2.err")
lock_rc=$?
set -e
wait "$holder" || true
check "a second owner of one session is refused" "1" "$lock_rc"
case $(cat "$TMP/lock2.err") in
  *"already open"*) ok "the refusal names the lock" ;;
  *) bad "the refusal does not mention the lock: $(cat "$TMP/lock2.err")" ;;
esac
check "the first owner still finished" "slow done" "$(cat "$TMP/lock.out")"

# ---- prompt and version come from the component ---------------------------------------
check "prompt comes from the component" "yes" \
  "$(cd "$node1" && "$LIMES_BIN" prompt 2>/dev/null | head -1 | grep -q 'minimal cloud runtime' && echo yes || echo no)"
check "version names the kernel" "yes" \
  "$("$LIMES_BIN" version 2>/dev/null | grep -q 'limes-kernel' && echo yes || echo no)"

# ---- doctor tells the truth about where the credential is --------------------------
# These two lines are the difference between "the key is somewhere" and "the model's own
# commands can read it": the diagnostic has to say which situation a run is in.
dirty=$(cd "$node1" && LIMES_API_KEY=sk-test-value LIMES_MODEL=m "$LIMES_BIN" doctor 2>/dev/null)
case $dirty in
  *'credential: key in this process'*)
    ok "doctor reports a key held by this process" ;;
  *) bad "doctor did not report the key: $(printf '%s' "$dirty" | grep credential)" ;;
esac
case $dirty in
  *"model's commands"*'can read'*/proc/*)
    ok "doctor warns that the model can read this environment" ;;
  *) bad "doctor did not warn about the exposure: $(printf '%s' "$dirty" | grep warning)" ;;
esac

clean=$(cd "$node1" && LIMES_LLM_PROXY=1 LIMES_MODEL=m "$LIMES_BIN" doctor 2>/dev/null)
case $clean in
  *'credential: no key here (credential gateway)'*)
    ok "doctor reports gateway mode as keyless" ;;
  *) bad "doctor did not report gateway mode: $(printf '%s' "$clean" | grep credential)" ;;
esac
case $clean in
  *"model's commands"*)
    bad "gateway mode claims an exposure it does not have" ;;
  *) ok "gateway mode prints no exposure warning" ;;
esac

# ---- the terminal door: watch, say, stop ------------------------------------------------
#
# Three small commands: they need no service, no token and no browser, so they work over SSH
# where only files and `limes` exist — and they write the human channel through the same
# function the console API uses, so a message cannot land in a file the host never reads.
WATCH_HOME="$TMP/terminal"
mkdir -p "$WATCH_HOME"
cat > "$TMP/terminal-mock.txt" <<'MOCK'
{"action":"exec","shell":"echo watched-command","timeout_s":5}
{"action":"done","summary":"one watched command"}
MOCK
( cd "$TMP" && LIMES_MOCK="$TMP/terminal-mock.txt" LIMES_HOME="$WATCH_HOME" \
    LIMES_AGENT_COMPONENT="$AGENT" LIMES_WORKDIR="$TMP" \
    "$LIMES_BIN" run --session term "watch me" > /dev/null 2>&1 )

watched=$(LIMES_HOME="$WATCH_HOME" timeout 20 "$LIMES_BIN" watch term 2>&1); rc=$?
check "watch exits when the session is finished" "0" "$rc"
case "$watched" in
  *'$ echo watched-command'*) ok "watch prints the command the host ran" ;;
  *) bad "watch did not print the command: $watched" ;;
esac
case "$watched" in
  *'watch me'*) ok "watch starts with the task the session was given" ;;
  *) bad "watch did not print the task: $watched" ;;
esac
# The run's own summary (what `limes run` prints) is not a transcript row: the timeline has
# the model's action, the command and the turn status, not the host's closing sentence.
case "$watched" in
  *'[turn 1 |'*) ok "watch prints the turn status line" ;;
  *) bad "watch did not print the status line" ;;
esac
stdout_json=$(LIMES_HOME="$WATCH_HOME" timeout 20 "$LIMES_BIN" watch term --json 2>/dev/null | head -1)
check "watch --json emits one object per row" "yes" \
  "$(printf '%s' "$stdout_json" | jq -e 'has("seq") and has("kind") and has("detail")' >/dev/null 2>&1 && echo yes || echo no)"

# say: the default shape (a session started by hand)
LIMES_HOME="$WATCH_HOME" "$LIMES_BIN" say term "use make -j4" > /dev/null 2>&1
check "say appends one line to the session's inbox" "use make -j4" \
  "$(cat "$WATCH_HOME/sessions/term/human/inbox.jsonl" 2>/dev/null)"
# say: the launched shape must win when it exists, or the message goes where the host never reads
mkdir -p "$WATCH_HOME/human/term"
LIMES_HOME="$WATCH_HOME" "$LIMES_BIN" say term "second message" > /dev/null 2>&1
check "say uses the launched human channel when it exists" "second message" \
  "$(cat "$WATCH_HOME/human/term/inbox.jsonl" 2>/dev/null)"
check "the old path is left untouched once the channel moved" "1" \
  "$(wc -l < "$WATCH_HOME/sessions/term/human/inbox.jsonl" | tr -d ' ')"
check "say refuses a session id that leaves the directory" "yes" \
  "$(LIMES_HOME="$WATCH_HOME" "$LIMES_BIN" say ../etc "x" 2>&1 | grep -qi 'invalid\|separator\|dot' && echo yes || echo no)"

# stop: a file, which is what the host watches
LIMES_HOME="$WATCH_HOME" "$LIMES_BIN" stop term > /dev/null 2>&1
check "stop creates the stop file" "yes" \
  "$([ -f "$WATCH_HOME/sessions/term/stop" ] && echo yes || echo no)"
check "stop still refuses a traversal" "yes" \
  "$(LIMES_HOME="$WATCH_HOME" "$LIMES_BIN" stop ../etc 2>&1 | grep -qi 'invalid\|separator\|dot' && echo yes || echo no)"

# ---- the kernel fixture is still drivable ---------------------------------------------
check "kernel step compiles a command" "exec" \
  "$("$LIMES_BIN" kernel step 1 10 1000 '{"action":"exec","shell":"ls","timeout_s":5}' | jq -r .action)"
check "kernel prompt is the agent's prompt" "yes" \
  "$("$LIMES_BIN" kernel prompt | grep -q 'minimal cloud runtime' && echo yes || echo no)"

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all cli checks passed"; else echo "$fails cli check(s) failed"; exit 1; fi
