//! Reading the ledger, parsing one chained line, and verifying the chain.
//!
//! The format is the gateway's (see the doc comment on `gateway/gateway.mbtx`). One line is one
//! compact JSON object, a newline-terminated append, with a fixed field order:
//!
//! ```text
//! {"ts":…,"model":…[,"owner":…],"input_tokens":…,"output_tokens":…,"cached_tokens":…,
//!  "cost_usd":…,"status":…,"duration_ms":…[,"error":…],"prev":"<64 hex>","hash":"<64 hex>"}
//! ```
//!
//! `hash` is SHA-256 over the line's text with the `,"hash":"…"` suffix removed. Because that
//! text still ends with `"prev":"…"`, each hash commits to its predecessor: changing, moving or
//! dropping a line invalidates every line after it. The verifier re-derives the hash from the
//! raw bytes rather than re-serialising the JSON, so reordered keys, added whitespace or a
//! differently-formatted number are all breaks, not silent renormalisations.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::{GENESIS_HASH, HASH_FIELD_MARKER, is_hash, sha256_hex};

/// One parsed ledger line.
#[derive(Debug, Clone)]
pub struct Entry {
    /// 1-based line number in the file, for messages that a person can act on.
    pub line_no: usize,
    /// The line's exact text, without its newline (and without a `\r` if the file uses CRLF).
    pub raw: String,
    /// The line's JSON text with the `hash` field removed: the preimage of `hash`, and a valid
    /// JSON object in its own right.
    pub canonical: String,
    /// The previous line's `hash` (or [`crate::GENESIS_HASH`] for the first line).
    pub prev: String,
    /// This line's hash as written in the file.
    pub hash: String,
    /// The parsed JSON object, for summary/export. Never used to *verify* — the chain is
    /// checked against the raw bytes, so a JSON library's formatting cannot weaken it.
    pub json: Value,
}

impl Entry {
    /// A field of the line as text, or `None` when absent/null. Exports use this, and so does
    /// the summary; a value the provider omitted stays absent instead of becoming 0.
    pub fn text(&self, key: &str) -> Option<String> {
        match self.json.get(key) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }

    /// An integer field (tokens, status, duration, ts). JSON numbers may arrive as floats when
    /// a producer is sloppy; an integral float is accepted, anything else is `None`.
    pub fn integer(&self, key: &str) -> Option<i64> {
        match self.json.get(key) {
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            _ => None,
        }
    }

