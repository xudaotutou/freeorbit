Background commands: the host owns the processes, the model owns the policy. Spawning
returns a handle immediately, and the model decides when to poll, wait or cancel. Output
goes to a log file rather than into the reply, so polling does not grow the transcript.

Every function is async: one async interface keeps a single lowering shape on both sides
(the async trait), instead of mixing sync and async functions in one interface.
Background work, of one of two kinds: a shell command, or another instance of this same
agent. Both get a handle and the same four follow-up operations, because the lifecycle is
identical — spawn, poll, wait, cancel — and only the payload differs. Keeping one
interface is what stops the models' two copies of that lifecycle from drifting apart.