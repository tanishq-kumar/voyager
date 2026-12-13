//! Golden and negative tests for the anonymous `*1..1` quantifier unroll rule.
//!
//! Every statement under test is built with [`QueryBuilder`]. The same builder is
//! compiled at [`OptimizationLevel::None`] and [`OptimizationLevel::Standard`] so a
//! test can assert the exact text the rule changes, and a disabled-rule run pins
//! that the toggle restores the unoptimized text.

use voyager_ogm::ast::{AstNode, BinaryOp, LabelExpression, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{
    CompileOptions, Dialect, compile_with_report as compile_query_with_report,
};
use voyager_ogm::emitters::cypher::CypherEmitter;
use voyager_ogm::optimizer::AstOptimizer;
use voyager_ogm::optimizer::{OptimizationLevel, OptimizerRule};
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::visitor::CompiledQuery;

const REPORT_PREFIX: &str = "quantifier_unroll_single_hop:";
const KNOWS_REPORT: &str = "quantifier_unroll_single_hop: unrolled anonymous 1..1 quantifier on edge `KNOWS` to single hop";

fn all_dialects() -> Vec<Dialect> {
    vec![
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("quantifier_unroll"),
        Dialect::IsoGql,
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ]
}

fn compile_with(
    build: impl FnOnce(&mut QueryBuilder),
    dialect: Dialect,
    level: OptimizationLevel,
    disabled_rules: Vec<OptimizerRule>,
) -> Result<(CompiledQuery, Vec<String>), String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = CompileOptions::default()
        .with_optimization_level(level)
        .with_optimization_report(true)
        .with_disabled_rules(disabled_rules);
    compile_query_with_report(builder, dialect, &options)
        .map(|(compiled, report)| (compiled, report.changes))
        .map_err(|error| error.to_string())
}

fn quantifier_changes(changes: &[String]) -> Vec<&String> {
    changes
        .iter()
        .filter(|change| change.starts_with(REPORT_PREFIX))
        .collect()
}

/// A single anonymous `*1..1` hop followed by a projection.
fn build_positive(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("a", "name", Some("a_name"));
}

fn build_optional(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder
        .optional_match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"]);
    builder.field("a", "name", Some("a_name"));
}

fn build_mixed_chain(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .node(Some("c"), vec!["Person"])
        .field("c", "name", Some("c_name"));
}

fn build_inline_map(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("b_name"));
}

fn build_exists(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec!["KNOWS"])
            .hops(1, 1)
            .node(Some("b"), vec!["Person"]);
    });
    let exists = builder.exists_subquery(path);
    builder.where_expr(exists);
    builder.field("a", "name", Some("a_name"));
}

#[test]
fn unrolls_anonymous_1_1_on_every_dialect() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let (standard, changes) = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} standard compile failed: {error}"));

        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must report exactly one unrolled edge: {changes:?}"
        );
        assert!(
            !standard.statement.contains("*1..1") && !standard.statement.contains("{1,1}"),
            "{name} must no longer emit a quantifier: {}",
            standard.statement
        );

        match dialect {
            Dialect::SqlPgq => {
                let baseline = compile_with(
                    build_positive,
                    Dialect::SqlPgq,
                    OptimizationLevel::None,
                    vec![],
                );
                assert!(
                    baseline.is_err(),
                    "PostgreSQL 19 SQL/PGQ rejects a bounded quantifier before the rule runs"
                );
            }
            dialect => {
                let (baseline, _) = compile_with(
                    build_positive,
                    dialect.clone(),
                    OptimizationLevel::None,
                    vec![],
                )
                .unwrap_or_else(|error| panic!("{name} baseline compile failed: {error}"));
                let marker = if matches!(
                    dialect,
                    Dialect::Cypher | Dialect::Cypher25 | Dialect::FalkorDb | Dialect::Age { .. }
                ) {
                    "*1..1"
                } else {
                    "{1,1}"
                };
                assert!(
                    baseline.statement.contains(marker),
                    "{name} baseline must keep {marker}: {}",
                    baseline.statement
                );
                assert_ne!(
                    baseline.statement, standard.statement,
                    "{name} standard output must differ from the unoptimized output"
                );
            }
        }
    }
}

