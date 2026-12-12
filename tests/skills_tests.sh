#!/bin/sh
# Offline tests for skills: a read-only directory of SKILL.md files becomes one index that
# lives in the session directory. No skill content enters the prompt — the prompt names the
# index and the model decides what to read — and a run without skills is unchanged.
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
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$LIMES_BIN" ] || { echo "limes missing: $LIMES_BIN (run make host)" >&2; exit 1; }
[ -f "$AGENT" ] || { echo "agent component missing: $AGENT (run make kernel)" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "jq is needed for these tests" >&2; exit 1; }

WORK=$TMP/work && mkdir -p "$WORK"
SESSIONS=$WORK/.limes/sessions

# run_session <session> <mock> [KEY=VALUE ...] -- one scripted session from $WORK.
run_session() {
  session=$1; mock=$2; shift 2
  ( cd "$WORK" && env LIMES_AGENT_COMPONENT="$AGENT" LIMES_MOCK="$mock" \
      LIMES_HOME="$WORK/.limes" "$@" "$LIMES_BIN" run --session "$session" "use your skills" \
      > "$TMP/$session.out" 2> "$TMP/$session.err" )
}

cat > "$TMP/done.txt" <<'MOCK'
{"action":"done","summary":"finished without skills"}
MOCK

cat > "$TMP/cat-index.txt" <<'MOCK'
{"action":"exec","shell":"cat \"$LIMES_SESSION_DIR/skills/index.json\"","timeout_s":10}
{"action":"done","summary":"read the skill index"}
MOCK

# ---- no skills directory: the run is exactly as it was before skills existed ----------
rc=0
run_session none "$TMP/done.txt" LIMES_SKILLS="$TMP/no-such-skills" || rc=$?
check "a run with no skills directory still completes" "0" "$rc"
check "it reports the model's summary" "finished without skills" "$(cat "$TMP/none.out")"
check "no index is written when nothing is mounted" "no" \
  "$([ -e "$SESSIONS/none/skills/index.json" ] && echo yes || echo no)"
case $(cat "$TMP/none.err") in
  *skill*) bad "a missing skills directory produced noise: $(grep skill "$TMP/none.err" | head -1)" ;;
  *) ok "a missing skills directory is silent" ;;
esac

# ---- one skill: its frontmatter becomes one index entry -----------------------------
SKILLS=$TMP/skills && mkdir -p "$SKILLS/hello"
cat > "$SKILLS/hello/SKILL.md" <<'SKILL'
---
name: hello-skill
description: Greet people: "politely" and by name
---
# Hello
Say hello to the person.
SKILL

rc=0
run_session one "$TMP/cat-index.txt" LIMES_SKILLS="$SKILLS" || rc=$?
idx=$SESSIONS/one/skills/index.json
check "a mounted skill produces an index" "0" "$rc"
check "the index exists and is not empty" "yes" "$([ -s "$idx" ] && echo yes || echo no)"
check "the index has one entry" "1" "$(jq 'length' "$idx")"
check "the frontmatter name is used" "hello-skill" "$(jq -r '.[0].name' "$idx")"
check "the description keeps its colon and quotes" 'Greet people: "politely" and by name' \
  "$(jq -r '.[0].description' "$idx")"
