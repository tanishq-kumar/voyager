use voyager_ogm::ast::{LiteralValue, MapProjectionElement, NodeHandle};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::{AgeEmitter, CypherEmitter, IsoGqlEmitter, SqlPgqEmitter};
use voyager_ogm::visitor::AstVisitor;

#[test]
fn map_literal_and_projection_emit_per_dialect() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let name = builder.prop("p", "name");
    let age = builder.prop("p", "age");
    let one = builder.literal(LiteralValue::Int64(1));
    let literal = builder.map_literal(vec![
        ("name".to_string(), name),
        ("odd_key".to_string(), age),
        ("one".to_string(), one),
    ]);
    let target = builder.ident("p");
    let projection_name = builder.prop("p", "name");
    let projection = builder.map_projection(
        target,
        vec![
            MapProjectionElement::Property("name".to_string()),
            MapProjectionElement::Entry {
                key: "alias".to_string(),
                expression: projection_name,
            },
        ],
    );
    builder
        .r#return()
        .custom_expr(literal, Some("m"))
        .custom_expr(projection, Some("bad"));
    let (arena, root) = builder.build();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled
            .statement
            .contains("RETURN {name: p.name, odd_key: p.age, one: $__v0} AS m")
    );
    assert!(
        compiled
            .statement
            .contains("p {.name, alias: p.name} AS bad")
    );

    let mut gql = IsoGqlEmitter::new();
    let error = gql
        .visit_query(&arena, root)
        .expect_err("ISO GQL has no map projection");
    assert!(error.to_string().contains("Map projections"));

    let mut age = AgeEmitter::new("age_graph");
    let compiled = age.visit_query(&arena, root).unwrap();
    assert!(
        compiled
            .statement
            .contains("p {.name, alias: p.name} AS bad")
    );

    let mut pgq = SqlPgqEmitter::new("g");
    let compiled = pgq.visit_query(&arena, root).unwrap();
    assert!(compiled.statement.contains(
        "jsonb_build_object('name', \"p\".\"name\", 'odd_key', \"p\".\"age\", 'one', CAST($__v0 AS BIGINT)) AS \"m\""
    ));
    assert!(compiled.statement.contains(
        "jsonb_build_object('name', \"p\".\"name\", 'alias', \"p\".\"name\") AS \"bad\""
    ));
}

#[test]
fn map_validation_rejects_duplicate_and_empty_keys() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let name = builder.prop("p", "name");
    let duplicate = builder.map_literal(vec![("a".to_string(), name), ("a".to_string(), name)]);
    builder.r#return().custom_expr(duplicate, Some("m"));
    let error = builder.try_build().expect_err("duplicate keys are refused");
    assert!(error.to_string().contains("duplicate key \"a\""));

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let null = builder.literal(LiteralValue::Null);
    let empty = builder.map_literal(vec![(String::new(), null)]);
    builder.r#return().custom_expr(empty, Some("m"));
    let error = builder.try_build().expect_err("empty keys are refused");
    assert!(error.to_string().contains("Invalid map key"));

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let target = builder.ident("p");
    let projection = builder.map_projection(target, Vec::new());
    builder.r#return().custom_expr(projection, Some("m"));
    let error = builder
        .try_build()
        .expect_err("an empty map projection is refused");
    assert!(error.to_string().contains("at least one selector"));
}

#[test]
fn map_keys_use_the_property_identifier_rule() {
    for key in [
        "odd key",
        "$$) ; SELECT 1; --",
        "a`b",
        "a'b",
        "a\"b",
        "back\\slash",
        "50%",
        "line\nbreak",
        "tab\tkey",
        "esc\u{1b}[31m",
    ] {
        let mut builder = QueryBuilder::new();
        builder.r#match().node(Some("p"), vec!["Person"]);
        let null = builder.literal(LiteralValue::Null);
        let map = builder.map_literal(vec![(key.to_string(), null)]);
        builder.r#return().custom_expr(map, Some("m"));
        let error = builder
            .try_build()
            .expect_err("a key outside the identifier rule is refused");
        assert!(
            error.to_string().contains("Invalid map key"),
            "key {key:?}: {error}"
        );
    }
}

