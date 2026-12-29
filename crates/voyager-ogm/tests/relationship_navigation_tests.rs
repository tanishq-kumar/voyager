#![cfg(feature = "serde")]
//! Tests for declarative relationship navigation builders and schema metadata.

use voyager_ogm::ast::{BinaryOp, Direction, LiteralValue};
use voyager_ogm::builder::{
    QueryBuilder, RelationshipBatchSpec, RelationshipConnectSpec, RelationshipDisconnectSpec,
    RelationshipEndpoint, RelationshipNavigationSpec, SelectInLoadSpec,
};
use voyager_ogm::compile::{CompileOptions, Dialect, compile as compile_query};
use voyager_ogm::emitters::CypherEmitter;
use voyager_ogm::error::Error;
use voyager_ogm::schema::{
    FieldDescriptor, FieldType, NodeSchema, RelationshipDeclaration, SchemaRegistry,
};
use voyager_ogm::spec::export::{SpecExportError, spec_from_ast};
use voyager_ogm::spec::{SpecCompileOptions, compile as compile_spec};
use voyager_ogm::visitor::AstVisitor;

fn compile(builder: &mut QueryBuilder) -> (String, usize) {
    let (arena, root) = builder.clone().build();
    let mut emitter = CypherEmitter::new();
    let result = emitter.visit_query(&arena, root).unwrap();
    (result.statement, result.parameters.len())
}

fn endpoint(variable: &str, key_value: impl Into<LiteralValue>) -> RelationshipEndpoint {
    RelationshipEndpoint::new(variable, vec!["Person"], "id", key_value)
}

fn target(variable: &str) -> RelationshipEndpoint {
    RelationshipEndpoint::new(variable, vec!["Person"], "id", LiteralValue::Null)
}

#[test]
fn navigation_matches_source_by_key_and_traverses_outgoing() {
    let mut builder = QueryBuilder::new();
    builder.navigate_relationship(&RelationshipNavigationSpec::new(
        endpoint("src", "alice"),
        target("dst"),
        "KNOWS",
        Direction::Outgoing,
    ));
    builder.r#return();
    let dst = builder.ident("dst");
    builder.select_expr(dst, None::<String>);

    let (statement, params) = compile(&mut builder);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0})-[:KNOWS]->(dst:Person) RETURN dst"
    );
    assert_eq!(params, 1);
}

#[test]
fn navigation_traverses_incoming_and_applies_a_filter() {
    let mut builder = QueryBuilder::new();
    builder.navigate_relationship(
        &RelationshipNavigationSpec::new(
            endpoint("src", "alice"),
            target("dst"),
            "FOLLOWS",
            Direction::Incoming,
        )
        .with_rel_variable(Some("rel".to_string())),
    );
    builder.where_gte("dst", "age", 18i64);
    builder.r#return();
    let dst = builder.ident("dst");
    builder.select_expr(dst, None::<String>);

    let (statement, params) = compile(&mut builder);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0})<-[rel:FOLLOWS]-(dst:Person) WHERE dst.age >= $__v1 RETURN dst"
    );
    assert_eq!(params, 2);
}

#[test]
fn complete_navigation_query_applies_optional_filters_and_returns_target() {
    let spec = RelationshipNavigationSpec::new(
        endpoint("src", "alice"),
        target("dst"),
        "KNOWS",
        Direction::Outgoing,
    );

    let mut unfiltered = QueryBuilder::new();
    unfiltered.build_navigation_query(&spec, &[]);
    let (statement, _) = compile(&mut unfiltered);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0})-[:KNOWS]->(dst:Person) RETURN dst"
    );

    let mut filtered = QueryBuilder::new();
    filtered.build_navigation_query(
        &spec,
        &[("age".to_string(), BinaryOp::Gte, LiteralValue::Int64(18))],
    );
    let (statement, params) = compile(&mut filtered);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0})-[:KNOWS]->(dst:Person) WHERE dst.age >= $__v1 RETURN dst"
    );
    assert_eq!(params, 2);
}

#[test]
fn connect_matches_both_nodes_and_creates_the_edge_with_properties() {
    let mut builder = QueryBuilder::new();
    builder
        .connect_relationship(
            &RelationshipConnectSpec::new(
                endpoint("src", "alice"),
                endpoint("dst", "bob"),
                "KNOWS",
                Direction::Outgoing,
            )
            .with_properties(vec![("since".to_string(), LiteralValue::Int64(2026))]),
        )
        .unwrap();

    let (statement, params) = compile(&mut builder);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0}) MATCH (dst:Person {id: $__v1}) CREATE (src)-[:KNOWS {since: $__v2}]->(dst)"
    );
    assert_eq!(params, 3);
}

#[test]
fn connect_incoming_creates_the_edge_from_target_to_source() {
    let mut builder = QueryBuilder::new();
    builder
        .connect_relationship(&RelationshipConnectSpec::new(
            endpoint("src", "alice"),
            endpoint("dst", "bob"),
            "FOLLOWS",
            Direction::Incoming,
        ))
        .unwrap();

    let (statement, _) = compile(&mut builder);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0}) MATCH (dst:Person {id: $__v1}) CREATE (src)<-[:FOLLOWS]-(dst)"
    );
}

#[test]
fn disconnect_deletes_the_matched_edge() {
    let mut builder = QueryBuilder::new();
    builder
        .disconnect_relationship(&RelationshipDisconnectSpec::new(
            endpoint("src", "alice"),
            endpoint("dst", "bob"),
            "KNOWS",
            Direction::Outgoing,
            "rel",
        ))
        .unwrap();

    let (statement, params) = compile(&mut builder);
    assert_eq!(
        statement,
        "MATCH (src:Person {id: $__v0})-[rel:KNOWS]->(dst:Person {id: $__v1}) DELETE rel"
    );
    assert_eq!(params, 2);
}

