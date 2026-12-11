//! A record of what the session actually ran, chained so it cannot be edited in hindsight.
//!
//! The transcript is the model's memory: the model may rewrite it, and it says what the model
//! *believed* happened. `meta.json` records the outcome. Neither says "these commands ran".
//! `log/tasks/index.jsonl` covers background tasks, and `log/last-command.txt` is one command
//! overwritten each time. So before this module the honest answer to "what did the agent do on
//! my machine?" was: whatever the model chose to say.
//!
//! Every command the host starts now appends one chained line to `<session>/exec.jsonl`
//! (`ORBIT_EXEC_LOG` overrides the path). The format is the gateway ledger's — `prev`/`hash`,
//! SHA-256 over the line's own bytes — so `orbitd-audit verify` checks it with the same code
//! and the same meaning: changing a byte, removing a line or reordering them is reported at
//! the line it happened, and the chain continues across a restart.
//!
//! **What this can and cannot prove.** It is written by the host, not by the model, and the
//! model has no reason to prefer it — but the host and the model's commands share one
//! container and one uid, and the file lives in the session directory (which is writable,
//! because the transcript lives there). So a model that deliberately rewrites this file can.
//! What the chain buys: accidental damage and after-the-fact edits are visible, and a person
//! reviewing a session gets a list the model did not compose. What it does not buy:
//! accountability against a hostile model. That needs an executor outside the sandbox — the
//! second execution boundary of [ADR 0004](../../docs/adr/0004-execution-boundary.md), which is
//! deliberately not built until one of its triggers fires.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::sessions;

/// The first `prev` in a chain: sixty-four zeros.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The file the record lives in, inside the session directory unless overridden.
pub const LOG_FILE: &str = "exec.jsonl";

/// Where the record goes: `ORBIT_EXEC_LOG`, else `<session>/exec.jsonl`.
pub fn path_for(session: &Path) -> PathBuf {
    match std::env::var_os("ORBIT_EXEC_LOG") {
        Some(path) if !path.is_empty() => {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                session.join(path)
            }
        }
        _ => session.join(LOG_FILE),
    }
}

/// One command, as the host saw it.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// `exec` (one shell command), `batch` (execute-many) or `background` (a task).
    pub kind: &'static str,
    /// The command text exactly as the model asked for it.
    pub shell: String,
    /// Where it ran.
    pub workdir: String,
    /// Exit code when the command finished (`None` while running, or for a spawn).
    pub exit: Option<i32>,
    /// Wall time the host spent on it.
    pub duration_ms: u64,
    /// The host stopped reading output because it hit its cap; the exit code may be stale.
    pub truncated: bool,
    /// The command was stopped because its output matched `stop_on`, or a person asked.
    pub stopped_early: bool,
}

/// The session's append-only record, with the chain head in memory.
#[derive(Debug)]
pub struct ExecLog {
    path: PathBuf,
    prev: Mutex<String>,
    seq: Mutex<u64>,
}

impl ExecLog {
    /// Open the record, continuing the chain if the file already exists (a resumed session).
    pub fn open(path: PathBuf) -> Self {
        let (prev, seq) = match last_line(&path) {
            Some((hash, seq)) => (hash, seq),
            None => (GENESIS.to_string(), 0),
        };
        Self {
            path,
            prev: Mutex::new(prev),
            seq: Mutex::new(seq),
        }
    }

    /// The record for a session directory, opening (and creating the parent) at most once.
    pub fn for_session(session: &Path) -> Self {
        let path = path_for(session);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self::open(path)
    }

