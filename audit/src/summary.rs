//! Totals over a ledger: calls, tokens, cost and the time range, grouped by model.
//!
//! This is the "what was spent" view. It deliberately reports *how many calls carry no cost*
//! instead of folding a missing price into 0: a provider that does not price calls and a free
//! call are different facts, and a total that hides the difference is a total someone will
//! quote as if it were complete.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::chain::Ledger;

/// Totals for one model, or for the whole ledger.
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
}

/// Summarise a parsed ledger.
pub fn summarize(ledger: &Ledger) -> Summary {
    let mut models: BTreeMap<String, Totals> = BTreeMap::new();
    let mut all = Totals::default();
    for entry in &ledger.entries {
        all.add(entry);
        models.entry(entry.model()).or_default().add(entry);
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
        }
        out
    }
}

fn render_cost(totals: &Totals) -> String {
    if totals.calls_with_cost() == 0 {
        "unknown".to_string()
    } else {
        format!("{:.6}", totals.cost_usd)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::chain::{RawLedger, parse_ledger};
    use crate::chain::test_support::{chain_text, fields};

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
    fn an_empty_ledger_summarises_to_zeroes() {
        let summary = summarize(&ledger(&[]));
        assert_eq!(summary.calls, 0);
        assert_eq!(summary.first_ts, None);
        assert_eq!(summary.last_ts, None);
        assert!(summary.models.is_empty());
        assert!(summary.render("usage.jsonl").contains("calls: 0"));
    }
}
