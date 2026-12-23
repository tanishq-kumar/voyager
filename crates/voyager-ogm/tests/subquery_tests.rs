#![cfg(feature = "serde")]
//! `COLLECT { ... }` expressions and anonymous `CALL { ... }` subquery clauses.

use voyager_ogm::ErrorCode;
use voyager_ogm::ast::{AstNode, BinaryOp, QueryClause};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::optimizer::{AstOptimizer, OptimizationLevel};

fn collect_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let mut sub = QueryBuilder::new();
    sub.param("batch");
    sub.unwind_param("batch", "x");
    let ident = sub.ident("x.name");
    sub.select_expr(ident, Some("n"));
    let sub_handle = sub.build();
    let sub_handle = builder.import_subarena(sub_handle.0, sub_handle.1);
    let collect = builder.collect_subquery_handle(sub_handle);
    builder.select_expr(collect, Some("names"));
    builder
}

fn call_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.unwind_param("batch", "r");
    let mut sub = QueryBuilder::new();
    let ident = sub.ident("r");
    sub.select_expr(ident, Some("v"));
    let sub_handle = sub.build();
    let sub_handle = builder.import_subarena(sub_handle.0, sub_handle.1);
    builder.call_subquery_handle(sub_handle, vec!["r".to_string()]);
    builder.r#return();
    let v = builder.ident("v");
    builder.select_expr(v, None::<String>);
    builder
}

fn call_in_transactions_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.unwind_param("batch", "r");
    let mut sub = QueryBuilder::new();
    sub.create().node(None::<String>, vec!["Event"]);
    let sub_handle = sub.build();
    let sub_handle = builder.import_subarena(sub_handle.0, sub_handle.1);
    builder.call_subquery_in_transactions_handle(sub_handle, vec!["r".to_string()], Some(100));
    builder.r#return();
    let r = builder.ident("r");
    builder.select_expr(r, None::<String>);
    builder
}

fn compiled(builder: QueryBuilder, dialect: Dialect) -> Result<String, voyager_ogm::error::Error> {
    compile(builder, dialect, &CompileOptions::default()).map(|compiled| compiled.statement)
}

#[test]
fn collect_subquery_emits_on_cypher_family_only() {
    assert_eq!(
        compiled(collect_builder(), Dialect::Cypher).unwrap(),
        "MATCH (p:Person) RETURN COLLECT { UNWIND $batch AS x RETURN x.name AS n } AS names"
    );
    assert_eq!(
        compiled(collect_builder(), Dialect::Cypher25).unwrap(),
        "MATCH (p:Person) RETURN COLLECT { UNWIND $batch AS x RETURN x.name AS n } AS names"
    );
    for dialect in [
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ] {
        let error = compiled(collect_builder(), dialect.clone()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect:?}");
    }
}

#[test]
fn call_subquery_imports_per_dialect() {
    assert_eq!(
        compiled(call_builder(), Dialect::Cypher).unwrap(),
        "UNWIND $batch AS r CALL { WITH r RETURN r AS v } RETURN v"
    );
    assert_eq!(
        compiled(call_builder(), Dialect::Cypher25).unwrap(),
        "UNWIND $batch AS r CALL (r) { RETURN r AS v } RETURN v"
    );
    assert_eq!(
        compiled(call_builder(), Dialect::FalkorDb).unwrap(),
        "UNWIND $batch AS r CALL { WITH r RETURN r AS v } RETURN v"
    );
    assert_eq!(
        compiled(call_builder(), Dialect::IsoGql).unwrap(),
        "UNWIND $batch AS r CALL (r) { RETURN r AS v } RETURN v"
    );
    for dialect in [Dialect::age("age_graph"), Dialect::SqlPgq, Dialect::DuckPgq] {
        let error = compiled(call_builder(), dialect.clone()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect:?}");
    }
}