#[test]
fn batched_connect_and_disconnect_unwind_target_keys() {
    let mut connect = QueryBuilder::new();
    connect
        .relationship_batch(
            &RelationshipBatchSpec::new_connect(
                endpoint("src", "alice"),
                target("dst"),
                "KNOWS",
                Direction::Outgoing,
            )
            .with_properties(vec![("since".to_string(), LiteralValue::Int64(2026))])
            .with_batch_param("targets")
            .with_row_alias("target_key"),
        )
        .unwrap();
    let (statement, _) = compile(&mut connect);
    assert_eq!(
        statement,
        "UNWIND $targets AS target_key MATCH (src:Person {id: $__v0}) MATCH (dst:Person {id: target_key}) CREATE (src)-[:KNOWS {since: $__v1}]->(dst)"
    );

    let mut disconnect = QueryBuilder::new();
    disconnect
        .relationship_batch(
            &RelationshipBatchSpec::new_disconnect(
                endpoint("src", "alice"),
                target("dst"),
                "FOLLOWS",
                Direction::Incoming,
                "rel",
            )
            .with_batch_param("targets")
            .with_row_alias("target_key"),
        )
        .unwrap();
    let (statement, _) = compile(&mut disconnect);
    assert_eq!(
        statement,
        "UNWIND $targets AS target_key MATCH (src:Person {id: $__v0})<-[rel:FOLLOWS]-(dst:Person {id: target_key}) DELETE rel"
    );
}

