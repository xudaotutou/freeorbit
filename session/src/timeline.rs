//! A session's timeline: its transcript and its task ledger, merged into readable events.
//!
//! Two append-only files describe a session, and neither carries timestamps:
//!
//! - `transcript.json` is the conversation, in order: the system prompt, the task, the
//!   model's actions, the tool output of each turn, the human's lines (`[human] ...`) and the
//!   status line the guest appends after a turn (`[turn N | ...]`).
//! - `log/tasks/index.jsonl` is the background work: one `start` line and one `end` line per
//!   task, in the order the host recorded them.
//!
//! They are independent files with no shared clock, so the merge is by source order:
//! **the transcript first, in its own order; then the task ledger, in its own order.** The
//! transcript is the session's narrative and the ledger is the appendix of background work.
//! [`Event::seq`] is the index in that merged list, and is what [`Session::timeline`]'s
//! `since` pages on. When a source does record a timestamp the event carries it in
//! [`Event::at`]; today neither file does, so it stays `None` and `seq` is the order.
//!
//! Nothing here fails: a torn last line, a missing file and a message with an unexpected
//! shape are all skipped or defaulted. A live session is being written while this runs.

use std::path::Path;

use serde_json::Value;

use crate::session::Session;

/// One row of a session's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// Position in the merged timeline, 0-based. Absolute: paging with `since` does not
    /// renumber.
    pub seq: usize,
    /// What kind of event this is.
    pub kind: EventKind,
    /// The event in the words a person reads: transcript content as-is, and task events
    /// phrased by the crate.
    pub detail: String,
    /// The timestamp the source recorded, when it records one (`epoch:<secs>`). Neither the
    /// transcript nor the task ledger records one today.
    pub at: Option<String>,
}

/// The vocabulary a timeline row can have.
///
/// `Task` is a background task starting (or still running) and `Done` is one reaching a
/// terminal state; the rest map the transcript roles the guest writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    /// The transcript's system prompt.
    System,
    /// A model reply.
    Model,
    /// A turn's tool output (the `user` role in the transcript).
    Tool,
    /// A person's line, from a `[human] ...` transcript message.
    Human,
    /// The guest's per-turn status line (`[turn N | ...]`).
    Status,
    /// A background task starting or still running.
    Task,
    /// A background task ending, or any other terminal note.
    Done,
    /// A message whose role the crate does not know.
    Unknown,
}

impl EventKind {
    /// The lowercase name, as used on screen and in the console's JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Model => "model",
            Self::Tool => "tool",
            Self::Human => "human",
            Self::Status => "status",
            Self::Task => "task",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for EventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The whole timeline, or the part of it after `since`.
pub(crate) fn build(session: &Session, since: Option<usize>) -> Vec<Event> {
    let mut events = Vec::new();
    events.extend(transcript_events(session.dir()));
    events.extend(exec_events(session.dir()));
    events.extend(ledger_events(session.dir()));
    for (seq, event) in events.iter_mut().enumerate() {
        event.seq = seq;
    }
    match since {
        Some(last_seen) => events
            .into_iter()
            .filter(|event| event.seq > last_seen)
            .collect(),
        None => events,
    }
}

/// What the host actually ran, from `exec.jsonl`.
///
/// The transcript says what the model *believed* it did; this is the host's own record, in the
/// order it ran things. It goes after the transcript events and before task bookkeeping because
/// a command is what a turn does, and a task's start/end is bookkeeping about it.
///
/// The file is line-oriented JSON with `prev`/`hash` (see the host's `exec_log`); a line that
/// does not parse is skipped rather than failing the whole timeline, because a timeline that
/// disappears is worse than one that is short.
fn exec_events(dir: &Path) -> Vec<Event> {
    let mut events = Vec::new();
    // The session's own commands first, then each sub-agent's, merged below by timestamp.
    collect_exec(dir, None, &mut events);
    if let Ok(entries) = std::fs::read_dir(dir.join("agents")) {
        let mut agents: Vec<_> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        agents.sort();
        for agent in agents {
            let name = agent
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "agent".to_string());
            collect_exec(&agent, Some(&name), &mut events);
        }
    }
    // Chronological, because two agents run at once: the record's own timestamp decides, and
    // the insertion order above breaks ties deterministically.
    events.sort_by_key(|event| {
        let stamp = event
            .at
            .as_deref()
            .and_then(|at| at.strip_prefix("epoch:"))
            .and_then(|secs| secs.parse::<u64>().ok())
            .unwrap_or(0);
        (stamp, event.seq)
    });
    for (seq, event) in events.iter_mut().enumerate() {
        event.seq = seq;
    }
    events
}

