//! Totals over a ledger: calls, tokens, cost and the time range, grouped by model and by owner.
//!
//! This is the "what was spent" view. It deliberately reports *how many calls carry no cost*
//! instead of folding a missing price into 0: a provider that does not price calls and a free
//! call are different facts, and a total that hides the difference is a total someone will
//! quote as if it were complete.
//!
//! The owner grouping is attribution as recorded by the gateway (`ORBIT_LEDGER_OWNER`), not an
//! identity check: the label was copied from an environment variable nobody here can verify.
//! Lines written without an owner — an older ledger, or a gateway started without the
//! variable — are grouped under [`UNOWNED`], kept visibly apart from a real owner.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::chain::Ledger;

/// The bucket for ledger lines that carry no `owner` field (or an empty one). Reserved: a line
/// whose owner is literally `"unowned"` is grouped here too, which is acceptable for a label
/// that is advisory by design.
pub const UNOWNED: &str = "unowned";

/// Totals for one model, one owner, or the whole ledger.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Totals {
    pub calls: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    /// Sum of the costs the provider did report. Calls whose cost was `null` are not in here;
    /// they are counted in `calls_without_cost`.
    pub cost_usd: f64,
    /// Calls that did not report a cost. `calls = calls_with_cost + calls_without_cost`.
    pub calls_without_cost: u64,
}

impl Totals {
    fn add(&mut self, entry: &crate::chain::Entry) {
        self.calls += 1;
        self.input_tokens += entry.integer("input_tokens").unwrap_or(0);
        self.output_tokens += entry.integer("output_tokens").unwrap_or(0);
        self.cached_tokens += entry.integer("cached_tokens").unwrap_or(0);
        match entry.float("cost_usd") {
            Some(cost) => self.cost_usd += cost,
            None => self.calls_without_cost += 1,
        }
    }

    pub fn calls_with_cost(&self) -> u64 {
        self.calls - self.calls_without_cost
    }
}

/// The whole-ledger summary.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub calls: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub cost_usd: f64,
    pub calls_without_cost: u64,
    /// `ts` of the first line. Append order, not sorted order (concurrent calls can overlap).
    pub first_ts: Option<i64>,
    /// `ts` of the last line.
    pub last_ts: Option<i64>,
    /// Per model, in name order so two runs over the same ledger print identically.
    pub models: BTreeMap<String, Totals>,
    /// Per attribution label, in name order. Lines with no owner are grouped under
    /// [`UNOWNED`], so the old, unattributed shape is visible instead of silently merged into
    /// whichever owner happens to sort first.
    pub by_owner: BTreeMap<String, Totals>,
}

/// Summarise a parsed ledger.
pub fn summarize(ledger: &Ledger) -> Summary {
    let mut models: BTreeMap<String, Totals> = BTreeMap::new();
    let mut by_owner: BTreeMap<String, Totals> = BTreeMap::new();
    let mut all = Totals::default();
    for entry in &ledger.entries {
        all.add(entry);
        models.entry(entry.model()).or_default().add(entry);
        by_owner
            .entry(entry.owner().unwrap_or_else(|| UNOWNED.to_string()))
            .or_default()
            .add(entry);
    }
    Summary {
        calls: all.calls,
        input_tokens: all.input_tokens,
        output_tokens: all.output_tokens,
        cached_tokens: all.cached_tokens,
        cost_usd: all.cost_usd,
        calls_without_cost: all.calls_without_cost,
        first_ts: ledger.entries.first().and_then(|e| e.integer("ts")),
        last_ts: ledger.entries.last().and_then(|e| e.integer("ts")),
        models,
        by_owner,
    }
}

impl Summary {
    /// Calls whose provider reported a cost.
    pub fn calls_with_cost(&self) -> u64 {
        self.calls - self.calls_without_cost
    }

    /// Human-readable rendering. One fact per line and no boxes, so it diffs cleanly and is
    /// equally readable piped into a log.
    pub fn render(&self, path: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "usage ledger: {path}");
        let _ = writeln!(out, "calls: {}", self.calls);
        let _ = writeln!(
            out,
            "tokens: input {}, output {}, cached {}",
            self.input_tokens, self.output_tokens, self.cached_tokens
        );
        if self.calls_without_cost == 0 {
            let _ = writeln!(out, "cost: ${:.6}", self.cost_usd);
        } else if self.calls_with_cost() == 0 {
            let _ = writeln!(
                out,
                "cost: unknown for all {} call(s) (the provider reported none)",
                self.calls
            );
        } else {
            let _ = writeln!(
                out,
                "cost: ${:.6} over {} priced call(s); {} call(s) reported no cost",
                self.cost_usd,
                self.calls_with_cost(),
                self.calls_without_cost
            );
        }
        match (self.first_ts, self.last_ts) {
            (Some(first), Some(last)) => {
                let _ = writeln!(out, "time: {first} .. {last} (unix seconds)");
            }
            _ => {
                let _ = writeln!(out, "time: unknown (no line carries a numeric ts)");
            }
        }
        if !self.models.is_empty() {
            let _ = writeln!(out, "by model:");
            for (model, totals) in &self.models {
                let name = if model.is_empty() { "(empty)" } else { model.as_str() };
                render_totals_line(&mut out, name, totals);
            }
        }
        if !self.by_owner.is_empty() {
            let _ = writeln!(out, "by owner (missing owner = {UNOWNED}, attribution only):");
            for (owner, totals) in &self.by_owner {
                render_totals_line(&mut out, owner, totals);
            }
        }
        out
    }
}