    /// A finite floating-point field (`cost_usd`). `null` and strings are `None`.
    pub fn float(&self, key: &str) -> Option<f64> {
        match self.json.get(key) {
            Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    /// The model name as written. Empty string stays an empty model rather than "unknown":
    /// the gateway always writes the field, and inventing a name would hide that it was blank.
    pub fn model(&self) -> String {
        self.text("model").unwrap_or_default()
    }

    /// The attribution label the gateway copied from `ORBIT_LEDGER_OWNER`, if it wrote one.
    /// `None` covers both "no `owner` field" (a pre-owner ledger, or a gateway started without
    /// the variable) and an explicitly empty string. This is attribution, not authentication:
    /// nothing about the line proves who set the label — see `docs/audit.md`.
    pub fn owner(&self) -> Option<String> {
        self.text("owner").filter(|owner| !owner.is_empty())
    }
}

/// A ledger file that has been split into lines, before any line is parsed. Verification works
/// from this so a malformed line is reported as a break (exit 1) instead of a usage error.
#[derive(Debug, Clone)]
pub struct RawLedger {
    pub path: PathBuf,
    /// The file's exact bytes. Kept so `verify --seal` checks the HMAC over the very bytes the
    /// chain was read from, instead of re-reading the file and risking a mixed verdict.
    pub bytes: Vec<u8>,
    pub lines: Vec<String>,
    /// Empty lines at the end of the file. They are not ledger lines; the chain ignores them
    /// and `seal` is what notices them. Reported so a person can see why `verify` and the seal
    /// can disagree.
    pub trailing_blank_lines: usize,
    /// False when the last line has no terminating newline. The gateway always writes one;
    /// a missing one is legal JSON on the last line and is only caught by the seal.
    pub ends_with_newline: bool,
}

/// A ledger whose lines all parsed.
#[derive(Debug, Clone)]
pub struct Ledger {
    pub path: PathBuf,
    pub entries: Vec<Entry>,
    pub trailing_blank_lines: usize,
    pub ends_with_newline: bool,
}

impl Ledger {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The hash of the last line, or genesis for an empty ledger. This is what a seal records
    /// as `last_hash`.
    pub fn head(&self) -> &str {
        self.entries
            .last()
            .map(|e| e.hash.as_str())
            .unwrap_or(GENESIS_HASH)
    }
}

/// Read the ledger's bytes and split them into lines, without parsing any line.
///
/// Line framing is deliberately narrow: `\n` separates lines, a `\r` before a newline is
/// treated as part of the line ending (CRLF), and blank lines are only tolerated at the end of
/// the file. A blank line between content lines means a line was replaced by nothing, which is
/// not the format.
pub fn read_raw_ledger(path: &Path) -> Result<RawLedger> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read the ledger {}", path.display()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("the ledger {} is not valid UTF-8", path.display()))?;
    let ends_with_newline = text.ends_with('\n');
    let mut parts: Vec<&str> = text.split('\n').collect();
    if ends_with_newline {
        parts.pop();
    }
    let mut trailing_blank_lines = 0;
    while parts.last().is_some_and(|line| line.is_empty()) {
        parts.pop();
        trailing_blank_lines += 1;
    }
    let mut lines = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        let line = part.strip_suffix('\r').unwrap_or(part);
        if line.is_empty() {
            return Err(anyhow!(
                "line {} of {} is blank: a blank line inside the ledger means a line is missing or was replaced",
                index + 1,
                path.display()
            ));
        }
        lines.push(line.to_string());
    }
    Ok(RawLedger {
        path: path.to_path_buf(),
        bytes,
        lines,
        trailing_blank_lines,
        ends_with_newline,
    })
}

/// Parse one line. Returns a human-readable reason as the error, which `verify` turns into a
/// malformed-line break.
pub fn parse_line(line_no: usize, raw: &str) -> Result<Entry, String> {
    if raw.is_empty() {
        return Err("the line is empty".to_string());
    }
    if !raw.ends_with('}') {
        return Err(format!(
            "the line does not end with '}}' (it was truncated?): {}",
            tail(raw, 32)
        ));
    }
    let marker_at = raw.rfind(HASH_FIELD_MARKER).ok_or_else(|| {
        "the line has no `,\"hash\":\"…\"` field: it predates the hash chain or was rewritten"
            .to_string()
    })?;
    let suffix = &raw[marker_at + HASH_FIELD_MARKER.len()..];
    if suffix.len() != 64 + 2 || !suffix.ends_with("\"}") {
        return Err(format!(
            "the `hash` field is not the last field or is not 64 hex characters: {}",
            tail(suffix, 40)
        ));
    }
    let hash = &suffix[..64];
    if !is_hash(hash) {
        return Err(format!("the `hash` field is not 64 lowercase hex characters: {hash:?}"));
    }
    // The preimage is the line with `,"hash":"…"}` swapped back for `}`.
    let body = &raw[..marker_at];
    let canonical = format!("{body}}}");
    let json: Value = serde_json::from_str(&canonical)
        .map_err(|error| format!("the line is not valid JSON: {error}"))?;
    let object = json
        .as_object()
        .ok_or_else(|| "the line is not a JSON object".to_string())?;
    if object.contains_key("hash") {
        return Err("a `hash` field appears before the end of the line".to_string());
    }
    let prev = object
        .get("prev")
        .and_then(Value::as_str)
        .ok_or_else(|| "the line has no string `prev` field".to_string())?;
    if !is_hash(prev) {
        return Err(format!(
            "`prev` is not 64 lowercase hex characters: {:?}",
            tail(prev, 40)
        ));
    }
    let expected_tail = format!(",\"prev\":\"{prev}\"");
    if !body.ends_with(&expected_tail) {
        return Err("`prev` is not the last field before `hash`".to_string());
    }
    Ok(Entry {
        line_no,
        raw: raw.to_string(),
        canonical,
        prev: prev.to_string(),
        hash: hash.to_string(),
        json,
    })
}