#[test]
fn unrolls_inside_optional_match() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let result = compile_with(
            build_optional,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        );
        if matches!(dialect, Dialect::SqlPgq | Dialect::DuckPgq) {
            // SQL/PGQ has no OPTIONAL MATCH; the rule still never fabricates one.
            assert!(result.is_err(), "{name} must keep rejecting OPTIONAL MATCH");
            continue;
        }
        let (compiled, changes) =
            result.unwrap_or_else(|error| panic!("{name} optional compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must unroll the OPTIONAL MATCH edge: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} OPTIONAL MATCH must be a plain hop: {}",
            compiled.statement
        );
    }
}

#[test]
fn unrolls_only_the_quantified_edge_in_a_mixed_chain() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let (compiled, changes) = compile_with(
            build_mixed_chain,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} mixed-chain compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must unroll only the quantified edge: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} mixed chain still contains a quantifier: {}",
            compiled.statement
        );
    }
}

#[test]
fn unrolls_an_edge_with_an_inline_property_map() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let (compiled, changes) = compile_with(
            build_inline_map,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} inline-map compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must unroll the edge and keep its map: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} inline-map edge still contains a quantifier: {}",
            compiled.statement
        );
        assert!(
            !compiled.statement.contains("@>"),
            "{name} must not use agtype containment: {}",
            compiled.statement
        );
    }

    let (age, _) = compile_with(
        build_inline_map,
        Dialect::age("quantifier_unroll"),
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("AGE inline-map compile");
    assert!(
        age.statement.contains("WHERE") && age.statement.contains(".since = "),
        "AGE must move the anonymous edge map to a WHERE equality: {}",
        age.statement
    );
}

#[test]
fn unrolls_inside_exists_subquery() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::IsoGql] {
        let name = dialect.canonical_name();
        let (compiled, changes) = compile_with(
            build_exists,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} EXISTS compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must unroll inside EXISTS: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} EXISTS body still contains a quantifier: {}",
            compiled.statement
        );
    }
}

#[test]
fn disabling_the_rule_restores_the_unoptimized_text() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let baseline = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::None,
            vec![],
        );
        let disabled = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::QuantifierUnrollSingleHop],
        );
        match (baseline, disabled) {
            (Ok((baseline, _)), Ok((disabled, changes))) => {
                assert_eq!(
                    disabled.statement, baseline.statement,
                    "{name} disabled rule must keep the baseline text"
                );
                assert_eq!(
                    disabled.parameters, baseline.parameters,
                    "{name} disabled rule must keep the baseline parameters"
                );
                assert!(
                    quantifier_changes(&changes).is_empty(),
                    "{name} disabled rule must record no report entry: {changes:?}"
                );
            }
            (Err(baseline), Err(disabled)) => assert_eq!(
                baseline, disabled,
                "{name} disabled rule must keep the same compile error"
            ),
            (baseline, disabled) => panic!(
                "{name} disabled rule changed whether the query compiles: baseline={baseline:?} disabled={disabled:?}"
            ),
        }
    }
}

fn assert_unchanged_by_the_rule(build: impl Fn(&mut QueryBuilder) + Copy) {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let baseline = compile_with(build, dialect.clone(), OptimizationLevel::None, vec![]);
        let standard = compile_with(build, dialect.clone(), OptimizationLevel::Standard, vec![]);
        match (baseline, standard) {
            (Ok((baseline, _)), Ok((standard, changes))) => {
                assert_eq!(
                    standard.statement, baseline.statement,
                    "{name} must keep the quantifier unchanged"
                );
                assert_eq!(
                    standard.parameters, baseline.parameters,
                    "{name} must keep the same parameters"
                );
                assert!(
                    quantifier_changes(&changes).is_empty(),
                    "{name} must record no unroll entry: {changes:?}"
                );
            }
            (Err(baseline), Err(standard)) => assert_eq!(
                baseline, standard,
                "{name} must fail the same way with the rule enabled"
            ),
            (baseline, standard) => panic!(
                "{name} changed whether the query compiles: baseline={baseline:?} standard={standard:?}"
            ),
        }
    }
}

#[test]
fn does_not_unroll_a_named_edge_variable() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 1)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn does_not_unroll_a_path_bound_pattern() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .r#match()
            .path_variable("p")
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .hops(1, 1)
            .node(Some("b"), vec!["Person"]);
        builder.field("b", "name", Some("b_name"));
    });
}

#[test]
fn does_not_unroll_zero_to_one() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .hops(0, 1)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn does_not_unroll_one_to_two() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn does_not_unroll_two_to_two() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .hops(2, 2)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn does_not_unroll_an_unbounded_range() {
    assert_unchanged_by_the_rule(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .hops_opt(Some(1), None::<u32>)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
    });
}

