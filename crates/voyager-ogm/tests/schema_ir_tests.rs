#![cfg(feature = "serde")]
use std::collections::BTreeMap;

use serde_json::{Value, json};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::schema::{
    FieldDescriptor, FieldType, FullTextIndexConfig, NodeSchema, RelationshipSchema,
    SchemaRegistry, VectorSimilarity,
};
use voyager_ogm::schema_diff::{EngineCapabilities, EngineTarget, SchemaDiff};
use voyager_ogm::schema_ir::{
    Confidence, ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, PgqElementKind,
    PgqElementMapping, PgqPhysicalSchema, PropertyEntry, SCHEMA_SPEC_VERSION, SchemaDocument,
    SchemaSource, SourceKind,
};

fn all_field_types() -> Vec<FieldType> {
    vec![
        FieldType::String,
        FieldType::Int64,
        FieldType::Float64,
        FieldType::Boolean,
        FieldType::DateTime,
        FieldType::Date,
        FieldType::Time,
        FieldType::Duration,
        FieldType::Bytes,
        FieldType::Point,
        FieldType::List(Box::new(FieldType::String)),
        FieldType::List(Box::new(FieldType::Int64)),
        FieldType::List(Box::new(FieldType::Float64)),
        FieldType::List(Box::new(FieldType::Boolean)),
        FieldType::List(Box::new(FieldType::Date)),
        FieldType::List(Box::new(FieldType::Time)),
        FieldType::List(Box::new(FieldType::DateTime)),
        FieldType::List(Box::new(FieldType::Duration)),
        FieldType::List(Box::new(FieldType::Bytes)),
        FieldType::List(Box::new(FieldType::Point)),
        FieldType::List(Box::new(FieldType::List(Box::new(FieldType::Int64)))),
        FieldType::List(Box::new(FieldType::Map)),
        FieldType::List(Box::new(FieldType::Any)),
        FieldType::Map,
        FieldType::Any,
        FieldType::Custom("DECIMAL".to_string()),
    ]
}

#[test]
fn field_type_parse_and_roundtrip() {
    assert_eq!(FieldType::parse_str("POINT"), FieldType::Point);
    assert_eq!(FieldType::parse_str("time"), FieldType::Time);
    assert_eq!(FieldType::parse_str("local time"), FieldType::Time);
    assert_eq!(FieldType::parse_str("zoned time"), FieldType::Time);
    assert_eq!(FieldType::parse_str("bytes"), FieldType::Bytes);
    assert_eq!(FieldType::parse_str("bytea"), FieldType::Bytes);
    assert_eq!(FieldType::parse_str("blob"), FieldType::Bytes);
    assert_eq!(
        FieldType::parse_str("LIST<STRING NOT NULL> NOT NULL"),
        FieldType::List(Box::new(FieldType::String))
    );
    assert_eq!(
        FieldType::parse_str("LIST<LIST<INTEGER>>"),
        FieldType::List(Box::new(FieldType::List(Box::new(FieldType::Int64))))
    );
    assert_eq!(
        FieldType::parse_str("text[]"),
        FieldType::List(Box::new(FieldType::String))
    );
    assert_eq!(
        FieldType::parse_str("bigint[][]"),
        FieldType::List(Box::new(FieldType::List(Box::new(FieldType::Int64))))
    );

    assert!(FieldType::Point.matches_literal(&LiteralValue::Map(Vec::new())));
    assert!(FieldType::Time.matches_literal(&LiteralValue::String("12:34:56".into())));
    assert!(FieldType::Bytes.matches_literal(&LiteralValue::List(vec![LiteralValue::Int64(1)])));
}

