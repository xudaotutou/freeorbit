//! Export a ledger to stdout as jsonl or CSV, with optional filters.
//!
//! The jsonl form re-emits each line's exact bytes, so an export is a byte-for-byte slice of
//! the ledger: the chain fields travel with it. (A slice is verifiable only from its own first
//! line, whose `prev` points outside the slice — re-verify against the file it came from.)
//!
//! The CSV form is for spreadsheets and for people who do not want to parse JSON. Its column
//! order is fixed and documented here because a CSV whose columns move is not data:
//!
//! ```text
//! ts,model,owner,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash
//! ```
//!
//! `owner` sits after `model`, mirroring its position in the ledger line. A line without an
//! `owner` field (an older ledger, or a gateway started without `LIMES_LEDGER_OWNER`) gets an
//! empty cell — never the string "unowned": the attribution is simply absent.
//!
//! Missing values are empty cells, never `0` and never `null`: a call with no reported cost and
//! a call that cost nothing are different rows. Fields are quoted only when they need to be
//! (RFC 4180 style), and lines end with `\n`.

use std::fmt;
use std::io::{self, Write};
use std::str::FromStr;

use crate::chain::{Entry, Ledger};

/// The fixed CSV header. Tests pin it; changing it is a format change.
pub const CSV_COLUMNS: [&str; 12] = [
    "ts",
    "model",
    "owner",
    "input_tokens",
    "output_tokens",
    "cached_tokens",
    "cost_usd",
    "status",
    "duration_ms",
    "error",
    "prev",
    "hash",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Jsonl,
    Csv,
}

impl FromStr for Format {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "jsonl" => Ok(Format::Jsonl),
            "csv" => Ok(Format::Csv),
            other => Err(format!("unknown format {other:?}: expected jsonl or csv")),
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Format::Jsonl => f.write_str("jsonl"),
            Format::Csv => f.write_str("csv"),
        }
    }
}

/// Which lines an export keeps. All bounds are inclusive; an absent bound is no bound.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Keep lines whose `ts` is at least this, in unix seconds.
    pub since: Option<i64>,
    /// Keep lines whose `ts` is at most this, in unix seconds.
    pub until: Option<i64>,
    /// Keep lines whose `model` is exactly this.
    pub model: Option<String>,
}

impl Filter {
    fn matches(&self, entry: &Entry) -> bool {
        if let Some(model) = &self.model {
            if &entry.model() != model {
                return false;
            }
        }
        if self.since.is_some() || self.until.is_some() {
            // A line with no usable ts cannot satisfy a time bound; excluding it is the only
            // answer that does not invent a timestamp.
            let Some(ts) = entry.integer("ts") else {
                return false;
            };
            if let Some(since) = self.since {
                if ts < since {
                    return false;
                }
            }
            if let Some(until) = self.until {
                if ts > until {
                    return false;
                }
            }
        }
        true
    }
}

/// Write the matching lines to `out`; returns how many data lines were written.
pub fn export<W: Write>(
    ledger: &Ledger,
    format: Format,
    filter: &Filter,
    out: &mut W,
) -> io::Result<u64> {
    let mut written = 0u64;
    match format {
        Format::Jsonl => {
            for entry in &ledger.entries {
                if !filter.matches(entry) {
                    continue;
                }
                // The raw line, not a re-serialisation: an export must not quietly renormalise
                // what the gateway wrote.
                write!(out, "{}\n", entry.raw)?;
                written += 1;
            }
        }
        Format::Csv => {
            write!(out, "{}\n", CSV_COLUMNS.join(","))?;
            for entry in &ledger.entries {
                if !filter.matches(entry) {
                    continue;
                }
                let cells: Vec<String> = CSV_COLUMNS.iter().map(|column| cell(entry, column)).collect();
                write!(out, "{}\n", cells.join(","))?;
                written += 1;
            }
        }
    }
    Ok(written)
}

fn cell(entry: &Entry, column: &str) -> String {
    match column {
        "ts" | "input_tokens" | "output_tokens" | "cached_tokens" | "status" | "duration_ms"
        | "cost_usd" => entry
            .text(column)
            .map(|text| csv_escape(&text))
            .unwrap_or_default(),
        "model" | "error" | "owner" => entry
            .text(column)
            .map(|text| csv_escape(&text))
            .unwrap_or_default(),
        // `prev` is in the parsed object; `hash` is not, because the parsed object is the
        // canonical preimage (the hash field stripped). Take it from the parsed line.
        "prev" => entry.text(column).unwrap_or_default(),
        "hash" => entry.hash.clone(),
        other => panic!("every CSV column must be rendered: {other}"),
    }
}

