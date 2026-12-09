Things a person says to a session that is already running.

The human side is a file (`$ORBIT_INBOX`, one message per line) because the transcript is
the model's write surface and two writers would race: the guest reads it at the top of a
turn and writes it back after the model replies, so anything written in between is lost.
`recv` parks this coroutine on the host — no polling, no thread.