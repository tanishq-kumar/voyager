//! Regression tests for whole-union ORDER BY and aggregate-position guards.

use voyager_ogm::ast::BinaryOp;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::optimizer::OptimizationLevel;

fn person(label: &str, alias: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some(alias), vec![label]);
    builder
}

fn aggregate_builder() -> QueryBuilder {
    let mut builder = person("Person", "p");
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let one = builder.literal(1);
    let predicate = builder.binary_expr(count, BinaryOp::Eq, one);
    builder.where_predicate(predicate);
    builder.field("p", "name", None::<String>);
    builder
}

#[test]
fn aggregate_in_match_where_is_invalid_clause_on_the_cypher_family_and_iso_gql() {
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
        Dialect::age("age_graph"),
    ] {
        let error = compile(
            aggregate_builder(),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .expect_err("an aggregate in MATCH WHERE must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::InvalidClause,
            "{dialect:?}: {error:?}"
        );
        assert!(
            error.to_string().contains("aggregate function"),
            "{dialect:?}: {error}"
        );
        assert!(
            error.to_string().contains("WITH p, count(p) AS c"),
            "{error}"
        );
    }
}

#[test]
fn aggregate_in_order_by_after_a_non_aggregating_return_is_invalid_clause() {
    let mut builder = person("Person", "p");
    builder.field("p", "name", None::<String>);
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    builder.order_by(count, true);
    let error = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect_err("an aggregate in ORDER BY without an aggregate projection must be refused");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error.to_string().contains("root RETURN ORDER BY"),
        "{error}"
    );
}

#[test]
fn aggregate_order_by_after_an_aggregating_return_still_compiles() {
    let mut builder = person("Person", "p");
    let p = builder.ident("p");
    builder.select_aggregate(p, voyager_ogm::ast::AggregationFunc::Count, Some("c"));
    let p = builder.ident("p");
    let order = builder.function("count", vec![p]);
    builder.order_by(order, true);
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("an aggregate ORDER BY after an aggregate projection is accepted");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN COUNT(p) AS c ORDER BY count(p) ASC"
    );
}

#[test]
fn let_cannot_rebind_an_in_scope_name() {
    let mut builder = person("Person", "p");
    let age = builder.prop("p", "age");
    builder.let_("p", age);
    builder.return_wildcard();
    let error = builder
        .try_build()
        .expect_err("LET must not re-bind an in-scope name");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error.to_string().contains("LET cannot re-bind 'p'"),
        "{error}"
    );
}

fn dotted_union() -> QueryBuilder {
    let mut left = person("Person", "p");
    left.field("p", "name", Some("a.b"));
    let mut right = person("Employee", "q");
    right.field("q", "name", Some("a.b"));
    left.union(right);
    let output = left.ident("a.b");
    left.order_by(output, true).limit(2);
    left
}

#[test]
fn whole_union_order_by_matches_a_dotted_output_column_exactly() {
    let compiled = compile(
        dotted_union(),
        Dialect::Cypher25,
        &CompileOptions::default(),
    )
    .expect("a dotted output column may be ordered by its exact name");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN p.name AS `a.b` UNION MATCH (q:Employee) RETURN q.name AS `a.b` NEXT RETURN `a.b` ORDER BY `a.b` ASC LIMIT 2"
    );
}

#[test]
fn whole_union_order_by_does_not_match_a_dotted_identifier_by_its_root() {
    let mut left = person("Person", "p");
    left.field("p", "name", Some("name"));
    let mut right = person("Employee", "q");
    right.field("q", "name", Some("name"));
    left.union(right);
    let output = left.ident("name.length");
    left.order_by(output, true).limit(2);
    let error = compile(left, Dialect::Cypher25, &CompileOptions::default())
        .expect_err("a dotted name is not the output column `name`");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        matches!(&error, Error::InvalidClause(message) if message.contains("cannot read 'name.length'")),
        "{error}"
    );
}

fn folded_false_and_count() -> QueryBuilder {
    let mut builder = person("Person", "p");
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let one = builder.literal(1);
    let predicate = builder.binary_expr(count, BinaryOp::Eq, one);
    let false_value = builder.literal(false);
    let conjunction = builder.binary_expr(false_value, BinaryOp::And, predicate);
    builder.where_predicate(conjunction);
    builder.field("p", "name", None::<String>);
    builder
}

#[test]
fn optimizer_folded_match_where_compiles_but_unoptimized_is_refused() {
    let compiled = compile(
        folded_false_and_count(),
        Dialect::Cypher,
        &CompileOptions::default(),
    )
    .expect("the optimized query folds the aggregate away before validation");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WHERE $__v0 RETURN p.name"
    );

    let error = compile(
        folded_false_and_count(),
        Dialect::Cypher,
        &CompileOptions::default().without_optimization(),
    )
    .expect_err("the unoptimized predicate keeps the aggregate in WHERE");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("aggregate function"));
}