/// RFC 4180 escaping: quote a field only when it contains a delimiter, a quote, or a newline,
/// and double the quotes inside.
fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::chain::test_support::{chain_text, fields, fields_owned, make_line};
    use crate::chain::{RawLedger, parse_ledger};
    use crate::GENESIS_HASH;

    fn ledger(lines: &[String]) -> Ledger {
        let text = chain_text(lines);
        let raw = RawLedger {
            path: PathBuf::from("<memory>"),
            bytes: text.as_bytes().to_vec(),
            lines: text.lines().map(str::to_string).collect(),
            trailing_blank_lines: 0,
            ends_with_newline: true,
        };
        parse_ledger(&raw).unwrap()
    }

    #[test]
    fn csv_has_a_stable_header_and_one_row_per_line() {
        let ledger = ledger(&[
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-b", 20, 3, Some(0.00042)),
            fields(1_700_000_003, "model-a", 30, 4, None),
        ]);
        let mut out = Vec::new();
        let rows = export(&ledger, Format::Csv, &Filter::default(), &mut out).unwrap();
        assert_eq!(rows, 3);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "header plus three data rows");
        assert_eq!(
            lines[0],
            "ts,model,owner,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash"
        );
        // Column order is the header's, cell by cell. No owner on these lines: empty cell.
        let second: Vec<&str> = lines[1].split(',').collect();
        assert_eq!(second[0], "1700000001");
        assert_eq!(second[1], "model-a");
        assert_eq!(second[2], "");
        assert_eq!(second[3], "10");
        assert_eq!(second[4], "2");
        assert_eq!(second[7], "200");
        assert_eq!(second[8], "1");
        // No cost is an empty cell, not 0 and not null.
        assert_eq!(second[6], "");
        assert_eq!(second[9], "");
        assert_eq!(second[10], GENESIS_HASH);
        assert_eq!(second[11].len(), 64);
        // A reported cost keeps the number as written.
        assert_eq!(lines[2].split(',').nth(6), Some("0.00042"));
    }

    #[test]
    fn csv_has_an_owner_column_after_model() {
        let ledger = ledger(&[
            fields_owned(1_700_000_001, "model-a", Some("alice"), 10, 2, None),
            fields(1_700_000_002, "model-b", 20, 3, None),
        ]);
        let mut out = Vec::new();
        export(&ledger, Format::Csv, &Filter::default(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let header: Vec<&str> = lines[0].split(',').collect();
        assert_eq!(header[2], "owner", "owner is documented right after model");
        assert_eq!(lines[1].split(',').nth(2), Some("alice"));
        // A line with no owner gets an empty cell, never the word "unowned" and never "null".
        assert_eq!(lines[2].split(',').nth(2), Some(""));
    }

    #[test]
    fn csv_quotes_the_fields_that_need_it() {
        let body = format!(
            "\"ts\":1700000001,\"model\":\"a,b\",\"input_tokens\":1,\"output_tokens\":1,\
             \"cached_tokens\":0,\"cost_usd\":null,\"status\":500,\"duration_ms\":1,\
             \"error\":\"boom \\\"quoted\\\"\""
        );
        let (line, _) = make_line(&body, GENESIS_HASH);
        let mut text = line.clone();
        text.push('\n');
        let raw = RawLedger {
            path: PathBuf::from("<memory>"),
            bytes: text.as_bytes().to_vec(),
            lines: vec![line],
            trailing_blank_lines: 0,
            ends_with_newline: true,
        };
        let ledger = parse_ledger(&raw).unwrap();
        let mut out = Vec::new();
        export(&ledger, Format::Csv, &Filter::default(), &mut out).unwrap();
        let csv = String::from_utf8(out).unwrap();
        let row = csv.lines().nth(1).unwrap();
        assert!(row.contains("\"a,b\""), "a comma forces quoting: {row}");
        // Inside quotes, the quote itself is doubled; the cell starts with a quote marker.
        assert!(row.contains("\"\"quoted\"\"") || row.contains("\"boom \"\"quoted\"\"\""), "{row}");
    }

    #[test]
    fn jsonl_re_emits_the_exact_lines_and_filters() {
        let ledger = ledger(&[
            fields(1_700_000_001, "model-a", 10, 2, None),
            fields(1_700_000_002, "model-b", 20, 3, None),
            fields(1_700_000_003, "model-a", 30, 4, None),
        ]);
        let mut out = Vec::new();
        let rows = export(&ledger, Format::Jsonl, &Filter::default(), &mut out).unwrap();
        assert_eq!(rows, 3);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{}\n{}\n{}\n", ledger.entries[0].raw, ledger.entries[1].raw, ledger.entries[2].raw)
        );

        // model filter
        let mut out = Vec::new();
        let only_a = Filter {
            model: Some("model-a".to_string()),
            ..Filter::default()
        };
        assert_eq!(export(&ledger, Format::Jsonl, &only_a, &mut out).unwrap(), 2);

        // inclusive time window: only the middle line
        let mut out = Vec::new();
        let window = Filter {
            since: Some(1_700_000_002),
            until: Some(1_700_000_002),
            model: None,
        };
        assert_eq!(export(&ledger, Format::Jsonl, &window, &mut out).unwrap(), 1);

        // a filter that excludes everything still writes no jsonl rows
        let mut out = Vec::new();
        let none = Filter {
            model: Some("nope".to_string()),
            ..Filter::default()
        };
        assert_eq!(export(&ledger, Format::Jsonl, &none, &mut out).unwrap(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn csv_escapes_only_when_needed() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("two\nlines"), "\"two\nlines\"");
    }
}
