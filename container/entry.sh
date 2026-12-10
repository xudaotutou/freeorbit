#!/usr/bin/env bash
# Container entry point.
#
# In proxy mode the credential lives in a sidecar, so this process must not start before
# that sidecar is listening: a keyless agent that raced ahead would report a network error
# for what is really a startup order. Waiting here keeps the failure honest, and the wait
# is bounded so a missing sidecar fails fast instead of hanging.
set -u

if [ "${ORBIT_LLM_PROXY:-}" = "1" ]; then
  host=127.0.0.1
  port=18990
  base=${ORBIT_API_BASE:-}
  if [ -n "$base" ]; then
    rest=${base#http://}
    rest=${rest#https://}
    hostport=${rest%%/*}
    case $hostport in
      *:*) host=${hostport%:*}; port=${hostport##*:} ;;
      *) host=$hostport ;;
    esac
  fi
  i=0
  while [ $i -lt 100 ]; do
    if (exec 3<>/dev/tcp/$host/$port) 2>/dev/null; then
      exec 3<&- 2>/dev/null || true
      break
    fi
    i=$((i + 1))
    sleep 0.1
  done
  if [ $i -ge 100 ]; then
    echo "freeorbit: no credential gateway at $host:$port; refusing to run keyless" >&2
    exit 1
  fi
fi

# A one-shot deployment needs a way to see that the session ended: the gateway sidecar
# exits when this file appears, so a Pod or a compose stack can finish by itself.
if [ -n "${ORBIT_DONE_FILE:-}" ]; then
  orbitd "$@"
  code=$?
  : > "$ORBIT_DONE_FILE" 2>/dev/null || true
  exit $code
fi

exec orbitd "$@"
