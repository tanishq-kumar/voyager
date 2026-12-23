//! Ordered optimizer rule registry.
//!
//! The pipeline is deterministic and single-pass:
//! 1. [`constant_folding`] folds literals and walks subquery bodies and pattern
//!    comprehensions.
//! 2. [`quantifier_unroll`] clears anonymous `*1..1` bounds so the edge emits as a
//!    plain single hop.
//! 3. [`predicate_pushdown`] hoists single-node equality predicates within the
//!    `MATCH` clause that owns the `WHERE`, only for variables no earlier clause
//!    binds (never into an earlier clause).
//! 4. [`with_predicate_pushdown`] moves a conjunction of typed comparison,
//!    literal-list `IN` and node-label atoms (relationship property
//!    comparisons stay allowed) from a pure pass-through `WITH`
//!    into its preceding `MATCH` (which must have no remaining `WHERE` after
//!    predicate pushdown) when every projection is a bare variable, every
//!    conjunct is eligible, and no `CALL` subquery or procedure `CALL` (with or without `YIELD`)
//!    precedes the target `MATCH` in the same query part.
//! 5. [`edge_predicate_pushdown`] hoists a single-hop edge property equality into
//!    the inline edge pattern when the value is an inline non-null scalar literal.
//! 6. [`subquery_predicate_pushdown`] hoists a single-node equality into an inline
//!    node pattern inside eligible `EXISTS`/`COUNT` subquery bodies, for inline
//!    non-null scalar literals and bodies whose every bound or mentioned name is
//!    fresh for the whole statement.
//! 7. [`dead_var_pruning`] anonymises fresh internal `_`-prefixed node and path
//!    aliases that occur once in `MATCH` patterns within their clause scope
//!    (occurrence counts reset at `WITH`), are not already bound in scope, and
//!    are never used elsewhere in aggressive mode.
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
pub(crate) mod edge_predicate_pushdown;
pub(crate) mod predicate_pushdown;
pub(crate) mod quantifier_unroll;
pub(crate) mod subquery_predicate_pushdown;
pub(crate) mod with_predicate_pushdown;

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
const WITH_PREDICATE_PUSHDOWN: with_predicate_pushdown::WithPredicatePushdownRule =
    with_predicate_pushdown::WithPredicatePushdownRule;
const EDGE_PREDICATE_PUSHDOWN: edge_predicate_pushdown::EdgePredicatePushdownRule =
    edge_predicate_pushdown::EdgePredicatePushdownRule;
const SUBQUERY_PREDICATE_PUSHDOWN: subquery_predicate_pushdown::SubqueryPredicatePushdownRule =
    subquery_predicate_pushdown::SubqueryPredicatePushdownRule;
const DEAD_VAR_PRUNING: dead_var_pruning::DeadVariablePruningRule =
    dead_var_pruning::DeadVariablePruningRule;

/// Returns the rule pipeline in its fixed execution order.
pub(crate) fn default_rules() -> [&'static dyn RewriteRule; 7] {
    [
        &CONSTANT_FOLDING,
        &QUANTIFIER_UNROLL,
        &PREDICATE_PUSHDOWN,
        &WITH_PREDICATE_PUSHDOWN,
        &EDGE_PREDICATE_PUSHDOWN,
        &SUBQUERY_PREDICATE_PUSHDOWN,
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
