#![doc = include_str!("../README.md")]
//!
//! ## Modules
//! - [`ast`]: AST node definitions and handle-based memory management.
//! - [`builder`]: Ergonomic fluent query builder API.
//! - [`emitters`]: Multi-dialect query string emitters (openCypher, SQL:2023 PGQ, ISO GQL, Apache AGE).
//! - [`visitor`]: AST Visitor trait and compilation result containers.
//! - [`error`]: Error types and diagnostic reporting.
//! - `arrow`: Apache Arrow bridge (available with the `arrow` feature).
//! - [`bulk`]: Bulk-ingestion plan and statement compilation.
//! - [`cache`]: Compiled-query cache.
//! - [`mod@compile`]: High-level compilation entry points.
//! - `config`: Project configuration discovery and trust (available with the `config` feature).
//! - [`diagnostics`]: Diagnostic codes and metadata.
//! - [`governance`]: Unified statement classification and guardrail evaluation.
//! - [`ident`]: Per-dialect identifier validation and quoting.
//! - `migrations`: Versioned schema migrations engine (available with the `migrations` feature).
//! - [`optimizer`]: AST optimizer and optimization levels.
//! - [`schema`]: Schema registry, constraints, indexes, and conformance reports.
//! - [`schema_diff`]: Schema diffing and engine capability checks.
//! - `schema_ir`: Schema IR v1 types and serialization (available with the `serde` feature).
//! - `spec`: Query Spec v1 AST representation and export (available with the `serde` feature).
//! - [`topology`]: Graph topology extraction.
//! - [`transaction`]: Transactions, savepoints, and units of work.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "arrow")]
#[cfg_attr(docsrs, doc(cfg(feature = "arrow")))]
pub mod arrow;
pub mod ast;
pub mod builder;
pub mod bulk;
pub mod cache;
pub mod compile;
#[cfg(feature = "config")]
#[cfg_attr(docsrs, doc(cfg(feature = "config")))]
pub mod config;
pub mod diagnostics;
pub mod emitters;
pub mod error;
#[cfg(any(feature = "config", feature = "migrations"))]
mod fs_digest;
pub mod governance;
mod guards;
pub mod ident;
#[cfg(feature = "migrations")]
#[cfg_attr(docsrs, doc(cfg(feature = "migrations")))]
pub mod migrations;
pub mod optimizer;
pub mod schema;
pub mod schema_diff;
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
pub mod schema_ir;
mod scope;
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
pub mod spec;
pub mod topology;
pub mod transaction;
pub mod visitor;

pub use ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LabelExpression, LiteralValue,
    MapProjectionElement, NodeHandle, PaginationValue, ProjectionItem, QueryAstArena, QueryClause,
};
pub use builder::{QueryBuilder, SelectInLoadSpec};
pub use cache::{CacheMetrics, CompiledQueryCache, global_query_cache};
pub use compile::{
    CompileInput, CompileOptions, DEFAULT_PGQ_GRAPH, Dialect, compile, compile_with_report,
    engine_guard_refuses,
};
pub use emitters::{
    AgeEmitter, CypherEmitter, DEFAULT_AGE_GRAPH, DEFAULT_FALKORDB_GRAPH, IsoGqlEmitter,
    SUPPORTED_QUERY_DIALECT_ALIASES, SUPPORTED_QUERY_DIALECTS, SqlPgqEmitter, SqlPgqFlavor,
    emit_cypher_drop_node_ddl, emit_cypher_drop_rel_ddl, emit_cypher_node_ddl, emit_cypher_rel_ddl,
    emit_cypher25_drop_graph_type_ddl, emit_cypher25_graph_type_ddl, emit_gql_alter_node_ddl,
    emit_gql_alter_rel_ddl, emit_gql_drop_graph_type_ddl, emit_gql_graph_type_ddl,
    emit_memgraph_drop_node_ddl, emit_memgraph_drop_rel_ddl, emit_memgraph_node_ddl,
    emit_memgraph_rel_ddl, emit_node_constraint_ddl, emit_node_constraint_ddl_with_graph,
    emit_node_drop_constraint_ddl, emit_node_drop_constraint_ddl_with_graph,
    emit_node_drop_index_ddl, emit_node_drop_index_ddl_with_graph, emit_node_index_ddl,
    emit_node_index_ddl_with_graph, emit_node_table_ddl, emit_pgq_drop_property_graph_ddl,
    emit_pgq_drop_property_graph_ddl_with_dialect, emit_pgq_property_graph_ddl,
    emit_pgq_property_graph_ddl_with_dialect, emit_pgq_schema_ddl, emit_rel_constraint_ddl,
    emit_rel_constraint_ddl_with_graph, emit_rel_drop_constraint_ddl,
    emit_rel_drop_constraint_ddl_with_graph, emit_rel_drop_index_ddl,
    emit_rel_drop_index_ddl_with_graph, emit_rel_index_ddl, emit_rel_index_ddl_with_graph,
    emit_rel_table_ddl, emit_table_ddl, field_type_to_sql, field_type_to_sql_field,
    pgq_edge_sequence_name, resolve_edge_surrogate_key_name, unsupported_query_dialect_message,
};
pub use error::{Error, ErrorCode, Result};
pub use optimizer::{AstOptimizer, OptimizationLevel, OptimizationReport, OptimizerRule};
pub use schema::{
    ConformanceDiagnostic, ConformanceReport, DEFAULT_MEMGRAPH_VECTOR_CAPACITY,
    DEFAULT_VECTOR_DIMENSIONS, DdlDialect, DiagnosticSeverity, FieldDescriptor, FieldType,
    FullTextIndexConfig, IndexType, ModelBinding, NodeSchema, RelationshipSchema,
    ResolvedFullTextSearch, SchemaRegistry, SchemaSnapshot, VectorIndexConfig, VectorSimilarity,
    adapt_tantivy_query, canonical_fulltext_index_name, canonical_vector_index_name,
    global_schema_registry, resolve_fulltext_search,
};
pub use schema_diff::{
    DiffChangeKind, DiffSeverity, EngineCapabilities, EngineTarget, TypeEquivalenceClass,
    normalize_index_kind,
};
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
pub use schema_diff::{SchemaChange, SchemaDiff};
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
pub use schema_ir::{
    Confidence, ConstraintEntry, ConstraintKind, DeclaredModelExtras, DeclaredPropertyExtras,
    EntityKind, IndexEntry, NodeEntry, PgqElementKind, PgqElementMapping, PgqPhysicalSchema,
    PropertyEntry, RelationshipEntry, SCHEMA_SPEC_VERSION, SchemaDocument, SchemaSource,
    SourceKind, VectorInfo,
};
pub use topology::{GraphTopology, TopologyEdge, TopologyNode};
pub use transaction::{
    CheckpointState, EntityMutation, Savepoint, Transaction, TransactionState, UnitOfWork,
};
pub use visitor::{AstVisitor, ColumnMeta, CompiledQuery};

/// Voyager OGM engine version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_core_initialization() {
        assert!(!VERSION.is_empty());
    }
}