#[test]
fn map_projection_target_must_be_a_variable() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let target = builder.prop("p", "name");
    let projection = builder.map_projection(
        target,
        vec![MapProjectionElement::Property("x".to_string())],
    );
    builder.r#return().custom_expr(projection, Some("m"));
    let error = builder
        .try_build()
        .expect_err("a property target is refused");
    assert!(error.to_string().contains("Invalid map projection target"));
}

#[test]
#[should_panic(expected = "duplicate key")]
fn fragment_build_rejects_duplicate_map_keys() {
    let mut builder = QueryBuilder::new();
    let null = builder.literal(LiteralValue::Null);
    builder.map_literal(vec![("a".to_string(), null), ("a".to_string(), null)]);
    // `build()` is the unchecked-scope fragment entry point; it must still run
    // the shared map-structure checks.
    let _ = builder.build();
}

#[test]
fn sql_pgq_map_with_aggregate_groups_plain_entries() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let name = builder.prop("p", "name");
    let age = builder.prop("p", "age");
    let sum = builder.function("sum", vec![age]);
    let map = builder.map_literal(vec![("name".to_string(), name), ("total".to_string(), sum)]);
    builder.r#return().custom_expr(map, Some("m"));
    let (arena, root) = builder.build();
    let mut pgq = SqlPgqEmitter::new("g");
    let compiled = pgq.visit_query(&arena, root).unwrap();
    assert!(compiled.statement.starts_with(
        "SELECT jsonb_build_object('name', \"name\", 'total', COALESCE(SUM(\"total\"), 0)) AS \"m\""
    ));
    assert!(compiled.statement.ends_with("GROUP BY \"name\""));
}

#[test]
fn cypher_rejects_an_implicit_grouping_key_in_a_map() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let name = builder.prop("p", "name");
    let age = builder.prop("p", "age");
    let sum = builder.function("sum", vec![age]);
    let map = builder.map_literal(vec![("name".to_string(), name), ("total".to_string(), sum)]);
    builder.r#return().custom_expr(map, Some("m"));
    let (arena, root) = builder.build();
    for mut emitter in [CypherEmitter::new(), CypherEmitter::new().for_cypher_25()] {
        let error = emitter
            .visit_query(&arena, root)
            .expect_err("an implicit grouping key is refused");
        assert!(error.to_string().contains("implicit grouping key"));
    }
    let mut age = AgeEmitter::new("age_graph");
    let error = age
        .visit_query(&arena, root)
        .expect_err("an implicit grouping key is refused");
    assert!(error.to_string().contains("implicit grouping key"));
}

/// Builds `MATCH (p:Person) RETURN $literal AS m` for a pre-built literal.
fn query_with_literal(value: LiteralValue) -> (voyager_ogm::ast::QueryAstArena, NodeHandle) {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let literal = builder.literal(value);
    builder.r#return().custom_expr(literal, Some("m"));
    builder.build()
}

fn non_finite_map_cases() -> Vec<(&'static str, LiteralValue)> {
    vec![
        (
            "nan",
            LiteralValue::Map(vec![("key".to_string(), LiteralValue::Float64(f64::NAN))]),
        ),
        (
            "infinity",
            LiteralValue::Map(vec![(
                "key".to_string(),
                LiteralValue::Float64(f64::INFINITY),
            )]),
        ),
        (
            "nested",
            LiteralValue::Map(vec![(
                "outer".to_string(),
                LiteralValue::Map(vec![(
                    "inner".to_string(),
                    LiteralValue::Float64(f64::INFINITY),
                )]),
            )]),
        ),
        (
            "list_of_maps",
            LiteralValue::List(vec![LiteralValue::Map(vec![(
                "item".to_string(),
                LiteralValue::Float64(f64::NAN),
            )])]),
        ),
    ]
}

#[test]
fn empty_map_renders_as_an_empty_record_on_iso_gql() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let map = builder.map_literal(vec![]);
    builder.r#return().custom_expr(map, Some("m"));
    let (arena, root) = builder.build();
    let mut gql = IsoGqlEmitter::new();
    let compiled = gql.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.ends_with("RETURN RECORD {} AS m"),
        "{}",
        compiled.statement
    );
}

