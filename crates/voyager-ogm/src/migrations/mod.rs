//! Versioned schema migrations engine, `voyager.sum` checksums, guardrails, and drift reports.

pub mod checksum;
pub mod compiler;
pub mod loader;
pub mod model;

#[cfg(test)]
mod tests;

pub use checksum::{
    ChecksumManifest, normalize_checksum, sha256_bytes, sha256_hex, sha256_prefixed,
};
pub use compiler::{
    CompileMigrationOptions, GraphSyncMode, MigrationPlan, PlannedRevision, PlannedStep,
    TargetIdentity, check_plan_guardrails, compile_plan, compute_plan_hash,
    default_database_for_target, resolve_plan_database, resolve_target_identity_for_engine,
};
pub use loader::{
    SqlToken, SqlTokenKind, VOYAGER_SUM_FILENAME, lint_migrations, lint_migrations_with_sum,
    load_migrations_dir, load_voyager_sum, load_voyager_sum_at, order_revisions, resolve_sum_path,
    scan_sql_statements, scan_sql_statements_checked, split_raw_statements,
    split_raw_statements_checked, split_raw_statements_for_dialect,
    split_raw_statements_for_dialect_checked, verify_voyager_sum_at_if_present,
    verify_voyager_sum_if_present, write_voyager_sum, write_voyager_sum_at,
};
pub use model::{
    DriftReport, FullTextStepSpec, LintIssue, LintReport, LintSeverity, LoadedRevision,
    MIGRATION_LOCK_LABEL, MIGRATION_NODE_LABEL, MIGRATION_NODE_LABEL_PREFIX,
    MIGRATION_PG_LOCK_TABLE, MIGRATION_PG_PROGRESS_TABLE, MIGRATION_PG_TABLE,
    MIGRATION_PG_TABLE_PREFIX, MIGRATION_PROGRESS_LABEL, MIGRATION_SCHEMA_VERSION, MigrationChain,
    MigrationDirection, MigrationRevision, MigrationStep, NodeStepSpec, PropertyStepSpec,
    RelationshipStepSpec, StepSafety, filter_schema_document, is_internal_migration_entity,
};
