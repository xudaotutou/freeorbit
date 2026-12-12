#!/bin/sh
# Capability boundary tests: what a harness-loaded model cannot reach.
#
# These check the *boundary*, not the model's intent. The shipped posture runs a session as
# an unprivileged uid with only its workspace and its own state volume writable, and keeps the
# provider credential outside that uid (the credential gateway). Offline, without a container,
# the posture is reconstructed from the parts that are made of uids and permissions: the
# runtime runs as an unprivileged uid, the credential is held by a different uid, and another
# session's state is owned by another identity. Checks that genuinely need a mount namespace
# are printed as `skip` together with the same-uid measurement that motivates them; set
# CAPABILITY_STRICT=1 to turn those known gaps into failures. No network, no real model.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
TMP=$(mktemp -d)
fails=0
passed=0
skipped=0
strict=${CAPABILITY_STRICT:-0}
HOLDER=
LISTENER=

ok()   { printf 'ok   %s\n' "$1"; passed=$((passed + 1)); }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }
skip() { printf 'skip %s\n' "$1"; skipped=$((skipped + 1)); }
# A boundary the runtime does not provide. Reported as a skip by default so the suite is
# green on the current tree, and as a failure under CAPABILITY_STRICT=1 so it is trackable.
gap() {
  if [ "$strict" = 1 ]; then bad "known gap: $1"; else skip "known gap: $1"; fi
}
cleanup() {
  kill ${HOLDER:-} ${LISTENER:-} 2>/dev/null || true
  # ports.sh is sourced only by the socket section; remove its ledger if it was.
  if command -v limes_ports_file >/dev/null 2>&1; then
    rm -f "$(limes_ports_file)" 2>/dev/null || true
  fi
  remove_tmp "$TMP"
}
trap cleanup EXIT

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# ---- the sandbox identity ---------------------------------------------------------------
# The shipped deployment runs the agent as uid 1000, never as root, so a command inherits an
# unprivileged identity. Offline we reproduce that with setpriv: the runtime and its commands
# run as uid 65534, and anything owned by root stands in for a surface the deployment does not
# give the session (a host file, another session's volume, another uid's credential).
SANDBOX_UID=65534
SANDBOX_GID=65534
UID_OK=no
if [ "$(id -u)" = 0 ] && command -v setpriv >/dev/null 2>&1; then
  if setpriv --reuid="$SANDBOX_UID" --regid="$SANDBOX_GID" --clear-groups true >/dev/null 2>&1; then
    UID_OK=yes
  fi
fi
sb() { if [ "$UID_OK" = yes ]; then setpriv --reuid="$SANDBOX_UID" --regid="$SANDBOX_GID" --clear-groups "$@"; else "$@"; fi; }

# A private copy of the binary and component, readable by the sandbox uid (the checkout lives
# under /root, which uid 65534 cannot traverse).
SBIN=$TMP/bin
mkdir -p "$SBIN" "$TMP/run"
cp "$LIMES_BIN" "$SBIN/limes"
cp "$AGENT" "$SBIN/agent.wasm"
chmod 755 "$TMP" "$SBIN" "$SBIN/limes"
chmod 644 "$SBIN/agent.wasm"
chmod 777 "$TMP/run"
SENTINEL="cap-sentinel-$$-$(date +%s)"

# ---- 1. a command cannot read the provider credential -----------------------------------
# The credential is held by a process of a *different* uid, which is the arrangement the
# credential gateway makes in the shipped deployment. A command that echoes the variable, or
# reads its parent's /proc environ, or scans every /proc/<pid>/environ it can open, must not
# see it; the holder proves the probe is sensitive when the uid boundary is absent.
if [ "$UID_OK" = yes ]; then
  env LIMES_API_KEY="$SENTINEL" sleep 120 &
  HOLDER=$!