#[test]
fn node_schema_stores_relationship_declarations_through_snapshot_restore() {
    let node = NodeSchema::new("Person", vec!["Person".to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
        .with_relationship_declaration(
            RelationshipDeclaration::new("friends", "KNOWS", Direction::Outgoing, "Person")
                .with_relationship_model("Knows"),
        )
        .with_relationship_declaration(RelationshipDeclaration::new(
            "followers",
            "FOLLOWS",
            Direction::Incoming,
            "Person",
        ));

    assert_eq!(
        node.relationship_declaration("friends")
            .unwrap()
            .relationship_model
            .as_deref(),
        Some("Knows")
    );

    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id("social.Person", node)
        .unwrap();
    let json = registry.to_json().unwrap();
    assert!(json.contains("relationship_declarations"));
    assert!(json.contains("friends"));

    let restored = SchemaRegistry::new();
    restored.from_json(&json).unwrap();
    let entry = restored.get_node("Person").unwrap();
    assert_eq!(entry.relationship_declarations.len(), 2);
    assert_eq!(
        entry.relationship_declarations[0].direction,
        Direction::Outgoing
    );
    assert_eq!(
        entry.relationship_declarations[1].direction,
        Direction::Incoming
    );
}

#[test]
fn relationship_declarations_attach_to_a_registered_node_by_identity() {
    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id(
            "social.Person",
            NodeSchema::new("Person", vec!["Person".to_string()])
                .with_field(FieldDescriptor::new("id", FieldType::String).primary_key()),
        )
        .unwrap();
    assert!(
        registry
            .get_node("social.Person")
            .unwrap()
            .relationship_declarations
            .is_empty()
    );

    registry
        .add_relationship_declarations(
            "social.Person",
            vec![RelationshipDeclaration::new(
                "friends",
                "KNOWS",
                Direction::Outgoing,
                "Person",
            )],
        )
        .unwrap();

    let node = registry.get_node("social.Person").unwrap();
    assert_eq!(node.name, "Person");
    assert_eq!(node.relationship_declarations.len(), 1);
    assert_eq!(node.relationship_declarations[0].name, "friends");
    assert_eq!(registry.node_schemas().len(), 1);

    let missing = registry.add_relationship_declarations("Unknown", Vec::new());
    assert!(missing.is_err());
}

#[test]
fn snapshots_without_relationship_declarations_still_restore() {
    let json = r#"{
        "nodes": {
            "Person": {
                "name": "Person",
                "labels": ["Person"],
                "fields": {},
                "primary_key": null,
                "fulltext_indexes": []
            }
        },
        "relationships": {}
    }"#;
    let registry = SchemaRegistry::new();
    registry.from_json(json).unwrap();
    assert!(
        registry
            .get_node("Person")
            .unwrap()
            .relationship_declarations
            .is_empty()
    );
}

fn base_selectin_spec(direction: Direction) -> SelectInLoadSpec {
    SelectInLoadSpec::new(
        "src",
        vec!["Person".to_string()],
        "id",
        "KNOWS",
        direction,
        "dst",
        vec!["Person".to_string()],
    )
    .with_source_key_alias("__voyager_src_key")
    .with_keys_param("keys")
    .with_rel_variable("rel")
    .with_target_columns(vec![
        ("id".to_string(), "id".to_string()),
        ("name".to_string(), "name".to_string()),
        ("age".to_string(), "age".to_string()),
    ])
    .with_edge_columns(vec![(
        "since".to_string(),
        "__voyager_rel_since".to_string(),
    )])
    .with_target_element_id_alias(Some("__voyager_dst_eid".to_string()))
    .with_target_labels_alias(Some("__voyager_dst_labels".to_string()))
    .with_edge_element_id_alias(Some("__voyager_rel_eid".to_string()))
}

fn graph_options_for(dialect: &Dialect) -> CompileOptions {
    let graph_name = if matches!(dialect, Dialect::Age { .. }) {
        "age_graph"
    } else {
        "g"
    };
    CompileOptions::default().with_graph_name(graph_name)
}

fn compile_selectin(spec: &SelectInLoadSpec, dialect: Dialect) -> voyager_ogm::CompiledQuery {
    let mut builder = QueryBuilder::new();
    builder.selectin_relationship(spec).unwrap();
    let opts = graph_options_for(&dialect);
    compile_query(&builder, dialect, &opts).unwrap()
}

#[test]
fn selectin_relationship_compiles_all_dialects_and_directions_with_c8_metadata() {
    let all_dialects = [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::SqlPgq,
        Dialect::DuckPgq,
        Dialect::IsoGql,
    ];

    for direction in [
        Direction::Outgoing,
        Direction::Incoming,
        Direction::Undirected,
    ] {
        let spec = base_selectin_spec(direction);
        let mut builder = QueryBuilder::new();
        builder.selectin_relationship(&spec).unwrap();

        let cypher_edge = match direction {
            Direction::Outgoing => "-[rel:KNOWS]->",
            Direction::Incoming => "<-[rel:KNOWS]-",
            Direction::Undirected => "-[rel:KNOWS]-",
        };
        let pgq_edge = match direction {
            Direction::Outgoing => r#"-["rel" IS "KNOWS"]->"#,
            Direction::Incoming => r#"<-["rel" IS "KNOWS"]-"#,
            Direction::Undirected => r#"-["rel" IS "KNOWS"]-"#,
        };

        for dialect in &all_dialects {
            let opts = graph_options_for(dialect);
            let compiled = compile_query(&builder, dialect.clone(), &opts).unwrap();
            assert!(
                compiled.parameters.is_empty(),
                "expected no literal params for {dialect:?}, got {:?}",
                compiled.parameters
            );

            let col_names: Vec<&str> = compiled.columns.iter().map(|c| c.name.as_str()).collect();
            match dialect {
                Dialect::Cypher | Dialect::Cypher25 => {
                    assert_eq!(
                        compiled.statement,
                        format!(
                            "MATCH (src:Person){cypher_edge}(dst:Person) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, dst.age AS age, rel.since AS __voyager_rel_since, elementId(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, elementId(rel) AS __voyager_rel_eid"
                        )
                    );
                    assert_eq!(
                        col_names,
                        vec![
                            "__voyager_src_key",
                            "id",
                            "name",
                            "age",
                            "__voyager_rel_since",
                            "__voyager_dst_eid",
                            "__voyager_dst_labels",
                            "__voyager_rel_eid",
                        ]
                    );
                }
                Dialect::FalkorDb => {
                    assert_eq!(
                        compiled.statement,
                        format!(
                            "MATCH (src:Person){cypher_edge}(dst:Person) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, dst.age AS age, rel.since AS __voyager_rel_since, id(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, id(rel) AS __voyager_rel_eid"
                        )
                    );
                    assert_eq!(col_names.len(), 8);
                }
                Dialect::Age { .. } => {
                    assert_eq!(
                        compiled.statement,
                        format!(
                            "SELECT * FROM cypher('age_graph', $$ MATCH (src:Person){cypher_edge}(dst:Person) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, dst.age AS age, rel.since AS __voyager_rel_since, id(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, id(rel) AS __voyager_rel_eid $$, %s) AS (\"__voyager_src_key\" agtype, \"id\" agtype, \"name\" agtype, \"age\" agtype, \"__voyager_rel_since\" agtype, \"__voyager_dst_eid\" agtype, \"__voyager_dst_labels\" agtype, \"__voyager_rel_eid\" agtype)"
                        )
                    );
                    assert_eq!(col_names.len(), 8);
                }
                Dialect::SqlPgq | Dialect::DuckPgq => {
                    let membership = if matches!(dialect, Dialect::DuckPgq) {
                        "CASE WHEN ($keys) IS NULL THEN NULL ELSE \"src\".\"id\" = ANY($keys) END"
                    } else {
                        "\"src\".\"id\" = ANY($keys)"
                    };
                    assert_eq!(
                        compiled.statement,
                        format!(
                            r#"SELECT * FROM GRAPH_TABLE (g MATCH ("src" IS "Person") {pgq_edge} ("dst" IS "Person") WHERE {membership} COLUMNS ("src"."id" AS "__voyager_src_key", "dst"."id" AS "id", "dst"."name" AS "name", "dst"."age" AS "age", "rel"."since" AS "__voyager_rel_since"))"#
                        )
                    );
                    assert_eq!(
                        col_names,
                        vec![
                            "__voyager_src_key",
                            "id",
                            "name",
                            "age",
                            "__voyager_rel_since",
                        ]
                    );
                }
                Dialect::IsoGql => {
                    assert_eq!(
                        compiled.statement,
                        format!(
                            "MATCH (src:Person){cypher_edge}(dst:Person) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, dst.age AS age, rel.since AS __voyager_rel_since"
                        )
                    );
                    assert_eq!(
                        col_names,
                        vec![
                            "__voyager_src_key",
                            "id",
                            "name",
                            "age",
                            "__voyager_rel_since",
                        ]
                    );
                }
                _ => unreachable!("unexpected dialect variant in test: {dialect:?}"),
            }
        }
    }
}

#[test]
fn selectin_relationship_supports_field_aliases_partial_and_omitted_metadata() {
    let mut spec = base_selectin_spec(Direction::Outgoing);
    spec.target_labels = vec!["Movie".to_string()];
    spec.rel_type = "ACTED_IN".to_string();
    spec.target_columns = vec![
        ("movie_title".to_string(), "title".to_string()),
        ("release_year".to_string(), "year".to_string()),
    ];
    spec.edge_columns = Vec::new();
    spec.target_element_id_alias = Some("__voyager_dst_eid".to_string());
    spec.target_labels_alias = None;
    spec.edge_element_id_alias = None;

    let cypher = compile_selectin(&spec, Dialect::Cypher);
    assert_eq!(
        cypher.statement,
        "MATCH (src:Person)-[rel:ACTED_IN]->(dst:Movie) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.movie_title AS title, dst.release_year AS year, elementId(dst) AS __voyager_dst_eid"
    );

    let falkor = compile_selectin(&spec, Dialect::FalkorDb);
    assert_eq!(
        falkor.statement,
        "MATCH (src:Person)-[rel:ACTED_IN]->(dst:Movie) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.movie_title AS title, dst.release_year AS year, id(dst) AS __voyager_dst_eid"
    );

    let pgq = compile_selectin(&spec, Dialect::SqlPgq);
    assert_eq!(
        pgq.statement,
        r#"SELECT * FROM GRAPH_TABLE (g MATCH ("src" IS "Person") -["rel" IS "ACTED_IN"]-> ("dst" IS "Movie") WHERE "src"."id" = ANY($keys) COLUMNS ("src"."id" AS "__voyager_src_key", "dst"."movie_title" AS "title", "dst"."release_year" AS "year"))"#
    );

    spec.target_element_id_alias = None;
    let cypher_no_meta = compile_selectin(&spec, Dialect::Cypher);
    assert_eq!(
        cypher_no_meta.statement,
        "MATCH (src:Person)-[rel:ACTED_IN]->(dst:Movie) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.movie_title AS title, dst.release_year AS year"
    );
    let age_no_meta = compile_selectin(&spec, Dialect::age("age_graph"));
    assert_eq!(
        age_no_meta.statement,
        "SELECT * FROM cypher('age_graph', $$ MATCH (src:Person)-[rel:ACTED_IN]->(dst:Movie) WHERE src.id IN $keys RETURN src.id AS __voyager_src_key, dst.movie_title AS title, dst.release_year AS year $$, %s) AS (\"__voyager_src_key\" agtype, \"title\" agtype, \"year\" agtype)"
    );
}

#[test]
fn selectin_relationship_handles_multilabel_targets_per_dialect() {
    let mut spec = base_selectin_spec(Direction::Outgoing);
    spec.target_labels = vec!["Person".to_string(), "Employee".to_string()];
    spec.edge_columns = Vec::new();
    spec.target_element_id_alias = None;
    spec.target_labels_alias = None;
    spec.edge_element_id_alias = None;

    let mut builder = QueryBuilder::new();
    builder.selectin_relationship(&spec).unwrap();
    let opts = CompileOptions::default().with_graph_name("g");

    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let compiled = compile_query(&builder, dialect, &opts).unwrap();
        assert!(compiled.statement.contains("(dst:Person:Employee)"));
    }

    let iso_gql = compile_query(&builder, Dialect::IsoGql, &opts).unwrap();
    assert!(iso_gql.statement.contains("(dst:Person&Employee)"));

    for dialect in [Dialect::age("age_graph"), Dialect::SqlPgq, Dialect::DuckPgq] {
        let dialect_opts = graph_options_for(&dialect);
        let err = compile_query(&builder, dialect, &dialect_opts).unwrap_err();
        assert!(
            matches!(err, Error::UnsupportedFeature { .. }),
            "expected UnsupportedFeature for multi-label target, got {err:?}"
        );
    }
}

