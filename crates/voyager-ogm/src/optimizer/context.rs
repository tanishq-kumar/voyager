//! Shared mutable state for the optimizer passes.
//!
//! [`OptimizerContext`] carries the report switch, the set of disabled rules and the
//! report buffer so every rewrite records its description through one place. A pass
//! that formats a change message goes through [`OptimizerContext::record`], which only
//! runs the formatting closure when the caller asked for a report.

use std::collections::HashSet;

use crate::optimizer::OptimizerRule;

/// State threaded through every optimizer pass.
pub(crate) struct OptimizerContext<'a> {
    /// Whether a human-readable report is being collected.
    pub(crate) collect_changes: bool,
    /// Rules the caller switched off for this run.
    disabled_rules: &'a HashSet<OptimizerRule>,
    /// Accumulated report entries, in rewrite order.
    pub(crate) changes: &'a mut Vec<String>,
}

impl<'a> OptimizerContext<'a> {
    /// Creates a context over `changes` with the given report switch and disabled rules.
    pub(crate) fn new(
        collect_changes: bool,
        disabled_rules: &'a HashSet<OptimizerRule>,
        changes: &'a mut Vec<String>,
    ) -> Self {
        Self {
            collect_changes,
            disabled_rules,
            changes,
        }
    }

    /// Returns whether `rule` is still enabled for this run.
    pub(crate) fn is_enabled(&self, rule: OptimizerRule) -> bool {
        !self.disabled_rules.contains(&rule)
    }

    /// Records one rewrite when reporting is enabled.
    ///
    /// The message closure is not called when `collect_changes` is `false`, so
    /// `without_report` keeps the optimizer allocation-free for report strings.
    pub(crate) fn record(&mut self, message: impl FnOnce() -> String) {
        if self.collect_changes {
            self.changes.push(message());
        }
    }
}
