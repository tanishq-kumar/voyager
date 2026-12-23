#![cfg(feature = "serde")]
//! Apache AGE semantic rewrites and conformance tests.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use voyager_ogm::ast::{AggregationFunc, BinaryOp, LiteralValue};
use voyager_ogm::emitters::age::AgeEmitter;
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::{CompileOptions, Dialect, QueryBuilder, compile};

fn age_options() -> CompileOptions {
    CompileOptions::default()
}

fn compile_age(builder: &QueryBuilder) -> voyager_ogm::Result<voyager_ogm::visitor::CompiledQuery> {
    compile(builder, Dialect::age("age_graph"), &age_options())
}

fn compile_dialect(
    builder: &QueryBuilder,
    dialect: &Dialect,
) -> voyager_ogm::Result<voyager_ogm::visitor::CompiledQuery> {
    compile(builder, dialect.clone(), &age_options())
}

fn compile_age_in(values: Vec<LiteralValue>) -> voyager_ogm::visitor::CompiledQuery {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_property("p", "name", BinaryOp::In, LiteralValue::List(values))
        .field("p", "name", None::<String>);
    compile_age(&builder).unwrap()
}

#[test]
fn in_literal_list_with_null_and_safe_members_is_inlined() {
    let compiled = compile_age_in(vec![LiteralValue::Int64(0), LiteralValue::Null]);
    assert!(
        compiled.statement.contains("p.name IN [$__v0, $__v1]"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(0))
    );
    assert_eq!(compiled.parameters.get("__v1"), Some(&LiteralValue::Null));

    for safe in [
        LiteralValue::String("Alice".to_string()),
        LiteralValue::Bool(true),
        LiteralValue::Int64(9_007_199_254_740_991),
        LiteralValue::Int64(-9_007_199_254_740_991),
    ] {
        let compiled = compile_age_in(vec![safe.clone(), LiteralValue::Null]);
        assert!(
            compiled.statement.contains("p.name IN [$__v0, $__v1]"),
            "{}",
            compiled.statement
        );
        assert_eq!(compiled.parameters.get("__v0"), Some(&safe));
        assert_eq!(compiled.parameters.get("__v1"), Some(&LiteralValue::Null));
    }
}

#[test]
fn in_literal_list_outside_exact_rule_keeps_parameter_form() {
    for values in [
        vec![LiteralValue::Float64(3.0)],
        vec![LiteralValue::Null, LiteralValue::Float64(3.0)],
        vec![
            LiteralValue::Null,
            LiteralValue::Int64(9_007_199_254_740_992),
        ],
        vec![LiteralValue::Int64(9_007_199_254_740_993)],
        vec![
            LiteralValue::String("Alice".to_string()),
            LiteralValue::String("Bob".to_string()),
        ],
        vec![
            LiteralValue::Null,
            LiteralValue::List(vec![LiteralValue::Int64(1)]),
        ],
    ] {
        let expected = LiteralValue::List(values.clone());
        let compiled = compile_age_in(values);
        assert!(
            compiled.statement.contains("p.name IN $__v0"),
            "{}",
            compiled.statement
        );
        assert!(
            !compiled.statement.contains("IN [$__v0"),
            "{}",
            compiled.statement
        );
        assert_eq!(compiled.parameters.get("__v0"), Some(&expected));
    }
}

#[test]
fn not_in_literal_list_with_null_is_inlined() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_property(
            "p",
            "score",
            BinaryOp::NotIn,
            LiteralValue::List(vec![LiteralValue::Int64(0), LiteralValue::Null]),
        )
        .field("p", "name", None::<String>);

    let compiled = compile_age(&builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("NOT (p.score IN [$__v0, $__v1])"),
        "{}",
        compiled.statement
    );
}

#[test]
fn in_literal_list_reuses_parameters_in_same_statement() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let score = builder.prop("p", "score");
    let items = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(3),
        LiteralValue::Null,
    ]));
    let first = builder.binary_expr(score, BinaryOp::In, items);
    let score = builder.prop("p", "score");
    let items = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(3),
        LiteralValue::Null,
    ]));
    let second = builder.binary_expr(score, BinaryOp::In, items);
    builder
        .r#return()
        .custom_expr(first, Some("a"))
        .custom_expr(second, Some("b"));

    let compiled = compile_age(&builder).unwrap();
    assert!(
        compiled.statement.contains(
            "MATCH (p:Person) RETURN p.score IN [$__v0, $__v1] AS a, p.score IN [$__v0, $__v1] AS b"
        ),
        "{}",
        compiled.statement
    );
    assert_eq!(compiled.parameters.len(), 2);
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(3))
    );
    assert_eq!(compiled.parameters.get("__v1"), Some(&LiteralValue::Null));
}