    /// The file being written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one entry. Returns the hash when it was written.
    ///
    /// Every failure is soft: a record that cannot be written must not stop a session that is
    /// running (same choice the gateway makes for its ledger), but it must be loud, because a
    /// silent gap in the record is exactly what this module exists to prevent.
    pub fn record(&self, entry: &Entry) -> Option<String> {
        let mut prev = self.prev.lock().unwrap_or_else(|e| e.into_inner());
        let mut seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        let body = line_body(*seq + 1, entry, &prev);
        let hash = sha256_hex(&body);
        let line = format!("{},\"hash\":\"{hash}\"}}\n", &body[..body.len() - 1]);
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
        {
            Ok(()) => {
                *seq += 1;
                *prev = hash.clone();
                Some(hash)
            }
            Err(error) => {
                eprintln!(
                    "orbitd: could not append to the exec record {}: {error}",
                    self.path.display()
                );
                None
            }
        }
    }
}

/// The line without its `hash` field: `{...,"prev":"<prev>"}`.
///
/// Field order is fixed and the text is hashed verbatim, so the verifier never re-serializes:
/// changing key order, spacing or number formatting breaks the chain, which is what makes the
/// bytes the evidence rather than a parsing of them.
fn line_body(seq: u64, entry: &Entry, prev: &str) -> String {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let exit = match entry.exit {
        Some(code) => code.to_string(),
        None => "null".to_string(),
    };
    format!(
        "{{\"ts\":{timestamp},\"seq\":{seq},\"kind\":{},\"shell\":{},\"workdir\":{},\
         \"exit\":{exit},\"duration_ms\":{},\"truncated\":{},\"stopped_early\":{},\"prev\":{prev:?}}}",
        serde_json::to_string(entry.kind).unwrap_or_else(|_| "\"exec\"".into()),
        serde_json::to_string(&entry.shell).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(&entry.workdir).unwrap_or_else(|_| "\"\"".into()),
        entry.duration_ms,
        entry.truncated,
        entry.stopped_early,
    )
}

/// The last line's hash and seq, so a resumed session continues the chain.
fn last_line(path: &Path) -> Option<(String, u64)> {
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let hash = value.get("hash")?.as_str()?.to_string();
    let seq = value.get("seq").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if hash.len() == 64 {
        Some((hash, seq))
    } else {
        None
    }
}