#[test]
fn selectin_relationship_preserves_explicit_metadata_function_errors() {
    // User-written elementId(dst) / labels(dst) must still fail on SQL/PGQ and DuckPGQ.
    let mut user_builder = QueryBuilder::new();
    let dst = user_builder.ident("dst");
    let eid_call = user_builder.function("elementId", vec![dst]);
    user_builder
        .match_node(Some("dst"), vec!["Person"])
        .select_expr(eid_call, Some("eid"));
    let opts = CompileOptions::default().with_graph_name("g");
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let err = compile_query(&user_builder, dialect, &opts).unwrap_err();
        assert!(matches!(err, Error::UnsupportedFeature { .. }));
    }
}

#[test]
fn selectin_relationship_coexists_with_other_parameters_and_rejects_reserved_param() {
    let mut reserved_spec = base_selectin_spec(Direction::Outgoing);
    reserved_spec.keys_param = "__v0".to_string();
    let mut reserved_builder = QueryBuilder::new();
    let err = reserved_builder
        .selectin_relationship(&reserved_spec)
        .unwrap_err();
    assert!(matches!(err, Error::InvalidClause(_)));

    let mut reserved_upper = base_selectin_spec(Direction::Outgoing);
    reserved_upper.keys_param = "__V1".to_string();
    assert!(matches!(
        QueryBuilder::new().selectin_relationship(&reserved_upper),
        Err(Error::InvalidClause(_))
    ));

    // Coexistence with generated literal parameters and named pagination parameter.
    let spec = base_selectin_spec(Direction::Outgoing);
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("other"), vec!["Person"])
        .where_gt("other", "age", 21i64)
        .r#with()
        .field("other", "id", Some("other_id"))
        .selectin_relationship(&spec)
        .unwrap()
        .limit_param("max_rows");

    let cypher = compile_query(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert!(cypher.statement.contains("$__v0"));
    assert!(cypher.statement.contains("$keys"));
    assert!(cypher.statement.contains("LIMIT $max_rows"));
    assert_eq!(
        cypher.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
}

#[test]
fn selectin_relationship_validates_empty_and_invalid_spec_fields() {
    type SpecMutator = fn(&mut SelectInLoadSpec);
    let cases: &[(&str, SpecMutator)] = &[
        ("empty source_variable", |s| s.source_variable.clear()),
        ("empty source_key", |s| s.source_key.clear()),
        ("empty source_key_alias", |s| s.source_key_alias.clear()),
        ("empty keys_param", |s| s.keys_param.clear()),
        ("dollar keys_param", |s| s.keys_param = "$keys".to_string()),
        ("empty rel_type", |s| s.rel_type.clear()),
        ("empty rel_variable", |s| s.rel_variable.clear()),
        ("empty target_variable", |s| s.target_variable.clear()),
        ("empty target_columns", |s| s.target_columns.clear()),
        ("empty target_element_id_alias", |s| {
            s.target_element_id_alias = Some(String::new())
        }),
        ("empty target_labels_alias", |s| {
            s.target_labels_alias = Some(String::new())
        }),
        ("empty edge_element_id_alias", |s| {
            s.edge_element_id_alias = Some(String::new())
        }),
        ("invalid source_label", |s| {
            s.source_labels = vec!["Person; DROP".to_string()]
        }),
        ("invalid target_label", |s| {
            s.target_labels = vec![String::new()]
        }),
        ("invalid target_column prop", |s| {
            s.target_columns = vec![("bad prop".to_string(), "ok".to_string())]
        }),
        ("invalid edge_column alias", |s| {
            s.edge_columns = vec![("since".to_string(), "bad alias".to_string())]
        }),
        ("source == target variable", |s| {
            s.target_variable = s.source_variable.clone()
        }),
        ("source == rel variable", |s| {
            s.rel_variable = s.source_variable.clone()
        }),
        ("rel == target variable", |s| {
            s.rel_variable = s.target_variable.clone()
        }),
        ("duplicate alias source_key_alias vs target_column", |s| {
            s.source_key_alias = "id".to_string()
        }),
        ("duplicate alias edge_column vs target_column", |s| {
            s.edge_columns = vec![("since".to_string(), "age".to_string())]
        }),
        ("duplicate alias metadata vs target_column", |s| {
            s.target_element_id_alias = Some("id".to_string())
        }),
        ("duplicate alias metadata vs metadata", |s| {
            s.target_element_id_alias = Some("dup_meta".to_string());
            s.edge_element_id_alias = Some("dup_meta".to_string());
        }),
    ];

    for (label, mutate) in cases {
        let mut spec = base_selectin_spec(Direction::Outgoing);
        mutate(&mut spec);
        let mut builder = QueryBuilder::new();
        let err = builder
            .selectin_relationship(&spec)
            .expect_err(&format!("expected error for case: {label}"));
        assert!(
            matches!(err, Error::InvalidClause(_)),
            "expected InvalidClause for {label}, got {err:?}"
        );
    }

    // Calling selectin_relationship after RETURN must fail cleanly.
    let spec = base_selectin_spec(Direction::Outgoing);
    let mut after_return = QueryBuilder::new();
    after_return
        .match_node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "id", None::<String>);
    let err = after_return.selectin_relationship(&spec).unwrap_err();
    assert!(matches!(err, Error::InvalidClause(_)));
}