#[test]
fn char_length_and_string_literal_size_fold_to_character_counts() {
    for (value, expected) in [
        ("甲", 1),
        ("", 0),
        ("😀", 1),
        ("e\u{0301}", 2),
        ("Alice", 5),
    ] {
        for name in ["size", "char_length", "character_length"] {
            let mut builder = QueryBuilder::new();
            let literal = builder.literal(LiteralValue::String(value.to_string()));
            let size_expr = builder.function(name, vec![literal]);
            builder
                .match_node(Some("p"), vec!["Person"])
                .custom_expr(size_expr, Some("n"));

            let compiled = compile_age(&builder).unwrap();
            assert!(
                compiled
                    .statement
                    .contains("MATCH (p:Person) RETURN $__v0 AS n"),
                "{name}({value:?}): {}",
                compiled.statement
            );
            assert_eq!(
                compiled.parameters.get("__v0"),
                Some(&LiteralValue::Int64(expected)),
                "{name}({value:?})"
            );
            assert!(!compiled.statement.contains("split("));
            assert!(!compiled.statement.contains("CASE WHEN"));
        }
    }

    for name in ["size", "char_length", "character_length"] {
        let mut builder = QueryBuilder::new();
        let null = builder.literal(LiteralValue::Null);
        let expression = builder.function(name, vec![null]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .custom_expr(expression, Some("n"));

        let compiled = compile_age(&builder).unwrap();
        assert!(
            compiled
                .statement
                .contains("MATCH (p:Person) RETURN $__v0 AS n"),
            "{name}(null): {}",
            compiled.statement
        );
        assert_eq!(compiled.parameters.get("__v0"), Some(&LiteralValue::Null));
    }
}

#[test]
fn string_functions_with_non_literal_arguments_keep_standard_emission() {
    let mut property_size_builder = QueryBuilder::new();
    let prop = property_size_builder.prop("p", "name");
    let size_prop = property_size_builder.function("size", vec![prop]);
    property_size_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(size_prop, Some("n"));

    let compiled = compile_age(&property_size_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size(p.name) AS n"),
        "{}",
        compiled.statement
    );

    let mut property_char_builder = QueryBuilder::new();
    let prop = property_char_builder.prop("p", "name");
    let char_length = property_char_builder.function("char_length", vec![prop]);
    property_char_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(char_length, Some("n"));

    let compiled = compile_age(&property_char_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size(p.name) AS n"),
        "{}",
        compiled.statement
    );

    let mut param_builder = QueryBuilder::new();
    let param = param_builder.param("text");
    let char_length = param_builder.function("character_length", vec![param]);
    param_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(char_length, Some("n"));

    let compiled = compile_age(&param_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size($text) AS n"),
        "{}",
        compiled.statement
    );
    assert!(compiled.parameters.is_empty());

    let mut function_size_builder = QueryBuilder::new();
    let prop = function_size_builder.prop("p", "name");
    let upper = function_size_builder.function("toUpper", vec![prop]);
    let size_expr = function_size_builder.function("size", vec![upper]);
    function_size_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(size_expr, Some("n"));

    let compiled = compile_age(&function_size_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size(toUpper(p.name)) AS n"),
        "{}",
        compiled.statement
    );

    let mut function_char_builder = QueryBuilder::new();
    let prop = function_char_builder.prop("p", "name");
    let lower = function_char_builder.function("toLower", vec![prop]);
    let char_length = function_char_builder.function("char_length", vec![lower]);
    function_char_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(char_length, Some("n"));

    let compiled = compile_age(&function_char_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size(toLower(p.name)) AS n"),
        "{}",
        compiled.statement
    );

    let mut list_builder = QueryBuilder::new();
    let list = list_builder.literal(LiteralValue::List(vec![LiteralValue::Int64(1)]));
    let size_list = list_builder.function("size", vec![list]);
    list_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(size_list, Some("n"));

    let compiled = compile_age(&list_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size($__v0) AS n"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::List(vec![LiteralValue::Int64(1)]))
    );

    let mut int_builder = QueryBuilder::new();
    let value = int_builder.literal(LiteralValue::Int64(1));
    let size_int = int_builder.function("size", vec![value]);
    int_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(size_int, Some("n"));

    let compiled = compile_age(&int_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN size($__v0) AS n"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );
    assert!(!compiled.statement.contains("split("));
    assert!(!compiled.statement.contains("reduce("));
    assert!(!compiled.statement.contains("CASE WHEN"));
}

#[test]
fn replace_empty_search_folds_only_when_all_arguments_are_literals() {
    for (source, replacement, expected) in [
        ("a", "x", "xax"),
        ("", "x", "x"),
        ("ab", "|", "|a|b|"),
        ("甲", "|", "|甲|"),
        ("e\u{0301}", "|", "|e|\u{0301}|"),
        ("😀", "|", "|?|?|"),
        ("😀", "", "😀"),
        ("a", "😀", "😀a😀"),
    ] {
        let mut builder = QueryBuilder::new();
        let old = builder.literal(LiteralValue::String(source.to_string()));
        let search = builder.literal(LiteralValue::String(String::new()));
        let new = builder.literal(LiteralValue::String(replacement.to_string()));
        let replaced = builder.function("replace", vec![old, search, new]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .custom_expr(replaced, Some("s"));

        let compiled = compile_age(&builder).unwrap();
        assert!(
            compiled
                .statement
                .contains("MATCH (p:Person) RETURN $__v0 AS s"),
            "{source:?} -> {replacement:?}: {}",
            compiled.statement
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String(expected.to_string())),
            "{source:?} -> {replacement:?}"
        );
    }

    for (source, search, replacement) in [
        (
            LiteralValue::Null,
            LiteralValue::String(String::new()),
            LiteralValue::String("x".to_string()),
        ),
        (
            LiteralValue::String("a".to_string()),
            LiteralValue::String(String::new()),
            LiteralValue::Null,
        ),
        (
            LiteralValue::String("a".to_string()),
            LiteralValue::Null,
            LiteralValue::String("x".to_string()),
        ),
        (
            LiteralValue::String("a".to_string()),
            LiteralValue::String("b".to_string()),
            LiteralValue::Null,
        ),
    ] {
        let mut builder = QueryBuilder::new();
        let old = builder.literal(source);
        let search = builder.literal(search);
        let new = builder.literal(replacement);
        let replaced = builder.function("replace", vec![old, search, new]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .custom_expr(replaced, Some("s"));

        let compiled = compile_age(&builder).unwrap();
        assert!(
            compiled
                .statement
                .contains("MATCH (p:Person) RETURN $__v0 AS s"),
            "{}",
            compiled.statement
        );
        assert_eq!(compiled.parameters.get("__v0"), Some(&LiteralValue::Null));
    }
}

#[test]
fn replace_outside_literal_arguments_keeps_standard_emission() {
    let mut property_builder = QueryBuilder::new();
    let name = property_builder.prop("p", "name");
    let search = property_builder.literal(LiteralValue::String(String::new()));
    let new = property_builder.literal(LiteralValue::String("x".to_string()));
    let replaced = property_builder.function("replace", vec![name, search, new]);
    property_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&property_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace(p.name, $__v0, $__v1) AS s"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String(String::new()))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::String("x".to_string()))
    );

    let mut nonempty_builder = QueryBuilder::new();
    let name = nonempty_builder.prop("p", "name");
    let search = nonempty_builder.literal(LiteralValue::String("a".to_string()));
    let new = nonempty_builder.literal(LiteralValue::String("x".to_string()));
    let replaced = nonempty_builder.function("replace", vec![name, search, new]);
    nonempty_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&nonempty_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace(p.name, $__v0, $__v1) AS s"),
        "{}",
        compiled.statement
    );

    let mut all_literal_nonempty_builder = QueryBuilder::new();
    let old = all_literal_nonempty_builder.literal(LiteralValue::String("a".to_string()));
    let search = all_literal_nonempty_builder.literal(LiteralValue::String("b".to_string()));
    let new = all_literal_nonempty_builder.literal(LiteralValue::String("x".to_string()));
    let replaced = all_literal_nonempty_builder.function("replace", vec![old, search, new]);
    all_literal_nonempty_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&all_literal_nonempty_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace($__v0, $__v1, $__v2) AS s"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("a".to_string()))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::String("b".to_string()))
    );
    assert_eq!(
        compiled.parameters.get("__v2"),
        Some(&LiteralValue::String("x".to_string()))
    );

    let mut param_builder = QueryBuilder::new();
    let name = param_builder.prop("p", "name");
    let search = param_builder.param("search");
    let new = param_builder.literal(LiteralValue::String("x".to_string()));
    let replaced = param_builder.function("replace", vec![name, search, new]);
    param_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&param_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace(p.name, $search, $__v0) AS s"),
        "{}",
        compiled.statement
    );

    let mut function_source_builder = QueryBuilder::new();
    let name = function_source_builder.prop("p", "name");
    let upper = function_source_builder.function("toUpper", vec![name]);
    let search = function_source_builder.literal(LiteralValue::String(String::new()));
    let new = function_source_builder.literal(LiteralValue::String("x".to_string()));
    let replaced = function_source_builder.function("replace", vec![upper, search, new]);
    function_source_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&function_source_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace(toUpper(p.name), $__v0, $__v1) AS s"),
        "{}",
        compiled.statement
    );

    let mut nondeterministic_builder = QueryBuilder::new();
    let old = nondeterministic_builder.literal(LiteralValue::String("a".to_string()));
    let search = nondeterministic_builder.literal(LiteralValue::String(String::new()));
    let rand = nondeterministic_builder.function("rand", vec![]);
    let new = nondeterministic_builder.function("toString", vec![rand]);
    let replaced = nondeterministic_builder.function("replace", vec![old, search, new]);
    nondeterministic_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&nondeterministic_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN replace($__v0, $__v1, toString(rand())) AS s"),
        "{}",
        compiled.statement
    );
    assert_eq!(compiled.statement.matches("rand()").count(), 1);
    assert!(!compiled.statement.contains("reduce("));
    assert!(!compiled.statement.contains("CASE WHEN"));
}

