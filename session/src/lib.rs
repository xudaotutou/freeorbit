//! The shared reader for a FreeOrbit session directory.
//!
//! A session is a plain directory under `$ORBIT_HOME/sessions/<id>`:
//!
//! ```text
//! <session>/
//!   meta.json                 counters and status (written by the host)
//!   transcript.json           the model's working memory: [{role, content}, ...]
//!   inbox.jsonl               legacy human surface (pre-P0-2 sessions)
//!   human/inbox.jsonl         where a person writes; append-only, one message per line
//!   stop                      touch it to stop the command that is running now
//!   log/tasks/index.jsonl     append-only record of background tasks (start/end lines)
//! ```
//!
//! The console API and the host's terminal commands (`orbitd watch`, `orbitd say`) both
//! need to read this, and the whole point of this crate is that they do it *once*. It has
//! no UI dependency — only `serde_json` and `anyhow` — so the console can depend on it
//! without dragging a terminal toolkit in.
//!
//! Two rules hold everywhere here:
//!
//! - **Reading never panics.** A torn or missing file is an absence, not a crash: a live
//!   session is being written to while this runs.
//! - **Writing is append or touch.** [`Session::send_human`] appends to the human inbox and
//!   [`Session::request_stop`] touches `stop`. Nothing here ever rewrites the transcript:
//!   that file is the model's own memory, and the model is invited to rewrite it itself.
//!
//! What it does *not* do: launch sessions (that is the console's launcher or the CLI),
//! hold locks on a session, or decide anything from what it reads. The transcript and
//! `meta.json` are untrusted, model-influenced data; treating them as evidence is the
//! console's decision to get wrong, not this crate's job to make.

pub mod meta;
pub mod session;
pub mod timeline;

pub use meta::Meta;
pub use session::{human_inbox_for, send_human, Session, SessionInfo, Task};
pub use timeline::{Event, EventKind, TimelineCache};

/// The subdirectory of a session that holds the human's write surface.
pub const HUMAN_DIR: &str = "human";

/// `$ORBIT_HOME`, defaulting to `./.orbit` — the same rule the host uses.
pub fn default_home() -> std::path::PathBuf {
    std::env::var_os("ORBIT_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(".orbit"))
}