/// One file's lines, with an optional `[agent-N] ` prefix so a reader knows who ran it.
fn collect_exec(dir: &Path, who: Option<&str>, events: &mut Vec<Event>) {
    let Ok(text) = std::fs::read_to_string(dir.join("exec.jsonl")) else {
        return;
    };
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let shell = value
            .get("shell")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let exit = value.get("exit").and_then(serde_json::Value::as_i64);
        let duration = value
            .get("duration_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let mut detail = format!("$ {shell}");
        if let Some(code) = exit {
            detail.push_str(&format!(" → exit {code}, {duration} ms"));
        } else {
            detail.push_str(" → started in the background");
        }
        if value
            .get("stopped_early")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            detail.push_str(", stopped early");
        }
        let detail = match who {
            Some(who) => format!("[{who}] {detail}"),
            None => detail,
        };
        events.push(Event {
            seq: 0,
            kind: EventKind::Tool,
            detail,
            at: value
                .get("ts")
                .and_then(serde_json::Value::as_u64)
                .map(|ts| format!("epoch:{ts}")),
        });
    }
}

/// The merged timeline, re-read only when the transcript or the ledger changed.
///
/// A session is a stat + a parse per tick in the TUI, and the console polls the same way;
/// this keeps that cheap without hiding a change. A torn read is impossible to cache
/// wrongly because length *and* mtime are both part of the fingerprint.
#[derive(Debug, Default)]
pub struct TimelineCache {
    stamp: Option<(u64, u64, u64, u64, u64, u64)>,
    events: Vec<Event>,
}

impl TimelineCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The whole timeline, from the cache when no source file changed.
    pub fn events(&mut self, session: &Session) -> &[Event] {
        let stamp = session.source_stamp();
        if self.stamp != Some(stamp) {
            self.events = session.timeline(None);
            self.stamp = Some(stamp);
        }
        &self.events
    }

    /// The events after `since`, from the cache when it is current.
    pub fn since(&mut self, session: &Session, since: Option<usize>) -> Vec<Event> {
        let events = self.events(session);
        match since {
            Some(last_seen) => events
                .iter()
                .filter(|event| event.seq > last_seen)
                .cloned()
                .collect(),
            None => events.to_vec(),
        }
    }

    /// Drop the cached timeline; the next call re-reads.
    pub fn invalidate(&mut self) {
        self.stamp = None;
        self.events.clear();
    }
}

fn transcript_events(dir: &Path) -> Vec<Event> {
    let Ok(text) = std::fs::read_to_string(dir.join("transcript.json")) else {
        return Vec::new();
    };
    // A transcript being renamed into place mid-read parses as garbage; treat it as empty
    // rather than as an error, and the next tick picks it up.
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(messages) = parsed.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let role = message["role"].as_str().unwrap_or("?");
        let content = content_text(&message["content"]);
        let trimmed = content.trim_start();
        let (kind, detail) = match role {
            "system" => (EventKind::System, content),
            "assistant" => (EventKind::Model, content),
            "user" if trimmed.starts_with("[human]") => (
                EventKind::Human,
                trimmed
                    .strip_prefix("[human]")
                    .unwrap_or(trimmed)
                    .trim_start()
                    .to_string(),
            ),
            "user" if trimmed.starts_with("[turn ") => (EventKind::Status, content),
            "user" => (EventKind::Tool, content),
            _ => (EventKind::Unknown, content),
        };
        out.push(Event {
            seq: 0,
            kind,
            detail,
            at: None,
        });
    }
    out
}

/// The message content as text. The guest writes strings; a provider-shaped array of
/// content blocks is flattened so a future format change does not blank the timeline.
fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let mut out = String::new();
            for block in blocks {
                let piece = block
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| block.get("content").and_then(Value::as_str));
                if let Some(piece) = piece {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(piece);
                }
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn ledger_events(dir: &Path) -> Vec<Event> {
    let Ok(text) =
        std::fs::read_to_string(dir.join("log").join("tasks").join("index.jsonl"))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A torn last line from a crash is skipped; the rest of the ledger is still true.
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = record["id"].as_u64() else {
            continue;
        };
        let task = record["kind"].as_str().unwrap_or("shell");
        // The ledger's "at" is a path, not a time; only a "ts" field would be a timestamp.
        let at = record
            .get("ts")
            .and_then(Value::as_u64)
            .map(|secs| format!("epoch:{secs}"));
        match record["event"].as_str() {
            Some("start") => out.push(Event {
                seq: 0,
                kind: EventKind::Task,
                detail: format!("{task} task {id} started"),
                at,
            }),
            Some("end") => {
                let (kind, detail) = match record["state"].as_str().unwrap_or("running") {
                    "done" => {
                        let exit = record["exit"]
                            .as_u64()
                            .map(|code| format!(" (exit {code})"))
                            .unwrap_or_default();
                        (EventKind::Done, format!("{task} task {id} done{exit}"))
                    }
                    "failed" => (
                        EventKind::Done,
                        format!(
                            "{task} task {id} failed: {}",
                            record["error"].as_str().unwrap_or("unknown error")
                        ),
                    ),
                    "cancelled" => (EventKind::Done, format!("{task} task {id} cancelled")),
                    other => (EventKind::Task, format!("{task} task {id} {other}")),
                };
                out.push(Event {
                    seq: 0,
                    kind,
                    detail,
                    at,
                });
            }
            _ => {}
        }
    }
    out
}
