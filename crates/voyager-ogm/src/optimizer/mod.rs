//! Rule-based AST Query Optimizer for Voyager OGM.
//!
//! Provides multi-level rule-based optimizations over [`QueryAstArena`]:
//! - **Constant Folding**: Pre-evaluates literal arithmetic (excluding `Int64 / Int64`, whose truncation vs. float semantics differ across Cypher/PostgreSQL/AGE and DuckPGQ, and float modulo, which PostgreSQL SQL/PGQ rejects for `double precision`), float operations, relational comparisons (`10 > 5` -> `true`, leaving `NaN` and negative-zero ordered comparisons to the engine), boolean identities, literal-only numeric identities (`+ 0`/`0 +` only for known integer subtrees because IEEE `-0.0 + 0.0` is `+0.0`; `- 0`, `* 1`, `1 *` for known numeric subtrees; float `/ 1` for known float subtrees), and associative integer reassociation (only for non-folding literal-only integer arithmetic subtrees; identifiers, properties, parameters, and function calls have unknown type and never reassociate) at compile time.
//! - **Anonymous Single-Hop Unrolling**: Clears `*1..1` bounds on anonymous edges that have no path variable, so they emit as plain hops instead of variable-length expansions.
//! - **Predicate Pushdown**: Hoists single-node equality filters from `WHERE` clauses into inline node property patterns (`(p:Person {city: $__v0})`) to enable database index seeks before path traversal. A predicate moves only within the `MATCH` clause that owns the `WHERE`, never into an earlier clause or across an `OPTIONAL MATCH`; a variable bound by an earlier clause or an earlier clause kind the rule cannot reason about refuses the rewrite fail-closed.
//! - **Pass-through `WITH` Pushdown**: Moves a conjunction of typed comparison, literal-list `IN` and node-label atoms (relationship property comparisons stay allowed) from a pure pass-through `WITH` into its immediately preceding `MATCH` that has no remaining `WHERE` of its own after predicate pushdown, only when every projection is a bare variable, every `WHERE` conjunct matches the positive atom grammar, and no `CALL` subquery or procedure `CALL` (with or without `YIELD`) precedes the target `MATCH` in the same query part.
//! - **Edge Property Pushdown**: Hoists a single-hop edge property equality with an inline non-null scalar literal into the inline edge pattern (`-[r:TYPE {prop: $__v0}]->`) only within the `MATCH` that owns the `WHERE`, refusing an edge bound by an earlier clause.
//! - **Subquery Predicate Pushdown**: Hoists a single-node equality with an inline non-null scalar literal into an inline node pattern inside an eligible `EXISTS { ... }` or `COUNT { ... }` body, only when every name the body binds or mentions is fresh for the whole statement (not bound, projected, aliased or mentioned anywhere else in the statement, including other clauses, subqueries and `UNION` branches).
//! - **Boolean Simplification**: Flattens conjunction chains (`AND`) and strips redundant boolean constants.
//! - **Dead Variable Pruning**: In aggressive mode, anonymises fresh internal `_`-prefixed node and path aliases only when they occur once in `MATCH` patterns within their clause scope (occurrence counts reset at `WITH`), are not already bound in scope (`WITH`, `CALL`, `UNWIND`, `LET`, `LOAD CSV`, or an earlier clause), and are never referenced elsewhere in the statement.
//!
//! The passes live in [`rules`] behind the [`rules::RewriteRule`] registry; shared
//! traversal and analysis live in `walk` and `analysis`. The public API is re-exported
//! from this module.

mod analysis;
mod context;
mod rules;
mod walk;

use std::collections::HashSet;

use crate::ast::NodeHandle;
use crate::ast::QueryAstArena;
use crate::error::Result;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use context::OptimizerContext;

/// Optimization level for the rule-based AST query optimizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum OptimizationLevel {
    /// No optimization passes applied. The AST is preserved exactly as constructed.
    None,
    /// Standard rule-based optimizations (constant folding, anonymous `*1..1`
    /// unrolling, predicate pushdown, pass-through `WITH` pushdown, edge
    /// property pushdown, `EXISTS`/`COUNT` subquery predicate pushdown,
    /// boolean simplification).
    #[default]
    Standard,
    /// Aggressive optimizations (Standard passes + Dead variable pruning).
    Aggressive,
}

impl OptimizationLevel {
    /// Parses an optimization level from string ("none", "standard", "aggressive").
    pub fn from_str_opt(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "none" | "0" | "off" | "false" => Self::None,
            "aggressive" | "2" | "all" | "high" => Self::Aggressive,
            _ => Self::Standard,
        }
    }
}

