#![cfg(feature = "serde")]
//! First-class wildcard projections: `WITH *` and `RETURN *`.

use voyager_ogm::ast::{AggregationFunc, AstNode, BinaryOp, ProjectionItem};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::optimizer::OptimizationLevel;
use voyager_ogm::spec::export::spec_from_ast;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile as compile_spec};

fn person_query() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder
}

#[test]
fn return_wildcard_compiles_on_every_supported_dialect() {
    let mut builder = person_query();
    builder.return_wildcard();
    for (dialect, expected) in [
        (Dialect::Cypher, "MATCH (p:Person) RETURN *"),
        (Dialect::Cypher25, "MATCH (p:Person) RETURN *"),
        (Dialect::FalkorDb, "MATCH (p:Person) RETURN *"),
        (Dialect::IsoGql, "MATCH (p:Person) RETURN *"),
    ] {
        let compiled = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert_eq!(compiled.statement, expected, "{dialect}");
        assert_eq!(compiled.columns.len(), 1, "{dialect}");
        assert_eq!(compiled.columns[0].name, "p", "{dialect}");
    }

    let age = builder
        .compile(Dialect::age("age_graph"), &CompileOptions::default())
        .expect_err("AGE RETURN * needs an explicit column list");
    assert!(matches!(
        age,
        Error::UnsupportedFeature { ref dialect, .. } if dialect == "age"
    ));

    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let error = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .expect_err("SQL/PGQ needs explicit columns");
        assert!(
            matches!(error, Error::UnsupportedFeature { .. }),
            "{dialect}: {error:?}"
        );
    }
}

