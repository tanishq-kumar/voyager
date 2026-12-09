//! Ordered optimizer passes.
//!
//! The pipeline is deterministic and single-pass:
//! 1. [`constant_folding`] folds literals and walks subquery bodies and pattern
//!    comprehensions.
//! 2. [`predicate_pushdown`] hoists single-node equalities across transparent clauses.
//! 3. [`dead_var_pruning`] removes unreferenced internal aliases in aggressive mode.

pub(crate) mod constant_folding;
pub(crate) mod dead_var_pruning;
pub(crate) mod predicate_pushdown;