#[test]
fn age_constant_folds_apply_in_every_clause() {
    let mut return_builder = QueryBuilder::new();
    let literal = return_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = return_builder.function("char_length", vec![literal]);
    return_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(carried, Some("n"));
    let compiled = compile_age(&return_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN $__v0 AS n"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut with_builder = QueryBuilder::new();
    let literal = with_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = with_builder.function("size", vec![literal]);
    with_builder
        .match_node(Some("p"), vec!["Person"])
        .r#with()
        .custom_expr(carried, Some("n"));
    let alias = with_builder.ident("n");
    with_builder.r#return().select_expr(alias, None::<String>);
    let compiled = compile_age(&with_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) WITH $__v0 AS n RETURN n"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut where_builder = QueryBuilder::new();
    let literal = where_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = where_builder.function("character_length", vec![literal]);
    let one = where_builder.literal(LiteralValue::Int64(1));
    let predicate = where_builder.binary_expr(carried, BinaryOp::Eq, one);
    where_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);
    let compiled = compile_age(&where_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) WHERE $__v0 = $__v1 RETURN p.name"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::Int64(1))
    );

    let mut order_builder = QueryBuilder::new();
    let literal = order_builder.literal(LiteralValue::String("甲".to_string()));
    let ordering = order_builder.function("size", vec![literal]);
    order_builder
        .match_node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<String>);
    order_builder.order_by(ordering, true);
    let compiled = compile_age(&order_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN p.name ORDER BY $__v0 ASC"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut distinct_order_builder = QueryBuilder::new();
    let literal = distinct_order_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = distinct_order_builder.function("char_length", vec![literal]);
    let literal = distinct_order_builder.literal(LiteralValue::String("甲".to_string()));
    let ordering = distinct_order_builder.function("size", vec![literal]);
    distinct_order_builder
        .match_node(Some("p"), vec!["Person"])
        .r#return()
        .custom_expr(carried, Some("n"));
    distinct_order_builder.distinct(true);
    distinct_order_builder.order_by(ordering, true);
    let compiled = compile_age(&distinct_order_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN DISTINCT $__v0 AS n ORDER BY $__v0 ASC"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );
    assert_eq!(compiled.parameters.len(), 1);

    let mut grouping_builder = QueryBuilder::new();
    let literal = grouping_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = grouping_builder.function("size", vec![literal]);
    let node = grouping_builder.ident("p");
    grouping_builder.match_node(Some("p"), vec!["Person"]);
    grouping_builder
        .r#return()
        .custom_expr(carried, Some("n"))
        .select_aggregate(node, AggregationFunc::Count, Some("c"));
    let compiled = compile_age(&grouping_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN $__v0 AS n, COUNT(p) AS c"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut aggregate_arg_builder = QueryBuilder::new();
    let literal = aggregate_arg_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = aggregate_arg_builder.function("size", vec![literal]);
    aggregate_arg_builder.match_node(Some("p"), vec!["Person"]);
    aggregate_arg_builder
        .r#return()
        .select_aggregate(carried, AggregationFunc::Count, Some("c"));
    let compiled = compile_age(&aggregate_arg_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) RETURN COUNT($__v0) AS c"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut set_builder = QueryBuilder::new();
    let literal = set_builder.literal(LiteralValue::String("甲".to_string()));
    let carried = set_builder.function("char_length", vec![literal]);
    set_builder
        .match_node(Some("p"), vec!["Person"])
        .set_property_expr("p", "score", carried)
        .r#return()
        .field("p", "score", None::<String>);
    let compiled = compile_age(&set_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person) SET p.score = $__v0 RETURN p.score"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1))
    );

    let mut create_builder = QueryBuilder::new();
    let literal = create_builder.literal(LiteralValue::String("甲".to_string()));
    let search = create_builder.literal(LiteralValue::String(String::new()));
    let replacement = create_builder.literal(LiteralValue::String("x".to_string()));
    let carried = create_builder.function("replace", vec![literal, search, replacement]);
    create_builder
        .create()
        .node_with_prop_exprs(Some("q"), vec!["Thing"], vec![("name", carried)])
        .r#return()
        .field("q", "name", None::<String>);
    let compiled = compile_age(&create_builder).unwrap();
    assert!(
        compiled
            .statement
            .contains("CREATE (q:Thing {name: $__v0}) RETURN q.name"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("x甲x".to_string()))
    );
}

#[test]
fn string_literal_ordering_comparison_folds_to_code_point_result() {
    for (left, op, right, expected) in [
        ("a", BinaryOp::Lt, "B", false),
        ("z", BinaryOp::Lt, "Ā", true),
        ("e\u{0301}", BinaryOp::Lt, "é", true),
        ("😀", BinaryOp::Lt, "\u{ffff}", false),
    ] {
        let mut builder = QueryBuilder::new();
        let left_handle = builder.literal(LiteralValue::String(left.to_string()));
        let right_handle = builder.literal(LiteralValue::String(right.to_string()));
        let comparison = builder.binary_expr(left_handle, op, right_handle);
        builder
            .match_node(Some("p"), vec!["Person"])
            .custom_expr(comparison, Some("cmp"));

        let compiled = compile_age(&builder).unwrap();
        assert!(
            compiled.statement.contains(if expected {
                "RETURN true AS cmp"
            } else {
                "RETURN false AS cmp"
            }),
            "{}",
            compiled.statement
        );
        assert!(compiled.parameters.is_empty());
    }
}

#[test]
fn non_literal_string_ordering_comparisons_compile_unchanged() {
    let mut function_builder = QueryBuilder::new();
    let name = function_builder.prop("p", "name");
    let lowered = function_builder.function("toLower", vec![name]);
    let bound = function_builder.literal(LiteralValue::String("B".to_string()));
    let predicate = function_builder.binary_expr(lowered, BinaryOp::Lt, bound);
    function_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);

    let compiled = compile_age(&function_builder).unwrap();
    assert!(
        compiled.statement.contains("WHERE toLower(p.name) < $__v0"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("B".to_string()))
    );

    let mut property_builder = QueryBuilder::new();
    let left = property_builder.prop("p", "name");
    let right = property_builder.literal(LiteralValue::String("B".to_string()));
    let predicate = property_builder.binary_expr(left, BinaryOp::Lt, right);
    property_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);

    let compiled = compile_age(&property_builder).unwrap();
    assert!(
        compiled.statement.contains("WHERE p.name < $__v0"),
        "{}",
        compiled.statement
    );
}