#[test]
fn schema_document_roundtrip_every_field_type_and_engine() {
    let registry = SchemaRegistry::new();
    let mut node = NodeSchema::new(
        "AllTypes",
        vec!["AllTypes".to_string(), "Entity".to_string()],
    )
    .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
    .with_field(
        FieldDescriptor::new("explicit_null", FieldType::String).with_default(LiteralValue::Null),
    )
    .with_field(
        FieldDescriptor::new("count", FieldType::Int64).with_default(LiteralValue::Int64(7)),
    )
    .with_field(FieldDescriptor::new("email", FieldType::String).unique())
    .with_field(FieldDescriptor::new("required_note", FieldType::String).nullable(false))
    .with_field(FieldDescriptor::new("title", FieldType::String).indexed())
    .with_field(
        FieldDescriptor::new("embedding", FieldType::List(Box::new(FieldType::Float64)))
            .with_vector_index(4, VectorSimilarity::Cosine, Some("vec_idx".to_string())),
    )
    .with_fulltext_index(FullTextIndexConfig::new(
        "fts_idx",
        vec!["title".to_string()],
    ));

    for (idx, ft) in all_field_types().into_iter().enumerate() {
        node = node.with_field(FieldDescriptor::new(format!("f_{idx}"), ft));
    }

    let rel = RelationshipSchema::new("Rel", "REL")
        .with_endpoints(vec!["AllTypes".to_string()], vec!["AllTypes".to_string()])
        .with_field(FieldDescriptor::new("weight", FieldType::Float64).indexed())
        .with_field(FieldDescriptor::new("payload", FieldType::Bytes));

    registry.register_node(node).unwrap();
    registry.register_relationship(rel).unwrap();

    let declared = SchemaDocument::from_registry(&registry);
    assert_eq!(declared.schema_version, SCHEMA_SPEC_VERSION);
    assert_eq!(declared.source.kind, SourceKind::Declared);
    assert_eq!(declared.confidence, Confidence::Catalog);

    let json_text = declared.to_json_string().unwrap();
    let decoded = SchemaDocument::from_json_str(&json_text).unwrap();
    assert_eq!(decoded, declared);

    // Explicit default=Null vs omitted default must round-trip faithfully.
    let props = &decoded.nodes[0].properties;
    assert_eq!(props["explicit_null"].default, Some(Value::Null));
    assert_eq!(props["count"].default, Some(json!(7)));
    assert_eq!(props["email"].default, None);

    // Every FieldType round-trips via PropertyEntry::resolved_field_type().
    for (idx, ft) in all_field_types().into_iter().enumerate() {
        let prop = &props[&format!("f_{idx}")];
        assert_eq!(prop.resolved_field_type(), Some(ft), "f_{idx}");
    }

    // Round-trip observed SchemaDocument for each engine profile (including PGQ physical).
    let engines = [
        ("postgresql", None, Confidence::Catalog),
        ("duckdb", None, Confidence::Catalog),
        ("age", None, Confidence::Sampled),
        ("neo4j", Some("community"), Confidence::Sampled),
        ("neo4j", Some("enterprise"), Confidence::Sampled),
        ("memgraph", None, Confidence::Sampled),
        ("falkordb", None, Confidence::Sampled),
    ];

    for (engine, edition, conf) in engines {
        let mut observed = declared.clone();
        observed.source = SchemaSource {
            kind: SourceKind::Observed,
            engine: Some(engine.to_string()),
            server_version: Some("1.0".to_string()),
            edition: edition.map(str::to_string),
            database: Some("zz_core496_db".to_string()),
            sample_size: Some(1000),
        };
        observed.confidence = conf;
        if engine == "postgresql" {
            observed.physical = Some(PgqPhysicalSchema {
                graph: "zz_core496_pg".to_string(),
                elements: vec![
                    PgqElementMapping {
                        kind: PgqElementKind::Vertex,
                        relid: 1001,
                        table: Some("alltypes".to_string()),
                        alias: "alltypes".to_string(),
                        labels: vec!["AllTypes".to_string(), "Entity".to_string()],
                        key: vec!["id".to_string()],
                        source_key: Vec::new(),
                        source_alias: None,
                        source_ref: Vec::new(),
                        destination_key: Vec::new(),
                        destination_alias: None,
                        destination_ref: Vec::new(),
                    },
                    PgqElementMapping {
                        kind: PgqElementKind::Edge,
                        relid: 1002,
                        table: Some("rel".to_string()),
                        alias: "rel".to_string(),
                        labels: vec!["REL".to_string()],
                        key: vec!["id".to_string()],
                        source_key: vec!["src_id".to_string()],
                        source_alias: Some("alltypes".to_string()),
                        source_ref: vec!["id".to_string()],
                        destination_key: vec!["dst_id".to_string()],
                        destination_alias: Some("alltypes".to_string()),
                        destination_ref: vec!["id".to_string()],
                    },
                ],
            });
        }

        let round = SchemaDocument::from_json_str(&observed.to_json_string().unwrap()).unwrap();
        assert_eq!(round, observed, "engine={engine} edition={edition:?}");
    }
}