#[test]
fn call_subquery_in_transactions_is_cypher_only() {
    assert_eq!(
        compiled(call_in_transactions_builder(), Dialect::Cypher).unwrap(),
        "UNWIND $batch AS r CALL { WITH r CREATE (:Event) } IN TRANSACTIONS OF 100 ROWS RETURN r"
    );
    assert_eq!(
        compiled(call_in_transactions_builder(), Dialect::Cypher25).unwrap(),
        "UNWIND $batch AS r CALL (r) { CREATE (:Event) } IN TRANSACTIONS OF 100 ROWS RETURN r"
    );
    for dialect in [
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ] {
        let error = compiled(call_in_transactions_builder(), dialect.clone()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect:?}");
    }
}

#[test]
fn collect_subquery_must_return_one_read_only_column() {
    let mut two_columns = QueryBuilder::new();
    let sub_handle = two_columns.subquery(|sub| {
        sub.param("batch");
        sub.unwind_param("batch", "x");
        let a = sub.ident("x");
        sub.select_expr(a, Some("a"));
        let b = sub.ident("x");
        sub.select_expr(b, Some("b"));
    });
    let collect = two_columns.collect_subquery_handle(sub_handle);
    two_columns.select_expr(collect, Some("c"));
    let error = two_columns.try_build().unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("exactly 1 column"));

    let mut with_write = QueryBuilder::new();
    let sub_handle = with_write.subquery(|sub| {
        sub.create().node(None::<String>, vec!["Event"]);
    });
    let collect = with_write.collect_subquery_handle(sub_handle);
    with_write.select_expr(collect, Some("c"));
    let error = with_write.try_build().unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("cannot contain mutations"));
}

#[test]
fn call_subquery_rejects_unknown_duplicate_and_shadowing_names() {
    let build = |imports: Vec<&str>, output: &str| {
        let mut builder = QueryBuilder::new();
        builder.unwind_param("batch", "x");
        let sub_handle = builder.subquery(|sub| {
            let value = sub.ident(output);
            sub.select_expr(value, Some(output));
        });
        builder.call_subquery_handle(
            sub_handle,
            imports.into_iter().map(str::to_string).collect(),
        );
        builder.r#return();
        let value = builder.ident(output);
        builder.select_expr(value, None::<String>);
        builder.try_build()
    };

    let unknown = build(vec!["zz"], "v").unwrap_err();
    assert_eq!(unknown.code(), ErrorCode::InvalidClause);
    assert!(unknown.to_string().contains("not in scope"));

    let duplicate = build(vec!["x", "x"], "v").unwrap_err();
    assert_eq!(duplicate.code(), ErrorCode::InvalidClause);
    assert!(duplicate.to_string().contains("duplicate"));

    let shadow = build(vec!["x"], "x").unwrap_err();
    assert_eq!(shadow.code(), ErrorCode::InvalidClause);
    assert!(shadow.to_string().contains("shadow"));
}

#[test]
fn call_subquery_batch_rules_and_terminal_rule() {
    let mut wrong_batch = QueryBuilder::new();
    wrong_batch.unwind_param("batch", "r");
    let sub_handle = wrong_batch.subquery(|sub| {
        let value = sub.ident("r");
        sub.select_expr(value, Some("v"));
    });
    wrong_batch.call_subquery_handle(sub_handle, vec!["r".to_string()]);
    wrong_batch.r#return();
    let v = wrong_batch.ident("v");
    wrong_batch.select_expr(v, None::<String>);
    assert!(wrong_batch.try_build().is_ok());

    let mut zero_batch = QueryBuilder::new();
    zero_batch.unwind_param("batch", "r");
    let sub_handle = zero_batch.subquery(|sub| {
        sub.create().node(None::<String>, vec!["Event"]);
    });
    zero_batch.call_subquery_in_transactions_handle(sub_handle, vec!["r".to_string()], Some(0));
    let error = zero_batch.try_build().unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("positive"));

    let mut terminal_returning = QueryBuilder::new();
    terminal_returning.unwind_param("batch", "r");
    let sub_handle = terminal_returning.subquery(|sub| {
        let value = sub.ident("r");
        sub.select_expr(value, Some("v"));
    });
    terminal_returning.call_subquery_handle(sub_handle, vec!["r".to_string()]);
    let error = terminal_returning.try_build().unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("returning CALL"));

    let mut terminal_unit = QueryBuilder::new();
    let sub_handle = terminal_unit.subquery(|sub| {
        sub.create().node(None::<String>, vec!["Event"]);
    });
    terminal_unit.call_subquery_handle(sub_handle, Vec::new());
    let (arena, root) = terminal_unit
        .try_build()
        .expect("unit call may be terminal");
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).unwrap() else {
        panic!("expected QueryStatement");
    };
    assert!(matches!(clauses.as_slice(), [QueryClause::CallSubquery(_)]));
}

