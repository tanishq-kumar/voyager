//! DDL dialect alias parity with query compilation (BH-15).
//!
//! Query compilation accepts `duck_pgq`, `postgres_age`, and the other consumer
//! aliases. DDL emitters must accept exactly the same spellings instead of
//! silently falling back to openCypher, and must reject unknown dialects.

use voyager_ogm::DdlDialect;
use voyager_ogm::ErrorCode;
use voyager_ogm::emitters::ddl::{DdlOp, ensure_ddl_supported, parse_table_ddl_dialect};
use voyager_ogm::emitters::{emit_node_index_ddl, emit_pgq_property_graph_ddl_with_dialect};
use voyager_ogm::schema::{FieldDescriptor, FieldType, NodeSchema, VectorSimilarity};

fn indexed_node() -> NodeSchema {
    NodeSchema::new("Article", vec!["Article".to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
        .with_field(FieldDescriptor::new("title", FieldType::String).indexed())
}

fn vector_node() -> NodeSchema {
    NodeSchema::new("VectorArticle", vec!["VectorArticle".to_string()]).with_field(
        FieldDescriptor::new("embedding", FieldType::List(Box::new(FieldType::Float64)))
            .with_vector_index(4, VectorSimilarity::Cosine, Some("idx_embedding".into())),
    )
}

#[test]
fn parse_str_accepts_every_query_dialect_alias() {
    for alias in [
        "cypher",
        "cypher_25",
        "opencypher",
        "neo4j",
        "CYPHER",
        "  Neo4j  ",
    ] {
        assert_eq!(
            DdlDialect::parse_str(alias),
            Some(DdlDialect::Cypher),
            "alias {alias:?}"
        );
    }
    for alias in ["sql", "postgres", "postgresql", "sql_pgq", "pgq"] {
        assert_eq!(
            DdlDialect::parse_str(alias),
            Some(DdlDialect::Sql),
            "alias {alias:?}"
        );
    }
    for alias in ["falkordb", "falkor"] {
        assert_eq!(
            DdlDialect::parse_str(alias),
            Some(DdlDialect::FalkorDb),
            "alias {alias:?}"
        );
    }
    for alias in ["age", "apache_age", "postgres_age"] {
        assert_eq!(
            DdlDialect::parse_str(alias),
            Some(DdlDialect::Age),
            "alias {alias:?}"
        );
    }
    assert_eq!(
        DdlDialect::parse_str("memgraph"),
        Some(DdlDialect::Memgraph)
    );
    for alias in ["duckdb", "duckpgq", "duck_pgq", "DUCK_PGQ"] {
        assert_eq!(
            DdlDialect::parse_str(alias),
            Some(DdlDialect::DuckDb),
            "alias {alias:?}"
        );
    }
}

#[test]
fn ensure_ddl_supported_routes_aliases_to_the_same_family() {
    for alias in ["cypher", "cypher_25", "opencypher", "neo4j"] {
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
            DdlDialect::Cypher
        );
    }
    for alias in ["sql", "postgres", "postgresql", "sql_pgq", "pgq"] {
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
            DdlDialect::Sql
        );
    }
    for alias in ["duckdb", "duckpgq", "duck_pgq"] {
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
            DdlDialect::DuckDb
        );
    }
    assert_eq!(
        ensure_ddl_supported("memgraph", DdlOp::CreateConstraint).unwrap(),
        DdlDialect::Memgraph
    );
    for alias in ["falkordb", "falkor"] {
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
            DdlDialect::FalkorDb
        );
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateConstraint).unwrap(),
            DdlDialect::FalkorDb
        );
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::DropConstraint).unwrap(),
            DdlDialect::FalkorDb
        );
    }
    for alias in ["age", "apache_age", "postgres_age"] {
        assert_eq!(
            ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
            DdlDialect::Age
        );
        assert!(ensure_ddl_supported(alias, DdlOp::CreateConstraint).is_err());
    }
}

#[test]
fn ensure_ddl_supported_rejects_unknown_dialects() {
    for dialect in ["bogus", "gql", "iso_gql", ""] {
        let err = ensure_ddl_supported(dialect, DdlOp::CreateIndex)
            .expect_err("unknown DDL dialects must not fall back to Cypher");
        let message = err.to_string();
        assert!(
            message.contains("DDL generation"),
            "unexpected message for {dialect:?}: {message}"
        );
    }
}