#[test]
fn with_wildcard_carries_scope_and_adds_extra_items() {
    let mut builder = person_query();
    builder.with_wildcard();
    builder.select_property("p", "age", Some("age"));
    let age = builder.ident("age");
    let minimum = builder.literal(21);
    let predicate = builder.binary_expr(age, BinaryOp::Gt, minimum);
    builder.where_expr(predicate);
    builder.order_by_asc("p", "name");
    builder.r#return().field("p", "name", Some("name"));

    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
    ] {
        let compiled = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            compiled
                .statement
                .contains("WITH *, p.age AS age WHERE age > "),
            "{dialect}: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("ORDER BY p.name ASC"),
            "{dialect}: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("RETURN p.name AS name"),
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn with_wildcard_where_order_keeps_the_split_rule() {
    let mut builder = person_query();
    builder.with_wildcard();
    builder.where_gt("p", "age", 21);
    builder.order_by_asc("p", "name");
    builder.r#return().field("p", "name", None::<String>);

    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
    ] {
        let compiled = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            compiled
                .statement
                .contains("WITH * WHERE p.age > $__v0 WITH p ORDER BY p.name ASC"),
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn wildcard_rejects_alias_duplicate_and_empty_scope() {
    let mut aliased = person_query();
    let star = aliased.ident("*");
    aliased.select_expr(star, Some("x"));
    let error = aliased.try_build().expect_err("wildcard cannot be aliased");
    assert!(matches!(error, Error::InvalidClause(_)));
    assert!(error.to_string().contains("cannot have an alias"));

    let mut duplicate = person_query();
    duplicate.select_wildcard().select_wildcard();
    let error = duplicate.try_build().expect_err("one wildcard per clause");
    assert!(error.to_string().contains("at most one wildcard"));

    let mut empty = QueryBuilder::new();
    empty.return_wildcard();
    let error = empty.try_build().expect_err("RETURN * needs scope");
    assert!(error.to_string().contains("requires at least one variable"));

    let mut empty_with = QueryBuilder::new();
    empty_with.with_wildcard();
    empty_with.r#return().field("x", "", None::<String>);
    let error = empty_with.try_build().expect_err("WITH * needs scope");
    assert!(error.to_string().contains("requires at least one variable"));
}

#[test]
fn wildcard_is_rejected_in_a_union_branch() {
    let mut left = QueryBuilder::new();
    left.match_node(Some("p"), vec!["Person"]);
    left.return_wildcard();
    let mut right = QueryBuilder::new();
    right.match_node(Some("q"), vec!["Person"]);
    right.return_wildcard();
    left.union(right);
    let error = left
        .try_build()
        .expect_err("UNION branches cannot use RETURN *");
    assert!(matches!(error, Error::InvalidClause(_)));
    assert!(error.to_string().contains("cannot use RETURN *"));
}

#[test]
fn aggressive_optimizer_keeps_otherwise_unused_variables_at_a_wildcard() {
    for with_wildcard in [false, true] {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("_dummy_0"), vec!["Temporary"])
            .to(vec!["CONNECTED_TO"], None::<&str>)
            .node(Some("p"), vec!["Person"]);
        if with_wildcard {
            builder.with_wildcard();
        }
        builder.r#return().select_wildcard();
        if with_wildcard {
            builder.select_property("p", "name", Some("name"));
        }
        let compiled = builder
            .compile(
                Dialect::Cypher,
                &CompileOptions::new().with_optimization_level(OptimizationLevel::Aggressive),
            )
            .expect("wildcard query compiles under aggressive optimization");
        assert!(
            compiled.statement.contains("_dummy_0"),
            "wildcard must keep the in-scope variable, got: {}",
            compiled.statement
        );
    }
}

#[test]
fn legacy_star_spellings_build_the_first_class_wildcard() {
    for (builder, expected) in [
        (
            person_query_with(|builder| {
                builder.return_wildcard();
            }),
            "RETURN *",
        ),
        (
            person_query_with(|builder| {
                builder.r#return().field("*", "", None::<String>);
            }),
            "RETURN *",
        ),
    ] {
        let compiled = builder
            .compile(Dialect::Cypher, &CompileOptions::default())
            .expect("legacy star compiles as the wildcard");
        assert!(
            compiled.statement.contains(expected),
            "{}",
            compiled.statement
        );
    }

    let mut spec_builder = person_query();
    spec_builder.r#return().field("*", "", None::<String>);
    let (arena, root) = spec_builder.try_build().expect("legacy star validates");
    assert!(matches!(
        arena.get(root),
        Ok(AstNode::QueryStatement { .. })
    ));
}

fn person_query_with(f: impl FnOnce(&mut QueryBuilder)) -> QueryBuilder {
    let mut builder = person_query();
    f(&mut builder);
    builder
}

#[test]
fn query_spec_wildcard_round_trips_and_compiles() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{
            "projections": [["wildcard"], ["field", "p", "age", "age"]],
            "where": ["bin", "gt", ["ident", "age"], ["lit", 21]]
        }],
        "projections": [["wildcard"], ["field", "p", "name", "name"]]
    });
    let builder = build_query(&spec).expect("wildcard spec builds");
    let (arena, root) = builder.try_build().expect("wildcard spec validates");
    let exported = spec_from_ast(&arena, root)
        .expect("wildcard export succeeds")
        .to_json_value();
    assert_eq!(
        exported["projections"],
        serde_json::json!([["wildcard"], ["field", "p", "name", "name"]])
    );
    assert_eq!(
        exported["with_clauses"][0]["projections"],
        serde_json::json!([["wildcard"], ["field", "p", "age", "age"]])
    );

    let rebuilt = build_query(&exported).expect("exported wildcard spec builds");
    let (rebuilt_arena, rebuilt_root) = rebuilt.try_build().expect("exported wildcard validates");
    let re_exported = spec_from_ast(&rebuilt_arena, rebuilt_root)
        .expect("re-export succeeds")
        .to_json_value();
    assert_eq!(re_exported, exported);

    for dialect in ["cypher", "cypher_25", "falkordb", "iso_gql"] {
        let from_spec = compile_spec(&exported, dialect, &SpecCompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(from_spec.compiled.statement.contains("WITH *"), "{dialect}");
        assert!(
            from_spec.compiled.statement.contains("RETURN *"),
            "{dialect}"
        );
    }

    let age = compile_spec(&exported, "age", &SpecCompileOptions::default())
        .expect_err("AGE RETURN * is unsupported");
    assert_eq!(age.code(), ErrorCode::UnsupportedFeature);
    for dialect in ["sql_pgq", "duck_pgq"] {
        let error = compile_spec(&exported, dialect, &SpecCompileOptions::default())
            .expect_err("SQL/PGQ wildcards are unsupported");
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect}");
    }
}

#[test]
fn query_spec_wildcard_rejects_extra_items_at_the_item_path() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["wildcard", "extra"]]
    });
    let error = build_query(&spec).expect_err("wildcard shape is exact");
    assert_eq!(error.path(), Some("/projections/0"));
    assert!(error.to_string().contains("exactly"));
}