#[test]
fn numeric_boundary_comparisons_keep_standard_emission() {
    let mut property_builder = QueryBuilder::new();
    let score = property_builder.prop("p", "score");
    let boundary = property_builder.literal(LiteralValue::Float64(9_007_199_254_740_992.0));
    let predicate = property_builder.binary_expr(score, BinaryOp::Eq, boundary);
    property_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);

    let compiled = compile_age(&property_builder).unwrap();
    assert!(
        compiled.statement.contains("WHERE p.score = $__v0"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Float64(9_007_199_254_740_992.0))
    );

    let mut large_int_builder = QueryBuilder::new();
    let score = large_int_builder.prop("p", "score");
    let boundary = large_int_builder.literal(LiteralValue::Int64(9_007_199_254_740_993));
    let predicate = large_int_builder.binary_expr(score, BinaryOp::Eq, boundary);
    large_int_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);

    let compiled = compile_age(&large_int_builder).unwrap();
    assert!(
        compiled.statement.contains("WHERE p.score = $__v0"),
        "{}",
        compiled.statement
    );

    let mut literal_builder = QueryBuilder::new();
    let left = literal_builder.literal(LiteralValue::Int64(9_007_199_254_740_993));
    let right = literal_builder.literal(LiteralValue::Float64(9_007_199_254_740_992.0));
    let comparison = literal_builder.binary_expr(left, BinaryOp::Eq, right);
    literal_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(comparison, Some("eq"));

    let compiled = compile_age(&literal_builder).unwrap();
    assert!(
        compiled.statement.contains("RETURN $__v0 = $__v1 AS eq"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(9_007_199_254_740_993))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::Float64(9_007_199_254_740_992.0))
    );
}

