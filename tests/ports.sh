#!/bin/sh
# Port allocation for the test suite, so two scripts — or two calls in one script — can never
# claim the same port.
#
# Fixed numbers in test scripts are a slow-acting bug: they look safe until another script's
# dynamic range grows into them, and then the failure appears as "port N did not open" on a few
# percent of runs. Asking the OS is better, but not enough on its own: a sequence of
# `set -- $(alloc_ports N)` calls releases each socket before the next call binds, so the OS is
# free to hand the same number back. That happened here — the ledger suite's owner section
# allocated the ports the strict-mode section was already using, and one gateway talked to the
# other's mock.
#
# So this file keeps the numbers it has issued, per script (keyed by the shell's PID), and never
# issues one twice. The ledger is a dot file under $TMPDIR; a stale one only costs a few skipped
# ports, and each script's own cleanup removes it.

# The file this script's allocations are recorded in.
orbit_ports_file() {
  printf '%s/orbit-test-ports.%s' "${TMPDIR:-/tmp}" "$$"
}

# alloc_ports <count> — print <count> distinct free ports that this script has not used yet.
alloc_ports() {
  python3 - "$1" "$(orbit_ports_file)" <<'PY'
import os, socket, sys
want = int(sys.argv[1])
path = sys.argv[2]
used = set()
if os.path.exists(path):
    try:
        used = {int(x) for x in open(path, encoding="utf-8").read().split()}
    except ValueError:
        used = set()
socks, ports, tries = [], [], 0
while len(ports) < want and tries < 20000:
    tries += 1
    probe = socket.socket()
    try:
        probe.bind(("127.0.0.1", 0))
    except OSError:
        probe.close()
        continue
    port = probe.getsockname()[1]
    if port in used or port in ports:
        probe.close()
        continue
    socks.append(probe)
    ports.append(port)
for s in socks:
    s.close()
if len(ports) < want:
    sys.exit("could not find %d free ports" % want)
with open(path, "a", encoding="utf-8") as out:
    out.write(" ".join(str(p) for p in ports) + " ")
print(" ".join(str(p) for p in ports))
PY
}

# alloc_block <count> — print a base port whose next <count> ports are all free and unused.
alloc_block() {
  python3 - "$1" "$(orbit_ports_file)" <<'PY'
import os, socket, sys
span = int(sys.argv[1])
path = sys.argv[2]
used = set()
if os.path.exists(path):
    try:
        used = {int(x) for x in open(path, encoding="utf-8").read().split()}
    except ValueError:
        used = set()
for _ in range(4000):
    probe = socket.socket()
    try:
        probe.bind(("127.0.0.1", 0))
    except OSError:
        probe.close()
        continue
    base = probe.getsockname()[1]
    probe.close()
    if base < 1024 or base + span + 1 > 65535:
        continue
    if any(base + i in used for i in range(span + 1)):
        continue
    held, ok = [], True
    for i in range(span + 1):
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
        with open(path, "a", encoding="utf-8") as out:
            out.write(" ".join(str(base + i) for i in range(span + 1)) + " ")
        print(base)
        sys.exit(0)
sys.exit("no free port block of %d" % span)
PY
}