#[test]
fn aggressive_optimizer_keeps_imported_outer_variable_alive() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("_p"), vec!["Person"]);
    let sub_handle = builder.subquery(|sub| {
        let value = sub.ident("_p");
        sub.select_expr(value, Some("v"));
    });
    builder.call_subquery_handle(sub_handle, vec!["_p".to_string()]);
    builder.r#return();
    let v = builder.ident("v");
    builder.select_expr(v, None::<String>);
    let (mut arena, root) = builder.try_build().expect("query builds");
    AstOptimizer::new(OptimizationLevel::Aggressive)
        .optimize(&mut arena, root)
        .expect("optimizer runs");
    // The optimized arena still binds `_p` inside the MATCH pattern.
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).unwrap() else {
        panic!("expected QueryStatement");
    };
    let match_handle = clauses
        .iter()
        .find_map(|clause| match clause {
            QueryClause::Match(handle) => Some(*handle),
            _ => None,
        })
        .expect("MATCH clause");
    let AstNode::MatchClause { paths, .. } = arena.get(match_handle).unwrap() else {
        panic!("expected MatchClause");
    };
    let AstNode::NodePattern { variable, .. } = arena.get(paths[0]).unwrap() else {
        panic!("expected NodePattern");
    };
    assert_eq!(variable.as_deref(), Some("_p"));
}

fn call_body_with_literal() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let one = builder.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    let list = builder.list_literal(vec![one]);
    builder.unwind(list, "a");
    let mut body = QueryBuilder::new();
    let two = body.literal(voyager_ogm::ast::LiteralValue::Int64(2));
    body.select_expr(two, Some("b"));
    builder.call_subquery(body, Vec::new());
    builder.r#return();
    let a = builder.ident("a");
    builder.select_expr(a, None::<String>);
    let b = builder.ident("b");
    builder.select_expr(b, None::<String>);
    builder
}

#[test]
fn nested_call_literal_gets_a_distinct_parameter_name() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let compiled = compile(
            call_body_with_literal(),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .expect("query compiles");
        assert!(
            compiled.statement.contains("$__v0") && compiled.statement.contains("$__v1"),
            "{dialect:?} must number the outer and body literals apart: {}",
            compiled.statement
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&voyager_ogm::ast::LiteralValue::Int64(1)),
            "{dialect:?} outer literal"
        );
        assert_eq!(
            compiled.parameters.get("__v1"),
            Some(&voyager_ogm::ast::LiteralValue::Int64(2)),
            "{dialect:?} body literal"
        );
    }
    let compiled = compile(
        call_body_with_literal(),
        Dialect::IsoGql,
        &CompileOptions::default(),
    )
    .expect("ISO GQL compiles the variable-scope form");
    assert!(
        compiled.statement.contains("$__v0") && compiled.statement.contains("$__v1"),
        "iso_gql must number the outer and body literals apart: {}",
        compiled.statement
    );
}