fn tail(text: &str, width: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        text.to_string()
    } else {
        format!("…{}", chars[chars.len() - width..].iter().collect::<String>())
    }
}

/// Parse every line of a raw ledger. Fails on the first malformed line, for the commands that
/// need actual values (`summary`, `export`). `verify` does not use this: it reports a malformed
/// line as a chain break instead.
pub fn parse_ledger(raw: &RawLedger) -> Result<Ledger> {
    let mut entries = Vec::with_capacity(raw.lines.len());
    for (index, line) in raw.lines.iter().enumerate() {
        let entry = parse_line(index + 1, line)
            .map_err(|reason| anyhow!("{}:{}: {reason}", raw.path.display(), index + 1))?;
        entries.push(entry);
    }
    Ok(Ledger {
        path: raw.path.clone(),
        entries,
        trailing_blank_lines: raw.trailing_blank_lines,
        ends_with_newline: raw.ends_with_newline,
    })
}

/// Read and parse a ledger in one step.
pub fn read_ledger(path: &Path) -> Result<Ledger> {
    let raw = read_raw_ledger(path)?;
    parse_ledger(&raw)
}

/// The first place the chain stops adding up.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChainBreak {
    /// The line's own hash is not the SHA-256 of its canonical text: its bytes changed.
    HashMismatch {
        line: usize,
        expected_hash: String,
        actual_hash: String,
    },
    /// The line's hash is self-consistent, but `prev` is not the previous line's hash: a line
    /// was removed, reordered, inserted, or the chain was re-written from a different point.
    PrevMismatch {
        line: usize,
        expected_prev: String,
        actual_prev: String,
    },
    /// The line is not a chained ledger line at all (truncated, not JSON, no `hash` field…).
    Malformed { line: usize, detail: String },
}

impl ChainBreak {
    /// The 1-based line number of the first break.
    pub fn line(&self) -> usize {
        match self {
            ChainBreak::HashMismatch { line, .. }
            | ChainBreak::PrevMismatch { line, .. }
            | ChainBreak::Malformed { line, .. } => *line,
        }
    }
}

impl fmt::Display for ChainBreak {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainBreak::HashMismatch {
                line,
                expected_hash,
                actual_hash,
            } => write!(
                f,
                "line {line}: hash mismatch\n  expected hash: {expected_hash}\n  actual hash:   {actual_hash}"
            ),
            ChainBreak::PrevMismatch {
                line,
                expected_prev,
                actual_prev,
            } => write!(
                f,
                "line {line}: chain link broken\n  expected prev: {expected_prev}\n  actual prev:   {actual_prev}"
            ),
            ChainBreak::Malformed { line, detail } => {
                write!(f, "line {line}: malformed ledger line\n  {detail}")
            }
        }
    }
}

/// The outcome of walking the chain.
#[derive(Debug, Clone, Serialize)]
pub struct ChainReport {
    /// Number of lines in the file (including the ones after the first break: counting them
    /// tells a person how much was affected).
    pub lines: usize,
    /// The hash the next line should chain from. Equals the last line's hash when intact.
    pub head: String,
    /// The first break, or `None` when the chain is intact.
    pub broken: Option<ChainBreak>,
}

impl ChainReport {
    pub fn ok(&self) -> bool {
        self.broken.is_none()
    }
}

