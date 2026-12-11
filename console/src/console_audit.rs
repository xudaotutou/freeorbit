//! The console's own audit trail: one JSON line per control action (P2-4).
//!
//! This file is **not** the gateway's usage ledger and does not replace it:
//!
//! | file | written by | answers |
//! |---|---|---|
//! | `$ORBIT_HOME/console-audit.jsonl` | the console | **who asked the control plane to do what** (`launch`, `stop`, `message`), when, against which session, and whether it worked |
//! | the gateway's `usage.jsonl` (audit docs) | the gateway | **what a model call cost**, hash-chained |
//!
//! They are complementary by construction: the console never sees a provider response and the
//! gateway never sees an HTTP request, so neither can answer the other's question. "Who spent
//! this dollar" needs both: the ledger's optional `owner` field (written by the gateway from
//! `ORBIT_LEDGER_OWNER`, which the launcher sets per session) joins the spend to the user, and
//! this file joins the user to the actions they requested.
//!
//! One line per action, append-only, under the same rule as `launches.jsonl`: it is the
//! console's evidence, written outside every directory a launched agent can write (the agent
//! sees `$ORBIT_HOME` read-only). A failed append is reported on stderr and does **not** fail
//! the request: the action already happened, and refusing to answer after doing the work would
//! be worse than a missing audit line. The warning is the operational signal that the disk is
//! full or the volume is read-only.
//!
//! Values that come from a caller (`user`, `session`) are validated upstream
//! ([`crate::config::validate_user_name`], [`crate::ids::validate_session_id`]) and are written
//! as JSON strings, so a newline cannot forge an extra record.

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The console's own append-only audit file, under `$ORBIT_HOME`.
pub const CONSOLE_AUDIT_FILE: &str = "console-audit.jsonl";

/// A session was started through `POST /api/sessions`.
pub const ACTION_LAUNCH: &str = "launch";

/// A stop was requested: either `DELETE /api/sessions/{id}` (containers/Pod) or
/// `POST /api/sessions/{id}/stop` (the host's soft stop file). Both are "stop" because both
/// are the same intent from a person; the endpoint that carried it is in the request log, not
/// needed in the audit row.
pub const ACTION_STOP: &str = "stop";

/// A human message was appended to a session's inbox.
pub const ACTION_MESSAGE: &str = "message";

/// One line of `$ORBIT_HOME/console-audit.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleAuditEntry {
    /// Unix seconds when the action was recorded.
    pub ts: u64,
    /// The authenticated user who asked for it.
    pub user: String,
    /// `launch`, `stop` or `message`.
    pub action: String,
    /// The session the action targeted.
    pub session: String,
    /// Whether the action succeeded.
    pub ok: bool,
}

/// Serializes appends within this process, so two concurrent actions cannot interleave inside
/// one line. (`O_APPEND` makes a single `write` atomic; the mutex keeps a line from being
/// split across two writes.)
static AUDIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Append one audit entry.
pub fn append(home: &Path, entry: &ConsoleAuditEntry) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let path = home.join(CONSOLE_AUDIT_FILE);
    let line = serde_json::to_string(entry)
        .map_err(|error| std::io::Error::other(format!("could not serialize: {error}")))?;
    let _guard = AUDIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "{line}")
}

/// Record an action, best effort: a failure is a loud warning, never a failed request.
pub fn record(home: &Path, user: &str, action: &str, session: &str, ok: bool) {
    let entry = ConsoleAuditEntry {
        ts: crate::launcher::now_seconds(),
        user: user.to_string(),
        action: action.to_string(),
        session: session.to_string(),
        ok,
    };
    if let Err(error) = append(home, &entry) {
        eprintln!(
            "orbitd-console: warning: could not append to {}: {error}",
            home.join(CONSOLE_AUDIT_FILE).display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_appended_one_per_line_with_the_documented_fields() {
        let root = std::env::temp_dir().join(format!(
            "orbit-console-audit-{}-{}",
            std::process::id(),
            crate::launcher::now_seconds()
        ));
        let _ = std::fs::remove_dir_all(&root);

        record(&root, "alice", ACTION_LAUNCH, "s1", true);
        record(&root, "bob", ACTION_MESSAGE, "s1", false);

        let text = std::fs::read_to_string(root.join(CONSOLE_AUDIT_FILE)).expect("audit file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "one action, one line: {text}");

        let entry: ConsoleAuditEntry = serde_json::from_str(lines[0]).expect("valid JSON");
        assert_eq!(entry.user, "alice");
        assert_eq!(entry.action, ACTION_LAUNCH);
        assert_eq!(entry.session, "s1");
        assert!(entry.ok);
        assert!(entry.ts > 0);

        // The field order is part of the documented format. `serde_json::Value` sorts object
        // keys, so the check reads the raw line: the struct's serialization order is the
        // written order.
        assert!(lines[0].starts_with("{\"ts\":"), "{}", lines[0]);
        let positions: Vec<usize> = ["\"ts\"", "\"user\"", "\"action\"", "\"session\"", "\"ok\""]
            .iter()
            .map(|field| {
                lines[0]
                    .find(field)
                    .unwrap_or_else(|| panic!("missing {field}: {}", lines[0]))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "the fields are written in the documented order: {}",
            lines[0]
        );

        let second: ConsoleAuditEntry = serde_json::from_str(lines[1]).expect("valid JSON");
        assert!(!second.ok, "a failed action still produces a row");

        let _ = std::fs::remove_dir_all(&root);
    }
}