///|
pub fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Verify the record's chain from genesis. Returns the head hash when it is intact.
///
/// This exists so the host can check its own file in tests without the audit binary; the
/// operator's tool is `orbitd-audit verify`, which is an independent implementation.
pub fn verify(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut expected = GENESIS.to_string();
    for (index, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let number = index + 1;
        let marker = line
            .rfind(",\"hash\":\"")
            .ok_or_else(|| format!("line {number}: no hash field"))?;
        if !line.ends_with("\"}") || marker + 9 + 64 + 2 != line.len() {
            return Err(format!("line {number}: the hash field is not last"));
        }
        let hash = &line[marker + 9..marker + 9 + 64];
        let body = format!("{}}}", &line[..marker]);
        let computed = sha256_hex(&body);
        if computed != hash {
            return Err(format!(
                "line {number}: hash mismatch (expected {computed}, found {hash})"
            ));
        }
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("line {number}: {e}"))?;
        let prev = value
            .get("prev")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("line {number}: no prev field"))?;
        if prev != expected {
            return Err(format!(
                "line {number}: prev is {prev}, expected {expected}"
            ));
        }
        expected = hash.to_string();
    }
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-exec-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(shell: &str, exit: i32, duration_ms: u64) -> Entry {
        Entry {
            kind: "exec",
            shell: shell.to_string(),
            workdir: "/work".to_string(),
            exit: Some(exit),
            duration_ms,
            truncated: false,
            stopped_early: false,
        }
    }

    #[test]
    fn every_command_is_one_chained_line() {
        let dir = tmp("chain");
        let log = ExecLog::open(dir.join("exec.jsonl"));
        assert!(log.record(&entry("make -j4", 0, 1200)).is_some());
        assert!(log.record(&entry("cargo test", 1, 900)).is_some());
        assert!(verify(log.path()).is_ok());

        let text = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"shell\":\"make -j4\""), "{}", lines[0]);
        assert!(lines[1].contains("\"exit\":1"), "{}", lines[1]);
        // The second line links to the first.
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["prev"], first["hash"]);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_changed_byte_breaks_the_chain_at_that_line() {
        let dir = tmp("tamper");
        let log = ExecLog::open(dir.join("exec.jsonl"));
        log.record(&entry("first", 0, 1));
        log.record(&entry("second", 0, 2));
        log.record(&entry("third", 0, 3));

        let text = fs::read_to_string(log.path()).unwrap();
        let tampered = text.replace("\"shell\":\"second\"", "\"shell\":\"second \u{0}rm -rf /\"");
        fs::write(log.path(), tampered).unwrap();
        let error = verify(log.path()).unwrap_err();
        assert!(error.contains("line 2"), "{error}");
        assert!(error.contains("hash mismatch"), "{error}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_removed_line_breaks_the_link() {
        let dir = tmp("remove");
        let log = ExecLog::open(dir.join("exec.jsonl"));
        log.record(&entry("one", 0, 1));
        log.record(&entry("two", 0, 2));
        log.record(&entry("three", 0, 3));
        let text = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        fs::write(log.path(), format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        let error = verify(log.path()).unwrap_err();
        assert!(error.contains("line 2"), "{error}");
        assert!(error.contains("prev"), "{error}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_resumed_session_continues_the_chain() {
        let dir = tmp("resume");
        let path = dir.join("exec.jsonl");
        {
            let log = ExecLog::open(path.clone());
            log.record(&entry("before the restart", 0, 5));
        }
        {
            let log = ExecLog::open(path.clone());
            log.record(&entry("after the restart", 0, 6));
        }
        assert!(verify(&path).is_ok(), "the chain must continue, not restart");
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["prev"], first["hash"]);
        assert_eq!(second["seq"], 2, "the sequence number keeps counting");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn text_that_needs_escaping_survives() {
        let dir = tmp("escape");
        let log = ExecLog::open(dir.join("exec.jsonl"));
        let shell = "printf '%s' \"a\\b\" && echo $'line\\nbreak' 中文";
        log.record(&entry(shell, 0, 1));
        assert!(verify(log.path()).is_ok());
        let text = fs::read_to_string(log.path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["shell"], shell);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_record_that_cannot_be_written_is_loud_and_harmless() {
        // The path's parent does not exist and is never created by `open` in this case.
        let log = ExecLog::open(PathBuf::from("/nonexistent-parent-dir/exec.jsonl"));
        assert!(log.record(&entry("make", 0, 1)).is_none());
    }

    #[test]
    fn the_audit_binary_reads_the_same_format() {
        // The format is deliberately the gateway ledger's, so the independent verifier works
        // on it unchanged. This asserts the shape the parser needs: a `prev` field last,
        // then a 64-hex `hash`, and nothing before it.
        let dir = tmp("shape");
        let log = ExecLog::open(dir.join("exec.jsonl"));
        log.record(&entry("one", 0, 1));
        let line = fs::read_to_string(log.path()).unwrap();
        let line = line.trim_end();
        assert!(line.ends_with("\"}"));
        let marker = line.rfind(",\"hash\":\"").unwrap();
        assert_eq!(marker + 9 + 64 + 2, line.len(), "hash is the last field");
        // The parser reconstructs the preimage by putting the closing brace back, and requires
        // `prev` to be the last field before it.
        let canonical = format!("{}}}", &line[..marker]);
        let value: serde_json::Value = serde_json::from_str(&canonical).unwrap();
        let prev = value["prev"].as_str().unwrap();
        // The preimage must end with `,"prev":"<prev>"`: that is the rule the verifier applies.
        let mut expected = String::from(",\"prev\":\"");
        expected.push_str(prev);
        expected.push('"');
        // The rule is on the preimage *without* the closing brace restored: the verifier
        // checks `raw[..marker].ends_with(",\"prev\":\"<prev>\"")`.
        assert!(
            line[..marker].ends_with(&expected),
            "prev must be the last field before hash: {line}"
        );
        let _ = fs::remove_dir_all(dir);
    }
}