#[test]
fn rejects_unsupported_schema_version_and_invalid_schema_json() {
    let mut doc = SchemaDocument::new_declared();
    doc.schema_version = 99;
    let raw = serde_json::to_string(&doc).unwrap();
    let err = SchemaDocument::from_json_str(&raw).unwrap_err();
    assert_eq!(err.code(), voyager_ogm::ErrorCode::InvalidSchema);
    assert!(
        err.to_string().to_ascii_lowercase().contains("schema"),
        "{err}"
    );

    let bad_json = SchemaDocument::from_json_str("{not valid json").unwrap_err();
    assert_eq!(bad_json.code(), voyager_ogm::ErrorCode::InvalidSchema);
    assert!(
        bad_json.to_string().to_ascii_lowercase().contains("schema"),
        "{bad_json}"
    );

    let mut empty_node_doc = SchemaDocument::new_declared();
    empty_node_doc.nodes.push(voyager_ogm::NodeEntry {
        name: "   ".to_string(),
        model: None,
        labels: vec!["User".to_string()],
        description: None,
        primary_key: None,
        properties: Default::default(),
        relationship_attributes: None,
        confidence: None,
    });
    let invalid_content = empty_node_doc.validate().unwrap_err();
    assert_eq!(
        invalid_content.code(),
        voyager_ogm::ErrorCode::InvalidSchema
    );
    assert!(
        invalid_content
            .to_string()
            .to_ascii_lowercase()
            .contains("schema"),
        "{invalid_content}"
    );
}

#[test]
fn per_engine_type_equivalence_classes() {
    let pg = EngineCapabilities::for_engine(EngineTarget::Postgres19);
    assert!(pg.types_equivalent(&FieldType::String, &FieldType::Custom("VARCHAR".into())));
    assert!(pg.types_equivalent(&FieldType::String, &FieldType::Custom("TEXT".into())));
    assert!(pg.types_equivalent(&FieldType::String, &FieldType::Custom("UUID".into())));
    assert!(pg.types_equivalent(&FieldType::Int64, &FieldType::Custom("INT4".into())));
    assert!(pg.types_equivalent(&FieldType::Float64, &FieldType::Custom("NUMERIC".into())));
    assert!(pg.types_equivalent(&FieldType::Map, &FieldType::Custom("JSONB".into())));
    assert!(pg.types_equivalent(&FieldType::Bytes, &FieldType::Custom("BYTEA".into())));
    assert!(pg.types_equivalent(
        &FieldType::DateTime,
        &FieldType::Custom("TIMESTAMPTZ".into())
    ));
    assert!(pg.types_equivalent(&FieldType::Time, &FieldType::Custom("TIMETZ".into())));
    assert!(pg.types_equivalent(
        &FieldType::List(Box::new(FieldType::Float64)),
        &FieldType::Custom("VECTOR".into())
    ));
    assert!(!pg.types_equivalent(&FieldType::Int64, &FieldType::String));

    let duck = EngineCapabilities::for_engine(EngineTarget::DuckPgq);
    assert!(duck.types_equivalent(&FieldType::Bytes, &FieldType::Custom("BLOB".into())));
    assert!(!duck.supports_field_type(&FieldType::Point));

    let neo = EngineCapabilities::for_engine(EngineTarget::Neo4jEnterprise);
    assert!(neo.types_equivalent(&FieldType::Time, &FieldType::Custom("ZONED TIME".into())));
    assert!(neo.types_equivalent(&FieldType::Time, &FieldType::Custom("LOCAL TIME".into())));
    assert!(neo.types_equivalent(
        &FieldType::DateTime,
        &FieldType::Custom("ZONED DATETIME".into())
    ));
    assert!(!neo.supports_field_type(&FieldType::Map));
    assert!(
        !neo.supports_field_type(&FieldType::List(Box::new(FieldType::List(Box::new(
            FieldType::Int64
        )))))
    );

    let falkor = EngineCapabilities::for_engine(EngineTarget::FalkorDb);
    assert!(falkor.types_equivalent(
        &FieldType::List(Box::new(FieldType::String)),
        &FieldType::List(Box::new(FieldType::Any))
    ));
    assert!(!falkor.supports_field_type(&FieldType::Bytes));
    assert!(!falkor.supports_field_type(&FieldType::Point));
}