#[test]
fn comma_separated_patterns_compile_without_refusal() {
    let mut same_type = QueryBuilder::new();
    same_type
        .r#match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["E"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .pattern()
        .node(Some("a"), Vec::<String>::new())
        .to(vec!["E"], Some("s"))
        .node(Some("c"), vec!["Person"])
        .r#return()
        .field("a", "name", None::<String>);

    let compiled = compile_age(&same_type).unwrap();
    assert!(
        compiled.statement.contains("), ("),
        "{}",
        compiled.statement
    );
}

#[test]
fn non_age_dialects_keep_main_emission_for_touched_functions() {
    let mut in_builder = QueryBuilder::new();
    in_builder
        .match_node(Some("p"), vec!["Person"])
        .where_property(
            "p",
            "score",
            BinaryOp::In,
            LiteralValue::List(vec![LiteralValue::Int64(3), LiteralValue::Null]),
        )
        .field("p", "name", None::<String>);

    let mut size_builder = QueryBuilder::new();
    let literal = size_builder.literal(LiteralValue::String("甲".to_string()));
    let size_expr = size_builder.function("size", vec![literal]);
    size_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(size_expr, Some("n"));

    let mut char_builder = QueryBuilder::new();
    let prop = char_builder.prop("p", "name");
    let char_expr = char_builder.function("char_length", vec![prop]);
    char_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(char_expr, Some("n"));

    let mut char_literal_builder = QueryBuilder::new();
    let literal = char_literal_builder.literal(LiteralValue::String("甲".to_string()));
    let char_literal_expr = char_literal_builder.function("char_length", vec![literal]);
    char_literal_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(char_literal_expr, Some("n"));

    let mut replace_builder = QueryBuilder::new();
    let name = replace_builder.prop("p", "name");
    let search = replace_builder.literal(LiteralValue::String(String::new()));
    let new = replace_builder.literal(LiteralValue::String("x".to_string()));
    let replace_expr = replace_builder.function("replace", vec![name, search, new]);
    replace_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replace_expr, Some("s"));

    let mut replace_literal_builder = QueryBuilder::new();
    let old = replace_literal_builder.literal(LiteralValue::String("a".to_string()));
    let search = replace_literal_builder.literal(LiteralValue::String(String::new()));
    let new = replace_literal_builder.literal(LiteralValue::String("x".to_string()));
    let replace_literal_expr = replace_literal_builder.function("replace", vec![old, search, new]);
    replace_literal_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replace_literal_expr, Some("s"));

    let mut fold_builder = QueryBuilder::new();
    let left = fold_builder.literal(LiteralValue::String("a".to_string()));
    let right = fold_builder.literal(LiteralValue::String("B".to_string()));
    let comparison = fold_builder.binary_expr(left, BinaryOp::Lt, right);
    fold_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(comparison, Some("c"));

    let mut function_order_builder = QueryBuilder::new();
    let name = function_order_builder.prop("p", "name");
    let lower = function_order_builder.function("toLower", vec![name]);
    let bound = function_order_builder.literal(LiteralValue::String("B".to_string()));
    let predicate = function_order_builder.binary_expr(lower, BinaryOp::Lt, bound);
    function_order_builder
        .match_node(Some("p"), vec!["Person"])
        .where_expr(predicate)
        .field("p", "name", None::<String>);

    let mut numeric_builder = QueryBuilder::new();
    let left = numeric_builder.literal(LiteralValue::Int64(9_007_199_254_740_993));
    let right = numeric_builder.literal(LiteralValue::Float64(9_007_199_254_740_992.0));
    let equality = numeric_builder.binary_expr(left, BinaryOp::Eq, right);
    numeric_builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(equality, Some("eq"));

    for (dialect, char_statement, char_literal_statement) in [
        (
            Dialect::Cypher,
            "MATCH (p:Person) RETURN size(p.name) AS n",
            "MATCH (p:Person) RETURN size($__v0) AS n",
        ),
        (
            Dialect::Cypher25,
            "MATCH (p:Person) RETURN char_length(p.name) AS n",
            "MATCH (p:Person) RETURN char_length($__v0) AS n",
        ),
        (
            Dialect::FalkorDb,
            "MATCH (p:Person) RETURN size(p.name) AS n",
            "MATCH (p:Person) RETURN size($__v0) AS n",
        ),
    ] {
        let compiled = compile_dialect(&in_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) WHERE p.score IN $__v0 RETURN p.name"
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::List(vec![
                LiteralValue::Int64(3),
                LiteralValue::Null
            ]))
        );

        let compiled = compile_dialect(&size_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN size($__v0) AS n"
        );

        let compiled = compile_dialect(&char_builder, &dialect).unwrap();
        assert_eq!(compiled.statement, char_statement);

        let compiled = compile_dialect(&char_literal_builder, &dialect).unwrap();
        assert_eq!(compiled.statement, char_literal_statement);
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("甲".to_string()))
        );

        let compiled = compile_dialect(&replace_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN replace(p.name, $__v0, $__v1) AS s"
        );

        let compiled = compile_dialect(&replace_literal_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN replace($__v0, $__v1, $__v2) AS s"
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("a".to_string()))
        );
        assert_eq!(
            compiled.parameters.get("__v1"),
            Some(&LiteralValue::String(String::new()))
        );
        assert_eq!(
            compiled.parameters.get("__v2"),
            Some(&LiteralValue::String("x".to_string()))
        );

        let compiled = compile_dialect(&fold_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN $__v0 < $__v1 AS c"
        );

        let compiled = compile_dialect(&function_order_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) WHERE toLower(p.name) < $__v0 RETURN p.name"
        );

        let compiled = compile_dialect(&numeric_builder, &dialect).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN $__v0 = $__v1 AS eq"
        );
    }
}