#[test]
fn exists_and_count_bodies_get_distinct_parameter_names() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let one = builder.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    let age = builder.prop("p", "age");
    let outer = builder.binary_expr(age, BinaryOp::Gt, one);
    builder.where_expr(outer);
    let body = builder.subquery(|sub| {
        sub.r#match().node(Some("q"), vec!["Person"]);
        let two = sub.literal(voyager_ogm::ast::LiteralValue::Int64(2));
        let q_age = sub.prop("q", "age");
        let inner = sub.binary_expr(q_age, BinaryOp::Lt, two);
        sub.where_expr(inner);
    });
    let exists = builder.exists_subquery(body);
    builder.r#return();
    builder.select_expr(exists, Some("has"));
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("EXISTS query compiles");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(1)),
        "outer literal keeps its value: {}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(2)),
        "body literal gets its own value: {}",
        compiled.statement
    );

    let mut age_builder = QueryBuilder::new();
    age_builder.r#match().node(Some("p"), vec!["Person"]);
    let one = age_builder.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    let age = age_builder.prop("p", "age");
    let outer = age_builder.binary_expr(age, BinaryOp::Gt, one);
    age_builder.where_expr(outer);
    let body = age_builder.subquery(|sub| {
        sub.r#match().node(Some("q"), vec!["Person"]);
        let two = sub.literal(voyager_ogm::ast::LiteralValue::Int64(2));
        let q_age = sub.prop("q", "age");
        let inner = sub.binary_expr(q_age, BinaryOp::Lt, two);
        sub.where_expr(inner);
    });
    let exists = age_builder.exists_subquery(body);
    age_builder.r#return();
    age_builder.select_expr(exists, Some("has"));
    let compiled = compile(
        age_builder,
        Dialect::age("zz_g153_age"),
        &CompileOptions::default(),
    )
    .expect("AGE EXISTS query compiles");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(1)),
        "AGE outer literal keeps its value: {}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(2)),
        "AGE body literal gets its own value: {}",
        compiled.statement
    );
}

#[test]
fn collect_body_literal_gets_a_distinct_parameter_name() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    builder.r#return();
    let one = builder.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    builder.select_expr(one, Some("a"));
    let mut body = QueryBuilder::new();
    body.r#return();
    let two = body.literal(voyager_ogm::ast::LiteralValue::Int64(2));
    body.select_expr(two, Some("v"));
    let collect = builder.collect_subquery(body);
    builder.select_expr(collect, Some("xs"));
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("COLLECT query compiles");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(1)),
        "outer literal keeps its value: {}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(2)),
        "COLLECT body literal gets its own value: {}",
        compiled.statement
    );
}

fn call_union_with_imports() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let ten = builder.literal(voyager_ogm::ast::LiteralValue::Int64(10));
    let list = builder.list_literal(vec![ten]);
    builder.unwind(list, "r");
    let mut branch_one = QueryBuilder::new();
    let r = branch_one.ident("r");
    let one = branch_one.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    let first = branch_one.binary_expr(r, BinaryOp::Add, one);
    branch_one.select_expr(first, Some("v"));
    let mut branch_two = QueryBuilder::new();
    let r = branch_two.ident("r");
    let two = branch_two.literal(voyager_ogm::ast::LiteralValue::Int64(2));
    let second = branch_two.binary_expr(r, BinaryOp::Add, two);
    branch_two.select_expr(second, Some("v"));
    let mut union = branch_one;
    union.union_all(branch_two);
    builder.call_subquery(union, vec!["r".to_string()]);
    builder.r#return();
    let v = builder.ident("v");
    builder.select_expr(v, None::<String>);
    builder
}

#[test]
fn call_union_branches_can_read_imported_variables_from_the_fluent_api() {
    // The appended branch reads `r`, which only the CALL import binds; the
    // branch scope check is deferred so the body is constructible, and it is
    // validated against the imports when the whole query is built.
    assert!(call_union_with_imports().try_build().is_ok());
    let compiled = compile(
        call_union_with_imports(),
        Dialect::Cypher,
        &CompileOptions::default(),
    )
    .expect("legacy CALL UNION compiles");
    assert_eq!(
        compiled.statement,
        "UNWIND [$__v0] AS r CALL { WITH r RETURN r + $__v1 AS v UNION ALL WITH r RETURN r + $__v2 AS v } RETURN v"
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(1))
    );
    assert_eq!(
        compiled.parameters.get("__v2"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(2))
    );
    let compiled = compile(
        call_union_with_imports(),
        Dialect::Cypher25,
        &CompileOptions::default(),
    )
    .expect("cypher_25 CALL UNION compiles");
    let normalized = compiled
        .statement
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        normalized,
        "UNWIND [$__v0] AS r CALL (r) { RETURN r + $__v1 AS v UNION ALL RETURN r + $__v2 AS v } RETURN v"
    );
}