fn doc_with_node(
    label: &str,
    props: Vec<(&str, FieldType)>,
    constraints: Vec<ConstraintEntry>,
    indexes: Vec<IndexEntry>,
    confidence: Confidence,
) -> SchemaDocument {
    let mut properties = BTreeMap::new();
    for (name, ft) in props {
        let mut entry = PropertyEntry::new_observed(name);
        entry.type_name = Some(ft.as_str().to_string());
        entry.element_type = ft.list_element_type();
        properties.insert(name.to_string(), entry);
    }
    SchemaDocument {
        schema_version: 1,
        source: SchemaSource {
            kind: SourceKind::Observed,
            engine: None,
            server_version: None,
            edition: None,
            database: None,
            sample_size: None,
        },
        confidence,
        nodes: vec![voyager_ogm::schema_ir::NodeEntry {
            name: label.to_string(),
            model: None,
            labels: vec![label.to_string()],
            description: None,
            primary_key: None,
            properties,
            relationship_attributes: None,
            confidence: None,
        }],
        relationships: Vec::new(),
        constraints,
        indexes,
        physical: None,
    }
}

fn c(
    entity: EntityKind,
    label: &str,
    props: &[&str],
    kind: ConstraintKind,
    prop_type: Option<&str>,
    name: Option<&str>,
    confidence: Option<Confidence>,
) -> ConstraintEntry {
    ConstraintEntry {
        entity,
        label_or_type: label.to_string(),
        properties: props.iter().map(|s| s.to_string()).collect(),
        kind,
        property_type: prop_type.map(str::to_string),
        name: name.map(str::to_string),
        engine_type: format!("{kind:?}"),
        confidence,
    }
}

fn ix(
    entity: EntityKind,
    label: &str,
    props: &[&str],
    index_type: &str,
    name: Option<&str>,
    owning_constraint: Option<&str>,
    confidence: Option<Confidence>,
) -> IndexEntry {
    IndexEntry {
        entity,
        labels_or_types: vec![label.to_string()],
        properties: props.iter().map(|s| s.to_string()).collect(),
        index_type: index_type.to_string(),
        name: name.map(str::to_string),
        owning_constraint: owning_constraint.map(str::to_string),
        engine_type: index_type.to_string(),
        options: None,
        confidence,
    }
}

