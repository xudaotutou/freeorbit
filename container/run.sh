#!/usr/bin/env bash
# Run one session with the credential outside the sandbox, behind a hardened container.
#
# Two containers, one network namespace:
#   freeorbit-<id>          the agent: uid 1000, no capabilities, no key, read-only root
#   freeorbit-<id>-gateway  the credential: same netns, forwards model calls to the provider
#
# The command path is untouched: the model still runs `bash -lc` inside its own container,
# synchronously, with the same filesystem. The gateway is not in that path -- it only sits
# where `llm.complete` always sat, and the key it holds is the only thing the sandbox lacks.
#
#   ./container/run.sh "build the project and fix the failing test"
#   WORKDIR=/srv/project SESSION=nightly ./container/run.sh "..."
#
# Requires: podman, a built image (make image), ORBIT_API_KEY in the environment.
set -euo pipefail

IMAGE=${IMAGE:-freeorbit:dev}
WORKDIR=${WORKDIR:-$PWD}
# Session state is kept apart from the project tree: throwing the workspace away must not
# throw away the record of what happened. Default: one directory per image next to it.
STATE_DIR=${STATE_DIR:-$PWD/.orbit-state}
TASK=${TASK:-${1:-}}
SESSION=${SESSION:-}
MEMORY=${MEMORY:-1g}
CPUS=${CPUS:-1}
PIDS=${PIDS:-256}
GATEWAY_PORT=${GATEWAY_PORT:-18990}
# The session id decides two host directories, so run.sh generates one when the caller does
# not name a session. It is the same shape the runtime makes: `<unix seconds>-<6 hex>`.
SESSION=${SESSION:-$(date +%s)-$(od -An -N3 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n' || printf '%06x' $$)}
NAME=${NAME:-freeorbit-$SESSION}
# The person's side of the conversation: one directory per session, mounted read-only into
# the agent. Without this the host falls back to `<session>/human/inbox.jsonl`, which lives in
# the one directory the model can write (it has to, for the transcript) — and then a session
# could put words in a person's mouth.
HUMAN_DIR=${HUMAN_DIR:-$STATE_DIR/human/$SESSION}

if [ -z "$TASK" ]; then
  echo "usage: $0 \"<task>\"   (or set TASK=...)" >&2
  exit 2
fi
if [ -z "${ORBIT_API_KEY:-}" ] && [ -z "${ORBIT_GATEWAY_KEY_FILE:-}" ]; then
  echo "run.sh needs ORBIT_API_KEY (or ORBIT_GATEWAY_KEY_FILE) for the gateway" >&2
  exit 2
fi
if [ ! -d "$WORKDIR" ]; then
  echo "WORKDIR is not a directory: $WORKDIR" >&2
  exit 2
fi

mkdir -p "$STATE_DIR/human" "$STATE_DIR/ephemeral" "$STATE_DIR/sessions"
mkdir -p "$HUMAN_DIR"
# Podman would create these as root; the image runs as uid 1000 and has to write them.
mkdir -p "$STATE_DIR/sessions/$SESSION" "$STATE_DIR/ephemeral/$SESSION"

# What the model can read is decided here, not by the container: a `.env` in the workspace is
# a live credential for every command. Warn by default; STRICT=1 refuses to start.
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
if [ -x "$ROOT/scripts/workspace-scan.sh" ]; then
  set +e
  "$ROOT/scripts/workspace-scan.sh" "$WORKDIR"
  scan=$?
  set -e
  if [ "$scan" -ne 0 ]; then
    if [ "${STRICT:-0}" = "1" ]; then
      echo "run.sh: refusing to start: the workspace above will be readable by the model" >&2
      echo "run.sh: remove those files, use a sanitised copy, or unset STRICT=1 to proceed" >&2
      exit 3
    fi
    echo "run.sh: warning: those files will be readable by the model's commands" >&2
  fi
fi

# The same hardening for both containers: they differ only in what they hold.
HARDEN=(
  --userns=keep-id
  --cap-drop=ALL
  --security-opt no-new-privileges
  --pids-limit="$PIDS"
  --memory="$MEMORY"
  --cpus="$CPUS"
  --read-only
  --tmpfs /tmp:rw,size=64m
)

# Model settings belong to the agent; the credential belongs to the gateway.
AGENT_ENV=(
  -e ORBIT_LLM_PROXY=1
  -e ORBIT_API_BASE="http://127.0.0.1:$GATEWAY_PORT/v1"
  -e ORBIT_HOME=/state
  -e ORBIT_WORKDIR=/work
  # Read-only in the agent: it may read what a person said, never write it.
  -e ORBIT_HUMAN_DIR=/human
)
# EPHEMERAL=1 gives the session a copy of the workspace and returns a diff, so the real tree
# is never written. Off by default here: this script's job is "let the agent work in this
# directory", and a copy is a different bargain.
if [ "${EPHEMERAL:-0}" = "1" ]; then
  AGENT_ENV+=(-e ORBIT_EPHEMERAL=1)
fi
for var in ORBIT_MODEL ORBIT_API_STYLE ORBIT_MAX_TOKENS ORBIT_TEMPERATURE \
           ORBIT_RESPONSE_FORMAT ORBIT_LLM_RETRIES ORBIT_LLM_MIN_INTERVAL_MS \
           ORBIT_CTX_LIMIT ORBIT_MAX_COST; do
  if [ -n "${!var:-}" ]; then AGENT_ENV+=(-e "$var=${!var}"); fi
done

GATEWAY_ENV=(
  -e ORBIT_GATEWAY_LISTEN="127.0.0.1:$GATEWAY_PORT"
  -e ORBIT_API_BASE="${ORBIT_PROVIDER_BASE:-${ORBIT_API_BASE:-}}"
)
for var in ORBIT_API_STYLE ORBIT_API_TAGS ORBIT_ANTHROPIC_VERSION; do
  if [ -n "${!var:-}" ]; then GATEWAY_ENV+=(-e "$var=${!var}"); fi
done

cleanup() {
  podman rm -f "$NAME-gateway" >/dev/null 2>&1 || true
  podman rm -f "$NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

SESSION_ARGS=()
if [ -n "$SESSION" ]; then SESSION_ARGS=(--session "$SESSION"); fi

# The agent waits for the gateway's port before it execs orbitd (container/entry.sh), so the
# start order below is not a race.
# The workspace is mounted read-only exactly when the session works on a copy; /state is
# read-only with only this session's record and copy-workspace writable, so the model can
# write its own transcript but not its record, a sibling session, or the human's side.
WORK_MOUNT="$WORKDIR":/work:z
if [ "${EPHEMERAL:-0}" = "1" ]; then WORK_MOUNT="$WORKDIR":/work:ro,z; fi

podman run -d --name "$NAME" \
  "${HARDEN[@]}" \
  -v "$WORK_MOUNT" \
  -v "$STATE_DIR":/state:ro,z \
  -v "$STATE_DIR/sessions/$SESSION":/state/sessions/"$SESSION":z \
  -v "$STATE_DIR/ephemeral/$SESSION":/state/ephemeral/"$SESSION":z \
  -v "$HUMAN_DIR":/human:ro,z \
  "${AGENT_ENV[@]}" \
  "$IMAGE" run "${SESSION_ARGS[@]}" "$TASK" >/dev/null

if [ -n "${ORBIT_GATEWAY_KEY_FILE:-}" ]; then
  podman run -d --name "$NAME-gateway" \
    "${HARDEN[@]}" \
    --network="container:$NAME" \
    -v "$ORBIT_GATEWAY_KEY_FILE":/run/orbit-key:ro,z \
    -e ORBIT_GATEWAY_KEY_FILE=/run/orbit-key \
    "${GATEWAY_ENV[@]}" \
    --entrypoint /usr/local/bin/orbit-llm-gateway "$IMAGE" >/dev/null
else
  podman run -d --name "$NAME-gateway" \
    "${HARDEN[@]}" \
    --network="container:$NAME" \
    -e ORBIT_API_KEY="${ORBIT_API_KEY}" \
    "${GATEWAY_ENV[@]}" \
    --entrypoint /usr/local/bin/orbit-llm-gateway "$IMAGE" >/dev/null
fi

# Wait for the session, then show what it said. The exit code is the session's: podman
# prints it on stdout and may also exit with it, so accept either shape.
set +e
code=$(podman wait "$NAME")
waited=$?
set -e
if [ -z "$code" ]; then code=$waited; fi
podman logs "$NAME" 2>&1 || true
if [ "$code" != "0" ]; then
  echo "--- gateway ---" >&2
  podman logs "$NAME-gateway" 2>&1 | tail -5 >&2 || true
fi
exit "$code"
