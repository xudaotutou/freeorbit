#!/bin/sh
# The workspace scanner: what it must catch, and what it must not.
#
# A scanner that misses a `.env` is worse than none, because it buys confidence. A scanner
# that flags every file is also useless. These checks pin both sides with fixture trees.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$ROOT/tests/tmp.sh"
SCAN=$ROOT/scripts/workspace-scan.sh
TMP=$(mktemp -d)
trap 'remove_tmp "$TMP"' EXIT
fails=0

ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

[ -x "$SCAN" ] || { echo "missing scanner: $SCAN" >&2; exit 1; }

# ---- a clean tree is silent ----------------------------------------------------------
clean=$TMP/clean && mkdir -p "$clean/src" "$clean/docs"
printf 'fn main() {}\n' > "$clean/src/main.rs"
echo prose > "$clean/docs/readme.md"
out=$("$SCAN" "$clean" 2>&1) && rc=0 || rc=$?
check "a clean workspace exits 0" "0" "$rc"
case $out in
  *finding*) bad "a clean workspace reported findings: $out" ;;
  *) ok "a clean workspace reports nothing" ;;
esac

# ---- each kind of secret is caught ----------------------------------------------------
dirty=$TMP/dirty && mkdir -p "$dirty/src"
printf 'SECRET=1\n' > "$dirty/.env"
printf 'SECRET=1\n' > "$dirty/.env.production"
printf 'PRIVATE\n' > "$dirty/id_ed25519"
printf '//registry:_authToken=x\n' > "$dirty/.npmrc"
printf 'https://user:token@github.com\n' > "$dirty/.git-credentials"
printf -- '-----BEGIN KEY-----\n' > "$dirty/deploy.pem"
printf 'fn main() {}\n' > "$dirty/src/main.rs"
out=$("$SCAN" "$dirty" 2>/dev/null) && rc=0 || rc=$?
check "a workspace with secrets exits non-zero" "1" "$rc"
for name in .env .env.production id_ed25519 .npmrc .git-credentials deploy.pem; do
  case $out in
    *"$name"*) ok "the scanner reports $name" ;;
    *) bad "the scanner missed $name" ;;
  esac
done
case $out in
  *"src/main.rs"*) bad "the scanner flagged an ordinary source file" ;;
  *) ok "ordinary source files are not flagged" ;;
esac

# ---- dependency trees are skipped, a remote with a token is not ----------------------
mixed=$TMP/mixed && mkdir -p "$mixed/node_modules/pkg" "$mixed/.git"
printf 'SECRET=1\n' > "$mixed/node_modules/pkg/.env"
printf '[remote "origin"]\n\turl = https://user:tok@github.com/a/b.git\n' > "$mixed/.git/config"
out=$("$SCAN" "$mixed" 2>/dev/null) && rc=0 || rc=$?
check "a token in .git/config is caught" "1" "$rc"
case $out in
  *".git/config"*) ok "the reported file is .git/config" ;;
  *) bad "the token in .git/config was not reported" ;;
esac
case $out in
  *node_modules*) bad "the scanner walked into node_modules" ;;
  *) ok "node_modules is skipped" ;;
esac

# ---- a path that is not a workspace is refused, not guessed at -----------------------
rc=0
"$SCAN" "$TMP/does-not-exist" > /dev/null 2>&1 || rc=$?
check "a missing directory is a usage error" "2" "$rc"

# ---- the launcher actually consults it ----------------------------------------------
# A scanner nobody calls is a library. This pins the wiring, since running the container
# here would need podman.
if grep -q 'workspace-scan.sh' "$ROOT/container/run.sh" 2>/dev/null; then
  ok "container/run.sh consults the scanner"
else
  bad "container/run.sh does not consult the scanner"
fi
if grep -q 'STRICT' "$ROOT/container/run.sh" 2>/dev/null; then
  ok "container/run.sh can refuse to start on findings"
else
  bad "container/run.sh has no strict mode"
fi

if [ "$fails" -eq 0 ]; then echo "all hygiene checks passed"; else echo "$fails hygiene check(s) failed"; exit 1; fi