fn render_totals_line(out: &mut String, name: &str, totals: &Totals) {
    let _ = writeln!(
        out,
        "  {name}: calls={} input_tokens={} output_tokens={} cached_tokens={} cost_usd={} calls_without_cost={}",
        totals.calls,
        totals.input_tokens,
        totals.output_tokens,
        totals.cached_tokens,
        render_cost(totals),
        totals.calls_without_cost,
    );
}

fn render_cost(totals: &Totals) -> String {
    if totals.calls_with_cost() == 0 {
        "unknown".to_string()
    } else {
        format!("{:.6}", totals.cost_usd)
    }
}

/// One owner's spend, as `orbitd-audit spend --owner <name>` reports it.
///
/// This is the per-person view of the same ledger the summary totals: the cost the provider
/// reported for that owner's calls, how many of them reported no cost at all (so a `$0` total
/// is never mistaken for "free" when it really means "unpriced"), and the tokens.
#[derive(Debug, Clone, Serialize)]
pub struct Spend {
    /// The owner asked for. When it names no line, every total is 0 (not an error: an owner
    /// with no calls yet is a normal answer).
    pub owner: String,
    pub calls: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    /// `input_tokens + output_tokens + cached_tokens`, the plain sum of the columns above.
    pub total_tokens: i64,
    /// Sum of reported costs only; calls with no reported cost are counted separately.
    pub cost_usd: f64,
    /// Calls that reported no cost. `calls = calls_with_cost + calls_without_cost`.
    pub calls_without_cost: u64,
}

impl Spend {
    pub fn calls_with_cost(&self) -> u64 {
        self.calls - self.calls_without_cost
    }

    /// Human-readable rendering, one fact per line like the summary.
    pub fn render(&self, path: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "usage ledger: {path}");
        let _ = writeln!(out, "owner: {}", self.owner);
        let _ = writeln!(out, "calls: {}", self.calls);
        let _ = writeln!(
            out,
            "tokens: input {}, output {}, cached {}, total {}",
            self.input_tokens, self.output_tokens, self.cached_tokens, self.total_tokens
        );
        if self.calls == 0 {
            let _ = writeln!(out, "cost: $0.000000 (no calls for this owner)");
        } else if self.calls_without_cost == 0 {
            let _ = writeln!(out, "cost: ${:.6}", self.cost_usd);
        } else if self.calls_with_cost() == 0 {
            let _ = writeln!(
                out,
                "cost: unknown for all {} call(s) (the provider reported none)",
                self.calls
            );
        } else {
            let _ = writeln!(
                out,
                "cost: ${:.6} over {} priced call(s); {} call(s) reported no cost",
                self.cost_usd,
                self.calls_with_cost(),
                self.calls_without_cost
            );
        }
        out
    }
}