#[test]
fn query_spec_wildcard_rejects_empty_scope_at_the_item_path() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "with_clauses": [{"projections": [["wildcard"]]}],
        "projections": [["wildcard"]]
    });
    let error = build_query(&spec).expect_err("WITH * needs scope");
    assert_eq!(error.path(), Some("/with_clauses/0/projections/0"));
}

#[test]
fn wildcard_item_has_a_serde_default_for_older_ast_json() {
    let json = serde_json::json!({
        "expression": 0,
        "alias": null,
        "aggregation": null
    });
    let item: ProjectionItem = serde_json::from_value(json).expect("old projection item");
    assert!(!item.is_wildcard);
}

#[test]
fn wildcard_columns_expand_to_the_in_scope_variables() {
    let mut builder = person_query();
    builder.return_wildcard();
    builder.select_property("p", "name", Some("name"));
    let compiled =
        compile(builder, Dialect::Cypher, &CompileOptions::default()).expect("wildcard compiles");
    assert_eq!(compiled.columns.len(), 2, "{:?}", compiled.columns);
    assert_eq!(compiled.columns[0].name, "p");
    assert_eq!(compiled.columns[1].name, "name");

    let mut two = QueryBuilder::new();
    two.match_node(Some("z"), vec!["Person"]);
    two.match_node(Some("a"), vec!["Person"]);
    two.return_wildcard();
    let compiled = compile(two, Dialect::Cypher, &CompileOptions::default())
        .expect("two-variable wildcard compiles");
    assert_eq!(
        compiled
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["a", "z"],
        "RETURN * column metadata follows the engine's sorted expansion"
    );
}

#[test]
fn wildcard_must_be_the_first_projection_item() {
    let mut ret = person_query();
    ret.select_property("p", "name", Some("n"));
    ret.select_wildcard();
    let error = ret.try_build().expect_err("RETURN wildcard must be first");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("first item"), "{message}");
    assert!(message.contains("item 1"), "{message}");
    assert!(message.contains("projections[1]"), "{message}");

    let mut with = person_query();
    with.r#with();
    with.select_property("p", "age", Some("age"));
    with.select_wildcard();
    with.r#return().field("p", "name", None::<String>);
    let error = with.try_build().expect_err("WITH wildcard must be first");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("first item"), "{message}");
    assert!(
        message.contains("with_clauses[0].projections[1]"),
        "{message}"
    );

    let return_spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["field", "p", "name", "n"], ["wildcard"]]
    });
    let error = build_query(&return_spec).expect_err("spec RETURN wildcard must be first");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(error.path(), Some("/projections/1"), "{error}");

    let with_spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{"projections": [["field", "p", "age", "age"], ["wildcard"]]}],
        "projections": [["wildcard"]]
    });
    let error = build_query(&with_spec).expect_err("spec WITH wildcard must be first");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(
        error.path(),
        Some("/with_clauses/0/projections/1"),
        "{error}"
    );
}

#[test]
fn wildcard_rejects_a_duplicate_output_name() {
    let mut aliased = person_query();
    aliased.select_wildcard();
    aliased.select_property("p", "name", Some("p"));
    let error = aliased
        .try_build()
        .expect_err("RETURN *, p.name AS p duplicates p");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("duplicate output column 'p'"), "{message}");
    assert!(message.contains("projections[1]"), "{message}");

    let mut bare = person_query();
    bare.select_wildcard();
    let variable = bare.ident("p");
    bare.select_expr(variable, None::<String>);
    let error = bare
        .try_build()
        .expect_err("RETURN *, p duplicates the carried p");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(error.to_string().contains("duplicate output column 'p'"));

    let mut with = person_query();
    with.r#with();
    with.select_wildcard();
    with.select_property("p", "name", Some("p"));
    with.r#return().field("p", "name", None::<String>);
    let error = with
        .try_build()
        .expect_err("WITH *, p.name AS p duplicates the carried p");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(error.to_string().contains("with_clauses[0].projections[1]"));

    let return_spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["wildcard"], ["field", "p", "name", "p"]]
    });
    let error = build_query(&return_spec).expect_err("spec RETURN duplicate");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(error.path(), Some("/projections/1"), "{error}");

    let bare_return_spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["wildcard"], ["expr", ["ident", "p"], null]]
    });
    let error = build_query(&bare_return_spec).expect_err("spec RETURN *, p duplicate");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(error.path(), Some("/projections/1"), "{error}");

    let with_spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{"projections": [["wildcard"], ["field", "p", "name", "p"]]}],
        "projections": [["wildcard"]]
    });
    let error = build_query(&with_spec).expect_err("spec WITH duplicate");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(
        error.path(),
        Some("/with_clauses/0/projections/1"),
        "{error}"
    );
}