#[test]
fn where_after_call_subquery_is_flushed_before_return_and_mutation() {
    let filtered = |builder: &mut QueryBuilder| {
        builder.r#match().node(Some("p"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        let age = body.prop("p", "age");
        body.select_expr(age, Some("a"));
        builder.call_subquery(body, vec!["p".to_string()]);
        builder.where_property(
            "p",
            "age",
            BinaryOp::Gt,
            voyager_ogm::ast::LiteralValue::Int64(100),
        );
        builder.r#return();
        let name = builder.prop("p", "name");
        builder.select_expr(name, Some("name"));
    };
    let mut builder = QueryBuilder::new();
    filtered(&mut builder);
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("filtered CALL query compiles");
    assert!(
        compiled.statement.contains(
            "CALL { WITH p RETURN p.age AS a } WITH * WHERE p.age > $__v0 RETURN p.name AS name"
        ),
        "the post-CALL WHERE must be a linear filter: {}",
        compiled.statement
    );

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let mut body = QueryBuilder::new();
    let age = body.prop("p", "age");
    body.select_expr(age, Some("a"));
    builder.call_subquery(body, vec!["p".to_string()]);
    builder.where_property(
        "p",
        "age",
        BinaryOp::Gt,
        voyager_ogm::ast::LiteralValue::Int64(100),
    );
    builder.create().node(None::<String>, vec!["Person"]);
    let compiled = compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("filtered CALL mutation compiles");
    let filter = compiled
        .statement
        .find("WITH * WHERE p.age > $__v0")
        .expect("filter is present");
    let create = compiled
        .statement
        .find("CREATE")
        .expect("CREATE is present");
    assert!(
        filter < create,
        "filter must come before CREATE: {}",
        compiled.statement
    );
}

#[test]
fn invalid_subquery_bodies_raise_a_coded_error_instead_of_panicking() {
    let mut builder = QueryBuilder::new();
    let mut body = QueryBuilder::new();
    body.r#return();
    let one = body.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    body.select_expr(one, Some("a"));
    body.where_property(
        "a",
        "value",
        BinaryOp::Eq,
        voyager_ogm::ast::LiteralValue::Int64(1),
    );
    let collect = builder.collect_subquery(body);
    builder.select_expr(collect, Some("c"));
    let error = builder
        .try_build()
        .expect_err("a WHERE after RETURN is invalid");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
}

#[test]
fn batch_size_above_i64_max_is_invalid_clause() {
    let mut builder = QueryBuilder::new();
    let body = builder.subquery(|sub| {
        sub.create().node(None::<String>, vec!["Event"]);
    });
    builder.call_subquery_in_transactions_handle(body, Vec::new(), Some(i64::MAX as u64 + 1));
    let error = builder
        .try_build()
        .expect_err("oversized batch size is invalid");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("signed 64-bit"), "{error}");
}

#[test]
fn spec_batch_size_above_i64_max_is_invalid_spec() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "pipeline": [{
            "call_subquery": {
                "query": {"mutations": [{"create": [["node", null, ["Event"], {}]]}]},
                "in_transactions": true,
                "batch_size": 9223372036854775808u64
            }
        }]
    });
    let error = voyager_ogm::spec::compile(
        &spec,
        "cypher",
        &voyager_ogm::spec::SpecCompileOptions::default(),
    )
    .expect_err("an oversized batch size is invalid");
    assert_eq!(error.code().as_str(), "INVALID_SPEC");
    assert_eq!(error.path(), Some("/pipeline/0/call_subquery/batch_size"));
    assert!(error.to_string().contains("signed 64-bit"));
}

#[test]
fn spec_call_body_scope_error_keeps_the_nested_pointer() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "pipeline": [
            {"unwind": ["rows", "r"]},
            {"call_subquery": {
                "query": {"projections": [["expr", ["ident", "r"], "v"]]}
            }},
            {"return": {"projections": [["field", "v", "", null]]}}
        ]
    });
    let error = voyager_ogm::spec::compile(
        &spec,
        "cypher",
        &voyager_ogm::spec::SpecCompileOptions::default(),
    )
    .expect_err("an unimported body reference is invalid");
    assert_eq!(error.code().as_str(), "INVALID_SPEC", "{error}");
    let path = error.path().unwrap_or("");
    assert!(
        path.starts_with("/pipeline/1/call_subquery/query"),
        "scope error must keep the nested pointer, got {path}: {error}"
    );
}

