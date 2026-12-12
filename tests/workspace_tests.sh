#!/bin/sh
# The disposable workspace: a session works on a copy, and the real tree is untouched.
#
# This is the "irreversible actions" answer that no approval prompt can give (the harness
# does not decide, by design). What is checked here:
#   - the copy is what the commands see, and edits land in the copy;
#   - the source tree is byte-identical after the run unless --apply;
#   - the diff is written next to the session record, so it survives the copy;
#   - --apply copies the changes back, deletions included;
#   - a same-size edit is caught (a size-only diff would miss it);
#   - refusing to run is better than running without a copy when the source is missing.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
LIMES_BIN=${LIMES_BIN:-$ROOT/host/target/release/limes}
AGENT=${LIMES_AGENT_COMPONENT:-$ROOT/dist/limes-agent.component.wasm}
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT

fails=0
ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$3] got [$2]"; fi; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }

# A project tree with a nested file, so a basename-only copy would be caught.
proj=$TMP/proj
mkdir -p "$proj/src"
printf 'hello\n' > "$proj/src/a.txt"
printf 'keep me\n' > "$proj/notes.md"

cat > "$TMP/edit.txt" <<'MOCK'
{"action":"exec","shell":"printf 'edited' > src/a.txt && printf 'new' > src/b.txt && rm notes.md","timeout_s":5}
{"action":"done","summary":"edited the copy"}
MOCK

run_ephemeral() { # session, mock, extra args...
  session=$1; mock=$2; shift 2
  ( cd "$TMP" && LIMES_MOCK="$mock" LIMES_HOME="$TMP/state" LIMES_AGENT_COMPONENT="$AGENT" \
      LIMES_WORKDIR="$proj" "$LIMES_BIN" run --ephemeral --session "$session" "$@" "edit the copy" \
      > "$TMP/out.$session" 2> "$TMP/err.$session" )
}

# ---- the copy contains the whole tree, at the right relative paths ----------------
run_ephemeral s1 "$TMP/edit.txt"
check "the run finished in the copy" "edited the copy" "$(cat "$TMP/out.s1")"
check "the source file is untouched" "hello" "$(cat "$proj/src/a.txt")"
check "the source file the session deleted is still there" "yes" \
  "$([ -f "$proj/notes.md" ] && echo yes || echo no)"
check "the source tree gained no file" "no" \
  "$([ -f "$proj/src/b.txt" ] && echo yes || echo no)"
check "the copy is where the session worked" "edited" \
  "$(cat "$TMP/state/ephemeral/s1/work/src/a.txt")"

# ---- the diff is a record of what happened, and it is outside the workspace -------
diff=$TMP/state/ephemeral/s1/workspace.diff
check "a diff was written next to the session record" "yes" "$([ -f "$diff" ] && echo yes || echo no)"
check "the diff names the modified file at its real path" "yes" \
  "$(grep -q 'b/src/a.txt' "$diff" && echo yes || echo no)"
check "the diff shows the change, not just the size" "yes" \
  "$(grep -q '^-hello' "$diff" && grep -q '^+edited' "$diff" && echo yes || echo no)"
check "the diff records the new file" "yes" \
  "$(grep -q 'b/src/b.txt' "$diff" && echo yes || echo no)"
check "the summary line counts what changed" "yes" \
  "$(grep -q 'workspace: 1 added, 1 removed, 1 modified' "$TMP/err.s1" && echo yes || echo no)"

# ---- a same-size edit is caught: this is the case a size-only diff misses ----------
cat > "$TMP/samesize.txt" <<'MOCK'
{"action":"exec","shell":"printf 'HELLO\n' > src/a.txt","timeout_s":5}
{"action":"done","summary":"one byte changed"}
MOCK
proj2=$TMP/proj2 && mkdir -p "$proj2/src" && printf 'hello\n' > "$proj2/src/a.txt"
( cd "$TMP" && LIMES_MOCK="$TMP/samesize.txt" LIMES_HOME="$TMP/state2" LIMES_AGENT_COMPONENT="$AGENT" \
    LIMES_WORKDIR="$proj2" "$LIMES_BIN" run --ephemeral --session s2 "same size" > /dev/null 2>&1 )
check "a same-size edit is detected" "yes" \
  "$(grep -q '^-hello' "$TMP/state2/ephemeral/s2/workspace.diff" && echo yes || echo no)"

# ---- --apply writes the changes back, deletions included -------------------------
cat > "$TMP/apply.txt" <<'MOCK'
{"action":"exec","shell":"printf 'applied' > src/a.txt && printf 'brand new' > src/c.txt && rm notes.md","timeout_s":5}
{"action":"done","summary":"apply me"}
MOCK
run_ephemeral s3 "$TMP/apply.txt" --apply
check "apply wrote the modified file back" "applied" "$(cat "$proj/src/a.txt")"
check "apply wrote the new file back" "brand new" "$(cat "$proj/src/c.txt")"
check "apply carried the deletion back" "no" \
  "$([ -f "$proj/notes.md" ] && echo yes || echo no)"

