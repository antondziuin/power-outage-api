//! What the edge did, for the operator (rust/app/README.md, "The edge"). One stderr line for the
//! first Rust answer, for the first request each rule leaves to the original and for the first
//! hand-back (E4); the counts when the door stops. Without them a site where every request
//! quietly goes to Python (a proxy in front that adds a field rule 7 refuses, say) looks just
//! like one where Rust answers. No target, field or value is logged.

use std::sync::atomic::{AtomicU64, Ordering};

use super::rules::{RULES, Refusal};
use crate::log::log;

#[derive(Debug, Default)]
pub struct Tally {
    answered: AtomicU64,
    handed_back: AtomicU64,
    refused: [AtomicU64; RULES],
    /// Refusals and 429s of the admin gate (slice 3), also counted in `answered`.
    gate_answered: AtomicU64,
    /// Requests the gate left to the original untouched (Host, MCP, a byte above 0x7F in the target).
    left_by_gate: AtomicU64,
}

impl Tally {
    /// A Rust route answered.
    pub fn answered(&self) {
        if first(&self.answered) {
            log!("edge: Rust answered its first request");
        }
    }

    /// The admin gate answered (a refusal or the limiter's 429).
    pub fn gate_answered(&self) {
        self.answered();
        if first(&self.gate_answered) {
            log!("edge: the admin gate answered its first request");
        }
    }

    /// The admin gate left a request to the original before it looked at it.
    pub fn left_by_gate(&self) {
        if first(&self.left_by_gate) {
            log!(
                "edge: the admin gate left its first request to the original (Host, MCP host, target, head size or framing)"
            );
        }
    }

    /// The guard left a request to the original.
    pub fn refused(&self, refusal: Refusal) {
        if first(&self.refused[refusal.number() - 1]) {
            log!(
                "edge: rule {} ({}) left its first request to the original",
                refusal.number(),
                refusal.what()
            );
        }
    }

    /// A Rust route handed a request back (E4).
    pub fn handed_back(&self) {
        if first(&self.handed_back) {
            log!("edge: a Rust route handed its first request back to the original");
        }
    }

    /// The counts since the start, in one line.
    pub fn summary(&self) -> String {
        let refused: Vec<String> = self
            .refused
            .iter()
            .enumerate()
            .filter_map(|(at, count)| {
                let count = count.load(Ordering::Relaxed);
                (count > 0).then(|| format!("rule {} {count}", at + 1))
            })
            .collect();
        format!(
            "edge: {} answered in Rust ({} by the admin gate), {} handed back to the original; left to the original by the gate: {}, by the guard: {}",
            self.answered.load(Ordering::Relaxed),
            self.gate_answered.load(Ordering::Relaxed),
            self.handed_back.load(Ordering::Relaxed),
            self.left_by_gate.load(Ordering::Relaxed),
            if refused.is_empty() {
                "none".to_string()
            } else {
                refused.join(", ")
            }
        )
    }
}

/// Counts one; true the first time.
fn first(counter: &AtomicU64) -> bool {
    counter.fetch_add(1, Ordering::Relaxed) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_sums_up() {
        let tally = Tally::default();
        assert_eq!(
            tally.summary(),
            "edge: 0 answered in Rust (0 by the admin gate), 0 handed back to the original; left to the original by the gate: 0, by the guard: none"
        );
        tally.answered();
        tally.answered();
        tally.gate_answered();
        tally.left_by_gate();
        tally.handed_back();
        tally.refused(Refusal::Body);
        tally.refused(Refusal::Body);
        tally.refused(Refusal::HeadSize);
        assert_eq!(
            tally.summary(),
            "edge: 3 answered in Rust (1 by the admin gate), 1 handed back to the original; left to the original by the gate: 1, by the guard: rule 7 2, rule 9 1"
        );
    }
}
