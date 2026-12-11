//! The spend quota: what the gateway's ledger says one owner has spent.
//!
//! The console may decide *who may spend and how much* (platform authority, ADR 0006) but the
//! amount itself is the gateway's evidence — `usage.jsonl`, written outside the sandbox, not
//! `meta.json` (`docs/audit.md`). This module is the console's read-only side of that contract:
//!
//! - The file is `ORBIT_AUDIT_FILE`, or `$ORBIT_HOME/audit/usage.jsonl` when the variable is
//!   unset — the same variable the gateway writes with.
//! - A line counts toward a user only when it carries `"owner": "<user>"`. That field is
//!   **optional** by contract: older ledgers and deployments without attribution do not have
//!   it, and a line without an owner is skipped rather than guessed at. So a spend quota can
//!   be exact (every line attributed), under-count (some lines unattributed) or useless (no
//!   line attributed) — never *over*-count, and the API's 403 says the number it used.
//! - Malformed lines are skipped, like every other reader of this file. The ledger's own
//!   verifier (`orbitd-audit`) is what decides whether a chain is intact; the console only
//!   needs a number, and refusing to start a session because one line is torn would make an
//!   audit problem into an outage.
//!
//! ## How much this can be trusted
//!
//! It is a platform guardrail, not forensic accounting. The gateway writes the key, and per
//! session the ledger typically lives on a volume that disappears with the session; a
//! deployment that wants the spend quota to mean anything must ship each Pod's ledger to one
//! file (see `docs/multi-user.md`). The count also depends on the gateway recording
//! `ORBIT_LEDGER_OWNER`, which the launcher passes and the gateway's ledger writer must copy
//! into the line. When those two pieces are missing, the quota reads 0 and enforces nothing —
//! documented, not hidden.

use std::path::Path;

/// The total USD attributed to `owner` in the ledger at `path`.
///
/// A missing file is `0.0` (a fresh deployment, or a console that is not pointed at the
/// gateway's ledger). An unreadable file is an error: that is an operational problem the
/// caller should see, not silently "no spend".
pub fn spend_usd_for_owner(path: &Path, owner: &str) -> std::io::Result<f64> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0.0),
        Err(error) => return Err(error),
    };
    Ok(sum_spend(text.lines(), owner))
}

/// The sum over already-read lines, split out so it is testable without a filesystem.
pub fn sum_spend<'a>(lines: impl Iterator<Item = &'a str>, owner: &str) -> f64 {
    let mut total = 0.0f64;
    for line in lines {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // The contract with the gateway: an optional `owner` string, position-independent.
        if record.get("owner").and_then(serde_json::Value::as_str) != Some(owner) {
            continue;
        }
        if let Some(cost) = record.get("cost_usd").and_then(serde_json::Value::as_f64) {
            // A negative cost is a provider correction; clamp it to zero rather than letting
            // one bad line buy a user unlimited quota. A `null` cost (the provider did not
            // price the call) is skipped, as `orbitd-audit summary` does.
            total += cost.max(0.0);
        }
    }
    total
}

/// A monotonic-enough stamp for unique test paths (no clock dependency in the module itself).
#[cfg(test)]
fn now_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEDGER: &str = concat!(
        r#"{"ts":1,"model":"m","cost_usd":0.25,"owner":"alice"}"#,
        "\n",
        // No owner: skipped, never guessed.
        r#"{"ts":2,"model":"m","cost_usd":9.0}"#,
        "\n",
        r#"{"ts":3,"model":"m","cost_usd":0.5,"owner":"alice"}"#,
        "\n",
        r#"{"ts":4,"model":"m","cost_usd":null,"owner":"alice"}"#,
        "\n",
        r#"{"ts":5,"model":"m","cost_usd":2.0,"owner":"bob"}"#,
        "\n",
        // A torn line is skipped, not fatal.
        r#"{"ts":6,"model":"m""#,
        "\n",
        r#"{"ts":7,"model":"m","cost_usd":-5.0,"owner":"alice"}"#,
        "\n",
    );

    #[test]
    fn spend_counts_only_the_owners_attributed_lines() {
        let alice = sum_spend(LEDGER.lines(), "alice");
        assert!(
            (alice - 0.75).abs() < 1e-9,
            "0.25 + 0.5 + clamped -5: {alice}"
        );
        assert!((sum_spend(LEDGER.lines(), "bob") - 2.0).abs() < 1e-9);
        assert_eq!(sum_spend(LEDGER.lines(), "carol"), 0.0);
    }

    #[test]
    fn a_missing_ledger_is_zero_spend_and_an_unreadable_one_is_an_error() {
        // A path that cannot exist yet: the test does not remove it (writing/removing is a
        // capability only the launcher, the audit and retention modules hold — see
        // tests/security.rs), so it uses a unique file name instead.
        let missing = std::env::temp_dir()
            .join(format!("orbit-console-spend-{}", std::process::id()))
            .join(format!("usage-{}.jsonl", super::now_stamp()));
        assert_eq!(spend_usd_for_owner(&missing, "alice").unwrap(), 0.0);
        // A directory where the file should be is an I/O error, not "no spend".
        std::fs::create_dir_all(&missing).unwrap();
        assert!(spend_usd_for_owner(&missing, "alice").is_err());
    }
}