fn wrapped_aggregate_order_by() -> QueryBuilder {
    let mut builder = person("Person", "p");
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let one = builder.literal(1);
    let wrapped = builder.binary_expr(count, BinaryOp::Add, one);
    builder.select_expr(wrapped, Some("c"));
    let p = builder.ident("p");
    let order = builder.function("count", vec![p]);
    builder.order_by(order, true);
    builder
}

fn wrapped_aggregate_sibling_order_by() -> QueryBuilder {
    let mut builder = person("Person", "p");
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let one = builder.literal(1);
    let wrapped = builder.binary_expr(count, BinaryOp::Add, one);
    builder.select_expr(wrapped, Some("c"));
    let age = builder.prop("p", "age");
    let order = builder.function("sum", vec![age]);
    builder.order_by(order, true);
    builder
}

#[test]
fn wrapped_aggregate_projection_with_aggregate_order_by_compiles() {
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
        Dialect::age("graph"),
    ] {
        let compiled = compile(
            wrapped_aggregate_order_by(),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .expect("a wrapped aggregate projection keeps the ORDER BY scope of the base rule");
        assert!(
            compiled
                .statement
                .contains("count(p) + $__v0 AS c ORDER BY count(p) ASC"),
            "{dialect:?}: {}",
            compiled.statement
        );
    }
}

#[test]
fn wrapped_aggregate_projection_with_sibling_aggregate_order_by_compiles() {
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
        Dialect::age("graph"),
    ] {
        let compiled = compile(
            wrapped_aggregate_sibling_order_by(),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .expect("a sibling aggregate ORDER BY over a pre-projection variable is accepted");
        assert!(
            compiled
                .statement
                .contains("count(p) + $__v0 AS c ORDER BY sum(p.age) ASC"),
            "{dialect:?}: {}",
            compiled.statement
        );
    }
}

fn dotted_alias_expression_order_by() -> QueryBuilder {
    let mut builder = person("Person", "p");
    builder.field("p", "name", Some("a.b"));
    let dotted = builder.ident("a.b");
    let one = builder.literal(1);
    let expression = builder.binary_expr(dotted, BinaryOp::Add, one);
    builder.order_by(expression, true);
    builder
}

#[test]
fn dotted_alias_inside_an_expression_is_refused() {
    for dialect in [
        Dialect::Cypher,
        Dialect::age("graph"),
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ] {
        let error = compile(
            dotted_alias_expression_order_by(),
            dialect.clone(),
            &CompileOptions::default().with_graph_name("graph"),
        )
        .expect_err("a dotted alias inside an expression must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::InvalidClause,
            "{dialect:?}: {error}"
        );
        assert!(error.to_string().contains("dotted alias 'a.b'"), "{error}");
    }
}

fn dotted_alias_builder() -> QueryBuilder {
    let mut builder = person("Person", "p");
    builder.field("p", "name", Some("a.b"));
    let output = builder.ident("a.b");
    builder.order_by(output, true);
    builder
}

#[test]
fn dotted_alias_reference_is_quoted_in_order_by() {
    let compiled = compile(
        dotted_alias_builder(),
        Dialect::Cypher,
        &CompileOptions::default(),
    )
    .expect("a dotted alias may be ordered by its exact name");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN p.name AS `a.b` ORDER BY `a.b` ASC"
    );

    let compiled = compile(
        dotted_alias_builder(),
        Dialect::IsoGql,
        &CompileOptions::default(),
    )
    .expect("ISO GQL quotes the dotted alias too");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN p.name AS \"a.b\" ORDER BY \"a.b\" ASC"
    );
}

#[test]
fn dotted_alias_reference_is_quoted_after_with() {
    let mut builder = person("Person", "p");
    builder.r#with();
    builder.field("p", "name", Some("a.b"));
    builder.r#return();
    let output = builder.ident("a.b");
    builder.select_expr(output, None::<String>);
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("a dotted alias reference after WITH is quoted");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p.name AS `a.b` RETURN `a.b`"
    );
}

#[test]
fn sql_pgq_union_order_by_refuses_cypher_rendered_property_name() {
    let mut left = person("Person", "p");
    left.field("p", "name", None::<String>);
    let mut right = person("Employee", "p");
    right.field("p", "name", None::<String>);
    left.union(right);
    let output = left.ident("p.name");
    left.order_by(output, true);
    let compiled = compile(
        left,
        Dialect::SqlPgq,
        &CompileOptions::default().with_graph_name("graph"),
    );
    let error = compiled.expect_err("SQL/PGQ exposes the property column as `name`, not `p.name`");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error
            .to_string()
            .contains("UNION ORDER BY cannot read 'p.name'"),
        "{error}"
    );
}

#[test]
fn optimization_none_still_accepts_a_wrapped_aggregate_projection() {
    let compiled = compile(
        wrapped_aggregate_order_by(),
        Dialect::Cypher,
        &CompileOptions::default().with_optimization_level(OptimizationLevel::None),
    )
    .expect("the aggregate guard runs after optimizer even when optimization is off");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN count(p) + $__v0 AS c ORDER BY count(p) ASC"
    );
}