#[test]
fn iso_gql_drops_a_path_kind_shadowed_by_a_wildcard_extra() {
    let mut builder = QueryBuilder::new();
    builder.path_variable("p");
    builder.match_node(Some("a"), vec!["Person"]);
    builder.to(vec!["KNOWS"], Some("r"));
    builder.node(Some("b"), vec!["Person"]);
    builder.r#with();
    builder.select_wildcard();
    let literal = builder.literal("x");
    builder.select_expr(literal, Some("p"));
    builder.r#return();
    let path = builder.ident("p");
    let length = builder.function("length", vec![path]);
    builder.select_expr(length, Some("n"));

    // `build()` skips scope validation, which is what lets this AST reach the
    // emitter with the path variable shadowed; the query itself is still valid
    // input for the emitter check under test.
    let (arena, root) = builder.build();
    let compiled = compile((&arena, root), Dialect::IsoGql, &CompileOptions::default())
        .expect("ISO GQL compiles the shadowed path query");
    assert!(
        compiled.statement.contains("char_length(p)"),
        "{}",
        compiled.statement
    );
    assert!(
        !compiled.statement.contains("path_length"),
        "{}",
        compiled.statement
    );
}

#[test]
fn select_normalizes_the_star_identifier_sentinel() {
    let mut builder = person_query();
    let expression = builder.ident("*");
    builder.select(vec![ProjectionItem::simple(expression)]);
    let compiled = builder
        .compile(Dialect::Cypher, &CompileOptions::default())
        .expect("select normalizes the star sentinel");
    assert_eq!(compiled.statement, "MATCH (p:Person) RETURN *");
    assert_eq!(compiled.columns.len(), 1);
    assert_eq!(compiled.columns[0].name, "p");

    let (arena, root) = builder.try_build().expect("normalized wildcard validates");
    let exported = spec_from_ast(&arena, root)
        .expect("normalized wildcard exports")
        .to_json_value();
    assert_eq!(exported["projections"], serde_json::json!([["wildcard"]]));
}

#[test]
fn wildcard_alias_and_aggregation_are_rejected_when_scope_validation_is_skipped() {
    fn build_panic_message(builder: QueryBuilder) -> String {
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder.build()))
            .expect_err("'build() must reject the invalid wildcard");
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|text| text.to_string()))
            .unwrap_or_default()
    }

    let mut aliased = person_query();
    let star = aliased.ident("*");
    aliased.select_expr(star, Some("x"));
    let message = build_panic_message(aliased);
    assert!(message.contains("cannot have an alias"), "{message}");

    let mut aggregated = person_query();
    let star = aggregated.ident("*");
    aggregated.select(vec![ProjectionItem {
        expression: star,
        alias: None,
        aggregation: Some(AggregationFunc::Count),
        is_wildcard: true,
    }]);
    let message = build_panic_message(aggregated);
    assert!(
        message.contains("cannot have an alias or an aggregation"),
        "{message}"
    );
}

#[test]
fn query_spec_reports_an_aliased_wildcard_at_the_item_pointer() {
    for (spec, expected_path) in [
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["expr", ["ident", "*"], "x"]]
            }),
            "/projections/0",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "with_clauses": [{"projections": [["expr", ["ident", "*"], "x"]]}],
                "projections": [["wildcard"]]
            }),
            "/with_clauses/0/projections/0",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["field", "*", "", "x"]]
            }),
            "/projections/0",
        ),
    ] {
        let error = build_query(&spec).expect_err("aliased wildcard is rejected");
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some(expected_path), "{error}");
        assert!(
            error.to_string().contains("cannot have an alias"),
            "{error}"
        );
    }
}

