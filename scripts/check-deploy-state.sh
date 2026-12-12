#!/bin/sh
# The agent's session state must not live in the workspace the model can write.
#
# /work is mounted writable into the agent container, and every command the model runs can
# change it; the session record (transcript, meta, logs) must survive losing /work. The split
# is about losing the workspace, not about making the record tamper-proof — the session shares
# orbitd's uid (docs/limitations.md). Both shipped manifests therefore keep ORBIT_HOME on a
# volume of its own at /state, separate from the workspace at /work. This is the regression
# guard for that split:
# it fails if ORBIT_HOME moves back under /work, or if the /state mount or the workspace
# mount disappears.
#
# Run from anywhere: sh scripts/check-deploy-state.sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
COMPOSE=$ROOT/deploy/compose.yaml
K8S=$ROOT/deploy/kubernetes.yaml
fails=0

ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

[ -f "$COMPOSE" ] || { echo "missing $COMPOSE" >&2; exit 1; }
[ -f "$K8S" ] || { echo "missing $K8S" >&2; exit 1; }

# A manifest without its comment lines: prose about /work must not trip a value check.
code() { grep -v '^[[:space:]]*#' "$1" || true; }
# block <file> <start-regex> <end-regex> — the code between two section headings.
block() { code "$1" | awk -v start="$2" -v end="$3" '$0 ~ start {f=1} $0 ~ end {f=0} f'; }

home_of() { # <text> <how-to-read-the-value> ; prints the value without quotes
  printf '%s\n' "$1" | sed -n 's/^[[:space:]]*ORBIT_HOME:[[:space:]]*//p' | head -1 | tr -d '"'
}

# ---- nothing under deploy/ may put session state in the model's workspace --------------
for manifest in "$ROOT"/deploy/*.yaml; do
  if code "$manifest" | grep -qE '/work/\.orbit'; then
    bad "$(basename "$manifest"): session state is still under /work"
  else
    ok "$(basename "$manifest"): no session state under /work"
  fi
done

# ---- compose: the agent's ORBIT_HOME is /state, on a mounted volume of its own ---------
compose_agent=$(block "$COMPOSE" '^  agent:[[:space:]]*$' '^volumes:[[:space:]]*$')
compose_home=$(home_of "$compose_agent")
case $compose_home in
  '')          bad "compose: the agent has no ORBIT_HOME" ;;
  /work|/work/*) bad "compose: the agent's ORBIT_HOME is under /work ($compose_home); session state must stay on its own volume at /state" ;;
  /state)      ok "compose: the agent's ORBIT_HOME is /state" ;;
  *)           bad "compose: the agent's ORBIT_HOME is $compose_home, expected /state" ;;
esac
if printf '%s\n' "$compose_agent" | grep -qE '^[[:space:]]*-[[:space:]]*orbit-state:/state[[:space:]]*$'; then
  ok "compose: the agent mounts the state volume at /state"
else
  bad "compose: the agent does not mount orbit-state at /state"
fi
if printf '%s\n' "$compose_agent" | grep -qE '^[[:space:]]*-[[:space:]]*[^[:space:]]*:/work[[:space:]]*$'; then
  ok "compose: the agent still mounts the workspace at /work"
else
  bad "compose: the agent no longer mounts a workspace at /work"
fi
compose_volumes=$(code "$COMPOSE" | awk '/^volumes:[[:space:]]*$/{f=1; next} f')
if printf '%s\n' "$compose_volumes" | grep -qE '^[[:space:]]*orbit-state:[[:space:]]*$'; then
  ok "compose: the orbit-state volume is declared"
else
  bad "compose: the orbit-state volume is not declared under volumes:"
fi

# ---- kubernetes: the agent container's ORBIT_HOME is /state, on its own emptyDir -------
k8s_agent=$(block "$K8S" '^    - name: agent[[:space:]]*$' '^  volumes:[[:space:]]*$')
k8s_home=$(printf '%s\n' "$k8s_agent" | awk '
  /- name: ORBIT_HOME[[:space:]]*$/ {
    getline
    gsub(/^[[:space:]]*value:[[:space:]]*/, "")
    gsub(/"/, "")
    print
    exit
  }')
case $k8s_home in
  '')          bad "kubernetes: the agent has no ORBIT_HOME" ;;
  /work|/work/*) bad "kubernetes: the agent's ORBIT_HOME is under /work ($k8s_home); session state must stay on its own volume at /state" ;;
  /state)      ok "kubernetes: the agent's ORBIT_HOME is /state" ;;
  *)           bad "kubernetes: the agent's ORBIT_HOME is $k8s_home, expected /state" ;;
esac
if printf '%s\n' "$k8s_agent" | grep -qE 'name: state' &&
   printf '%s\n' "$k8s_agent" | grep -qE 'mountPath: /state'; then
  ok "kubernetes: the agent mounts the state volume at /state"
else
  bad "kubernetes: the agent does not mount the state volume at /state"
fi
if printf '%s\n' "$k8s_agent" | grep -qE 'mountPath: /work'; then
  ok "kubernetes: the agent still mounts the workspace at /work"
else
  bad "kubernetes: the agent no longer mounts a workspace at /work"
fi
k8s_volumes=$(code "$K8S" | awk '/^  volumes:[[:space:]]*$/{f=1; next} f')
if printf '%s\n' "$k8s_volumes" | grep -qE '^[[:space:]]*-[[:space:]]*name: state[[:space:]]*$'; then
  ok "kubernetes: the state volume is declared"
else
  bad "kubernetes: the state volume is not declared under volumes:"
fi

# ---- the done-file handshake the split must not disturb -------------------------------
if printf '%s\n' "$compose_agent" | grep -qE 'ORBIT_DONE_FILE: /session/agent\.done' &&
   printf '%s\n' "$compose_agent" | grep -qE -- '-[[:space:]]*session:/session'; then
  ok "compose: the agent's side of the done-file handshake is intact"
else
  bad "compose: the agent's done-file handshake changed"
fi
if printf '%s\n' "$k8s_agent" | grep -qE 'ORBIT_DONE_FILE' &&
   printf '%s\n' "$k8s_agent" | grep -qE 'mountPath: /session'; then
  ok "kubernetes: the agent's side of the done-file handshake is intact"
else
  bad "kubernetes: the agent's done-file handshake changed"
fi

if [ "$fails" -eq 0 ]; then
  echo "deploy state split is intact: ORBIT_HOME is /state, the workspace is /work"
else
  echo "$fails deploy state check(s) failed" >&2
  exit 1
fi
