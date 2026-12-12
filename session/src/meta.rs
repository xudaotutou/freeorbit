//! `meta.json`: the counters and status of a session.
//!
//! The field names are the ones the host has always written (they predate the Rust host),
//! so old sessions keep reading correctly. Every field is optional on read: a session that
//! was interrupted mid-write, or written by an older version, still yields a [`Meta`] with
//! defaults rather than an error or a panic.

use std::path::Path;

use serde_json::Value;

/// The metadata recorded next to a session's transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    /// The session id. Empty when `meta.json` is missing, unreadable, or has no id.
    pub session: String,
    /// The task the session was asked to do.
    pub task: String,
    /// Turns that have completed.
    pub turns: u64,
    /// Cumulative prompt tokens over the session's life.
    pub in_tokens: u64,
    /// Cumulative completion tokens over the session's life.
    pub out_tokens: u64,
    /// Cumulative cached prompt tokens, when the provider reports them.
    pub cached_tokens: u64,
    /// Cumulative cost in US dollars.
    pub cost_usd: f64,
    /// `running`, `done`, `failed`, `cancelled`, `interrupted`, or `unknown` when absent.
    pub status: String,
    /// When the session first started (`epoch:<secs>` today).
    pub started: String,
    /// When it reached a terminal status, if it has.
    pub finished: Option<String>,
    /// The model's closing summary, when it gave one.
    pub summary: Option<String>,
    /// Which harness (agent loop) ran the session — `None` for records written before the
    /// harness set existed, and for anything that is not a host-written record.
    pub harness: Option<String>,
    /// The digest of that harness's component bytes. Recorded is not pinned: this says what
    /// ran, not what the operator promised.
    pub component_sha256: Option<String>,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            session: String::new(),
            task: String::new(),
            turns: 0,
            in_tokens: 0,
            out_tokens: 0,
            cached_tokens: 0,
            cost_usd: 0.0,
            status: "unknown".to_string(),
            started: String::new(),
            finished: None,
            summary: None,
            harness: None,
            component_sha256: None,
        }
    }
}

impl Meta {
    /// Read `dir/meta.json`, falling back to [`Meta::default`] for anything missing or
    /// malformed. Never fails and never panics.
    pub fn load(dir: &Path) -> Self {
        match std::fs::read_to_string(dir.join("meta.json")) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    /// Parse the contents of a `meta.json`, tolerating missing fields and malformed JSON.
    pub fn parse(text: &str) -> Self {
        match serde_json::from_str::<Value>(text) {
            Ok(value) => Self::from_json(&value),
            Err(_) => Self::default(),
        }
    }

    /// Build a [`Meta`] from an already-parsed JSON object. Missing and mistyped fields
    /// take their defaults.
    pub fn from_json(value: &Value) -> Self {
        let default = Self::default();
        Self {
            session: string_field(value, "session").unwrap_or(default.session),
            task: string_field(value, "task").unwrap_or_default(),
            turns: u64_field(value, "turns").unwrap_or(0),
            in_tokens: u64_field(value, "in_tokens").unwrap_or(0),
            out_tokens: u64_field(value, "out_tokens").unwrap_or(0),
            cached_tokens: u64_field(value, "cached_tokens").unwrap_or(0),
            cost_usd: value["cost_usd"].as_f64().unwrap_or(0.0),
            status: string_field(value, "status").unwrap_or(default.status),
            started: string_field(value, "started").unwrap_or_default(),
            finished: string_field(value, "finished"),
            summary: string_field(value, "summary"),
            harness: string_field(value, "harness"),
            component_sha256: string_field(value, "component_sha256"),
        }
    }

    /// The session is live: the host has not reached a terminal status yet.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// The session has ended, cleanly or not.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "done" | "failed" | "cancelled" | "interrupted"
        )
    }
}

fn string_field(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn u64_field(value: &Value, name: &str) -> Option<u64> {
    value.get(name).and_then(Value::as_u64)
}
