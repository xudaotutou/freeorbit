#!/bin/sh
# What the model is about to see.
#
# The workspace is bind-mounted into the sandbox, so every file in it is readable by every
# command the model runs. That is the point of the bind mount, and it is also the one
# reachability decision an operator makes without noticing: a repository with a `.env` in it
# hands over a live credential before any sandbox question is asked.
#
# This scans a directory for the things that are almost never meant to be in a workspace and
# reports them. It does not redact, block, or upload anything; it prints a list and returns a
# non-zero status so a launcher can decide (container/run.sh warns, or refuses with STRICT=1).
#
#   scripts/workspace-scan.sh <dir>
#
# Exits 0 when nothing was found, 1 when something was. Skips dependency trees and VCS
# internals for speed, except `.git/config`, which is checked for credentials in remote URLs.

set -u

DIR=${1:-}
if [ -z "$DIR" ] || [ ! -d "$DIR" ]; then
  echo "usage: $0 <directory>" >&2
  exit 2
fi

findings=0

report() { # path, kind, advice
  printf '%s\t%s\t%s\n' "$1" "$2" "$3"
  findings=$((findings + 1))
}

# Fast, portable prune: dependency outputs and VCS internals are not where a secret lives.
files=$(find "$DIR" \
  \( -name node_modules -o -name target -o -name _build -o -name dist \
     -o -name .git -o -name .mooncakes -o -name .orbit -o -name vendor \) -prune -o \
  -type f -print 2>/dev/null || true)

while IFS= read -r path; do
  [ -n "$path" ] || continue
  base=${path##*/}
  rel=${path#"$DIR"/}
  case "$base" in
    .env|.env.*)
      report "$rel" "environment file" "a live credential for whatever it configures" ;;
    id_rsa*|id_dsa*|id_ecdsa*|id_ed25519*)
      report "$rel" "ssh private key" "remove it; the workspace is readable by commands" ;;
    .npmrc|.netrc|.pgpass|.git-credentials|.pypirc|.htpasswd)
      report "$rel" "credential file" "remove it or mount a sanitised copy" ;;
    credentials|credentials.json|service-account*.json|kubeconfig|config.json)
      report "$rel" "cloud credential (check it)" "review: is this a real secret or a template?" ;;
    *.pem|*.key|*.p12|*.pfx|*.jks)
      report "$rel" "key material" "remove it, or confirm it is a test fixture" ;;
    authorized_keys|known_hosts)
      report "$rel" "ssh trust file (check it)" "usually harmless; review before granting a shell" ;;
  esac
done <<EOF
$files
EOF

# A socket in the workspace is a live control channel, not a file.
sockets=$(find "$DIR" -type s \( -name '*.sock' -o -name 'docker.sock' -o -name 'podman.sock' \) 2>/dev/null || true)
if [ -n "$sockets" ]; then
  printf '%s\n' "$sockets" | while IFS= read -r path; do
    [ -n "$path" ] || continue
    report "${path#"$DIR"/}" "unix socket" "a mounted socket is the host's authority, not a file"
  done
  findings=$((findings + 1))
fi

# Remote URLs can carry a token: https://user:token@host/…
if [ -f "$DIR/.git/config" ]; then
  if grep -Eq 'https?://[^/@[:space:]]+:[^/@[:space:]]+@' "$DIR/.git/config" 2>/dev/null; then
    report ".git/config" "credential in a remote URL" "rewrite the remote without the token"
  fi
fi

if [ "$findings" -eq 0 ]; then
  echo "workspace-scan: no credentials found in $DIR"
  exit 0
fi
echo "workspace-scan: $findings finding(s) in $DIR — the model's commands can read all of them" >&2
exit 1