/// Identifier for one independently switchable optimizer rewrite rule.
///
/// Pass [`Self`] values through [`CompileOptions::disabled_rules`](crate::compile::CompileOptions::disabled_rules)
/// or [`AstOptimizer::with_disabled_rules`] to switch a rule off. A disabled rule
/// leaves the AST untouched and records no [`OptimizationReport`] entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum OptimizerRule {
    /// Folds constant expressions and simplifies boolean and arithmetic identities.
    ConstantFolding,
    /// Clears `*1..1` bounds on anonymous edges in paths without a path variable.
    QuantifierUnrollSingleHop,
    /// Hoists single-node equality predicates into inline node properties only within the `MATCH` that owns the `WHERE`; refuses a target bound by an earlier clause or an earlier clause kind the rule cannot reason about.
    PredicatePushdown,
    /// Moves typed comparison, literal-list `IN` and node-label atoms from a pure pass-through `WITH` into its preceding `MATCH` (which must have no remaining `WHERE` after predicate pushdown) when every projection is a bare variable, every conjunct is eligible, and no `CALL` subquery or procedure `CALL` (with or without `YIELD`) precedes the target `MATCH` in the same query part.
    WithPredicatePushdown,
    /// Hoists a single-hop edge property equality predicate into the edge pattern (`-[r:TYPE {prop: value}]->`) when the edge has no quantifier, is bound by the same `MATCH` that owns the `WHERE` and not by an earlier clause, the value is an inline non-null scalar literal, and the property key is not already present.
    EdgePredicatePushdown,
    /// Hoists a single-node equality predicate into an inline node property pattern inside an eligible `EXISTS { ... }` or `COUNT { ... }` subquery body, only for inline non-null scalar literals and bodies whose every bound or mentioned name is fresh for the whole statement (not used anywhere else in the statement, including other clauses, subqueries and `UNION` branches).
    SubqueryPredicatePushdown,
    /// Anonymises fresh internal `_`-prefixed node and path aliases that occur once in `MATCH` patterns, are not already bound in scope, and are never referenced elsewhere in the statement at [`OptimizationLevel::Aggressive`].
    DeadVariablePruning,
}

/// Summary of rewrite passes applied by [`AstOptimizer`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct OptimizationReport {
    /// Optimization level applied.
    pub level: OptimizationLevel,
    /// Human-readable list of rewrites applied to the AST.
    pub changes: Vec<String>,
}

/// Rule-based query optimizer.
#[derive(Debug, Clone)]
pub struct AstOptimizer {
    level: OptimizationLevel,
    collect_changes: bool,
    disabled_rules: Vec<OptimizerRule>,
}

impl Default for AstOptimizer {
    fn default() -> Self {
        Self::new(OptimizationLevel::Standard)
    }
}

impl AstOptimizer {
    /// Creates a new optimizer instance with the specified optimization level.
    pub const fn new(level: OptimizationLevel) -> Self {
        Self {
            level,
            collect_changes: true,
            disabled_rules: Vec::new(),
        }
    }

    /// Creates an optimizer that applies the same rewrites without building a report.
    pub const fn without_report(level: OptimizationLevel) -> Self {
        Self {
            level,
            collect_changes: false,
            disabled_rules: Vec::new(),
        }
    }

    /// Disables the given rewrite rules for this optimizer.
    ///
    /// A disabled rule does not run and records no report entry. Rules that are not
    /// applicable at the current [`OptimizationLevel`] are unaffected.
    pub fn with_disabled_rules(mut self, rules: impl IntoIterator<Item = OptimizerRule>) -> Self {
        self.disabled_rules = rules.into_iter().collect();
        self
    }

    /// Returns the current optimization level.
    pub const fn level(&self) -> OptimizationLevel {
        self.level
    }

    /// Optimizes an AST rooted at `root` in the given `arena`.
    ///
    /// Returns the handle to the optimized root node.
    pub fn optimize(&self, arena: &mut QueryAstArena, root: NodeHandle) -> Result<NodeHandle> {
        let optimizer = AstOptimizer {
            level: self.level,
            collect_changes: false,
            disabled_rules: self.disabled_rules.clone(),
        };
        let (handle, _) = optimizer.optimize_with_report(arena, root)?;
        Ok(handle)
    }

    /// Optimizes an AST rooted at `root` in `arena` and returns a report of applied rewrites.
    pub fn optimize_with_report(
        &self,
        arena: &mut QueryAstArena,
        root: NodeHandle,
    ) -> Result<(NodeHandle, OptimizationReport)> {
        let mut report = OptimizationReport {
            level: self.level,
            changes: Vec::new(),
        };
        if self.level == OptimizationLevel::None {
            return Ok((root, report));
        }

        let disabled: HashSet<OptimizerRule> = self.disabled_rules.iter().copied().collect();
        let mut ctx = OptimizerContext::new(self.collect_changes, &disabled, &mut report.changes);

        // The registry keeps the fixed order and level gating of the passes:
        // folding, anonymous single-hop unrolling, node pushdown, pass-through
        // WITH pushdown, edge property pushdown, subquery predicate pushdown,
        // then aggressive-only pruning.
        for rule in rules::default_rules() {
            if !ctx.is_enabled(rule.id()) || !rules::level_satisfies(self.level, rule.min_level()) {
                continue;
            }
            rule.apply(arena, root, &mut ctx)?;
        }

        Ok((root, report))
    }