case $(jq -r '.[0].path' "$idx") in
  /*) ok "the index publishes an absolute path" ;;
  *) bad "the index path is not absolute: $(jq -r '.[0].path' "$idx")" ;;
esac
check "the path is the SKILL.md itself" "SKILL.md" "$(basename "$(jq -r '.[0].path' "$idx")")"
check "the indexed file exists" "yes" \
  "$([ -f "$(jq -r '.[0].path' "$idx")" ] && echo yes || echo no)"
case $(cat "$TMP/one.err") in
  *"limes: 1 skill(s) indexed"*) ok "the run says how many skills were indexed" ;;
  *) bad "no skill count on stderr: $(head -2 "$TMP/one.err")" ;;
esac

# ---- the model can read the index with its own command ------------------------------
notes=$(jq -r '[.[] | select(.role == "user") | .content] | join("\n")' \
  "$SESSIONS/one/transcript.json")
case $notes in
  *'"name": "hello-skill"'*) ok "the model's own command could read the index" ;;
  *) bad "the index was not readable from \$LIMES_SESSION_DIR: $(printf '%s' "$notes" | tail -3)" ;;
esac
case $notes in
  *'"path": "/'*) ok "what the model reads carries an absolute path it can open" ;;
  *) bad "the index the model read has no absolute path" ;;
esac

# ---- frontmatter is optional; a broken or absent one falls back to the directory ----
mkdir -p "$SKILLS/plain" "$SKILLS/half" "$SKILLS/no-md" "$SKILLS/broken/SKILL.md"
printf '# Plain\nNo frontmatter at all.\n' > "$SKILLS/plain/SKILL.md"
printf -- '---\ndescription: only a description here\n---\n' > "$SKILLS/half/SKILL.md"

rc=0
run_session few "$TMP/done.txt" LIMES_SKILLS="$SKILLS" || rc=$?
idx=$SESSIONS/few/skills/index.json
check "every readable skill is indexed, nothing else" "3" "$(jq 'length' "$idx")"
check "the index is sorted by name" "half hello-skill plain" "$(jq -r '[.[].name] | join(" ")' "$idx")"
check "a skill with no frontmatter is named after its directory" "yes" \
  "$([ "$(jq -r '.[] | select(.name == "plain") | .description' "$idx")" = "" ] && echo yes || echo no)"
case $(jq -r '.[] | select(.name == "half") | .description' "$idx") in
  *"only a description"*) ok "a skill with only a description falls back to the directory name" ;;
  *) bad "the half-filled frontmatter was not read: $(jq -c . "$idx")" ;;
esac
check "a directory without a SKILL.md is not a skill" "0" \
  "$(jq -r '[.[] | select(.name == "no-md")] | length' "$idx")"
check "a SKILL.md that is a directory is not a skill" "0" \
  "$(jq -r '[.[] | select(.name == "broken")] | length' "$idx")"
case $(cat "$TMP/few.err") in
  *"limes: 3 skill(s) indexed"*) ok "the count names all three skills" ;;
  *) bad "wrong skill count: $(head -2 "$TMP/few.err")" ;;
esac

# ---- a relative LIMES_SKILLS still yields absolute paths ----------------------------
rc=0
( cd "$TMP" && LIMES_AGENT_COMPONENT="$AGENT" LIMES_MOCK="$TMP/done.txt" \
    LIMES_HOME="$WORK/.limes" LIMES_SKILLS=skills "$LIMES_BIN" run --session rel "use skills" \
    > "$TMP/rel.out" 2> "$TMP/rel.err" ) || rc=$?
check "a relative LIMES_SKILLS is accepted" "0" "$rc"
check "the relative mount is indexed" "yes" \
  "$([ -s "$SESSIONS/rel/skills/index.json" ] && echo yes || echo no)"
case $(jq -r '.[0].path' "$SESSIONS/rel/skills/index.json") in
  /*) ok "a relative LIMES_SKILLS still yields absolute paths" ;;
  *) bad "a relative mount published a relative path: $(jq -r '.[0].path' "$SESSIONS/rel/skills/index.json")" ;;
esac

# ---- an unreadable skills path is soft-fail: no index, no failed session -----------
printf 'this is a file, not a skills directory\n' > "$TMP/not-a-dir"
rc=0
run_session bad "$TMP/done.txt" LIMES_SKILLS="$TMP/not-a-dir" || rc=$?
check "an unreadable skills path does not fail the session" "0" "$rc"
check "the session still finished" "finished without skills" "$(cat "$TMP/bad.out")"
check "no index is written for an unreadable skills path" "no" \
  "$([ -e "$SESSIONS/bad/skills/index.json" ] && echo yes || echo no)"
case $(cat "$TMP/bad.err") in
  *"limes: skills:"*) ok "the unreadable skills path is reported on stderr" ;;
  *) bad "the unreadable skills path was silent: $(head -2 "$TMP/bad.err")" ;;
esac

# ---- the default location is /skills, and an empty value means the default ---------
if [ ! -d /skills ]; then
  rc=0
  run_session default "$TMP/done.txt" LIMES_SKILLS= || rc=$?
  check "an empty LIMES_SKILLS falls back to the absent default" "0" "$rc"
  check "the absent default writes no index" "no" \
    "$([ -e "$SESSIONS/default/skills/index.json" ] && echo yes || echo no)"
fi

# ---- the prompt carries one pointer, never the skills themselves -------------------
prompt=$("$LIMES_BIN" prompt 2>/dev/null)
check "the prompt names the index exactly once" "1" \
  "$(printf '%s' "$prompt" | grep -o 'skills/index.json' | wc -l | tr -d ' ')"
case $prompt in
  *'$LIMES_SESSION_DIR/skills/index.json'*) ok "the prompt points at the path the session exports" ;;
  *) bad "the prompt does not name the index path" ;;
esac
case $prompt in
  *'Say hello to the person'*) bad "skill content leaked into the prompt" ;;
  *) ok "no skill content is in the prompt" ;;
esac

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then echo "all skills checks passed"; else echo "$fails skills check(s) failed"; exit 1; fi