#[test]
fn inline_non_finite_map_keys_keep_existing_text() {
    for (name, value) in non_finite_map_cases() {
        let (arena, root) = query_with_literal(value);

        let mut cypher = CypherEmitter::new();
        let compiled = cypher
            .visit_query(&arena, root)
            .unwrap_or_else(|error| panic!("{name}: cypher refused a valid key: {error}"));
        assert!(
            compiled.statement.contains('`'),
            "{name}: {}",
            compiled.statement
        );

        let mut age = AgeEmitter::new("age_graph");
        let compiled = age
            .visit_query(&arena, root)
            .unwrap_or_else(|error| panic!("{name}: age refused a valid key: {error}"));
        assert!(
            compiled.statement.contains('`'),
            "{name}: {}",
            compiled.statement
        );
    }
}

#[test]
fn inline_non_finite_map_keys_are_validated_at_every_depth() {
    for key in ["$$) ; SELECT 1; --", "odd key", "a`b"] {
        for (name, value) in [
            (
                "nan",
                LiteralValue::Map(vec![(key.to_string(), LiteralValue::Float64(f64::NAN))]),
            ),
            (
                "nested",
                LiteralValue::Map(vec![(
                    "outer".to_string(),
                    LiteralValue::Map(vec![(
                        key.to_string(),
                        LiteralValue::Float64(f64::INFINITY),
                    )]),
                )]),
            ),
            (
                "list_of_maps",
                LiteralValue::List(vec![LiteralValue::Map(vec![(
                    key.to_string(),
                    LiteralValue::Float64(f64::NAN),
                )])]),
            ),
        ] {
            let (arena, root) = query_with_literal(value);

            let mut cypher = CypherEmitter::new();
            let error = cypher
                .visit_query(&arena, root)
                .expect_err("cypher must refuse the key");
            assert!(
                error.to_string().contains("Invalid map key"),
                "cypher {name} {key:?}: {error}"
            );

            let mut age = AgeEmitter::new("age_graph");
            let error = age
                .visit_query(&arena, root)
                .expect_err("age must refuse the key");
            assert!(
                error.to_string().contains("Invalid map key"),
                "age {name} {key:?}: {error}"
            );
        }
    }
}

#[test]
fn inline_non_finite_map_is_parameterised_on_sql_and_gql() {
    for (name, value) in non_finite_map_cases() {
        let (arena, root) = query_with_literal(value);

        let mut gql = IsoGqlEmitter::new();
        let compiled = gql.visit_query(&arena, root).unwrap();
        assert!(
            !compiled.statement.contains('`'),
            "ISO GQL must not inline map keys: {}",
            compiled.statement
        );
        assert!(
            compiled
                .parameters
                .values()
                .any(|value| matches!(value, LiteralValue::Map(_) | LiteralValue::List(_))),
            "{name}: ISO GQL must bind the collection as a parameter"
        );

        let mut pgq = SqlPgqEmitter::new("g");
        let compiled = pgq.visit_query(&arena, root).unwrap();
        assert!(
            !compiled.statement.contains('`'),
            "SQL/PGQ must not inline map keys: {}",
            compiled.statement
        );
        assert!(
            compiled
                .parameters
                .values()
                .any(|value| matches!(value, LiteralValue::Map(_) | LiteralValue::List(_))),
            "{name}: SQL/PGQ must bind the collection as a parameter"
        );
    }
}

