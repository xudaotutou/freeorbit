#!/bin/sh
# Port allocation for the test suite, so two scripts can never claim the same port.
#
# Fixed port numbers in test scripts are a slow-acting bug: they look safe until a second
# script's dynamic range grows into them, and then the failure appears as "port N did not
# open" on a few percent of runs (measured: gateway_tests picked BASE+12 = the ledger's
# MOCK_OFF_PORT on one out of thirty runs, because BASE = 18600 + ($$ % 30) * 40).
#
# These helpers ask the operating system for free ports instead. `alloc_ports N` binds N
# sockets at once so no two are the same, prints them space-separated and closes them;
# `alloc_block N` finds a base port whose next N ports are all free, which keeps scripts that
# address a range as `BASE + k`.
#
# Both are a best effort by construction — the sockets are released before the server binds
# them — but the window is microseconds and nothing else in this suite runs concurrently
# with them.

# alloc_ports <count> — print <count> distinct free ports, space-separated.
alloc_ports() {
  python3 - "$1" <<'PY'
import socket, sys
n = int(sys.argv[1])
socks, ports = [], []
for _ in range(n):
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    socks.append(s)
    ports.append(s.getsockname()[1])
print(" ".join(str(p) for p in ports))
for s in socks:
    s.close()
PY
}

# alloc_block <count> — print a base port such that base..base+count are all free.
alloc_block() {
  python3 - "$1" <<'PY'
import socket, sys
n = int(sys.argv[1])
for _ in range(2000):
    probe = socket.socket()
    probe.bind(("127.0.0.1", 0))
    base = probe.getsockname()[1]
    probe.close()
    if base < 1024 or base + n + 1 > 65535:
        continue
    held, ok = [], True
    for i in range(n + 1):
        try:
            t = socket.socket()
            t.bind(("127.0.0.1", base + i))
            held.append(t)
        except OSError:
            ok = False
            break
    for t in held:
        t.close()
    if ok:
        print(base)
        sys.exit(0)
sys.exit("no free port block of %d" % n)
PY
}
