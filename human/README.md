# The human side of a conversation

`inbox.jsonl` here is where a person talks to a running session: one message per line, plain
text. The session reads it at a turn boundary and the lines arrive in its context as
`[human] ...`.

This directory is mounted **read-only** into the agent container (`HUMAN_DIR` in
`deploy/compose.yaml`, `ORBIT_HUMAN_DIR` in the runtime). That is the point: a message in a
person's voice is a write surface with one owner, and the owner is the person. A session can
read it; it cannot write it, not even by guessing the path.

```bash
echo "use make -j4" >> human/inbox.jsonl   # say something (or: orbitd say <id> "...")
orbitd stop <id>                            # ask the command it is running to stop
```

The console (ADR 0006) and `orbitd say` write here; a running `orbitd` only reads.