fn build_count(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec!["KNOWS"])
            .hops(1, 1)
            .node(Some("b"), vec!["Person"]);
    });
    let count = builder.count_subquery(path);
    let zero = builder.literal(0i64);
    let at_least_one = builder.binary_expr(count, BinaryOp::Gt, zero);
    builder.where_expr(at_least_one);
    builder.field("a", "name", Some("a_name"));
}

fn build_pattern_comprehension(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec!["KNOWS"])
            .hops(1, 1)
            .node(Some("b"), vec!["Person"]);
    });
    let name = builder.prop("b", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder.custom_expr(comprehension, Some("friend_names"));
}

fn build_label_expression(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to_expr(
            LabelExpression::or(
                LabelExpression::label("KNOWS"),
                LabelExpression::label("LIKES"),
            ),
            None::<String>,
        )
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("b_name"));
}

fn build_single_label_expression(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to_expr(LabelExpression::label("KNOWS"), None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("b_name"));
}

fn build_two_unrolled_edges(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("c"), vec!["Person"])
        .field("c", "name", Some("c_name"));
}

fn build_disabled_mix(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("b_name"));
    let six = builder.literal(6i64);
    let seven = builder.literal(7i64);
    let product = builder.binary_expr(six, BinaryOp::Mul, seven);
    builder.custom_expr(product, Some("answer"));
}

#[test]
fn does_not_unroll_min_hops_none_max_hops_one() {
    // The fluent builder normalises a null minimum to 1. Clear it in the built
    // arena to cover the `*..1` shape a parser can produce.
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("b_name"));
    let (mut arena, root) = builder.build();
    let mut cleared = false;
    for node in arena.nodes_mut() {
        if let AstNode::EdgePattern {
            min_hops, max_hops, ..
        } = node
            && *max_hops == Some(1)
        {
            *min_hops = None;
            cleared = true;
        }
    }
    assert!(cleared, "test fixture must contain a one-hop edge");

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let (_, report) = optimizer
        .optimize_with_report(&mut arena, root)
        .expect("optimizer runs on a *..1 edge");
    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with(REPORT_PREFIX)),
        "a *..1 edge must not be unrolled: {:?}",
        report.changes
    );

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).expect("*..1 compiles");
    assert!(
        compiled.statement.contains("*1..1") || compiled.statement.contains("*..1"),
        "the one-hop upper bound must stay explicit: {}",
        compiled.statement
    );
}

#[test]
fn unrolls_inside_count_subquery() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::IsoGql] {
        let name = dialect.canonical_name();
        let (compiled, changes) = compile_with(
            build_count,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} COUNT compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string()],
            "{name} must unroll inside COUNT: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} COUNT body still contains a quantifier: {}",
            compiled.statement
        );
    }
}

#[test]
fn does_not_unroll_a_pattern_comprehension() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::IsoGql] {
        let name = dialect.canonical_name();
        let (compiled, changes) = compile_with(
            build_pattern_comprehension,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} pattern comprehension compile failed: {error}"));
        assert!(
            quantifier_changes(&changes).is_empty(),
            "{name} must not unroll a pattern comprehension: {changes:?}"
        );
        let marker = if dialect == Dialect::IsoGql {
            "{1,1}"
        } else {
            "*1..1"
        };
        assert!(
            compiled.statement.contains(marker),
            "{name} pattern comprehension must keep {marker}: {}",
            compiled.statement
        );
    }
}

