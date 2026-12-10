#!/bin/sh
# Prove the task suite is not lying: every verifier must fail right after setup and pass
# after a known solution. Catches missing tools (e.g. `cmp` on minimal hosts) and vacuous
# checks before any model time is spent.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
fails=0
for t in "$HERE"/tasks/*/; do
  name=$(basename "$t")
  d="$W/$name"
  mkdir -p "$d"
  ( cd "$d" && sh "$t/setup.sh" >/dev/null 2>&1 )
  if ( cd "$d" && sh "$t/verify.sh" >/dev/null 2>&1 ); then
    echo "FAIL $name: verifier passed before the task was done"; fails=$((fails+1))
  else
    echo "ok   $name: fails before"
  fi
  ( cd "$d" && sh "$t/solve.sh" >/dev/null 2>&1 )
  if ( cd "$d" && sh "$t/verify.sh" >/dev/null 2>&1 ); then
    echo "ok   $name: passes after a solution"
  else
    echo "FAIL $name: verifier rejects the known solution"; fails=$((fails+1))
  fi
done
if [ "$fails" -eq 0 ]; then echo; echo "all task verifiers behave"; else echo; echo "$fails verifier problem(s)"; exit 1; fi