#[test]
fn review_probe_inputs_keep_their_verdicts() {
    // `p.*` is still unsupported: only the bare `*` projection is a wildcard.
    for (builder, expected) in [
        (
            person_query_with(|builder| {
                builder.r#return().field("p", "*", None::<String>);
            }),
            "Invalid property name",
        ),
        (
            person_query_with(|builder| {
                builder.r#return().field("p", "*", Some("x"));
            }),
            "Invalid property name",
        ),
    ] {
        let error = builder
            .compile(Dialect::Cypher, &CompileOptions::default())
            .expect_err("dotted star is not a wildcard");
        assert!(error.to_string().contains(expected), "{error}");
    }

    // The legacy nested spellings and the anonymous/named-path expansions still
    // produce the same wildcard text and column names.
    for (builder, statement, columns) in [
        (
            person_query_with(|builder| {
                let star = builder.ident("*");
                builder.select_expr(star, None::<String>);
            }),
            "MATCH (p:Person) RETURN *",
            vec!["p"],
        ),
        (
            {
                let mut builder = QueryBuilder::new();
                builder.path_variable("p");
                builder.match_node(None::<String>, vec!["Person"]);
                builder.to(vec!["KNOWS"], Some("r"));
                builder.node(None::<String>, vec!["Person"]);
                builder.return_wildcard();
                builder
            },
            "MATCH p = (:Person)-[r:KNOWS]->(:Person) RETURN *",
            vec!["p", "r"],
        ),
    ] {
        let compiled = builder
            .compile(Dialect::Cypher, &CompileOptions::default())
            .expect("probe query compiles");
        assert_eq!(compiled.statement, statement);
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            columns
        );
    }

    // Top-level `ident`/`prop` tags are not projection tags.
    for projection in [
        serde_json::json!(["ident", "*"]),
        serde_json::json!(["prop", "*", ""]),
    ] {
        let spec = serde_json::json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [projection]
        });
        let error = build_query(&spec).expect_err("top-level star tags stay unknown");
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/projections/0/0"), "{error}");
        assert!(
            error.to_string().contains("Unknown projection tag"),
            "{error}"
        );
    }
}

fn column_names(compiled: &voyager_ogm::visitor::CompiledQuery) -> Vec<&str> {
    compiled
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect()
}

fn two_unaliased_expressions() -> QueryBuilder {
    let mut builder = person_query();
    builder.r#return();
    let age = builder.prop("p", "age");
    let one = builder.literal(1);
    let greater = builder.binary_expr(age, BinaryOp::Gt, one);
    builder.select_expr(greater, None::<String>);
    let age = builder.prop("p", "age");
    let five = builder.literal(5);
    let less = builder.binary_expr(age, BinaryOp::Lt, five);
    builder.select_expr(less, None::<String>);
    builder
}