type LabelExpressionCase = (Dialect, fn(&mut QueryBuilder), &'static str);

#[test]
fn unrolls_an_edge_with_a_label_expression() {
    let cases: [LabelExpressionCase; 6] = [
        (Dialect::Cypher, build_label_expression, "KNOWS | LIKES"),
        (Dialect::Cypher25, build_label_expression, "KNOWS | LIKES"),
        (Dialect::FalkorDb, build_label_expression, "KNOWS | LIKES"),
        (Dialect::IsoGql, build_label_expression, "KNOWS | LIKES"),
        (Dialect::SqlPgq, build_label_expression, "KNOWS | LIKES"),
        (Dialect::DuckPgq, build_single_label_expression, "KNOWS"),
    ];
    for (dialect, build, label_text) in cases {
        let name = dialect.canonical_name();
        let (compiled, changes) =
            compile_with(build, dialect.clone(), OptimizationLevel::Standard, vec![])
                .unwrap_or_else(|error| panic!("{name} label-expression compile failed: {error}"));
        let expected = format!(
            "quantifier_unroll_single_hop: unrolled anonymous 1..1 quantifier on edge `{label_text}` to single hop"
        );
        assert_eq!(
            quantifier_changes(&changes),
            vec![&expected],
            "{name} must unroll a label-expression edge: {changes:?}"
        );
        assert!(
            !compiled.statement.contains("*1..1") && !compiled.statement.contains("{1,1}"),
            "{name} label-expression edge still contains a quantifier: {}",
            compiled.statement
        );
    }
}

#[test]
fn reports_one_entry_per_unrolled_edge() {
    for dialect in all_dialects() {
        let name = dialect.canonical_name();
        let (_, changes) = compile_with(
            build_two_unrolled_edges,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} two-edge compile failed: {error}"));
        assert_eq!(
            quantifier_changes(&changes),
            vec![&KNOWS_REPORT.to_string(), &KNOWS_REPORT.to_string()],
            "{name} must report both unrolled edges: {changes:?}"
        );
    }
}

#[test]
fn report_distinguishes_untyped_and_wildcard_edges() {
    let (_, untyped_changes) = compile_with(
        |builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to_expr_opt(None::<LabelExpression>, None::<String>)
                .hops(1, 1)
                .node(Some("b"), vec!["Person"])
                .field("b", "name", Some("b_name"));
        },
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("untyped edge compiles");
    assert_eq!(
        quantifier_changes(&untyped_changes),
        vec![&"quantifier_unroll_single_hop: unrolled anonymous 1..1 quantifier on edge `(no type)` to single hop".to_string()],
        "an untyped edge must not be reported as a wildcard type: {untyped_changes:?}"
    );

    let (_, wildcard_changes) = compile_with(
        |builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to_expr(LabelExpression::Wildcard, None::<String>)
                .hops(1, 1)
                .node(Some("b"), vec!["Person"])
                .field("b", "name", Some("b_name"));
        },
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("wildcard edge compiles");
    assert_eq!(
        quantifier_changes(&wildcard_changes),
        vec![&"quantifier_unroll_single_hop: unrolled anonymous 1..1 quantifier on edge `%` to single hop".to_string()],
        "a wildcard edge must keep the emitted wildcard spelling: {wildcard_changes:?}"
    );
}

#[test]
fn a_disabled_rule_still_folds_constants_and_keeps_the_quantifier() {
    let (compiled, changes) = compile_with(
        build_disabled_mix,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![OptimizerRule::QuantifierUnrollSingleHop],
    )
    .expect("disabled-rule query compiles");

    assert!(
        compiled.statement.contains("*1..1"),
        "disabling the unroll rule must keep the quantifier: {}",
        compiled.statement
    );
    assert!(
        compiled
            .parameters
            .values()
            .any(|value| *value == LiteralValue::Int64(42)),
        "constant folding must still run while the unroll rule is disabled: {:?}",
        compiled.parameters
    );
    assert!(
        changes
            .iter()
            .any(|change| change.starts_with("constant_folding:")),
        "the folding rule must still report its rewrite: {changes:?}"
    );
    assert!(
        quantifier_changes(&changes).is_empty(),
        "the disabled unroll rule must record no entry: {changes:?}"
    );
}

#[test]
fn unrolls_inside_a_procedure_call_argument() {
    let mut builder = QueryBuilder::new();
    let path = builder.subquery(|subquery| {
        subquery
            .node(Some("a"), vec!["Person"])
            .to_types(vec!["KNOWS"])
            .hops(1, 1)
            .node(Some("b"), vec!["Person"]);
    });
    let exists = builder.exists_subquery(path);
    builder.call_procedure("test.proc", vec![exists]);
    let (mut arena, root) = builder.build();

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let (_, report) = optimizer
        .optimize_with_report(&mut arena, root)
        .expect("optimizer runs on a procedure call");
    assert_eq!(
        report
            .changes
            .iter()
            .filter(|change| change.starts_with(REPORT_PREFIX))
            .count(),
        1,
        "wrong number of unroll report entries: {:?}",
        report.changes
    );
    assert!(
        !arena.nodes().iter().any(|node| matches!(
            node,
            AstNode::EdgePattern {
                min_hops: Some(_),
                max_hops: Some(_),
                ..
            }
        )),
        "the procedure-call argument must be unrolled"
    );
}
