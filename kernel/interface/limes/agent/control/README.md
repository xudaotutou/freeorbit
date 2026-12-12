Things a person says to a session that is already running.

The human side is a file (`<session>/human/inbox.jsonl`, one message per line) because the
transcript is the model's write surface and two writers would race: the guest reads it at
the top of a turn and writes it back after the model replies, so anything written in
between is lost. The path is deliberately **not** in the guest's environment: the model
must not be able to write the other side of the conversation.
`recv` parks this coroutine on the host — no polling, no thread.