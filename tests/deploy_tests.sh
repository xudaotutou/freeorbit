#!/bin/sh
# The deployment files are code: they name environment variables the runtime reads, and the
# two containers have to agree on the handshake that lets a one-shot session finish. These
# checks keep the manifests in step with the runtime, without needing Docker, a cluster, or a
# network — the manifests themselves were exercised against podman when they were written
# (docs/deploy.md says how).
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
COMPOSE=$ROOT/deploy/compose.yaml
K8S=$ROOT/deploy/kubernetes.yaml
NP=$ROOT/deploy/networkpolicy.yaml
SECRET=$ROOT/deploy/secret.yaml
fails=0

ok() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

[ -f "$COMPOSE" ] || { echo "missing $COMPOSE" >&2; exit 1; }
[ -f "$K8S" ] || { echo "missing $K8S" >&2; exit 1; }
[ -f "$SECRET" ] || { echo "missing $SECRET" >&2; exit 1; }

has() { # file label pattern
  if grep -qE -- "$3" "$1"; then ok "$2"; else bad "$2 (no match for: $3 in $(basename "$1"))"; fi
}
hasnt() {
  if grep -qE -- "$3" "$1"; then bad "$2 (found: $3)"; else ok "$2"; fi
}
block() { # file start end  -> the text between two section headings
  awk -v start="$2" -v end="$3" '$0 ~ start {f=1} $0 ~ end {f=0} f' "$1"
}

# ---- compose: the key is in the gateway, never in the agent -------------------------
gateway=$(block "$COMPOSE" '^  gateway:' '^  agent:')
agent=$(block "$COMPOSE" '^  agent:' '^volumes:')

if printf '%s' "$gateway" | grep -qE 'ORBIT_API_KEY:'; then
  ok "compose: the gateway holds the provider key"
else
  bad "compose: the gateway has no ORBIT_API_KEY"
fi
if printf '%s' "$agent" | grep -qE 'ORBIT_API_KEY:'; then
  bad "compose: the agent container is given the provider key"
else
  ok "compose: the agent container is given no provider key"
fi
if printf '%s' "$agent" | grep -qE 'ORBIT_LLM_PROXY: "1"'; then
  ok "compose: the agent runs keyless against the gateway"
else
  bad "compose: the agent is not in keyless mode"
fi
if printf '%s' "$agent" | grep -qE 'network_mode: "service:gateway"'; then
  ok "compose: the agent shares the gateway's network namespace"
else
  bad "compose: the agent does not share the gateway's network namespace"
fi

# ---- compose: the handshake that ends a one-shot session ----------------------------
if printf '%s' "$gateway" | grep -qE 'ORBIT_GATEWAY_EXIT_FILE: /session/agent\.done'; then
  ok "compose: the gateway watches for the session's done file"
else
  bad "compose: the gateway does not watch for the done file"
fi
if printf '%s' "$agent" | grep -qE 'ORBIT_DONE_FILE: /session/agent\.done'; then
  ok "compose: the agent writes the same done file"
else
  bad "compose: the agent does not write the done file"
fi
if printf '%s' "$gateway" | grep -qE -- '- session:/session' &&
   printf '%s' "$agent" | grep -qE -- '- session:/session'; then
  ok "compose: both containers mount the handshake volume"
else
  bad "compose: the handshake volume is not mounted by both containers"
fi

# ---- compose: hardening is not optional ---------------------------------------------
for pattern in 'cap_drop: \["ALL"\]' 'no-new-privileges:true' 'read_only: true'; do
  n=$(grep -cE -- "$pattern" "$COMPOSE" || true)
  if [ "$n" = "2" ]; then
    ok "compose: both services set ${pattern%%:*}"
  else
    bad "compose: ${pattern%%:*} is set on $n service(s), not 2"
  fi
done

# ---- kubernetes: same pairing, same handshake ---------------------------------------
if grep -qE 'valueFrom:' "$K8S" && grep -qE 'secretKeyRef:' "$K8S"; then
  ok "kubernetes: the gateway reads the key from a Secret"
else
  bad "kubernetes: the gateway does not read the key from a Secret"
fi
if grep -qE 'sk-[A-Za-z0-9]' "$K8S"; then
  bad "kubernetes: a literal key is in the manifest"