#[test]
fn semantic_matching_ignores_generated_names_and_backing_indexes() {
    let declared = doc_with_node(
        "Person",
        vec![
            ("id", FieldType::String),
            ("email", FieldType::String),
            ("name", FieldType::String),
        ],
        vec![
            c(
                EntityKind::Node,
                "Person",
                &["id"],
                ConstraintKind::Key,
                None,
                None,
                None,
            ),
            c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            ),
        ],
        vec![ix(
            EntityKind::Node,
            "Person",
            &["name"],
            "BTREE",
            Some("idx_person_name"),
            None,
            None,
        )],
        Confidence::Catalog,
    );

    let observed = doc_with_node(
        "Person",
        vec![
            ("id", FieldType::Custom("TEXT".into())),
            ("email", FieldType::Custom("VARCHAR".into())),
            ("name", FieldType::String),
        ],
        vec![
            c(
                EntityKind::Node,
                "Person",
                &["id"],
                ConstraintKind::Key,
                None,
                Some("person_pkey"),
                None,
            ),
            c(
                EntityKind::Node,
                "Person",
                &["id"],
                ConstraintKind::Exists,
                None,
                None,
                None,
            ),
            c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                Some("constraint_98f12"),
                None,
            ),
        ],
        vec![
            ix(
                EntityKind::Node,
                "Person",
                &["id"],
                "BTREE",
                Some("person_pkey"),
                Some("person_pkey"),
                None,
            ),
            ix(
                EntityKind::Node,
                "Person",
                &["email"],
                "RANGE",
                Some("index_email_auto"),
                Some("constraint_98f12"),
                None,
            ),
            ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "RANGE",
                Some("person_name_idx_xyz"),
                None,
                None,
            ),
            IndexEntry {
                entity: EntityKind::Node,
                labels_or_types: Vec::new(),
                properties: Vec::new(),
                index_type: "LOOKUP".to_string(),
                name: Some("token_lookup".to_string()),
                owning_constraint: None,
                engine_type: "LOOKUP".to_string(),
                options: None,
                confidence: None,
            },
        ],
        Confidence::Catalog,
    );

    let diff = SchemaDiff::diff(&declared, &observed, EngineTarget::Postgres19);
    assert!(
        diff.is_empty(),
        "expected semantic match with zero diff, got: {:#?}",
        diff.changes
    );
}