    /// Recursively evaluates and folds constant sub-expressions into literal nodes.
    ///
    /// Walks into the target of a property access, the arguments of a procedure call,
    /// and the operand, branches and else arm of a `CASE`, in addition to arithmetic,
    /// boolean and function expressions.
    pub fn fold_expression(
        &self,
        arena: &mut QueryAstArena,
        handle: NodeHandle,
    ) -> Result<NodeHandle> {
        if self
            .disabled_rules
            .contains(&OptimizerRule::ConstantFolding)
        {
            return Ok(handle);
        }
        let mut discarded = Vec::new();
        let disabled: HashSet<OptimizerRule> = self.disabled_rules.iter().copied().collect();
        let mut ctx = OptimizerContext::new(self.collect_changes, &disabled, &mut discarded);
        rules::constant_folding::fold_expression(arena, handle, &mut ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::BinaryOp;
    use crate::builder::QueryBuilder;
    use crate::emitters::cypher::CypherEmitter;
    use crate::visitor::AstVisitor;

    #[test]
    fn test_optimizer_predicate_pushdown_single_node() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_eq("p", "city", "New York")
            .field("p", "name", Some("name"));

        let (mut arena, root) = builder.build();

        let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
        optimizer.optimize(&mut arena, root).unwrap();

        let mut cypher = CypherEmitter::new();
        let res = cypher.visit_query(&arena, root).unwrap();

        // The where clause was hoisted into (p:Person {city: $__v0}) and WHERE was removed!
        assert!(
            res.statement.contains("(p:Person {city: $__v0})"),
            "Expected inlined property map, got: {}",
            res.statement
        );
        assert!(
            !res.statement.contains("WHERE"),
            "Expected WHERE clause to be completely eliminated, got: {}",
            res.statement
        );
    }

    #[test]
    fn test_optimizer_mixed_predicates_pushdown() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_eq("p", "city", "London")
            .where_gt("p", "age", 21)
            .field("p", "name", Some("name"));

        let (mut arena, root) = builder.build();

        let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
        optimizer.optimize(&mut arena, root).unwrap();

        let mut cypher = CypherEmitter::new();
        let res = cypher.visit_query(&arena, root).unwrap();

        // Equality is pushed down, inequality remains in WHERE clause
        assert!(
            res.statement.contains("(p:Person {city: $__v0})"),
            "Expected inlined city, got: {}",
            res.statement
        );
        assert!(
            res.statement.contains("WHERE p.age > $__v1"),
            "Expected WHERE p.age > $__v1, got: {}",
            res.statement
        );
    }

    #[test]
    fn test_optimizer_level_none() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_eq("p", "city", "Paris")
            .field("p", "name", Some("name"));

        let (mut arena, root) = builder.build();

        let optimizer = AstOptimizer::new(OptimizationLevel::None);
        optimizer.optimize(&mut arena, root).unwrap();

        let mut cypher = CypherEmitter::new();
        let res = cypher.visit_query(&arena, root).unwrap();

        // No optimization applied: WHERE p.city = $__v0 is preserved
        assert!(
            res.statement.contains("WHERE p.city = $__v0"),
            "Expected unoptimized WHERE, got: {}",
            res.statement
        );
    }

    #[test]
    fn test_optimizer_reports_with_before_linear_changes() {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);

        let three = builder.literal(3i64);
        let four = builder.literal(4i64);
        let let_expr = builder.binary_expr(three, BinaryOp::Mul, four);
        builder.let_("scaled", let_expr);

        let ten = builder.literal(10i64);
        let twenty = builder.literal(20i64);
        let with_expr = builder.binary_expr(ten, BinaryOp::Add, twenty);
        builder.r#with().select_expr(with_expr, Some("age"));
        builder.r#return().field("age", "", None::<String>);

        let (mut arena, root) = builder.build();
        let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
        let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

        let with_change = report
            .changes
            .iter()
            .position(|change| change.contains("folded `Add`"))
            .expect("WITH expression should fold");
        let linear_change = report
            .changes
            .iter()
            .position(|change| change.contains("folded `Mul`"))
            .expect("LINEAR expression should fold");
        assert!(
            with_change < linear_change,
            "WITH changes must be reported before LINEAR changes: {:?}",
            report.changes
        );
    }

    #[test]
    fn test_optimizer_skips_duplicate_property_key_and_null_pushdown() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_eq("p", "city", "Paris")
            .where_eq("p", "city", "Lyon")
            .where_eq("p", "nickname", crate::ast::LiteralValue::Null)
            .field("p", "name", Some("name"));

        let (mut arena, root) = builder.build();
        let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
        optimizer.optimize(&mut arena, root).unwrap();

        let mut cypher = CypherEmitter::new();
        let res = cypher.visit_query(&arena, root).unwrap();

        assert!(
            res.statement.contains("(p:Person {city: $__v0})"),
            "{}",
            res.statement
        );
        assert!(
            res.statement.contains("p.city = $__v1"),
            "{}",
            res.statement
        );
        assert!(
            res.statement.contains("p.nickname = $__v2"),
            "{}",
            res.statement
        );
    }
}