#[test]
fn table_ddl_parses_the_shared_alias_table() {
    for alias in ["sql", "postgres", "postgresql", "sql_pgq", "pgq"] {
        assert_eq!(
            parse_table_ddl_dialect(alias).unwrap(),
            DdlDialect::Sql,
            "alias {alias:?}"
        );
    }
    for alias in ["duckdb", "duckpgq", "duck_pgq"] {
        assert_eq!(
            parse_table_ddl_dialect(alias).unwrap(),
            DdlDialect::DuckDb,
            "alias {alias:?}"
        );
    }
    assert!(parse_table_ddl_dialect("postgres_age").is_err());
    assert!(parse_table_ddl_dialect("bogus").is_err());
}

#[test]
fn duck_pgq_alias_emits_identical_duckdb_ddl() {
    let node = indexed_node();
    let duckdb = emit_node_index_ddl(&node, "duckdb").unwrap();
    let alias = emit_node_index_ddl(&node, "duck_pgq").unwrap();
    assert_eq!(alias, duckdb);
    assert!(
        alias
            .iter()
            .any(|s| s.contains("CREATE INDEX IF NOT EXISTS"))
    );

    let nodes = [&node];
    let duckdb_graph =
        emit_pgq_property_graph_ddl_with_dialect("zz_graph", &nodes, &[], "duckdb").unwrap();
    let alias_graph =
        emit_pgq_property_graph_ddl_with_dialect("zz_graph", &nodes, &[], "duck_pgq").unwrap();
    assert_eq!(alias_graph, duckdb_graph);
    assert!(!alias_graph.contains("KEY ("));
    assert!(!alias_graph.contains("PROPERTIES ("));
}

#[test]
fn postgres_age_alias_emits_identical_age_ddl() {
    let node = vector_node();
    let age_err = emit_node_index_ddl(&node, "age").unwrap_err();
    let alias_err = emit_node_index_ddl(&node, "postgres_age").unwrap_err();
    assert_eq!(alias_err.to_string(), age_err.to_string());
    assert!(age_err.to_string().contains("vector indexes"));
}

#[test]
fn duckpgq_ddl_refuses_quoted_graph_names() {
    let node = indexed_node();
    let nodes = [&node];
    for dialect in ["duckdb", "duckpgq", "duck_pgq"] {
        for graph_name in ["zz'graph", "zz\"graph", "zz`graph"] {
            let err = emit_pgq_property_graph_ddl_with_dialect(graph_name, &nodes, &[], dialect)
                .expect_err("quoted DuckPGQ graph name must be refused");
            assert_eq!(err.code(), ErrorCode::InvalidInput);
            let message = err.to_string();
            assert!(message.contains("DuckPGQ"), "{message}");
            assert!(message.contains("quote"), "{message}");
        }
    }
    assert!(emit_pgq_property_graph_ddl_with_dialect("zz'graph", &nodes, &[], "postgres").is_ok());
    for dialect in ["duckdb", "duckpgq", "duck_pgq"] {
        for graph_name in ["zz'graph", "zz\"graph", "zz`graph"] {
            let err =
                voyager_ogm::emit_pgq_drop_property_graph_ddl_with_dialect(graph_name, dialect)
                    .expect_err("quoted DuckPGQ drop graph name must be refused");
            assert_eq!(err.code(), ErrorCode::InvalidInput);
            assert!(err.to_string().contains("quote"), "{err}");
        }
    }
    assert!(
        voyager_ogm::emit_pgq_drop_property_graph_ddl_with_dialect("zz'graph", "postgres").is_ok()
    );
}

#[test]
fn emitters_reject_unknown_dialects_instead_of_emitting_cypher() {
    let node = indexed_node();
    assert!(emit_node_index_ddl(&node, "bogus").is_err());
    assert!(emit_node_index_ddl(&node, "gql").is_err());

    let nodes = [&node];
    assert!(emit_pgq_property_graph_ddl_with_dialect("zz_graph", &nodes, &[], "bogus").is_err());
    assert!(emit_pgq_property_graph_ddl_with_dialect("zz_graph", &nodes, &[], "gql").is_err());
}