#[test]
fn sql_pgq_and_duckpgq_bind_map_collections_as_json_text() {
    let collection_cases: Vec<(&str, LiteralValue, &str)> = vec![
        ("empty_list", LiteralValue::List(vec![]), "[]"),
        (
            "ints",
            LiteralValue::List(vec![LiteralValue::Int64(1), LiteralValue::Int64(2)]),
            "[1,2]",
        ),
        (
            "mixed",
            LiteralValue::List(vec![
                LiteralValue::Int64(1),
                LiteralValue::String("a".to_string()),
            ]),
            "[1,\"a\"]",
        ),
        (
            "nulls",
            LiteralValue::List(vec![
                LiteralValue::String("a".to_string()),
                LiteralValue::Null,
            ]),
            "[\"a\",null]",
        ),
        ("empty_map", LiteralValue::Map(vec![]), "{}"),
        (
            "one_map",
            LiteralValue::Map(vec![("x".to_string(), LiteralValue::Int64(1))]),
            "{\"x\":1}",
        ),
        (
            "nested",
            LiteralValue::Map(vec![(
                "x".to_string(),
                LiteralValue::List(vec![
                    LiteralValue::Int64(1),
                    LiteralValue::Map(vec![("y".to_string(), LiteralValue::Int64(2))]),
                ]),
            )]),
            "{\"x\":[1,{\"y\":2}]}",
        ),
    ];

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let mut entries = Vec::new();
    for (key, value, _) in &collection_cases {
        let literal = builder.literal(value.clone());
        entries.push((key.to_string(), literal));
    }
    let map = builder.map_literal(entries);
    builder.r#return().custom_expr(map, Some("m"));
    let (arena, root) = builder.build();

    for (mut emitter, json_type) in [
        (SqlPgqEmitter::new("g"), "JSONB"),
        (SqlPgqEmitter::new("g").for_duckpgq(), "JSON"),
    ] {
        let compiled = emitter.visit_query(&arena, root).unwrap();
        for (index, (key, _, json_text)) in collection_cases.iter().enumerate() {
            let parameter = format!("__v{index}");
            assert!(
                compiled
                    .statement
                    .contains(&format!("'{key}', CAST(${parameter} AS {json_type})")),
                "{json_type} {key}: {}",
                compiled.statement
            );
            assert_eq!(
                compiled.parameters.get(&parameter),
                Some(&LiteralValue::String((*json_text).to_string())),
                "{json_type} {key}"
            );
        }
    }
}

fn aggregate_map_branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec![label]);
    let name = builder.prop("p", "name");
    let age = builder.prop("p", "age");
    let total = builder.function("sum", vec![age]);
    let map = builder.map_literal(vec![
        ("name".to_string(), name),
        ("total".to_string(), total),
    ]);
    builder.r#return().custom_expr(map, None::<String>);
    builder
}

#[test]
fn union_of_aggregate_maps_refuses_only_the_cypher_family() {
    let mut union = aggregate_map_branch("Person");
    union.union(aggregate_map_branch("Employee"));
    let (arena, root) = union.build();
    for (mut emitter, dialect) in [
        (SqlPgqEmitter::new("g"), "sql_pgq"),
        (SqlPgqEmitter::new("g").for_duckpgq(), "duck_pgq"),
    ] {
        emitter
            .visit_query(&arena, root)
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
    }
    fn assert_refused<V: AstVisitor>(
        mut emitter: V,
        dialect: &str,
        arena: &voyager_ogm::ast::QueryAstArena,
        root: NodeHandle,
    ) {
        let error = emitter
            .visit_query(arena, root)
            .expect_err("the cypher family refuses an implicit grouping key");
        assert!(
            error.to_string().contains("implicit grouping key"),
            "{dialect}: {error}"
        );
        assert!(
            error.to_string().contains(&format!("'{dialect}'")),
            "{dialect}: {error}"
        );
    }

    assert_refused(CypherEmitter::new(), "cypher", &arena, root);
    assert_refused(
        CypherEmitter::new().for_cypher_25(),
        "cypher_25",
        &arena,
        root,
    );
    assert_refused(
        CypherEmitter::new().with_dialect_name("falkordb"),
        "falkordb",
        &arena,
        root,
    );
    assert_refused(AgeEmitter::new("age_graph"), "age", &arena, root);
    assert_refused(IsoGqlEmitter::new(), "iso_gql", &arena, root);
}

#[test]
fn list_comprehension_variable_is_not_a_grouping_key() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let one = builder.literal(LiteralValue::Int64(1));
    let two = builder.literal(LiteralValue::Int64(2));
    let source = builder.list_literal(vec![one, two]);
    let item = builder.ident("x");
    let comprehension = builder.list_comprehension("x", source, None, Some(item));
    let map = builder.map_literal(vec![
        ("c".to_string(), count),
        ("xs".to_string(), comprehension),
    ]);
    builder.r#return().custom_expr(map, Some("m"));
    let (arena, root) = builder.build();
    for mut emitter in [CypherEmitter::new(), CypherEmitter::new().for_cypher_25()] {
        let compiled = emitter
            .visit_query(&arena, root)
            .expect("the comprehension variable is locally bound");
        assert!(
            compiled
                .statement
                .contains("{c: count(p), xs: [x IN [$__v0, $__v1] | x]}"),
            "{}",
            compiled.statement
        );
    }
}
