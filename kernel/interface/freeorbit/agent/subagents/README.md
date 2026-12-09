Sub-agents: another instance of this same component, run by the host on behalf of the
model. The shape is deliberately the one `jobs` uses — the model gets a handle and decides
when to poll, wait or cancel — because that is the whole point: the harness supplies the
mechanism, the model decides how much parallelism it wants.

All-async, for the same reason `jobs` is: one lowering shape per interface.