#[test]
fn non_wildcard_columns_use_the_dialect_default_name_scheme() {
    // Cypher-family dialects resolve the whole list at once, so two unnamed
    // expressions are col_0 and col_1; AGE and SQL/PGQ/DuckPGQ use col and
    // col_1 through their disambiguator, and complex projections get explicit
    // aliases so row keys match the metadata.
    for (dialect, expected) in [
        (Dialect::Cypher, ["col_0", "col_1"]),
        (Dialect::Cypher25, ["col_0", "col_1"]),
        (Dialect::FalkorDb, ["col_0", "col_1"]),
        (Dialect::IsoGql, ["col_0", "col_1"]),
        (Dialect::age("zz_f156c"), ["col", "col_1"]),
        (Dialect::SqlPgq, ["col", "col_1"]),
        (Dialect::DuckPgq, ["col", "col_1"]),
    ] {
        let compiled = compile(
            two_unaliased_expressions(),
            dialect.clone(),
            &CompileOptions::default(),
        )
        .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert_eq!(
            column_names(&compiled),
            expected,
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn wildcard_extras_number_by_absolute_projection_position() {
    let mut builder = person_query();
    builder.return_wildcard();
    let age = builder.prop("p", "age");
    let one = builder.literal(1);
    let age_plus = builder.math_expr(age, BinaryOp::Add, one);
    builder.select_expr(age_plus, None::<String>);
    let name = builder.prop("p", "name");
    let suffix = builder.literal("x");
    let name_plus = builder.binary_expr(name, BinaryOp::Add, suffix);
    builder.select_expr(name_plus, None::<String>);

    for dialect in [Dialect::Cypher, Dialect::IsoGql] {
        let compiled = compile(builder.clone(), dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert_eq!(
            column_names(&compiled),
            ["p", "col_1", "col_2"],
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn wildcard_extras_compare_the_emitted_column_name() {
    // `RETURN *, p.age` emits a dotted identifier, so it is not a duplicate of
    // the carried variable `p`.
    let mut dotted = person_query();
    dotted.select_wildcard();
    let age = dotted.ident("p.age");
    dotted.select_expr(age, None::<String>);
    let compiled = compile(dotted, Dialect::Cypher, &CompileOptions::default())
        .expect("RETURN *, p.age is valid");
    assert_eq!(compiled.statement, "MATCH (p:Person) RETURN *, p.age");
    assert_eq!(column_names(&compiled), ["p", "p.age"]);

    // The emitted name of `field(p, name)` is `p.name`, not the scope alias
    // `name`, so a carried variable literally called `name` does not collide.
    let mut named = QueryBuilder::new();
    named.match_node(Some("p"), vec!["Person"]);
    named.match_node(Some("name"), vec!["Person"]);
    named.select_wildcard();
    named.select_property("p", "name", None::<String>);
    let compiled = compile(named, Dialect::Cypher, &CompileOptions::default())
        .expect("RETURN *, p.name is valid with a `name` variable in scope");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) MATCH (name:Person) RETURN *, p.name"
    );
    assert_eq!(column_names(&compiled), ["name", "p", "p.name"]);

    // Two extras that emit the same dotted name still collide.
    let mut duplicate = person_query();
    duplicate.select_wildcard();
    let first = duplicate.ident("p.age");
    duplicate.select_expr(first, None::<String>);
    let second = duplicate.ident("p.age");
    duplicate.select_expr(second, None::<String>);
    let error = compile(duplicate, Dialect::Cypher, &CompileOptions::default())
        .expect_err("two identical dotted extras emit the same column");
    let message = error.to_string();
    assert!(
        message.contains("duplicate output column 'p.age'"),
        "{message}"
    );
    assert!(message.contains("projections[2]"), "{message}");

    // The real duplicates stay rejected.
    let mut aliased = person_query();
    aliased.select_wildcard();
    aliased.select_property("p", "name", Some("p"));
    let error = compile(aliased, Dialect::Cypher, &CompileOptions::default())
        .expect_err("RETURN *, p.name AS p duplicates p");
    assert!(
        error.to_string().contains("duplicate output column 'p'"),
        "{error}"
    );

    let mut bare = person_query();
    bare.select_wildcard();
    let variable = bare.ident("p");
    bare.select_expr(variable, None::<String>);
    let error = compile(bare, Dialect::Cypher, &CompileOptions::default())
        .expect_err("RETURN *, p duplicates p");
    assert!(
        error.to_string().contains("duplicate output column 'p'"),
        "{error}"
    );
}

#[test]
fn query_spec_compares_the_emitted_column_name_at_the_item_pointer() {
    let dotted = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["wildcard"], ["expr", ["ident", "p.age"], null]]
    });
    let compiled = compile_spec(&dotted, "cypher", &SpecCompileOptions::default())
        .expect("spec RETURN *, p.age compiles");
    assert_eq!(
        compiled.compiled.statement,
        "MATCH (p:Person) RETURN *, p.age"
    );
    assert_eq!(column_names(&compiled.compiled), ["p", "p.age"]);

    let named = serde_json::json!({
        "spec_version": 1,
        "matches": [
            {"paths": [[["node", "p", ["Person"]]]]},
            {"paths": [[["node", "name", ["Person"]]]]}
        ],
        "projections": [["wildcard"], ["field", "p", "name", null]]
    });
    let compiled = compile_spec(&named, "cypher", &SpecCompileOptions::default())
        .expect("spec RETURN *, p.name compiles with a `name` variable in scope");
    assert_eq!(
        compiled.compiled.statement,
        "MATCH (p:Person) MATCH (name:Person) RETURN *, p.name"
    );
    assert_eq!(column_names(&compiled.compiled), ["name", "p", "p.name"]);

    let duplicate = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["wildcard"],
            ["expr", ["ident", "p.age"], null],
            ["expr", ["ident", "p.age"], null]
        ]
    });
    let error = build_query(&duplicate).expect_err("the second dotted extra duplicates");
    assert_eq!(error.code(), ErrorCode::InvalidSpec);
    assert_eq!(error.path(), Some("/projections/2"), "{error}");
    assert!(
        error
            .to_string()
            .contains("duplicate output column 'p.age'"),
        "{error}"
    );
}