#[test]
fn unit_call_subquery_with_only_a_filter_is_invalid_clause() {
    let mut builder = QueryBuilder::new();
    builder.unwind_param("rows", "r");
    let mut body = QueryBuilder::new();
    body.create().node(None::<String>, vec!["Event"]);
    builder.call_subquery(body, vec!["r".to_string()]);
    let left = builder.ident("r");
    let right = builder.literal(voyager_ogm::ast::LiteralValue::Int64(1));
    let predicate = builder.binary_expr(left, BinaryOp::Gt, right);
    builder.r#where(predicate);
    let error = compiled(builder, Dialect::Cypher)
        .expect_err("a unit CALL followed only by a filter ends in WITH/FILTER");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error
            .to_string()
            .contains("needs a RETURN or a write clause after it"),
        "{error}"
    );
}

#[test]
fn spec_unit_call_subquery_with_only_a_filter_is_invalid_spec_at_the_call() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "pipeline": [
            {"unwind": ["rows", "r"]},
            {"call_subquery": {
                "query": {"mutations": [["create", [[["node", null, ["Event"], {}]]]]]},
                "import": ["r"]
            }},
            {"linear": ["filter", ["bin", "gt", ["ident", "r"], ["lit", 1]]]}
        ]
    });
    let error = voyager_ogm::spec::compile(
        &spec,
        "cypher",
        &voyager_ogm::spec::SpecCompileOptions::default(),
    )
    .expect_err("a unit CALL followed only by a filter is not a complete query");
    assert_eq!(error.code().as_str(), "INVALID_SPEC", "{error}");
    assert_eq!(error.path(), Some("/pipeline/1/call_subquery"));
}

#[test]
fn empty_call_and_collect_bodies_are_invalid_clause() {
    let mut builder = QueryBuilder::new();
    builder.unwind_param("rows", "r");
    builder.call_subquery(QueryBuilder::new(), vec!["r".to_string()]);
    builder.r#return();
    let r = builder.ident("r");
    builder.select_expr(r, None::<String>);
    let error = builder
        .try_build()
        .expect_err("an empty CALL body is invalid");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("at least one clause"), "{error}");

    let mut builder = QueryBuilder::new();
    let collect = builder.collect_subquery(QueryBuilder::new());
    builder.select_expr(collect, Some("c"));
    let error = builder
        .try_build()
        .expect_err("an empty COLLECT body is invalid");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("at least one clause"), "{error}");
}

#[test]
fn hand_built_oversized_batch_size_is_rejected_by_the_emitter_and_exporter() {
    let mut builder = QueryBuilder::new();
    builder.unwind_param("rows", "r");
    let body = builder.subquery(|sub| {
        sub.create().node(None::<String>, vec!["Event"]);
    });
    builder.call_subquery_in_transactions_handle(body, Vec::new(), Some(100));
    builder.r#return();
    let r = builder.ident("r");
    builder.select_expr(r, None::<String>);
    let (mut arena, root) = builder.build();
    let call_handle = match arena.get(root).expect("root node") {
        AstNode::QueryStatement { clauses, .. } => clauses
            .iter()
            .find_map(|clause| match clause {
                QueryClause::CallSubquery(handle) => Some(*handle),
                _ => None,
            })
            .expect("CALL subquery clause"),
        other => panic!("expected a query statement, got {other:?}"),
    };
    let AstNode::CallSubquery { batch_size, .. } =
        arena.get_mut(call_handle).expect("CALL subquery node")
    else {
        panic!("expected a CALL subquery node");
    };
    *batch_size = Some(i64::MAX as u64 + 1);

    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
    ] {
        let error = compile(
            (arena.clone(), root),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .expect_err("the emitter rejects an oversized hand-built batch size");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{dialect:?}");
        assert!(error.to_string().contains("signed 64-bit"), "{error}");
    }

    let error = voyager_ogm::spec::export::spec_from_ast(&arena, root)
        .expect_err("the exporter rejects an oversized hand-built batch size");
    assert!(matches!(
        error,
        voyager_ogm::spec::export::SpecExportError::Invalid(_)
    ));
    assert!(error.to_string().contains("signed 64-bit"), "{error}");
}