#[test]
fn selectin_relationship_does_not_intercept_user_function_calls() {
    let all_dialects = [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::SqlPgq,
        Dialect::DuckPgq,
        Dialect::IsoGql,
    ];

    for fn_name in ["__voyager_selectin_element_id", "__voyager_selectin_labels"] {
        // Multi-projection RETURN alongside id: never rewritten or dropped.
        let mut builder = QueryBuilder::new();
        let p = builder.ident("p");
        let call = builder.function(fn_name, vec![p]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "id", Some("id"))
            .select_expr(call, Some("custom_col"));

        for dialect in &all_dialects {
            let opts = graph_options_for(dialect);
            let compiled = compile_query(&builder, dialect.clone(), &opts).unwrap();
            assert!(
                compiled.statement.contains(fn_name),
                "expected {fn_name} preserved on {dialect:?}, got: {}",
                compiled.statement
            );
            assert_eq!(
                compiled
                    .columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["id", "custom_col"],
                "expected both columns on {dialect:?}"
            );
        }

        // Sole projection in RETURN: must never fail with EmissionError or drop.
        let mut sole = QueryBuilder::new();
        let p_sole = sole.ident("p");
        let sole_call = sole.function(fn_name, vec![p_sole]);
        sole.match_node(Some("p"), vec!["Person"])
            .r#return()
            .select_expr(sole_call, Some("only_col"));

        for dialect in &all_dialects {
            let opts = graph_options_for(dialect);
            let compiled = compile_query(&sole, dialect.clone(), &opts).unwrap();
            assert!(
                compiled.statement.contains(fn_name),
                "expected sole {fn_name} preserved on {dialect:?}, got: {}",
                compiled.statement
            );
            assert_eq!(
                compiled
                    .columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["only_col"]
            );
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn selectin_relationship_does_not_intercept_query_spec_functions() {
    let all_dialects = [
        "cypher",
        "cypher_25",
        "falkordb",
        "age",
        "sql_pgq",
        "duck_pgq",
        "iso_gql",
    ];

    for fn_name in ["__voyager_selectin_element_id", "__voyager_selectin_labels"] {
        let json_spec = serde_json::json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["expr", ["fn", fn_name, [["ident", "p"]]], "custom_col"]]
        });
        for dialect in all_dialects {
            let graph_name = if dialect == "age" { "age_graph" } else { "g" };
            let spec_opts = voyager_ogm::spec::SpecCompileOptions::new()
                .with_graph_name(Some(graph_name.to_string()));
            let result = voyager_ogm::spec::compile(&json_spec, dialect, &spec_opts).unwrap();
            let compiled = result.compiled;
            assert!(
                compiled.statement.contains(fn_name),
                "expected Query Spec {fn_name} preserved on {dialect}, got: {}",
                compiled.statement
            );
            assert_eq!(
                compiled
                    .columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["custom_col"]
            );
        }
    }
}

