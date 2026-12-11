#!/bin/sh
# Remove a temporary directory without letting the removal decide the script's exit status.
#
# A server killed a moment ago can still be writing, so `rm -rf` fails with "Directory not
# empty" — and a cleanup trap's status becomes the script's status, turning a green test into a
# red one (this happened in CI: "rm: cannot remove ...: Directory not empty" failed `make
# check` after every assertion had passed). Retry once, then give up quietly: a leftover
# temporary directory is not a test failure.
remove_tmp() {
  rm -rf "$1" 2>/dev/null || true
  if [ -d "$1" ]; then
    sleep 0.2
    rm -rf "$1" 2>/dev/null || true
  fi
  return 0
}