#[test]
fn table_driven_schema_diff_all_engines_four_buckets_and_sampled_rule() {
    struct EngineCase {
        engine: EngineTarget,
        unsupported_constraint: Option<ConstraintEntry>,
        unsupported_index: Option<IndexEntry>,
        unsupported_prop: Option<(&'static str, FieldType)>,
        supported_constraint: Option<ConstraintEntry>,
        supported_index: Option<IndexEntry>,
    }

    let cases = [
        EngineCase {
            engine: EngineTarget::Postgres19,
            unsupported_constraint: None,
            unsupported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["loc"],
                "POINT",
                None,
                None,
                None,
            )),
            unsupported_prop: None,
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::DuckPgq,
            unsupported_constraint: None,
            unsupported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["loc"],
                "POINT",
                None,
                None,
                None,
            )),
            unsupported_prop: Some(("loc", FieldType::Point)),
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::Age,
            unsupported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            unsupported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
            unsupported_prop: Some(("raw", FieldType::Bytes)),
            supported_constraint: None,
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["bio"],
                "FULLTEXT",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::Neo4jCommunity,
            unsupported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["name"],
                ConstraintKind::Exists,
                None,
                None,
                None,
            )),
            unsupported_index: None,
            unsupported_prop: Some(("meta", FieldType::Map)),
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::Neo4jEnterprise,
            unsupported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["raw"],
                ConstraintKind::Type,
                Some("BYTES"),
                None,
                None,
            )),
            unsupported_index: None,
            unsupported_prop: Some(("meta", FieldType::Map)),
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["id"],
                ConstraintKind::Key,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["loc"],
                "POINT",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::Memgraph,
            unsupported_constraint: Some(c(
                EntityKind::Relationship,
                "KNOWS",
                &["since"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            unsupported_index: Some(ix(
                EntityKind::Relationship,
                "KNOWS",
                &["vec"],
                "VECTOR",
                None,
                None,
                None,
            )),
            unsupported_prop: Some(("raw", FieldType::Bytes)),
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
        },
        EngineCase {
            engine: EngineTarget::FalkorDb,
            unsupported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["age"],
                ConstraintKind::Type,
                Some("INTEGER"),
                None,
                None,
            )),
            unsupported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["loc"],
                "POINT",
                None,
                None,
                None,
            )),
            unsupported_prop: Some(("raw", FieldType::Bytes)),
            supported_constraint: Some(c(
                EntityKind::Node,
                "Person",
                &["email"],
                ConstraintKind::Unique,
                None,
                None,
                None,
            )),
            supported_index: Some(ix(
                EntityKind::Node,
                "Person",
                &["name"],
                "BTREE",
                None,
                None,
                None,
            )),
        },
    ];

    for case in &cases {
        // 1. Additive: new property + supported constraint + supported index.
        let mut decl_props = vec![("id", FieldType::String), ("new_prop", FieldType::String)];
        if let Some((name, ref ft)) = case.unsupported_prop {
            decl_props.push((name, ft.clone()));
        }
        let mut decl_constraints = Vec::new();
        if let Some(ref sc) = case.supported_constraint {
            decl_constraints.push(sc.clone());
        }
        if let Some(ref uc) = case.unsupported_constraint {
            decl_constraints.push(uc.clone());
        }
        let mut decl_indexes = Vec::new();
        if let Some(ref si) = case.supported_index {
            decl_indexes.push(si.clone());
        }
        if let Some(ref ui) = case.unsupported_index {
            decl_indexes.push(ui.clone());
        }

        let declared = doc_with_node(
            "Person",
            decl_props,
            decl_constraints,
            decl_indexes,
            Confidence::Catalog,
        );

        // Observed has `id`, an extra `legacy` property, and an extra catalog index.
        let observed_catalog = doc_with_node(
            "Person",
            vec![("id", FieldType::String), ("legacy", FieldType::Int64)],
            vec![],
            vec![ix(
                EntityKind::Node,
                "Person",
                &["legacy"],
                "FULLTEXT",
                Some("legacy_idx"),
                None,
                Some(Confidence::Catalog),
            )],
            Confidence::Catalog,
        );

        let diff_cat = SchemaDiff::diff(&declared, &observed_catalog, case.engine);
        assert!(
            !diff_cat.additive().is_empty(),
            "{}: expected Additive changes",
            case.engine
        );
        assert!(
            !diff_cat.destructive().is_empty(),
            "{}: expected Destructive changes for catalog extras",
            case.engine
        );
        assert!(
            !diff_cat.unsupported_by_engine().is_empty(),
            "{}: expected UnsupportedByEngine changes",
            case.engine
        );

        // 2. Sampled rule: same observed extras with confidence = Sampled MUST NEVER produce Destructive.
        let observed_sampled = doc_with_node(
            "Person",
            vec![
                ("id", FieldType::Int64), // differs from declared String, but sampled!
                ("legacy", FieldType::Int64),
            ],
            vec![c(
                EntityKind::Node,
                "Person",
                &["legacy"],
                ConstraintKind::Unique,
                None,
                Some("sampled_c"),
                None,
            )],
            vec![ix(
                EntityKind::Node,
                "Person",
                &["legacy"],
                "BTREE",
                Some("sampled_idx"),
                None,
                None,
            )],
            Confidence::Sampled,
        );

        let diff_sampled = SchemaDiff::diff(&declared, &observed_sampled, case.engine);
        assert!(
            !diff_sampled.has_destructive(),
            "{}: sampled facts must NEVER produce Destructive changes, got: {:#?}",
            case.engine,
            diff_sampled.destructive()
        );
        assert!(
            !diff_sampled.unverifiable().is_empty(),
            "{}: expected Unverifiable changes from sampled facts",
            case.engine
        );
    }
}

#[test]
fn point_field_defaults_use_the_driver_point_map_shape() {
    let registry = SchemaRegistry::new();
    let node = NodeSchema::new("Place", vec!["Place".to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
        .with_field(FieldDescriptor::new("geo", FieldType::Point).with_default(
            LiteralValue::Point2D {
                srid: 4326,
                x: 2.35,
                y: 48.85,
            },
        ))
        .with_field(FieldDescriptor::new("cart", FieldType::Point).with_default(
            LiteralValue::Point3D {
                srid: 9157,
                x: 1.5,
                y: 2.5,
                z: 3.5,
            },
        ));
    registry.register_node(node).unwrap();

    let doc = SchemaDocument::from_registry(&registry).to_json_value();
    assert_eq!(
        doc["nodes"][0]["properties"]["geo"]["default"],
        json!({"latitude": 48.85, "longitude": 2.35})
    );
    assert_eq!(
        doc["nodes"][0]["properties"]["cart"]["default"],
        json!({"x": 1.5, "y": 2.5, "z": 3.5})
    );
}
