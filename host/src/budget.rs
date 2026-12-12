//! One spend ceiling for a whole session tree, not one per process.
//!
//! `ORBIT_MAX_COST` used to be enforced against each `HostState`'s own counter, and every
//! sub-agent gets its own `HostState`. So a root that had spent half its budget could spawn
//! four children and each of them could spend the whole ceiling again: the number the
//! operator set was a per-agent limit wearing the name of a session limit.
//!
//! The fix is one counter shared by every `HostState` in the tree. The root creates it, the
//! `Parts` a sub-agent runs from carries the same `Arc`, and every model call charges it.
//! `meter.cost-micros` reports the shared total, so the number the model sees is the number
//! that is actually left.
//!
//! What this does and does not bound: the check runs *before* a call and the charge happens
//! *after* it, because the cost of a call is only known once the provider answers. Two
//! children that pass the check at the same instant can therefore both complete one call
//! past the ceiling. The tree can overshoot by at most one in-flight call per agent, never
//! by a whole budget — which is the property that was missing. A hard bound would need a
//! reservation priced before the request, and that price is an estimate; this module does
//! not pretend to have one.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// A spend ceiling in micro-dollars shared by every session in one tree.
///
/// `limit_micros == 0` means unlimited, exactly as `ORBIT_MAX_COST` does.
#[derive(Debug)]
pub struct TreeBudget {
    limit_micros: u64,
    spent_micros: AtomicU64,
}

impl TreeBudget {
    /// An unlimited budget that still counts, so `meter` can report a number.
    pub fn unlimited() -> Arc<Self> {
        Self::with_spent(0, 0)
    }

    /// A budget for a tree that starts now.
    pub fn new(limit_micros: u64) -> Arc<Self> {
        Self::with_spent(limit_micros, 0)
    }

    /// A budget for a session being resumed: what earlier runs of the same session already
    /// spent counts against the ceiling, so a restart cannot refresh a budget.
    pub fn resumed(limit_micros: u64, already_spent_micros: u64) -> Arc<Self> {
        Self::with_spent(limit_micros, already_spent_micros)
    }

    fn with_spent(limit_micros: u64, spent_micros: u64) -> Arc<Self> {
        Arc::new(Self {
            limit_micros,
            spent_micros: AtomicU64::new(spent_micros),
        })
    }

    pub fn limit_micros(&self) -> u64 {
        self.limit_micros
    }

    pub fn spent_micros(&self) -> u64 {
        self.spent_micros.load(Ordering::Relaxed)
    }

    /// Whether another call would be refused. A ceiling of zero never refuses.
    pub fn exhausted(&self) -> bool {
        self.limit_micros > 0 && self.spent_micros() >= self.limit_micros
    }

    /// Add what a finished call really cost. Called after the provider answered, so the
    /// number is the billed one and not an estimate made before the request.
    pub fn charge(&self, micros: u64) {
        self.spent_micros.fetch_add(micros, Ordering::Relaxed);
    }

    /// One line for an error message: what was spent, against what ceiling.
    pub fn describe(&self) -> String {
        if self.limit_micros == 0 {
            format!("{} micros spent, no ceiling", self.spent_micros())
        } else {
            format!(
                "{} of {} micros spent",
                self.spent_micros(),
                self.limit_micros
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_refuses_but_still_counts() {
        let budget = TreeBudget::unlimited();
        assert!(!budget.exhausted());
        budget.charge(1_000);
        assert!(!budget.exhausted());
        assert_eq!(budget.spent_micros(), 1_000);
    }

    #[test]
    fn the_ceiling_is_a_tree_ceiling() {
        let budget = TreeBudget::new(1_000);
        // A root and a child share one counter: two charges that together cross the line
        // exhaust it for both of them.
        budget.charge(600);
        assert!(!budget.exhausted());
        budget.charge(600);
        assert!(budget.exhausted());
        assert_eq!(budget.spent_micros(), 1_200);
    }

    #[test]
    fn a_resumed_session_does_not_get_a_fresh_budget() {
        let budget = TreeBudget::resumed(1_000, 900);
        assert_eq!(budget.spent_micros(), 900);
        assert!(!budget.exhausted());
        budget.charge(100);
        assert!(budget.exhausted());
    }

    #[test]
    fn describe_names_both_numbers() {
        let budget = TreeBudget::new(540);
        budget.charge(540);
        assert_eq!(budget.describe(), "540 of 540 micros spent");
        assert_eq!(TreeBudget::unlimited().describe(), "0 micros spent, no ceiling");
    }
}