#[test]
fn selectin_relationship_rejects_omitted_metadata_in_order_by_and_union() {
    let opts = CompileOptions::default().with_graph_name("g");
    let spec = base_selectin_spec(Direction::Outgoing);

    // 1. Single-query ORDER BY on omitted metadata alias (bare identifier and expression).
    for use_expr in [false, true] {
        let mut builder = QueryBuilder::new();
        builder.selectin_relationship(&spec).unwrap();
        let meta_ident = builder.ident("__voyager_dst_eid");
        let order_expr = if use_expr {
            builder.function("lower", vec![meta_ident])
        } else {
            meta_ident
        };
        builder.order_by(order_expr, true);

        for dialect in [
            Dialect::Cypher,
            Dialect::Cypher25,
            Dialect::FalkorDb,
            Dialect::age("age_graph"),
        ] {
            let dialect_opts = graph_options_for(&dialect);
            let compiled = compile_query(&builder, dialect.clone(), &dialect_opts).unwrap();
            assert!(
                compiled.statement.contains("ORDER BY")
                    && compiled.statement.contains("__voyager_dst_eid"),
                "expected ORDER BY __voyager_dst_eid on {dialect:?}, got: {}",
                compiled.statement
            );
        }

        for dialect in [Dialect::IsoGql, Dialect::SqlPgq, Dialect::DuckPgq] {
            let err = compile_query(&builder, dialect.clone(), &opts).unwrap_err();
            assert!(
                matches!(err, Error::InvalidClause(_)),
                "expected InvalidClause for omitted metadata ORDER BY on {dialect:?}, got {err:?}"
            );
        }
    }

    // 2. UNION ALL + ORDER BY on omitted metadata alias vs valid scalar alias.
    let mut left_bad = QueryBuilder::new();
    left_bad.selectin_relationship(&spec).unwrap();
    let mut right_bad = QueryBuilder::new();
    right_bad.selectin_relationship(&spec).unwrap();
    left_bad.union_all(right_bad);
    let bad_order = left_bad.ident("__voyager_dst_eid");
    left_bad.order_by(bad_order, true);

    for dialect in [Dialect::Cypher25, Dialect::age("age_graph")] {
        let dialect_opts = graph_options_for(&dialect);
        let compiled = compile_query(&left_bad, dialect.clone(), &dialect_opts).unwrap();
        assert!(compiled.statement.contains("__voyager_dst_eid"));
    }
    for dialect in [Dialect::IsoGql, Dialect::SqlPgq, Dialect::DuckPgq] {
        let err = compile_query(&left_bad, dialect.clone(), &opts).unwrap_err();
        assert!(
            matches!(err, Error::InvalidClause(_)),
            "expected InvalidClause for UNION ORDER BY on omitted metadata on {dialect:?}, got {err:?}"
        );
    }

    // UNION ALL + ORDER BY valid column (`id`) succeeds and omits metadata on ISO GQL / PGQ.
    let mut left_ok = QueryBuilder::new();
    left_ok.selectin_relationship(&spec).unwrap();
    let mut right_ok = QueryBuilder::new();
    right_ok.selectin_relationship(&spec).unwrap();
    left_ok.union_all(right_ok);
    let ok_order = left_ok.ident("id");
    left_ok.order_by(ok_order, true);

    for dialect in [Dialect::IsoGql, Dialect::SqlPgq, Dialect::DuckPgq] {
        let compiled = compile_query(&left_ok, dialect.clone(), &opts).unwrap();
        assert!(
            !compiled.statement.contains("__voyager_dst_eid"),
            "expected omitted metadata in UNION on {dialect:?}, got: {}",
            compiled.statement
        );
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "__voyager_src_key",
                "id",
                "name",
                "age",
                "__voyager_rel_since",
            ]
        );
    }
}