/// Walk the chain from genesis and report the first break.
///
/// A break is not repaired and not skipped: everything after it is unverifiable, because the
/// only thing that could re-anchor it is the hash it just failed to match.
pub fn verify_chain(raw: &RawLedger) -> ChainReport {
    let mut expected_prev = GENESIS_HASH.to_string();
    let mut broken = None;
    for (index, line) in raw.lines.iter().enumerate() {
        let line_no = index + 1;
        let entry = match parse_line(line_no, line) {
            Ok(entry) => entry,
            Err(detail) => {
                broken = Some(ChainBreak::Malformed {
                    line: line_no,
                    detail,
                });
                break;
            }
        };
        let computed = sha256_hex(entry.canonical.as_bytes());
        if computed != entry.hash {
            broken = Some(ChainBreak::HashMismatch {
                line: line_no,
                expected_hash: computed,
                actual_hash: entry.hash,
            });
            break;
        }
        if entry.prev != expected_prev {
            broken = Some(ChainBreak::PrevMismatch {
                line: line_no,
                expected_prev: expected_prev.clone(),
                actual_prev: entry.prev,
            });
            break;
        }
        expected_prev = entry.hash;
    }
    ChainReport {
        lines: raw.lines.len(),
        head: expected_prev,
        broken,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Building chained lines for tests: the same format the gateway writes, in Rust.

    use crate::{sha256_hex, HASH_FIELD_MARKER};

    /// `fields` is the object body *without* braces, e.g. `"ts":1,"model":"m",…`.
    pub fn make_line(fields: &str, prev: &str) -> (String, String) {
        let canonical = format!("{{{fields},\"prev\":\"{prev}\"}}");
        let hash = sha256_hex(canonical.as_bytes());
        let line = format!(
            "{}{marker}{hash}\"}}",
            &canonical[..canonical.len() - 1],
            marker = HASH_FIELD_MARKER,
        );
        (line, hash)
    }

    pub fn fields(ts: i64, model: &str, input: i64, output: i64, cost: Option<f64>) -> String {
        fields_owned(ts, model, None, input, output, cost)
    }

    /// The same body with the optional `owner` field where the gateway puts it: between
    /// `model` and `input_tokens`. `None` is the pre-owner shape, `Some(name)` the new one.
    pub fn fields_owned(
        ts: i64,
        model: &str,
        owner: Option<&str>,
        input: i64,
        output: i64,
        cost: Option<f64>,
    ) -> String {
        let cost = match cost {
            Some(value) => value.to_string(),
            None => "null".to_string(),
        };
        let owner = match owner {
            Some(name) => format!(",\"owner\":\"{name}\""),
            None => String::new(),
        };
        format!(
            "\"ts\":{ts},\"model\":\"{model}\"{owner},\"input_tokens\":{input},\"output_tokens\":{output},\
             \"cached_tokens\":0,\"cost_usd\":{cost},\"status\":200,\"duration_ms\":1"
        )
    }

    /// A ledger built from a list of field bodies, chained correctly. Returns the file text.
    pub fn chain_text(bodies: &[String]) -> String {
        let mut prev = crate::GENESIS_HASH.to_string();
        let mut out = String::new();
        for body in bodies {
            let (line, hash) = make_line(body, &prev);
            out.push_str(&line);
            out.push('\n');
            prev = hash;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{chain_text, fields, fields_owned, make_line};
    use super::*;
    use crate::GENESIS_HASH;

    fn raw(text: &str) -> RawLedger {
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let ends_with_newline = text.ends_with('\n');
        if ends_with_newline {
            lines.pop();
        }
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        RawLedger {
            path: PathBuf::from("<memory>"),
            bytes: text.as_bytes().to_vec(),
            lines,
            trailing_blank_lines: 0,
            ends_with_newline,
        }
    }

    #[test]
    fn a_correct_chain_verifies_and_reports_its_head() {
        let bodies = [
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-b", 20, 3, Some(0.5)),
        ];
        let text = chain_text(&bodies);
        let report = verify_chain(&raw(&text));
        assert!(report.ok(), "expected an intact chain, got {:?}", report.broken);
        assert_eq!(report.lines, 2);
        // The head is the last line's hash, not genesis.
        assert_ne!(report.head, GENESIS_HASH);
        let ledger = parse_ledger(&raw(&text)).unwrap();
        assert_eq!(report.head, ledger.head());
        // The first line chains from genesis.
        assert_eq!(ledger.entries[0].prev, GENESIS_HASH);
        assert_eq!(ledger.entries[1].prev, ledger.entries[0].hash);
    }

    #[test]
    fn an_empty_ledger_is_an_intact_empty_chain() {
        let report = verify_chain(&raw(""));
        assert!(report.ok());
        assert_eq!(report.lines, 0);
        assert_eq!(report.head, GENESIS_HASH);
    }

    #[test]
    fn changing_a_number_breaks_the_line_that_changed() {
        let bodies = [
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-a", 20, 3, None),
            fields(1_700_000_003, "model-a", 30, 4, None),
        ];
        let mut text = chain_text(&bodies);
        // Tamper with the second line's input_tokens, leaving every other byte as it was.
        let tampered = text.replacen("\"input_tokens\":20", "\"input_tokens\":99", 1);
        assert_ne!(tampered, text);
        text = tampered;
        let report = verify_chain(&raw(&text));
        match report.broken {
            Some(ChainBreak::HashMismatch {
                line,
                expected_hash,
                actual_hash,
            }) => {
                assert_eq!(line, 2, "the break must be reported on the line that changed");
                assert_eq!(expected_hash.len(), 64);
                assert_eq!(actual_hash.len(), 64);
                assert_ne!(expected_hash, actual_hash);
                // The reported expected hash is what the tampered bytes actually hash to.
                let entry = parse_line(2, text.lines().nth(1).unwrap()).unwrap();
                assert_eq!(expected_hash, sha256_hex(entry.canonical.as_bytes()));
            }
            other => panic!("expected a hash mismatch on line 2, got {other:?}"),
        }
    }

    #[test]
    fn deleting_a_line_breaks_the_link_at_the_join() {
        let bodies = [
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-a", 20, 3, None),
            fields(1_700_000_003, "model-a", 30, 4, None),
        ];
        let text = chain_text(&bodies);
        let lines: Vec<&str> = text.lines().collect();
        let missing_middle = format!("{}\n{}\n", lines[0], lines[2]);
        let report = verify_chain(&raw(&missing_middle));
        match report.broken {
            Some(ChainBreak::PrevMismatch {
                line,
                expected_prev,
                actual_prev,
            }) => {
                // Line 2 of the file is the original third line: it carries the hash of the
                // deleted line, not the hash of the one now before it.
                assert_eq!(line, 2);
                assert_eq!(expected_prev, parse_line(1, lines[0]).unwrap().hash);
                assert_eq!(actual_prev, parse_line(2, lines[1]).unwrap().hash);
            }
            other => panic!("expected a prev mismatch on line 2, got {other:?}"),
        }
    }

    #[test]
    fn deleting_the_last_line_is_invisible_to_the_chain_alone() {
        // This is the documented limit: a truncated tail leaves a shorter, still-valid chain.
        // `seal` is what notices, by pinning the byte count and the last hash.
        let bodies = [
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-a", 20, 3, None),
        ];
        let text = chain_text(&bodies);
        let first_only = format!("{}\n", text.lines().next().unwrap());
        assert!(verify_chain(&raw(&first_only)).ok());
    }

    #[test]
    fn a_line_without_a_hash_field_is_malformed_not_a_mismatch() {
        let old_format = r#"{"ts":1700000001,"model":"model-a","input_tokens":10}"#;
        let report = verify_chain(&raw(&format!("{old_format}\n")));
        match report.broken {
            Some(ChainBreak::Malformed { line, detail }) => {
                assert_eq!(line, 1);
                assert!(detail.contains("hash"), "detail names the missing field: {detail}");
            }
            other => panic!("expected a malformed line, got {other:?}"),
        }
    }

    #[test]
    fn a_line_with_a_bad_prev_shape_is_reported_as_malformed() {
        let (line, _) = make_line(&fields(1, "m", 1, 1, None), "not-a-hash");
        match parse_line(1, &line) {
            Err(detail) => assert!(detail.contains("prev"), "{detail}"),
            Ok(_) => panic!("a short prev must not parse"),
        }
    }

    #[test]
    fn a_whitespace_change_is_a_break_not_a_renormalisation() {
        // The hash covers bytes. A verifier that re-serialised the JSON would accept this;
        // this one must not, because reformatting is an edit like any other.
        let body = fields(1_700_000_001, "model-a", 10, 2, None);
        let (line, _) = make_line(&body, GENESIS_HASH);
        let spaced = line.replacen('{', "{ ", 1);
        match parse_line(1, &spaced) {
            Ok(entry) => {
                let report = verify_chain(&raw(&format!("{spaced}\n")));
                assert_eq!(report.broken.as_ref().map(ChainBreak::line), Some(1));
                // Sanity: parse still works, because whitespace is valid JSON; the bytes are
                // what changed.
                assert_eq!(entry.prev, GENESIS_HASH);
            }
            Err(other) => panic!("whitespace should still parse as JSON: {other}"),
        }
    }

    #[test]
    fn an_owner_field_parses_and_a_missing_one_is_none() {
        // The gateway writes `owner` between `model` and `input_tokens`; the parser must not
        // care about position (the chain covers bytes, not field order), but it must read it.
        let bodies = [
            fields_owned(1_700_000_001, "model-a", Some("alice"), 10, 2, None),
            fields(1_700_000_002, "model-b", 20, 3, None),
            // An explicit empty string is the same fact as an absent field: unattributed.
            fields_owned(1_700_000_003, "model-c", Some(""), 30, 4, None),
        ];
        let text = chain_text(&bodies);
        let report = verify_chain(&raw(&text));
        assert!(report.ok(), "expected an intact chain, got {:?}", report.broken);
        let ledger = parse_ledger(&raw(&text)).unwrap();
        assert_eq!(ledger.entries[0].owner(), Some("alice".to_string()));
        assert_eq!(ledger.entries[1].owner(), None);
        assert_eq!(ledger.entries[2].owner(), None, "an empty owner is unowned");
    }

    #[test]
    fn an_owner_line_still_chains_and_carries_the_owner_in_its_preimage() {
        // The owner is a normal field inside the hashed body: adding it changes the hash, so
        // an edited owner is a hash mismatch like any other byte change.
        let bodies = [
            fields_owned(1_700_000_001, "model-a", Some("alice"), 10, 2, None),
            fields_owned(1_700_000_002, "model-a", Some("alice"), 20, 3, None),
        ];
        let text = chain_text(&bodies);
        assert!(verify_chain(&raw(&text)).ok());
        let tampered = text.replacen("\"owner\":\"alice\"", "\"owner\":\"bob\"", 1);
        let report = verify_chain(&raw(&tampered));
        assert_eq!(
            report.broken.as_ref().map(ChainBreak::line),
            Some(1),
            "an edited owner breaks the line it is on"
        );
    }

    #[test]
    fn a_trailing_blank_line_is_not_a_ledger_line() {
        let bodies = [fields(1_700_000_001, "model-a", 10, 2, None)];
        let text = format!("{}\n\n", chain_text(&bodies).trim_end_matches('\n'));
        let parsed = raw(&text);
        assert_eq!(parsed.lines.len(), 1);
        assert!(verify_chain(&parsed).ok());
    }
}