# ---- the environment variable is what a container can use ------------------------
proj3=$TMP/proj3 && mkdir -p "$proj3" && printf 'x\n' > "$proj3/f.txt"
cat > "$TMP/env.txt" <<'MOCK'
{"action":"exec","shell":"printf 'y' > f.txt","timeout_s":5}
{"action":"done","summary":"through the environment"}
MOCK
( cd "$TMP" && LIMES_EPHEMERAL=1 LIMES_MOCK="$TMP/env.txt" LIMES_HOME="$TMP/state3" \
    LIMES_AGENT_COMPONENT="$AGENT" LIMES_WORKDIR="$proj3" \
    "$LIMES_BIN" run --session s4 "env" > /dev/null 2>&1 )
check "LIMES_EPHEMERAL turns the copy on without a flag" "x" "$(cat "$proj3/f.txt")"
check "LIMES_EPHEMERAL produced a diff" "yes" \
  "$([ -f "$TMP/state3/ephemeral/s4/workspace.diff" ] && echo yes || echo no)"

# ---- jj metadata is skipped on copy-in; the diff ignores jj and git metadata ------
# A jj/git checkout in the source tree: jj's `.jj/` is machine-local and is not copied, but
# `.git/` is kept because inspecting git history can be the task. A session that runs jj in
# the copy writes fresh metadata; the workspace diff must still describe just the real edit.
proj4=$TMP/proj4
mkdir -p "$proj4/src" "$proj4/.jj/repo/store" "$proj4/.git/objects/ab"
printf 'hello\n' > "$proj4/src/a.txt"
printf 'object' > "$proj4/.jj/repo/store/0001"
printf 'object' > "$proj4/.git/objects/ab/cdef"
cat > "$TMP/vcs-copy.txt" <<'MOCK'
{"action":"exec","shell":"printf 'edited\n' > src/a.txt","timeout_s":5}
{"action":"done","summary":"edited the copy"}
MOCK
( cd "$TMP" && LIMES_MOCK="$TMP/vcs-copy.txt" LIMES_HOME="$TMP/state5" LIMES_AGENT_COMPONENT="$AGENT" \
    LIMES_WORKDIR="$proj4" "$LIMES_BIN" run --ephemeral --session s5 "vcs copy" \
    > "$TMP/out.s5" 2> "$TMP/err.s5" )
work5=$TMP/state5/ephemeral/s5/work
check "the copy keeps .git for history, skips jj's .jj" "yes" \
  "$([ -f "$work5/src/a.txt" ] && [ -f "$work5/.git/objects/ab/cdef" ] && [ ! -e "$work5/.jj" ] \
      && echo yes || echo no)"

# A session that runs jj (or git) in the copy: neither object store may reach the diff.
cat > "$TMP/vcs-diff.txt" <<'MOCK'
{"action":"exec","shell":"printf 'edited\n' > src/a.txt && mkdir -p .jj/repo && printf 'op' > .jj/repo/op_store && printf 'ref: x\n' > .git/HEAD","timeout_s":5}
{"action":"done","summary":"edited with jj and git metadata present"}
MOCK
( cd "$TMP" && LIMES_MOCK="$TMP/vcs-diff.txt" LIMES_HOME="$TMP/state6" LIMES_AGENT_COMPONENT="$AGENT" \
    LIMES_WORKDIR="$proj4" "$LIMES_BIN" run --ephemeral --session s6 "vcs diff" \
    > "$TMP/out.s6" 2> "$TMP/err.s6" )
diff6=$TMP/state6/ephemeral/s6/workspace.diff
check "the diff reports the real edit, not the .jj/.git metadata" "yes" \
  "$(grep -q 'workspace: 0 added, 0 removed, 1 modified' "$TMP/err.s6" \
      && grep -q 'b/src/a.txt' "$diff6" && ! grep -q -e '\.jj' -e '\.git' "$diff6" \
      && echo yes || echo no)"

# ---- flags that make no sense are refused, not ignored ---------------------------
check "--apply without --ephemeral is refused" "yes" \
  "$("$LIMES_BIN" run --apply "x" 2>&1 | grep -q -- '--apply needs --ephemeral' && echo yes || echo no)"

# ---- a missing source stops the run instead of editing the wrong tree ------------
check "a missing workspace is an error, not a silent run" "yes" \
  "$(LIMES_MOCK="$TMP/env.txt" LIMES_HOME="$TMP/state4" LIMES_AGENT_COMPONENT="$AGENT" \
      LIMES_WORKDIR="$TMP/does-not-exist" "$LIMES_BIN" run --ephemeral "x" 2>&1 \
      | grep -q 'does not exist' && echo yes || echo no)"

# ---- nothing was written into the source by the runtime itself -------------------
check "no session state was created inside the project tree" "no" \
  "$([ -d "$proj/.limes" ] && echo yes || echo no)"

printf '\n'
if [ "$fails" -eq 0 ]; then
  echo "all workspace checks passed"
else
  echo "$fails workspace check(s) failed"
  exit 1
fi