/// Sum one owner's lines. `owner` is compared with the line's `owner` field; the reserved name
/// [`UNOWNED`] also selects the lines that carry no owner at all.
pub fn spend(ledger: &Ledger, owner: &str) -> Spend {
    let mut totals = Totals::default();
    for entry in &ledger.entries {
        let matches = match entry.owner() {
            Some(line_owner) => line_owner == owner,
            None => owner == UNOWNED,
        };
        if matches {
            totals.add(entry);
        }
    }
    Spend {
        owner: owner.to_string(),
        calls: totals.calls,
        input_tokens: totals.input_tokens,
        output_tokens: totals.output_tokens,
        cached_tokens: totals.cached_tokens,
        total_tokens: totals.input_tokens + totals.output_tokens + totals.cached_tokens,
        cost_usd: totals.cost_usd,
        calls_without_cost: totals.calls_without_cost,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::chain::{RawLedger, parse_ledger};
    use crate::chain::test_support::{chain_text, fields, fields_owned};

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
    fn totals_group_by_model_and_count_missing_cost_separately() {
        let ledger = ledger(&[
            fields(1_700_000_001, "model-a", 10, 2, Some(0.25)),
            fields(1_700_000_002, "model-b", 20, 3, None),
            fields(1_700_000_003, "model-a", 30, 4, Some(0.5)),
        ]);
        let summary = summarize(&ledger);
        assert_eq!(summary.calls, 3);
        assert_eq!(summary.input_tokens, 60);
        assert_eq!(summary.output_tokens, 9);
        assert_eq!(summary.cached_tokens, 0);
        assert_eq!(summary.cost_usd, 0.75);
        assert_eq!(summary.calls_without_cost, 1);
        assert_eq!(summary.first_ts, Some(1_700_000_001));
        assert_eq!(summary.last_ts, Some(1_700_000_003));
        let a = &summary.models["model-a"];
        assert_eq!(a.calls, 2);
        assert_eq!(a.input_tokens, 40);
        assert_eq!(a.cost_usd, 0.75);
        assert_eq!(a.calls_without_cost, 0);
        let b = &summary.models["model-b"];
        assert_eq!(b.calls, 1);
        assert_eq!(b.input_tokens, 20);
        assert_eq!(b.cost_usd, 0.0);
        assert_eq!(b.calls_without_cost, 1);
        // JSON keys are stable, so the summary can be diffed or piped to jq.
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["models"]["model-a"]["calls"], 2);
        assert_eq!(json["calls_without_cost"], 1);
    }

    #[test]
    fn by_owner_groups_lines_and_keeps_unowned_separate() {
        let ledger = ledger(&[
            fields_owned(1_700_000_001, "model-a", Some("alice"), 10, 2, Some(0.25)),
            fields_owned(1_700_000_002, "model-b", Some("bob"), 20, 3, None),
            fields_owned(1_700_000_003, "model-a", Some("alice"), 30, 4, Some(0.5)),
            // No `owner` field: the pre-owner shape.
            fields(1_700_000_004, "model-c", 40, 5, None),
            // An explicitly empty owner is the same fact as a missing one.
            fields_owned(1_700_000_005, "model-c", Some(""), 50, 6, None),
        ]);
        let summary = summarize(&ledger);
        assert_eq!(summary.by_owner.len(), 3);
        let alice = &summary.by_owner["alice"];
        assert_eq!(alice.calls, 2);
        assert_eq!(alice.input_tokens, 40);
        assert_eq!(alice.cost_usd, 0.75);
        assert_eq!(alice.calls_without_cost, 0);
        let bob = &summary.by_owner["bob"];
        assert_eq!(bob.calls, 1);
        assert_eq!(bob.calls_without_cost, 1);
        // Both unattributed lines land in the reserved bucket, not in an owner's totals.
        let unowned = &summary.by_owner[UNOWNED];
        assert_eq!(unowned.calls, 2);
        assert_eq!(unowned.input_tokens, 90);
        // The whole-ledger totals add every line exactly once, regardless of grouping.
        assert_eq!(summary.calls, 5);
        // JSON keys are stable, so the console can read `by_owner` as a plain map.
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["by_owner"]["alice"]["calls"], 2);
        assert_eq!(json["by_owner"][UNOWNED]["calls"], 2);
        // The human view names the unowned bucket so it cannot be mistaken for a user.
        let rendered = summary.render("usage.jsonl");
        assert!(rendered.contains("by owner"), "{rendered}");
        assert!(rendered.contains("  alice: calls=2"), "{rendered}");
        assert!(rendered.contains(&format!("  {UNOWNED}: calls=2")), "{rendered}");
    }

    #[test]
    fn spend_sums_one_owners_lines_and_an_unknown_owner_is_zero() {
        let ledger = ledger(&[
            fields_owned(1_700_000_001, "model-a", Some("alice"), 10, 2, Some(0.25)),
            fields_owned(1_700_000_002, "model-a", Some("alice"), 20, 3, None),
            fields_owned(1_700_000_003, "model-b", Some("bob"), 100, 50, Some(2.0)),
            fields(1_700_000_004, "model-c", 1, 1, None),
        ]);
        let alice = spend(&ledger, "alice");
        assert_eq!(alice.calls, 2);
        assert_eq!(alice.input_tokens, 30);
        assert_eq!(alice.output_tokens, 5);
        assert_eq!(alice.cached_tokens, 0);
        assert_eq!(alice.total_tokens, 35);
        assert_eq!(alice.cost_usd, 0.25);
        assert_eq!(alice.calls_without_cost, 1);
        assert_eq!(alice.calls_with_cost(), 1);
        assert_eq!(serde_json::to_value(&alice).unwrap()["cost_usd"], 0.25);

        let bob = spend(&ledger, "bob");
        assert_eq!(bob.cost_usd, 2.0);
        assert_eq!(bob.calls_without_cost, 0);

        // The reserved bucket selects the lines with no attribution.
        assert_eq!(spend(&ledger, UNOWNED).calls, 1);

        // An owner that appears nowhere is a zero, not an error: a person who has not spent
        // anything yet is a normal answer.
        let ghost = spend(&ledger, "carol");
        assert_eq!(ghost.calls, 0);
        assert_eq!(ghost.cost_usd, 0.0);
        assert_eq!(ghost.total_tokens, 0);
        assert_eq!(ghost.calls_without_cost, 0);
        assert!(ghost.render("usage.jsonl").contains("cost: $0.000000"));
        assert_eq!(serde_json::to_value(&ghost).unwrap()["cost_usd"], 0.0);
    }

    #[test]
    fn an_empty_ledger_summarises_to_zeroes() {
        let summary = summarize(&ledger(&[]));
        assert_eq!(summary.calls, 0);
        assert_eq!(summary.first_ts, None);
        assert_eq!(summary.last_ts, None);
        assert!(summary.models.is_empty());
        assert!(summary.by_owner.is_empty());
        assert!(summary.render("usage.jsonl").contains("calls: 0"));
    }
}
