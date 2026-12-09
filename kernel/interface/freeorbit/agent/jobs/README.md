Background commands: the host owns the processes, the model owns the policy. Spawning
returns a handle immediately, and the model decides when to poll, wait or cancel. Output
goes to a log file rather than into the reply, so polling does not grow the transcript.

Every function is async: one async interface keeps a single lowering shape on both sides
(the async trait), instead of mixing sync and async functions in one interface.