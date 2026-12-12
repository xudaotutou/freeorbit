#!/bin/sh
# The rename guard: the tree is Limes now, and the old project name must not creep back.
#
# The migration is recorded in docs/rename.md. A few places deliberately keep the old
# identifiers, because they record what was true then rather than what is true now:
#
#   - docs/adr/**        quoted contracts, package names and binding names of that date;
#   - docs/rename.md     this migration's own mapping table;
#   - bench/**           the v0.7.0 comparison rows and the generated reports from them;
#   - docs/async-*       measured outputs from then (`freeorbit-kernel 0.7.0`);
#   - docs/roadmap.md, docs/limitations.md: the historical ORBIT_* variables in the
#     incidents they describe;
#   - kernel/async-core, ui/.mooncakes: vendored code we do not touch.
#
# Everything else must be Limes. The check is deliberately narrow: it catches the names a
# copy-paste would bring back, not every English word "orbit".
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT" || exit 1

fails=0
ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

[ -d .git ] || { echo "not a git checkout: $ROOT" >&2; exit 1; }

# Paths where the old name is history, not drift.
PATHS='
:(exclude)docs/adr/**
:(exclude)docs/rename.md
:(exclude)bench/COMPARE.md
:(exclude)bench/REPORT.md
:(exclude)bench/compare-results.jsonl
:(exclude)bench/results.jsonl
:(exclude)bench/work/**
:(exclude)bench/overhead.txt
:(exclude)docs/async-architecture.md
:(exclude)docs/async-wasi.md
:(exclude)docs/roadmap.md
:(exclude)docs/limitations.md
:(exclude)kernel/async-core/**
:(exclude)ui/.mooncakes/**
:(exclude)scripts/check-names.sh
:(exclude)bench/README.md
:(exclude)bench/compare.sh
:(exclude)bench/compare_report.py
:(exclude)bench/harness_metrics.py
:(exclude)bench/report.py
'

# shellcheck disable=SC2086
hits=$(git grep -nI -E '\bFreeOrbit\b|\bfreeorbit\b|\bFREEORBIT[A-Z_]*\b|\bOrbit[A-Z][A-Za-z]*\b|\bOrbit\b|\borbitd\b|\borbit-(session|mcp|llm-gateway|agent|kernel|harness-plan|console)\b|\borbit-[a-z][a-z-]*\b|\borbitpack\b' -- . $PATHS 2>/dev/null || true)

# The kernel version string is a historical measurement in the async docs; it is inside an
# allowed path above, so it does not reach here.

if [ -n "$hits" ]; then
  while IFS= read -r hit; do
    bad "old project name: $hit"
  done <<EOF
$hits
EOF
else
  ok "no current file names FreeOrbit, freeorbit, orbitd or an orbit-* binary"
fi

# ORBIT_* in current-state files is a configuration drift, not a historical quote. The two
# history files are excluded above with the other allowlisted paths.
# shellcheck disable=SC2086
env_hits=$(git grep -nI -E '\bORBIT_[A-Z0-9_]+\b' -- . $PATHS 2>/dev/null || true)
if [ -n "$env_hits" ]; then
  while IFS= read -r hit; do
    bad "old environment variable: $hit"
  done <<EOF
$env_hits
EOF
else
  ok "every current environment variable is LIMES_*"
fi

if [ "$fails" -eq 0 ]; then
  echo "the tree is Limes: no pre-rename identifier outside the documented history"
else
  echo "$fails name check(s) failed" >&2
  exit 1
fi
