# orbit-session

The shared reader for a FreeOrbit session directory, used by the console API and the host's
terminal commands `orbitd watch` and `orbitd say` (and available to any future CLI). No UI
dependency: only `serde_json` and `anyhow`, so the console can read sessions without dragging
a terminal toolkit in.

A session is a plain directory under `$ORBIT_HOME/sessions/<id>`:

| path | what it is |
|---|---|
| `meta.json` | counters and status (host-written; every field optional on read) |
| `transcript.json` | the model's working memory: `[{role, content}, ...]` |
| `human/inbox.jsonl` | where a person writes; append-only, one message per line |
| `stop` | touch it to stop the command that is running now |
| `log/tasks/index.jsonl` | append-only record of background tasks (one `start`/`end` line each) |

## API

```rust
use orbit_session::Session;

let sessions = Session::list(&home);            // newest first; non-sessions skipped
let session = Session::open(&dir)?;             // a directory, nothing read yet
let meta = session.meta();                      // defaults for missing fields, never panics
let events = session.timeline(None);            // transcript + task ledger, in order
let page = session.timeline(Some(last_seq));    // only events with seq > last_seq
session.send_human("please run the tests")?;    // appends to human/inbox.jsonl
session.request_stop()?;                        // touches stop

// The same thing addressed from outside a session, which is what the console API and
// `orbitd say` use: the channel resolution (ORBIT_HUMAN_DIR, else <home>/human/<id>/ for a
// launched session, else <session>/human/) lives in one place.
orbit_session::send_human(&home, "night-1", "use make -j4")?;
```

`TimelineCache` wraps the same timeline with the `(len, mtime)` fingerprint the console and
`orbitd watch` poll with, so a poller does not re-parse an unchanged transcript.

## The two rules

- **Reading never panics.** A torn, missing or mistyped file is an absence, not a crash: a
  live session is being written while this runs.
- **Writing is append or touch.** `send_human` appends, `request_stop` touches. Nothing here
  rewrites the transcript: that file is the model's own memory.

## Timeline order

`transcript.json` and `log/tasks/index.jsonl` are independent append-only files with no
shared clock, so the merge is by source order: **the transcript in its own order first, then
the task ledger in its own order.** `Event::seq` is the index in that merged list, which is
what `since` pages on; it is absolute, so pages compose. `Event::at` carries a timestamp when
a source records one (neither does today).

## Tests

```bash
cd session && cargo test
```

The demo prints a real session's timeline:

```bash
cargo run --example timeline -- /path/to/.orbit/sessions/<id>
```