else
  ok "kubernetes: no literal key in the manifest"
fi
if grep -qE 'ORBIT_LLM_PROXY' "$K8S"; then
  ok "kubernetes: the agent runs keyless against the gateway"
else
  bad "kubernetes: the agent is not in keyless mode"
fi
n=$(grep -cE 'ORBIT_DONE_FILE|ORBIT_GATEWAY_EXIT_FILE' "$K8S" || true)
if [ "$n" = "2" ]; then
  ok "kubernetes: the done-file handshake is on both containers"
else
  bad "kubernetes: the done-file handshake appears $n time(s), expected 2"
fi
n=$(grep -cE 'mountPath: /session' "$K8S" || true)
if [ "$n" = "2" ]; then
  ok "kubernetes: both containers mount the handshake volume"
else
  bad "kubernetes: /session is mounted $n time(s), expected 2"
fi
n=$(grep -cE 'name: session' "$K8S" || true)
if [ "$n" -ge 3 ]; then
  ok "kubernetes: the handshake volume is declared and mounted"
else
  bad "kubernetes: the session volume is declared $n time(s), expected a declaration and two mounts"
fi
n=$(grep -cE 'drop: \["ALL"\]' "$K8S" || true)
if [ "$n" = "2" ]; then
  ok "kubernetes: both containers drop every capability"
else
  bad "kubernetes: capabilities are dropped $n time(s), expected 2"
fi
if grep -qE '^[[:space:]]*automountServiceAccountToken:[[:space:]]*false' "$K8S"; then
  ok "kubernetes: the Pod does not automount a service-account token"
else
  bad "kubernetes: automountServiceAccountToken: false is not set on the Pod"
fi

# ---- networkpolicy: an opt-in egress policy for a real cluster ----------------------
# deploy/networkpolicy.yaml is applied separately (podman play kube ignores it), and it is
# the only thing that keeps a command from reaching cluster-internal services or the cloud
# metadata service. Keep it selecting the same Pod the manifest creates.
if [ -f "$NP" ] && grep -qE '^kind: NetworkPolicy' "$NP" && grep -qE '^[[:space:]]*app: freeorbit[[:space:]]*$' "$NP"; then
  ok "networkpolicy: a NetworkPolicy selects the app: freeorbit Pod"
else
  bad "networkpolicy: deploy/networkpolicy.yaml is missing or does not select app: freeorbit"
fi
if [ -f "$NP" ] && grep -qE '^[[:space:]]*-[[:space:]]*169\.254\.169\.254/32' "$NP"; then
  ok "networkpolicy: the cloud metadata service is excluded from egress"
else
  bad "networkpolicy: 169.254.169.254/32 is not excluded from egress"
fi

# ---- the secret template must stay a template ---------------------------------------
if grep -qE 'REPLACE_ME' "$SECRET"; then
  ok "the secret template still asks for the key"
else
  bad "the secret template no longer has a placeholder"
fi
if grep -qE 'sk-[A-Za-z0-9]{8}' "$SECRET"; then
  bad "the secret template contains something that looks like a key"
else
  ok "the secret template contains no key"
fi

# ---- the session record is memory, not evidence -------------------------------------
# The hash chain makes an edit visible, it does not prevent one. A doc or manifest that
# claims the record cannot be rewritten describes a product this repository does not ship,
# so catch that sentence in the places a person copies a deployment from.
hits=$(grep -nE 'cannot (edit|rewrite)[^.]*record' \
  "$ROOT/README.md" "$COMPOSE" "$K8S" "$ROOT/container/Containerfile" 2>/dev/null \
  | sed "s|^$ROOT/||" || true)
if [ -n "$hits" ]; then
  while IFS= read -r hit; do
    file=${hit%%:*}
    rest=${hit#*:}
    line=${rest%%:*}
    bad "$file:$line: claims the session record cannot be rewritten — the chain makes an edit visible, it does not prevent one"
  done <<EOF
$hits
EOF
else
  ok "no deployment doc claims the session record cannot be rewritten"
fi

if [ "$fails" -eq 0 ]; then echo "all deploy checks passed"; else echo "$fails deploy check(s) failed"; exit 1; fi