#[test]
fn selectin_relationship_handles_multilabel_source_and_empty_labels_per_dialect() {
    let opts = CompileOptions::default().with_graph_name("g");

    // Multi-label source_labels
    let mut multi_src = base_selectin_spec(Direction::Outgoing);
    multi_src.source_labels = vec!["Person".to_string(), "Employee".to_string()];
    multi_src.target_labels = vec!["Movie".to_string()];
    multi_src.edge_columns = Vec::new();
    multi_src.target_element_id_alias = None;
    multi_src.target_labels_alias = None;
    multi_src.edge_element_id_alias = None;

    let mut multi_builder = QueryBuilder::new();
    multi_builder.selectin_relationship(&multi_src).unwrap();
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let compiled = compile_query(&multi_builder, dialect, &opts).unwrap();
        assert!(compiled.statement.contains("(src:Person:Employee)"));
    }
    let iso_multi = compile_query(&multi_builder, Dialect::IsoGql, &opts).unwrap();
    assert!(iso_multi.statement.contains("(src:Person&Employee)"));
    for dialect in [Dialect::age("age_graph"), Dialect::SqlPgq, Dialect::DuckPgq] {
        let dialect_opts = graph_options_for(&dialect);
        let err = compile_query(&multi_builder, dialect, &dialect_opts).unwrap_err();
        assert!(
            matches!(err, Error::UnsupportedFeature { .. }),
            "expected UnsupportedFeature for multi-label source, got {err:?}"
        );
    }

    // Empty source_labels and target_labels (both empty, and each empty individually)
    for (src_labels, dst_labels) in [
        (Vec::new(), Vec::new()),
        (Vec::new(), vec!["Person".to_string()]),
        (vec!["Person".to_string()], Vec::new()),
    ] {
        let mut empty_spec = base_selectin_spec(Direction::Outgoing);
        empty_spec.source_labels = src_labels.clone();
        empty_spec.target_labels = dst_labels.clone();
        empty_spec.edge_columns = Vec::new();
        empty_spec.target_element_id_alias = None;
        empty_spec.target_labels_alias = None;
        empty_spec.edge_element_id_alias = None;

        let mut builder = QueryBuilder::new();
        builder.selectin_relationship(&empty_spec).unwrap();
        for dialect in [
            Dialect::Cypher,
            Dialect::Cypher25,
            Dialect::FalkorDb,
            Dialect::age("age_graph"),
            Dialect::SqlPgq,
            Dialect::DuckPgq,
            Dialect::IsoGql,
        ] {
            let dialect_opts = graph_options_for(&dialect);
            let compiled = compile_query(&builder, dialect.clone(), &dialect_opts)
                .unwrap_or_else(|e| panic!("empty labels failed for {dialect:?}: {e:?}"));
            if matches!(dialect, Dialect::SqlPgq | Dialect::DuckPgq) {
                if src_labels.is_empty() {
                    assert!(compiled.statement.contains(r#"("src")"#));
                } else {
                    assert!(compiled.statement.contains(r#"("src" IS "Person")"#));
                }
                if dst_labels.is_empty() {
                    assert!(compiled.statement.contains(r#"("dst")"#));
                } else {
                    assert!(compiled.statement.contains(r#"("dst" IS "Person")"#));
                }
            } else {
                if src_labels.is_empty() {
                    assert!(compiled.statement.contains("(src)-"));
                } else {
                    assert!(compiled.statement.contains("(src:Person)-"));
                }
                if dst_labels.is_empty() {
                    assert!(compiled.statement.contains("->(dst)"));
                } else {
                    assert!(compiled.statement.contains("->(dst:Person)"));
                }
            }
        }
    }
}

fn plain_selectin_matching_branch(include_metadata_cols: bool) -> QueryBuilder {
    let mut plain = QueryBuilder::new();
    plain
        .r#match()
        .node(Some("src"), vec!["Person"])
        .to(vec!["KNOWS"], Some("rel"))
        .node(Some("dst"), vec!["Person"]);
    plain
        .r#return()
        .field("src", "id", Some("__voyager_src_key"))
        .field("dst", "id", Some("id"))
        .field("dst", "name", Some("name"))
        .field("dst", "age", Some("age"))
        .field("rel", "since", Some("__voyager_rel_since"));
    if include_metadata_cols {
        plain
            .field("dst", "eid", Some("__voyager_dst_eid"))
            .field("dst", "lbls", Some("__voyager_dst_labels"))
            .field("rel", "reid", Some("__voyager_rel_eid"));
    }
    plain
}

#[test]
fn selectin_relationship_spec_export_refuses_metadata_and_roundtrips_without_metadata() {
    // Any selectin metadata alias refuses spec_from_ast with Unsupported.
    for variant in 0..4 {
        let mut spec = base_selectin_spec(Direction::Outgoing);
        match variant {
            0 => {}
            1 => {
                spec.target_labels_alias = None;
                spec.edge_element_id_alias = None;
            }
            2 => {
                spec.target_element_id_alias = None;
                spec.edge_element_id_alias = None;
            }
            _ => {
                spec.target_element_id_alias = None;
                spec.target_labels_alias = None;
            }
        }
        let mut builder = QueryBuilder::new();
        builder.selectin_relationship(&spec).unwrap();
        let (arena, root) = builder.try_build().unwrap();
        let err = spec_from_ast(&arena, root).unwrap_err();
        assert!(
            matches!(err, SpecExportError::Unsupported { .. }),
            "expected Unsupported for variant {variant}, got {err:?}"
        );
    }

    // Metadata-free selectin_relationship exports cleanly and compiles identically across all 7 dialects.
    let mut no_meta = base_selectin_spec(Direction::Outgoing);
    no_meta.target_element_id_alias = None;
    no_meta.target_labels_alias = None;
    no_meta.edge_element_id_alias = None;

    let mut clean_builder = QueryBuilder::new();
    clean_builder.selectin_relationship(&no_meta).unwrap();
    let (arena, root) = clean_builder.clone().try_build().unwrap();
    let exported = spec_from_ast(&arena, root).expect("metadata-free selectin exports");
    let spec_json = exported.to_json_value();

    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ] {
        let dialect_opts = graph_options_for(&dialect);
        let expected = compile_query(
            &clean_builder,
            dialect.clone(),
            &dialect_opts.without_optimization(),
        )
        .unwrap();
        let mut spec_opts = SpecCompileOptions::new().with_optimize(false);
        if matches!(
            dialect,
            Dialect::Age { .. } | Dialect::SqlPgq | Dialect::DuckPgq
        ) {
            let graph_name = if matches!(dialect, Dialect::Age { .. }) {
                "age_graph"
            } else {
                "g"
            };
            spec_opts.graph_name = Some(graph_name.to_string());
        }
        let from_spec = compile_spec(&spec_json, dialect.canonical_name(), &spec_opts).unwrap();
        assert_eq!(from_spec.compiled.statement, expected.statement);
        assert_eq!(from_spec.compiled.parameters, expected.parameters);
        assert_eq!(from_spec.compiled.columns, expected.columns);
    }
}

#[test]
fn selectin_relationship_mixed_union_and_call_subquery_agree_across_all_dialects() {
    let opts = CompileOptions::default().with_graph_name("g");
    let spec = base_selectin_spec(Direction::Outgoing);

    // 1. Mixed selectin + plain UNION (both branch orders), with and without ORDER BY __voyager_dst_eid.
    for selectin_first in [true, false] {
        for with_meta_order in [false, true] {
            let mut selectin_b = QueryBuilder::new();
            selectin_b.selectin_relationship(&spec).unwrap();
            let plain_b = plain_selectin_matching_branch(true);

            let mut union_b = if selectin_first {
                selectin_b.union_all(plain_b);
                selectin_b
            } else {
                let mut p = plain_b;
                p.union_all(selectin_b);
                p
            };

            if with_meta_order {
                let order_col = union_b.ident("__voyager_dst_eid");
                union_b.order_by(order_col, true);
            }

            for dialect in [
                Dialect::Cypher,
                Dialect::Cypher25,
                Dialect::FalkorDb,
                Dialect::age("age_graph"),
            ] {
                let dialect_opts = graph_options_for(&dialect);
                if with_meta_order && matches!(dialect, Dialect::Cypher | Dialect::FalkorDb) {
                    let err = compile_query(&union_b, dialect.clone(), &dialect_opts).unwrap_err();
                    assert!(
                        matches!(err, Error::UnsupportedFeature { .. }),
                        "expected UnsupportedFeature for whole-UNION ORDER BY on {dialect:?}, got {err:?}"
                    );
                    continue;
                }
                let compiled = compile_query(&union_b, dialect.clone(), &dialect_opts)
                    .unwrap_or_else(|e| {
                        panic!("expected mixed union to compile on {dialect:?}: {e:?}")
                    });
                assert_eq!(compiled.columns.len(), 8);
                assert!(
                    compiled
                        .columns
                        .iter()
                        .any(|c| c.name == "__voyager_dst_eid")
                );
            }

            for dialect in [Dialect::IsoGql, Dialect::SqlPgq, Dialect::DuckPgq] {
                let err = compile_query(&union_b, dialect.clone(), &opts).unwrap_err();
                assert!(
                    matches!(err, Error::InvalidClause(_)),
                    "expected InvalidClause for mixed union (selectin_first={selectin_first}, order={with_meta_order}) on {dialect:?}, got {err:?}"
                );
            }
        }
    }

    // 2. CALL { selectin } RETURN metadata alias vs scalar alias across all 7 dialects.
    for select_meta in [true, false] {
        let mut sub = QueryBuilder::new();
        sub.selectin_relationship(&spec).unwrap();
        let mut outer = QueryBuilder::new();
        outer.r#match().node(Some("seed"), vec!["Seed"]);
        outer.call_subquery(sub, Vec::new());
        let ret = outer.r#return();
        let id_expr = ret.ident("id");
        ret.select_expr(id_expr, None::<String>);
        if select_meta {
            let meta_expr = ret.ident("__voyager_dst_eid");
            ret.select_expr(meta_expr, None::<String>);
        }

        for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
            let compiled = compile_query(&outer, dialect.clone(), &opts)
                .unwrap_or_else(|e| panic!("CALL selectin failed on {dialect:?}: {e:?}"));
            if select_meta {
                assert!(compiled.statement.contains("__voyager_dst_eid"));
            }
        }

        for dialect in [Dialect::age("age_graph"), Dialect::SqlPgq, Dialect::DuckPgq] {
            let dialect_opts = graph_options_for(&dialect);
            let err = compile_query(&outer, dialect.clone(), &dialect_opts).unwrap_err();
            assert!(
                matches!(err, Error::UnsupportedFeature { .. }),
                "expected UnsupportedFeature for CALL on {dialect:?}, got {err:?}"
            );
        }

        if select_meta {
            let err = compile_query(&outer, Dialect::IsoGql, &opts).unwrap_err();
            assert!(
                matches!(err, Error::InvalidClause(_)),
                "expected InvalidClause for CALL {{ selectin }} RETURN __voyager_dst_eid on iso_gql, got {err:?}"
            );
        } else {
            let compiled = compile_query(&outer, Dialect::IsoGql, &opts).unwrap();
            assert!(!compiled.statement.contains("__voyager_dst_eid"));
            assert!(!compiled.statement.contains("elementId("));
        }
    }
}

#[test]
fn import_match_patterns_from_selectin_does_not_leak_metadata_into_spec_export() {
    use std::collections::HashSet;

    let spec = base_selectin_spec(Direction::Outgoing);
    let mut selectin_b = QueryBuilder::new();
    selectin_b.selectin_relationship(&spec).unwrap();

    let mut main_b = QueryBuilder::new();
    let mut seen = HashSet::new();
    main_b.import_match_patterns(&mut selectin_b, &mut seen);
    main_b.r#return().field("dst", "id", Some("id"));

    let (arena, root) = main_b.clone().try_build().unwrap();
    let exported = spec_from_ast(&arena, root).expect("imported patterns export cleanly");
    assert!(exported.to_json_string().unwrap().contains("matches"));
}
