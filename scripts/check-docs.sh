#!/bin/sh
# Documentation checks: the things that rot silently because no compiler reads prose.
#
#   1. every relative markdown link in README.md and docs/ resolves to an existing path;
#   2. every docs/*.md page is linked from README.md (docs/adr/ is exempt: ADRs are reached
#      through the ADR row in README, not one row each);
#   3. every docs/adr/*.md has a "Status:" and a "Date:" line;
#   4. no aggregate check count is stale;
#   5. the version README publishes is the version the host and the component report;
#   6. no README, deployment doc or manifest claims the session record cannot be rewritten
#      (the chain makes an edit visible, it does not prevent one).
#
# Written to be read, not to be clever: failures name the file and line, a failure count is
# printed, and the exit code is 1 if anything failed. Offline, no toolchain, like
# scripts/check_imports.sh.
set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT" || exit 1

fails=0
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
ok()  { printf 'ok   %s\n' "$1"; }
section() { section_fails=$fails; }
section_ok() { [ "$fails" -eq "$section_fails" ] && ok "$1"; }

# The one number here. It is the aggregate `make check` count that README.md and
# docs/verification.md publish; bump it in the same change that bumps the suite, then run
# this script and fix whatever it names. Per-suite counts are deliberately not published in
# prose (they rot faster than the total): the suites print their own `ok` lines.
EXPECTED_CHECKS=817

tmp=$(mktemp -d) || { echo "mktemp failed" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

# ---- 1. relative links resolve -------------------------------------------------------
# Extract markdown links with awk so fenced code blocks (where a `[x](y)` is an example,
# not a link) are skipped. Print "file:line:target" for every link, then resolve each one
# against its file's directory. http(s), mailto, bare #anchors and root-absolute paths are
# not this check's business.
section
find README.md docs -name '*.md' -type f | sort | while IFS= read -r f; do
  awk -v file="$f" '
    /^[[:space:]]*(```|~~~)/ { fence = !fence; next }
    fence { next }
    {
      line = $0
      while (match(line, /\]\([^)]*\)/)) {
        print file ":" NR ":" substr(line, RSTART + 2, RLENGTH - 3)
        line = substr(line, RSTART + RLENGTH)
      }
    }' "$f"
done > "$tmp/links"

links=0
while IFS= read -r rec; do
  file=${rec%%:*}
  rest=${rec#*:}
  line=${rest%%:*}
  link=${rest#*:}
  case $link in
    http://*|https://*|mailto:*|'#'*|'') continue ;;
  esac
  target=${link%%#*}
  [ -n "$target" ] || continue
  case $target in
    /*) continue ;;
    *) path="$(dirname "$file")/$target" ;;
  esac
  links=$((links + 1))
  [ -e "$path" ] || bad "$file:$line: link does not resolve: $link"
done < "$tmp/links"
section_ok "README.md and docs/: $links relative links resolve"

# ---- 2. every docs page is indexed ---------------------------------------------------
section
for f in docs/*.md; do
  [ -e "$f" ] || continue
  page=${f#docs/}
  grep -qF "docs/$page" README.md || bad "docs/$page is not linked from README.md"
done
section_ok "every docs/*.md page is linked from README.md (docs/adr/ exempt)"

# ---- 3. ADRs carry their status and date --------------------------------------------
section
adrs=0
for f in docs/adr/*.md; do
  [ -e "$f" ] || continue
  adrs=$((adrs + 1))
  grep -q '^Status:' "$f" || bad "$f has no 'Status:' line"
  grep -q '^Date:' "$f" || bad "$f has no 'Date:' line"
done
section_ok "every ADR ($adrs) has Status: and Date:"

# ---- 4. no stale aggregate check count ----------------------------------------------
# Only README.md and docs/*.md carry current claims; docs/adr/ records decisions made at a
# date, and its counts are evidence of what was true then, so it is deliberately exempt.
# A scoped claim names its scope ("19 deployment checks") and does not match.
section
grep -rnoE '[0-9]+\*{0,2} (shell |offline )?checks|[0-9]+\*{0,2} (shell|offline)\b' README.md docs/*.md 2>/dev/null \
  | awk -F: '{ num = $3; sub(/[^0-9].*$/, "", num); key = $1 ":" $2 ":" num; if (!seen[key]++) print $1 ":" $2 ":" num }' \
  > "$tmp/counts" || true
claims=0
while IFS= read -r rec; do
  file=${rec%%:*}
  rest=${rec#*:}
  line=${rest%%:*}
  number=${rest#*:}
  claims=$((claims + 1))
  [ "$number" = "$EXPECTED_CHECKS" ] || bad "$file:$line: stale check count '$number' (README and verification publish $EXPECTED_CHECKS)"
done < "$tmp/counts"
section_ok "aggregate check counts in README.md and docs/ agree with $EXPECTED_CHECKS ($claims claims)"

# ---- 5. the published version is the one the code reports ----------------------------
section
crate_version=$(sed -n 's/^version = "\([0-9][0-9.]*\)"$/\1/p' host/Cargo.toml | head -1)
kernel_version=$(sed -n 's/.*freeorbit-kernel \([0-9][0-9.]*\) .*/\1/p' kernel/src/protocol.mbt | head -1)
readme_version=$(sed -n 's/^| version | `\([0-9][0-9.]*\)`.*/\1/p' README.md | head -1)
[ -n "$readme_version" ] || bad "README.md: no '| version | \`x.y.z\`' row to check"
[ "$readme_version" = "$crate_version" ] \
  || bad "README.md publishes $readme_version but host/Cargo.toml says $crate_version"
[ "$readme_version" = "$kernel_version" ] \
  || bad "README.md publishes $readme_version but kernel/src/protocol.mbt says $kernel_version"
section_ok "the published version agrees with host/Cargo.toml and the component ($readme_version)"

# ---- 6. the session record is memory, not evidence -----------------------------------
# The hash chain makes an edit visible; it does not prevent one. Prose that says the record
# "cannot be rewritten" promises tamper-proofing the chain does not provide, and it is the
# kind of sentence a security review will quote back at us.
section
hits=$(grep -nE 'cannot (edit|rewrite)[^.]*record' README.md deploy/compose.yaml \
  deploy/kubernetes.yaml container/Containerfile 2>/dev/null || true)
if [ -n "$hits" ]; then
  while IFS= read -r hit; do
    file=${hit%%:*}
    rest=${hit#*:}
    line=${rest%%:*}
    bad "$file:$line: claims the session record cannot be rewritten — the chain makes an edit visible, it does not prevent one"
  done <<EOF
$hits
EOF
fi
section_ok "no README, deployment doc or manifest claims the session record cannot be rewritten"

# ---- verdict -------------------------------------------------------------------------
echo
if [ "$fails" -ne 0 ]; then
  printf 'docs check failed: %s failure(s)\n' "$fails" >&2
  exit 1
fi
printf 'docs are consistent: links, index, ADR headers and counts\n'
