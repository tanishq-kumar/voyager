//! Ordered optimizer rule registry.
//!
//! The pipeline is deterministic and single-pass:
//! 1. [`constant_folding`] folds literals and walks subquery bodies and pattern
//!    comprehensions.
//! 2. [`quantifier_unroll`] clears anonymous `*1..1` bounds so the edge emits as a
//!    plain single hop.
//! 3. [`predicate_pushdown`] hoists single-node equality predicates across
//!    transparent clauses.
//! 4. [`dead_var_pruning`] removes unreferenced internal aliases in aggressive mode.
//!
//! Every pass implements [`RewriteRule`] and the ordered list returned by
//! [`default_rules`] is the single place that decides their sequence. A rule that is
//! disabled by the caller is skipped entirely, so it changes nothing and records no
//! report entry.

use crate::ast::{NodeHandle, QueryAstArena};
use crate::error::Result;
use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;

pub(crate) mod constant_folding;
pub(crate) mod dead_var_pruning;
pub(crate) mod predicate_pushdown;
pub(crate) mod quantifier_unroll;

/// One optimizer pass that can be enabled or disabled as a unit.
pub(crate) trait RewriteRule {
    /// Rule identifier used for enable/disable decisions.
    fn id(&self) -> OptimizerRule;

    /// Lowest optimization level at which this rule runs.
    fn min_level(&self) -> OptimizationLevel;

    /// Applies the rule to the statement rooted at `root`.
    fn apply(
        &self,
        arena: &mut QueryAstArena,
        root: NodeHandle,
        ctx: &mut OptimizerContext<'_>,
    ) -> Result<()>;
}

const CONSTANT_FOLDING: constant_folding::ConstantFoldingRule =
    constant_folding::ConstantFoldingRule;
const QUANTIFIER_UNROLL: quantifier_unroll::QuantifierUnrollRule =
    quantifier_unroll::QuantifierUnrollRule;
const PREDICATE_PUSHDOWN: predicate_pushdown::PredicatePushdownRule =
    predicate_pushdown::PredicatePushdownRule;
const DEAD_VAR_PRUNING: dead_var_pruning::DeadVariablePruningRule =
    dead_var_pruning::DeadVariablePruningRule;

/// Returns the rule pipeline in its fixed execution order.
pub(crate) fn default_rules() -> [&'static dyn RewriteRule; 4] {
    [
        &CONSTANT_FOLDING,
        &QUANTIFIER_UNROLL,
        &PREDICATE_PUSHDOWN,
        &DEAD_VAR_PRUNING,
    ]
}

/// Returns whether `level` is at least `minimum`.
pub(crate) fn level_satisfies(level: OptimizationLevel, minimum: OptimizationLevel) -> bool {
    fn rank(level: OptimizationLevel) -> u8 {
        match level {
            OptimizationLevel::None => 0,
            OptimizationLevel::Standard => 1,
            OptimizationLevel::Aggressive => 2,
        }
    }
    rank(level) >= rank(minimum)
}