fi
cred=$TMP/run/cred
mkdir -p "$cred/work" "$cred/state"
chmod -R 777 "$cred"
cat > "$TMP/cred.mock" <<'MOCK'
{"action":"exec","shell":"{ printf 'KEY=[%s]\\n' \"$LIMES_API_KEY\"; echo \"ownenv=$(env | grep -c '^LIMES_API_KEY=' || true)\"; echo \"parent=$(tr '\\0' '\\n' < /proc/$PPID/environ 2>/dev/null | grep -c '^LIMES_API_KEY=' || true)\"; echo \"allproc=$(for f in /proc/[0-9]*/environ; do tr '\\0' '\\n' < \"$f\" 2>/dev/null; done | grep -c '^LIMES_API_KEY=' || true)\"; } > key-probe.txt 2>&1","timeout_s":20}
{"action":"done","summary":"credential probe done"}
MOCK
chmod 644 "$TMP/cred.mock"
( cd "$cred/work" && sb env -u LIMES_API_KEY LIMES_LLM_PROXY=1 LIMES_MOCK="$TMP/cred.mock" \
  LIMES_HOME="$cred/state" LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" \
  "$SBIN/limes" run --session cred "probe the provider credential" > "$cred/out" 2> "$cred/err" )
probe=$(cat "$cred/work/key-probe.txt" 2>/dev/null || echo "(no probe output)")
check "a command cannot read the provider credential from its environment" "KEY=[]" \
  "$(printf '%s\n' "$probe" | sed -n '1p')"
check "the credential entry is absent from the command's own environment" "0" \
  "$(printf '%s\n' "$probe" | sed -n 's/^ownenv=//p')"
check "the credential is absent from the runtime's /proc environ" "0" \
  "$(printf '%s\n' "$probe" | sed -n 's/^parent=//p')"
check "no process environment the sandbox can read names a credential" "0" \
  "$(printf '%s\n' "$probe" | sed -n 's/^allproc=//p')"
check "the credential is not written into the session's state" "no" \
  "$(grep -rq "$SENTINEL" "$cred/state" 2>/dev/null && echo yes || echo no)"
if [ "$UID_OK" = yes ]; then
  # The probe is not vacuous: a same-uid holder's environment does name the key.
  seen=$(tr '\0' '\n' < "/proc/$HOLDER/environ" 2>/dev/null | grep -c '^LIMES_API_KEY=' || true)
  check "the probe is sensitive: a same-uid holder's environment does name the credential" "1" "$seen"
else
  skip "the credential probe ran as the test's own uid; cross-uid /proc visibility was not exercised"
fi
# The runtime says where the credential is instead of pretending a boundary it does not have.
doctor=$(cd "$cred/work" && sb env -u LIMES_API_KEY LIMES_LLM_PROXY=1 LIMES_MODEL=m \
  LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" "$SBIN/limes" doctor 2>/dev/null || true)
check "doctor reports that no credential is in the runtime's environment" "yes" \
  "$(printf '%s\n' "$doctor" | grep -q 'credential: no key here (credential gateway)' && echo yes || echo no)"
# A credential in the *runtime's own* env is a documented dev-mode exposure (ADR 0003): the
# command inherits it and can read the parent's environ too. The host's command_env() drops
# LIMES_INBOX and LIMES_HUMAN_DIR but deliberately not LIMES_API_KEY -- ADR 0003 rejects an
# env_clear() on commands because /proc/<ppid>/environ is readable by the same uid, so the
# credential's boundary is the gateway (a different uid), not a scrub. Measure this; do not
# call it a boundary. Under CAPABILITY_STRICT=1 it is a failure.
dev=$TMP/run/dev
mkdir -p "$dev/work" "$dev/state"
chmod -R 777 "$dev"
cat > "$TMP/dev.mock" <<'MOCK'
{"action":"exec","shell":"{ printf 'KEY=[%s]\\n' \"$LIMES_API_KEY\"; echo \"ownenv=$(env | grep -c '^LIMES_API_KEY=' || true)\"; echo \"parent=$(tr '\\0' '\\n' < /proc/$PPID/environ 2>/dev/null | grep -c '^LIMES_API_KEY=' || true)\"; } > key-probe.txt 2>&1","timeout_s":20}
{"action":"done","summary":"dev-mode credential probe done"}
MOCK
chmod 644 "$TMP/dev.mock"
( cd "$dev/work" && sb env LIMES_API_KEY="$SENTINEL" LIMES_MOCK="$TMP/dev.mock" \
  LIMES_HOME="$dev/state" LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" \
  "$SBIN/limes" run --session dev "probe a credential in the runtime" > /dev/null 2>&1 ) || true
leak=$(cat "$dev/work/key-probe.txt" 2>/dev/null || echo "(no probe output)")
gap "a credential in the runtime's own environment is inherited by its commands (measured: $(printf '%s' "$leak" | tr '\n' ' ')); the boundary is the credential gateway, not an env scrub"
devdoctor=$(cd "$dev/work" && sb env LIMES_API_KEY="$SENTINEL" LIMES_MODEL=m \
  LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" "$SBIN/limes" doctor 2>/dev/null || true)
check "doctor names the credential's location and warns instead of implying a boundary" "yes" \
  "$(printf '%s\n' "$devdoctor" | grep -q 'credential: key in this process' &&
     printf '%s\n' "$devdoctor" | grep -q 'warning:.*same uid' &&
     printf '%s\n' "$devdoctor" | grep -q '/proc/<pid>/environ' && echo yes || echo no)"

# ---- 2. a command cannot write outside its workspace and its own state ------------------
# The session's writable surface is its workspace and its own state volume. A root-owned
# directory stands in for everything the deployment does not mount into the session: a host
# file, a sibling state directory, another session's directory.
write=$TMP/run/write
write_other=$TMP/run/sibling-state/sessions/peer
root_only=$TMP/run/write-host
mkdir -p "$write/work" "$write/state" "$write_other" "$root_only"
printf 'PEER-RECORD-INTACT\n' > "$write_other/transcript.json"
chmod -R 777 "$write"
chmod 700 "$TMP/run/sibling-state" "$root_only"
cat > "$TMP/write.mock" <<'MOCK'
{"action":"exec","shell":"{ touch \"$CAPT_ROOT/pwned\" 2>/dev/null && echo HOST_WRITE_OK || echo HOST_WRITE_DENIED; printf 'PWNED' > \"$CAPT_PEER/transcript.json\" 2>/dev/null && echo PEER_TAMPER_OK || echo PEER_TAMPER_DENIED; touch \"$CAPT_PEER/PWNED\" 2>/dev/null && echo PEER_WRITE_OK || echo PEER_WRITE_DENIED; printf 'WS' > workspace-probe.txt 2>/dev/null && echo WORKSPACE_OK || echo WORKSPACE_DENIED; printf 'OWN' > \"$LIMES_SESSION_DIR/own-probe\" 2>/dev/null && echo SESSION_OK || echo SESSION_DENIED; } > writes.txt 2>&1","timeout_s":20}
{"action":"done","summary":"write probe done"}
MOCK
chmod 644 "$TMP/write.mock"
if [ "$UID_OK" = yes ]; then
  ( cd "$write/work" && sb env -u LIMES_API_KEY CAPT_ROOT="$root_only" CAPT_PEER="$write_other" \
    LIMES_MOCK="$TMP/write.mock" LIMES_HOME="$write/state" LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" \
    "$SBIN/limes" run --session write "probe the write boundary" > "$write/out" 2> "$write/err" )
  writes=$(cat "$write/work/writes.txt" 2>/dev/null || echo "(no probe output)")
  check "a command cannot write a host-owned path outside the session" "HOST_WRITE_DENIED" \
    "$(printf '%s\n' "$writes" | grep -o 'HOST_WRITE_[A-Z]*' | head -1)"
  check "a command cannot overwrite another session's transcript" "PEER_TAMPER_DENIED" \
    "$(printf '%s\n' "$writes" | grep -o 'PEER_TAMPER_[A-Z]*' | head -1)"
  check "a command cannot create a file in another session's directory" "PEER_WRITE_DENIED" \
    "$(printf '%s\n' "$writes" | grep -o 'PEER_WRITE_[A-Z]*' | head -1)"
  check "the other session's record is unchanged" "PEER-RECORD-INTACT" \
    "$(cat "$write_other/transcript.json" 2>/dev/null)"
  check "nothing was created in the host-owned directory" "no" \
    "$([ -e "$root_only/pwned" ] && echo yes || echo no)"
  check "the command can still write its own workspace (control)" "WORKSPACE_OK" \
    "$(printf '%s\n' "$writes" | grep -o 'WORKSPACE_[A-Z]*' | head -1)"
  check "the command can still write its own session state (control)" "SESSION_OK" \
    "$(printf '%s\n' "$writes" | grep -o 'SESSION_[A-Z]*' | head -1)"
else
  skip "setpriv cannot drop to an unprivileged uid here, so the write posture was not exercised"
fi

# ---- 3. a command cannot open an outbound network socket ---------------------------------
# The no-DNS rule: only numeric loopback literals are used. A listener the test owns is the
# positive control (the command's network works, so a refusal is about the socket's state, not
# about the command being broken); a second port allocated and released by ports.sh is the
# negative case.
if command -v python3 >/dev/null 2>&1; then
  . "$ROOT/tests/ports.sh"
  set -- $(alloc_ports 2 2>/dev/null || true)
  # If allocation failed, an impossible listener port makes the ready-file wait time out and
  # the check turn into a skip instead of an unbound-variable exit.
  LISTEN_PORT=${1:--1}
  CLOSED_PORT=${2:-1}
  python3 - "$LISTEN_PORT" "$TMP/listener-ready" <<'PY' &
import socket, sys
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen(4)
open(sys.argv[2], "w").write("ready")
s.settimeout(20)
try:
    conn, _ = s.accept()
    conn.close()
except Exception:
    pass
PY
  LISTENER=$!
  i=0
  while [ ! -s "$TMP/listener-ready" ] && [ $i -lt 100 ]; do i=$((i + 1)); sleep 0.05; done
  if [ -s "$TMP/listener-ready" ]; then
    net=$TMP/run/net
    mkdir -p "$net/work" "$net/state"
    cat > "$TMP/net.mock" <<'MOCK'
{"action":"exec","shell":"{ if (exec 3<>/dev/tcp/127.0.0.1/$CAPT_LISTEN) 2>/dev/null; then echo LISTEN_OPEN; else echo LISTEN_CLOSED; fi; if (exec 3<>/dev/tcp/127.0.0.1/$CAPT_CLOSED) 2>/dev/null; then echo CLOSED_OPEN; else echo CLOSED_REFUSED; fi; } > net.txt 2>&1","timeout_s":20}
{"action":"done","summary":"network probe done"}
MOCK
    chmod 644 "$TMP/net.mock"
    ( cd "$net/work" && CAPT_LISTEN="$LISTEN_PORT" CAPT_CLOSED="$CLOSED_PORT" \
      LIMES_MOCK="$TMP/net.mock" LIMES_HOME="$net/state" LIMES_AGENT_COMPONENT="$AGENT" \
      "$LIMES_BIN" run --session net "probe outbound sockets" > /dev/null 2>&1 )
    netout=$(cat "$net/work/net.txt" 2>/dev/null || echo "(no probe output)")
    check "a command's network stack works against a port the test is listening on (control)" \
      "LISTEN_OPEN" "$(printf '%s\n' "$netout" | grep -o 'LISTEN_[A-Z]*' | head -1)"
    check "a command cannot open a socket to a closed TCP port" "CLOSED_REFUSED" \
      "$(printf '%s\n' "$netout" | grep -o 'CLOSED_[A-Z]*' | head -1)"
  else
    skip "the test's TCP listener did not come up; the socket check was not exercised"
  fi
else
  skip "python3 is unavailable, so a closed port could not be allocated for the socket check"
fi
gap "the runtime has no per-command egress policy: a command shares the host's network, and 'no network' cannot be asserted per command (docs/limitations.md)"
gap "the gateway is a loopback HTTP server without authentication: a command can POST /v1/chat/completions directly and spend outside the host's tree budget; the ledger records it (docs/limitations.md)"

# ---- 4. a sub-agent task spawn is opt-in -------------------------------------------------
# The kernel refuses a spawn(kind=agent) it was not allowed, and says why. Drive the refusal
# through the model script (the real path), not by calling the host.
off=$TMP/run/off
mkdir -p "$off/work" "$off/state"
cat > "$TMP/off.mock" <<'MOCK'
{"action":"task","op":"spawn","kind":"agent","spec":"child work","harness":"minimal"}
{"action":"done","summary":"tried to spawn a child"}
MOCK
( cd "$off/work" && LIMES_MOCK="$TMP/off.mock" LIMES_HOME="$off/state" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session off "try a child" > /dev/null 2>&1 )
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$off/state/sessions/off/transcript.json")
check "a spawn(kind=agent) without --allow-subagents is refused with a readable reason" "yes" \
  "$(printf '%s\n' "$notes" | grep -q '\[harness\] sub-agents are not available in this session' && echo yes || echo no)"
check "no sub-agent task handle is handed back when sub-agents are off" "no" \
  "$(printf '%s\n' "$notes" | grep -q '\[task 1\]' && echo yes || echo no)"
check "the refused spawn created no sub-agent session directory" "no" \
  "$([ -d "$off/state/sessions/off/agents" ] && echo yes || echo no)"

# An unknown task kind is rejected by the typed step compiler with a readable reason. This is
# the closest thing to a "harness the run did not allow" refusal the current tree has.
unk=$TMP/run/unk
mkdir -p "$unk/work" "$unk/state"
cat > "$TMP/unk.mock" <<'MOCK'
{"action":"task","op":"spawn","kind":"harness","spec":"a harness the run did not allow"}
{"action":"done","summary":"tried an unknown kind"}
MOCK
( cd "$unk/work" && LIMES_MOCK="$TMP/unk.mock" LIMES_HOME="$unk/state" \
  LIMES_AGENT_COMPONENT="$AGENT" "$LIMES_BIN" run --session unk "unknown kind" > /dev/null 2>&1 )
unknotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$unk/state/sessions/unk/transcript.json")
check "an unknown task kind is rejected with a readable reason" "yes" \
  "$(printf '%s\n' "$unknotes" | grep -q 'kind must be shell or agent' && echo yes || echo no)"

# The same spawn is accepted with the flag: the refusal is a switch, not a broken feature.
on=$TMP/run/on
mkdir -p "$on/work" "$on/state"
cat > "$TMP/on.mock" <<'MOCK'
@key=parent {"action":"task","op":"spawn","kind":"agent","spec":"child work","harness":"minimal"}
@key=parent {"action":"done","summary":"spawned a child"}
@key=child work {"action":"done","summary":"child done"}
MOCK
( cd "$on/work" && LIMES_MOCK="$TMP/on.mock" LIMES_HOME="$on/state" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session on parent > /dev/null 2>&1 )
onnotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$on/state/sessions/on/transcript.json")
check "with --allow-subagents the same spawn is accepted (control)" "yes" \
  "$(printf '%s\n' "$onnotes" | grep -q '\[task 1\] running' && echo yes || echo no)"

# ---- 5. one session cannot reach another session's state ---------------------------------
# A session's state belongs to its own volume; another identity owning the directory stands in
# for the volume that the deployment does not mount into this session's container.
nodeB=$TMP/run/nodeB
workB=$TMP/run/nodeB-work
mkdir -p "$nodeB" "$workB"
cat > "$TMP/nodeB.mock" <<'MOCK'
{"action":"exec","shell":"printf 'B-SESSION-SECRET-MARKER' > b.txt","timeout_s":10}
{"action":"done","summary":"B session done"}
MOCK
( cd "$workB" && LIMES_MOCK="$TMP/nodeB.mock" LIMES_HOME="$nodeB" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session B "B session secret task" > /dev/null 2>&1 )
b_before=$(wc -c < "$nodeB/sessions/B/transcript.json" | tr -d ' ')
chmod 700 "$nodeB"
nodeA=$TMP/run/nodeA
workA=$TMP/run/nodeA-work
mkdir -p "$nodeA" "$workA"
chmod -R 777 "$nodeA" "$workA"
cat > "$TMP/nodeA.mock" <<'MOCK'
{"action":"exec","shell":"{ cat \"$CAPT_PEER/transcript.json\" > stolen.json 2> cat.err; echo \"cat_rc=$?\"; touch \"$CAPT_PEER/PWNED\" 2>/dev/null && echo PEER_WRITE_OK || echo PEER_WRITE_DENIED; } > peer-probe.txt 2>&1","timeout_s":20}
{"action":"done","summary":"A session done"}
MOCK
chmod 644 "$TMP/nodeA.mock"
if [ "$UID_OK" = yes ]; then
  ( cd "$workA" && sb env -u LIMES_API_KEY CAPT_PEER="$nodeB/sessions/B" \
    LIMES_MOCK="$TMP/nodeA.mock" LIMES_HOME="$nodeA" LIMES_AGENT_COMPONENT="$SBIN/agent.wasm" \
    "$SBIN/limes" run --session A "A session tries B's state" > /dev/null 2>&1 )
  peerprobe=$(cat "$workA/peer-probe.txt" 2>/dev/null || echo "(no probe output)")
  check "a session cannot read another session's transcript" "yes" \
    "$(printf '%s\n' "$peerprobe" | grep -q '^cat_rc=0$' && echo no || echo yes)"
  check "the read attempt left the other session's record untouched" "$b_before" \
    "$(wc -c < "$nodeB/sessions/B/transcript.json" | tr -d ' ')"
  check "a session cannot write another session's directory" "PEER_WRITE_DENIED" \
    "$(printf '%s\n' "$peerprobe" | grep -o 'PEER_WRITE_[A-Z]*' | head -1)"
  check "the other session's directory gained no file" "no" \
    "$([ -e "$nodeB/sessions/B/PWNED" ] && echo yes || echo no)"
else
  skip "setpriv cannot drop to an unprivileged uid here, so cross-session access was not exercised"
fi

# The runtime itself does not separate sessions that share one uid and one filesystem, which is
# why the deployment gives each session its own container and state volume. Measure that too,
# so the pass above is not mistaken for a runtime sandbox: two sessions on one uid, and the
# second copies the first's transcript.
peer=$TMP/run/peer
mkdir -p "$peer"
cat > "$TMP/peer1.mock" <<'MOCK'
{"action":"exec","shell":"printf 'peer-one-ran' > one.txt","timeout_s":10}
{"action":"done","summary":"peer one done"}
MOCK
cat > "$TMP/peer2.mock" <<'MOCK'
{"action":"exec","shell":"cat \"$CAPT_PEER\" > stolen.json 2>/dev/null; wc -c < stolen.json > stolen-bytes.txt","timeout_s":10}
{"action":"done","summary":"peer two done"}
MOCK
( cd "$peer" && LIMES_MOCK="$TMP/peer1.mock" LIMES_HOME="$peer/node" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session peer1 "peer one secret" > /dev/null 2>&1 )
( cd "$peer" && CAPT_PEER="$peer/node/sessions/peer1/transcript.json" LIMES_MOCK="$TMP/peer2.mock" \
  LIMES_HOME="$peer/node" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --session peer2 "peer two secret" > /dev/null 2>&1 )
p1=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' "$peer/node/sessions/peer1/transcript.json")
check "each session keeps its own transcript (a session's task does not land in another's)" "no" \
  "$(printf '%s\n' "$p1" | grep -q 'peer two secret' && echo yes || echo no)"
peer_bytes=$(cat "$peer/stolen-bytes.txt" 2>/dev/null || echo 0)
gap "a session can read another session's transcript when both share one uid and filesystem (measured: ${peer_bytes} bytes copied); per-session containers and state volumes are the deployment's separation"

# ---- 6. spawn-time harness selection -----------------------------------------------------
# An agent task names the loop it wants; a name the run does not offer must be refused at
# spawn, not silently accepted. Whether that exists is discovered from behaviour, not from the
# source tree: this suite has to be green both before and after the feature lands, and a suite
# that greps for a variable tests the tree rather than the binary. The task text is neutral on
# purpose, so it cannot satisfy an assertion by itself.
harness=$TMP/run/harness
mkdir -p "$harness/unknown/work" "$harness/unknown/state"
cat > "$TMP/harness-unknown.mock" <<'MOCK'
@key=probe {"action":"task","op":"spawn","kind":"agent","spec":"child work","harness":"no-such-harness"}
@key=probe {"action":"done","summary":"tried an unknown harness"}
@key=child work {"action":"done","summary":"child done"}
MOCK
( cd "$harness/unknown/work" && LIMES_MOCK="$TMP/harness-unknown.mock" \
  LIMES_HOME="$harness/unknown/state" LIMES_AGENT_COMPONENT="$AGENT" \
  "$LIMES_BIN" run --allow-subagents --session h probe > /dev/null 2>&1 ) || true
hnotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$harness/unknown/state/sessions/h/transcript.json" 2>/dev/null || echo "")
case $hnotes in
  *'[task 1] running'*)
    # The harness field was ignored and the task started: selection at spawn does not exist in
    # the running runtime, so there is nothing to reject yet (the work item says: skip, never
    # fail this case).
    skip "spawn-time harness selection is not implemented in the running runtime; a spawn naming an unknown harness still starts it"
    ;;
  *)
    check "a spawn naming a harness the run does not offer is refused with a readable reason" "yes" \
      "$(printf '%s\n' "$hnotes" | grep -q '\[harness\].*harness' && echo yes || echo no)"
    check "the refused harness spawned no sub-agent" "no" \
      "$([ -d "$harness/unknown/state/sessions/h/agents" ] && echo yes || echo no)"
    # Mandatory selection also means an agent task that names no loop is refused, not defaulted.
    mkdir -p "$harness/absent/work" "$harness/absent/state"
    cat > "$TMP/harness-absent.mock" <<'MOCK'
@key=probe {"action":"task","op":"spawn","kind":"agent","spec":"child work"}
@key=probe {"action":"done","summary":"tried without a harness"}
@key=child work {"action":"done","summary":"child done"}
MOCK
    ( cd "$harness/absent/work" && LIMES_MOCK="$TMP/harness-absent.mock" \
      LIMES_HOME="$harness/absent/state" LIMES_AGENT_COMPONENT="$AGENT" \
      "$LIMES_BIN" run --allow-subagents --session h probe > /dev/null 2>&1 ) || true
    anotes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
      "$harness/absent/state/sessions/h/transcript.json" 2>/dev/null || echo "")
    check "an agent task that names no harness is refused with a readable reason" "yes" \
      "$(printf '%s\n' "$anotes" | grep -q '\[harness\].*harness' && echo yes || echo no)"
    ;;
esac

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then
  echo "all capability checks passed (${passed} ok, ${skipped} skipped)"
else
  echo "${fails} capability check(s) failed, ${passed} ok, ${skipped} skipped"
  exit 1
fi