#[test]
fn live_age_constant_folds_apply_in_set_and_create_values() {
    let port = 5455;
    let address: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket address");
    let required = std::env::var("VOYAGER_LIVE_REQUIRED").as_deref() == Ok("1");
    if TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_err() {
        if required {
            panic!("Apache AGE is required but unreachable on 127.0.0.1:{port}");
        }
        println!("[SKIP] Apache AGE is not reachable on 127.0.0.1:{port}");
        return;
    }
    let python = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    if !python.is_file() {
        if required {
            panic!("workspace .venv/bin/python is missing");
        }
        println!("[SKIP] workspace .venv/bin/python is missing");
        return;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let graph = format!("zz_fix680c_rust_{}_{nanos}", std::process::id());

    let mut create_builder = QueryBuilder::new();
    let old = create_builder.literal(LiteralValue::String("a".to_string()));
    let search = create_builder.literal(LiteralValue::String(String::new()));
    let new = create_builder.literal(LiteralValue::String("x".to_string()));
    let folded_replace = create_builder.function("replace", vec![old, search, new]);
    let source = create_builder.literal(LiteralValue::String("甲".to_string()));
    let folded_length = create_builder.function("char_length", vec![source]);
    create_builder
        .create()
        .node_with_prop_exprs(
            Some("q"),
            vec!["LiveThing"],
            vec![("name", folded_replace), ("score", folded_length)],
        )
        .r#return()
        .field("q", "name", None::<String>)
        .field("q", "score", None::<String>);
    let create = compile(&create_builder, Dialect::age(graph.clone()), &age_options()).unwrap();

    let mut set_builder = QueryBuilder::new();
    let emoji = set_builder.literal(LiteralValue::String("😀".to_string()));
    let search = set_builder.literal(LiteralValue::String(String::new()));
    let replacement = set_builder.literal(LiteralValue::String("|".to_string()));
    let folded_name = set_builder.function("replace", vec![emoji, search, replacement]);
    let emoji = set_builder.literal(LiteralValue::String("😀".to_string()));
    let folded_score = set_builder.function("size", vec![emoji]);
    set_builder
        .match_node(Some("q"), vec!["LiveThing"])
        .set_property_expr("q", "name", folded_name)
        .set_property_expr("q", "score", folded_score)
        .r#return()
        .field("q", "name", None::<String>)
        .field("q", "score", None::<String>);
    let set = compile(&set_builder, Dialect::age(graph.clone()), &age_options()).unwrap();

    let payload = serde_json::json!({
        "graph": graph,
        "queries": [
            {
                "name": "create",
                "statement": create.statement,
                "parameters": parameters_json(&create.parameters),
            },
            {
                "name": "set",
                "statement": set.statement,
                "parameters": parameters_json(&set.parameters),
            },
        ],
    });
    let script = r#"
import json
import sys

import psycopg
from voyager_ogm.agtype import decode_agtype
from voyager_ogm.query import CompiledQuery

payload = json.load(sys.stdin)
graph = payload["graph"]
conn = psycopg.connect(
    host="127.0.0.1",
    port=5455,
    user="postgres",
    password="voyagerpass123",
    dbname="voyager_graph",
    autocommit=True,
)
try:
    with conn.cursor() as cur:
        cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
        cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        output = {}
        for item in payload["queries"]:
            query = CompiledQuery(
                statement=item["statement"],
                parameters=item["parameters"],
                dialect="age",
            )
            cur.execute(*query.for_psycopg())
            columns = [description.name for description in cur.description]
            rows = [
                [decode_agtype(value) if isinstance(value, str) else value for value in row]
                for row in cur.fetchall()
            ]
            output[item["name"]] = {"columns": columns, "rows": rows}
    print(json.dumps(output))
finally:
    with conn.cursor() as cur:
        cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
        cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
    conn.close()
"#;

    let mut child = Command::new(&python)
        .arg("-c")
        .arg(script)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start python");
    let mut stdin = child.stdin.take().expect("python stdin");
    stdin
        .write_all(&serde_json::to_vec(&payload).expect("payload json"))
        .expect("write payload");
    drop(stdin);
    let output = child.wait_with_output().expect("wait for python");
    assert!(
        output.status.success(),
        "live AGE SET/CREATE runner failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).expect("runner json");
    assert_eq!(
        result["create"]["columns"],
        serde_json::json!(["name", "score"])
    );
    assert_eq!(result["create"]["rows"], serde_json::json!([["xax", 1]]));
    assert_eq!(
        result["set"]["columns"],
        serde_json::json!(["name", "score"])
    );
    assert_eq!(result["set"]["rows"], serde_json::json!([["|?|?|", 1]]));
}

fn parameters_json(parameters: &HashMap<String, LiteralValue>) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in parameters {
        let json_value = match value {
            LiteralValue::Null => serde_json::Value::Null,
            LiteralValue::Bool(value) => serde_json::Value::Bool(*value),
            LiteralValue::Int64(value) => serde_json::json!(value),
            LiteralValue::Float64(value) => serde_json::json!(value),
            LiteralValue::String(value) => serde_json::json!(value),
            other => panic!("unexpected live test parameter {key}: {other:?}"),
        };
        map.insert(key.clone(), json_value);
    }
    serde_json::Value::Object(map)
}

#[test]
fn start_and_end_node_emit_cypher_functions_not_raw_age_sql() {
    let mut builder = QueryBuilder::new();
    let relationship = builder.ident("r");
    let start = builder.function("startNode", vec![relationship]);
    let relationship = builder.ident("r");
    let end = builder.function("endNode", vec![relationship]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .to(vec!["E"], Some("r"))
        .node(Some("q"), vec!["Person"])
        .r#return()
        .custom_expr(start, Some("start_node"))
        .custom_expr(end, Some("end_node"));

    let (arena, root) = builder.build();
    let mut emitter = AgeEmitter::new("age_graph");
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert!(compiled.statement.contains("startNode(r) AS start_node"));
    assert!(compiled.statement.contains("endNode(r) AS end_node"));
    assert!(!compiled.statement.contains("age_startnode"));
    assert!(!compiled.statement.contains("age_endnode"));
}

#[test]
fn reused_age_emitter_does_not_reference_parameters_from_a_previous_query() {
    let mut builder = QueryBuilder::new();
    let text = builder.literal(LiteralValue::String("甲".to_string()));
    let length = builder.function("char_length", vec![text]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(length, Some("n"));
    let (arena, root) = builder.build();

    let mut emitter = AgeEmitter::new("age_graph");
    let first = emitter.visit_query(&arena, root).unwrap();
    let second = emitter.visit_query(&arena, root).unwrap();

    assert_eq!(first.statement, second.statement);
    assert_eq!(second.parameters.get("__v0"), Some(&LiteralValue::Int64(1)));
}

#[test]
fn replace_with_a_non_string_literal_is_not_folded() {
    let mut builder = QueryBuilder::new();
    let source = builder.literal(LiteralValue::Int64(1));
    let search = builder.literal(LiteralValue::String(String::new()));
    let replacement = builder.literal(LiteralValue::Null);
    let replaced = builder.function("replace", vec![source, search, replacement]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .custom_expr(replaced, Some("s"));

    let compiled = compile_age(&builder).unwrap();
    assert!(
        compiled.statement.contains("replace("),
        "{}",
        compiled.statement
    );
}
