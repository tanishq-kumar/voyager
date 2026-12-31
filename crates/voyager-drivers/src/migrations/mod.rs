//! Database-backed migration runner, lease locking, per-step progress (`--resume`),
//! and live drift reporting.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::Instrument as _;
use tracing::instrument::WithSubscriber as _;
use url::Url;
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, TokenKind};
use voyager_ogm::Error;
use voyager_ogm::migrations::{
    CompileMigrationOptions, DriftReport, MIGRATION_LOCK_LABEL, MIGRATION_NODE_LABEL,
    MIGRATION_PG_LOCK_TABLE, MIGRATION_PG_PROGRESS_TABLE, MIGRATION_PG_TABLE,
    MIGRATION_PROGRESS_LABEL, MigrationChain, MigrationDirection, MigrationPlan,
    check_plan_guardrails, compile_plan, compute_plan_hash, load_migrations_dir,
    load_voyager_sum_at, reclassify_plan_for_scs, resolve_sum_path,
    resolve_target_identity_for_engine, sha256_hex, verify_voyager_sum_at_if_present,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::schema_ir::{Confidence, SchemaDocument, SchemaSource};

use crate::client::{ConnectOptions, connect_any_with_options};
use crate::engine::{AsyncConnection, ExecuteOptions, QueryResult, ResultMode};
use crate::error::{NetError, Result};
use crate::introspect::{IntrospectOptions, introspect};
use crate::params::ParamValue;
use crate::redact::redact_connection_credentials;
use crate::uri::{DatabaseProtocol, ParsedUri};
use crate::value::ResultValue;

/// Default lease TTL for migration locks (5 minutes).
pub const DEFAULT_LOCK_TTL_SECONDS: u64 = 300;
/// Minimum sensible lease TTL for migration locks (2 seconds).
///
/// `0` and `1` are rejected because heartbeat renewal and clock jitter require a positive window.
pub const MIN_LOCK_TTL_SECONDS: u64 = 2;

/// Applied revision record stored in `:__VoyagerMigration` or `__voyager_migrations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AppliedMigration {
    /// Revision identifier.
    pub id: String,
    /// Parent revision id.
    pub parent: Option<String>,
    /// Recorded SHA-256 checksum (`sha256:<hex>`).
    pub checksum: String,
    /// Unix epoch milliseconds when applied.
    pub applied_at_ms: i64,
    /// Monotonically increasing application sequence number (prevents same-ms ordering ambiguity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

/// In-progress or failed revision checkpoint for `--resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MigrationProgress {
    /// Revision id currently in progress or failed.
    pub revision_id: String,
    /// `upgrade` or `downgrade`.
    pub direction: MigrationDirection,
    /// SHA-256 checksum of the revision when execution started (pinned on `--resume`).
    #[serde(default)]
    pub checksum: String,
    /// Database head revision when this revision began (pinned on `--resume`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_revision: Option<String>,
    /// Target revision of the run (pinned on `--resume`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_revision: Option<String>,
    /// Plan hash of the interrupted run.
    pub plan_hash: String,
    /// Number of completed steps (`0..=total_steps`).
    pub completed_steps: usize,
    /// Total steps in the revision.
    pub total_steps: usize,
    /// `"applying"`, `"in_progress"`, `"bookkeeping_pending"`, or `"failed"`.
    pub status: String,
    /// Last error message if `status == "failed"` or `"bookkeeping_pending"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Unix epoch milliseconds when updated.
    pub updated_at_ms: i64,
}

/// Current migration status returned by `status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MigrationStatus {
    /// Detected database engine profile.
    #[serde(rename = "engine_target")]
    pub engine: EngineTarget,
    /// Applied revisions recorded in the database.
    pub applied: Vec<AppliedMigration>,
    /// Current head revision in the database (`None` when none applied).
    pub current_revision: Option<String>,
    /// Ordered pending revision ids on disk.
    pub pending: Vec<String>,
    /// Latest revision id on disk (`None` when directory is empty).
    pub head_revision: Option<String>,
    /// Recorded interrupted/failed run progress if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<MigrationProgress>,
    /// Whether `voyager.sum` was present on disk.
    pub checksum_manifest_present: bool,
    /// Any checksum mismatch messages against `voyager.sum` or database records.
    pub checksum_errors: Vec<String>,
    /// Optional drift report when a declared schema was provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<DriftReport>,
}

/// Options for executing `upgrade` (`apply`), `downgrade`, or `plan`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MigrationRunOptions {
    /// Directory containing migration files and optional `voyager.sum`.
    pub migrations_dir: PathBuf,
    /// Optional explicit checksum manifest path (defaults to `<migrations_dir>/voyager.sum`).
    pub sum_file: Option<PathBuf>,
    /// Target revision id (`None` = head for upgrade, 1-step or base for downgrade).
    pub to: Option<String>,
    /// When `true`, computes and returns the plan without acquiring a lock or mutating the DB.
    pub dry_run: bool,
    /// Require the computed plan hash to match this value.
    pub plan_hash: Option<String>,
    /// Continue an interrupted/failed run from its recorded step progress.
    pub resume: bool,
    /// Refuse all changes (`read_only` mode).
    pub read_only: bool,
    /// Refuse destructive steps unless `allow_destructive` is true.
    pub protected: bool,
    /// Explicitly allow destructive steps in `protected` mode.
    pub allow_destructive: bool,
    /// Scoped approvals (`<rev>:<idx>:<digest12>`) allowing specific destructive steps under protected mode.
    pub allow_destructive_steps: Vec<String>,
    /// Allow skipping engine-unsupported constructs (such as Enterprise-only constraints on Neo4j Community).
    pub allow_unsupported: bool,
    /// Optional graph name override (FalkorDB, PostgreSQL SQL/PGQ, Apache AGE).
    pub graph_name: Option<String>,
    /// Optional target database override (from profile `database` or CLI).
    pub database: Option<String>,
    /// Optional target dialect override (e.g. `"age"` on a `postgresql://` URI).
    pub dialect: Option<String>,
    /// Lease lock TTL in seconds.
    pub lock_ttl_seconds: u64,
    /// Optional explicit lock owner identifier (for testing or orchestration).
    pub owner_id: Option<String>,
}

impl Default for MigrationRunOptions {
    fn default() -> Self {
        Self {
            migrations_dir: PathBuf::from("migrations"),
            sum_file: None,
            to: None,
            dry_run: false,
            plan_hash: None,
            resume: false,
            read_only: false,
            protected: false,
            allow_destructive: false,
            allow_destructive_steps: Vec::new(),
            allow_unsupported: false,
            graph_name: None,
            database: None,
            dialect: None,
            lock_ttl_seconds: DEFAULT_LOCK_TTL_SECONDS,
            owner_id: None,
        }
    }
}

impl MigrationRunOptions {
    /// Creates default migration execution options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the directory containing migration files.
    pub fn with_migrations_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.migrations_dir = dir.into();
        self
    }

    /// Sets an explicit checksum manifest path.
    pub fn with_sum_file(mut self, sum_file: Option<PathBuf>) -> Self {
        self.sum_file = sum_file;
        self
    }

    /// Sets the target revision id.
    pub fn with_to(mut self, to: Option<String>) -> Self {
        self.to = to;
        self
    }

    /// Sets dry-run mode.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Sets the required `plan_hash` match.
    pub fn with_plan_hash(mut self, plan_hash: Option<String>) -> Self {
        self.plan_hash = plan_hash;
        self
    }

    /// Enables or disables `--resume`.
    pub fn with_resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    /// Enables or disables read-only mode.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Enables or disables protected mode.
    pub fn with_protected(mut self, protected: bool) -> Self {
        self.protected = protected;
        self
    }

    /// Configures whether destructive steps are allowed in protected mode.
    pub fn with_allow_destructive(mut self, allow_destructive: bool) -> Self {
        self.allow_destructive = allow_destructive;
        self
    }

    /// Approves specific destructive steps formatted as `<rev>:<idx>:<digest12>`.
    pub fn with_allow_destructive_steps(mut self, steps: Vec<String>) -> Self {
        self.allow_destructive_steps = steps;
        self
    }

    /// Configures whether engine-unsupported constructs are skipped with warnings.
    pub fn with_allow_unsupported(mut self, allow_unsupported: bool) -> Self {
        self.allow_unsupported = allow_unsupported;
        self
    }

    /// Sets the optional graph name override.
    pub fn with_graph_name(mut self, graph_name: Option<String>) -> Self {
        self.graph_name = graph_name;
        self
    }

    /// Sets the optional target database override.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }

    /// Sets the optional target dialect override.
    pub fn with_dialect(mut self, dialect: Option<String>) -> Self {
        self.dialect = dialect;
        self
    }

    /// Sets the lease lock TTL in seconds.
    pub fn with_lock_ttl_seconds(mut self, lock_ttl_seconds: u64) -> Self {
        self.lock_ttl_seconds = lock_ttl_seconds;
        self
    }

    /// Sets an explicit lock owner identifier.
    pub fn with_owner_id(mut self, owner_id: Option<String>) -> Self {
        self.owner_id = owner_id;
        self
    }
}

/// Execution timing for a single applied or rolled-back revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AppliedRevisionTiming {
    /// Revision identifier.
    pub id: String,
    /// Elapsed wall-clock execution duration in milliseconds.
    pub duration_ms: u64,
}

/// Result returned by `upgrade` / `downgrade` (and `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MigrationApplyResult {
    /// `upgrade` or `downgrade`.
    pub direction: MigrationDirection,
    /// Target engine profile.
    #[serde(rename = "engine_target")]
    pub engine: EngineTarget,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Exact compiled plan.
    pub plan: MigrationPlan,
    /// Revisions actually applied/rolled back in this call.
    pub applied_revisions: Vec<String>,
    /// Per-revision execution timings in milliseconds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revision_durations: Vec<AppliedRevisionTiming>,
    /// Number of DDL/SQL/Cypher statements executed.
    pub executed_statements: usize,
    /// Step index resumed from when `--resume` continued an interrupted run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_step: Option<usize>,
    /// Database head revision after this run.
    pub current_revision: Option<String>,
}

/// Options for live schema drift detection.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DriftOptions {
    /// Maximum sampled entities per label/relationship type for graph engines.
    pub sample_size: usize,
    /// Optional label/type prefix filter (useful on shared multi-tenant databases).
    pub label_prefix: Option<String>,
    /// Optional graph name override.
    pub graph_name: Option<String>,
    /// Optional target database override.
    pub database: Option<String>,
    /// Optional target dialect override (e.g. `"age"`).
    pub dialect: Option<String>,
    /// Optional explicit checksum manifest path (defaults to `<migrations_dir>/voyager.sum`).
    pub sum_file: Option<PathBuf>,
}

impl Default for DriftOptions {
    fn default() -> Self {
        Self {
            sample_size: crate::introspect::DEFAULT_SAMPLE_SIZE,
            label_prefix: None,
            graph_name: None,
            database: None,
            dialect: None,
            sum_file: None,
        }
    }
}

/// Strips `Core compiler error: ` wrapper prefix for user-facing messages.
pub fn describe_error(error: &NetError) -> String {
    match error {
        NetError::CoreError(inner) => inner.to_string(),
        other => other.to_string(),
    }
}

fn is_pg_snippet_line(trimmed_start: &str) -> bool {
    let upper = trimmed_start.to_ascii_uppercase();
    if let Some(after) = upper.strip_prefix("LINE ") {
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && after[digits.len()..].starts_with(':') {
            return true;
        }
    }
    if upper.starts_with("QUERY:") || upper.starts_with("CONTEXT:") {
        return true;
    }
    let trimmed = trimmed_start.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| c == '^')
}

fn is_english_contraction(chars: &[char], i: usize) -> bool {
    let len = chars.len();
    i > 0
        && chars[i - 1].is_ascii_alphabetic()
        && !(matches!(chars[i - 1], 'E' | 'e' | 'N' | 'n')
            && (i == 1 || !chars[i - 2].is_ascii_alphanumeric()))
        && i + 1 < len
        && chars[i + 1].is_ascii_alphabetic()
        && {
            let has_closing = chars[i + 1..].contains(&'\'');
            !has_closing || (i + 2 < len && !chars[i + 2].is_ascii_alphanumeric()) || i + 2 == len
        }
}

fn unterminated_dollar_tag_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    if bytes.get(1) == Some(&b'$') {
        return Some(2);
    }
    let (end, _) = bytes
        .iter()
        .enumerate()
        .skip(2)
        .find(|(_, b)| **b == b'$')?;
    let tag = &text[..=end];
    // Delegate tag recognition to the shared PostgreSQL lexer so non-ASCII tags
    // (`$é$`, `$täg$`) are accepted exactly as PostgreSQL accepts them.
    voyager_lex::is_pg_dollar_tag(tag).then_some(end + 1)
}

const SQL_IDENTIFIER_SHAPE_KEYWORDS: &[&str] = &[
    "relation",
    "column",
    "table",
    "constraint",
    "index",
    "schema",
    "function",
    "type",
    "database",
    "role",
    "graph",
    "label",
];

fn is_allowlisted_sql_identifier_position(chars: &[char], quote_idx: usize) -> bool {
    let mut ws = quote_idx;
    while ws > 0 && chars[ws - 1].is_ascii_whitespace() {
        ws -= 1;
    }
    if ws == quote_idx || ws == 0 {
        return false;
    }
    let mut word_start = ws;
    while word_start > 0
        && (chars[word_start - 1].is_ascii_alphanumeric() || chars[word_start - 1] == '_')
    {
        word_start -= 1;
    }
    if word_start == ws {
        return false;
    }
    let word: String = chars[word_start..ws]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    SQL_IDENTIFIER_SHAPE_KEYWORDS.contains(&word.as_str())
}

fn prefixed_literal_extension(
    text: &str,
    token_start: usize,
    token_text: &str,
    kind: TokenKind,
    dialect: DialectConfig,
) -> Option<(usize, bool)> {
    if !matches!(
        kind,
        TokenKind::UnicodeStringLit | TokenKind::BitStringLit | TokenKind::HexStringLit
    ) {
        return None;
    }
    let quote_idx = token_text.find('\'')?;
    let opening_abs = token_start + quote_idx;
    let mut plain_dialect = dialect;
    plain_dialect.sql_prefixed_literals = false;
    let tok = Lexer::new(&text[opening_abs..], plain_dialect).next_token()?;
    let extended_end = opening_abs + tok.span.end as usize;
    let closed = match tok.kind {
        TokenKind::StringLit => true,
        TokenKind::Error(LexErrorKind::UnterminatedString) => false,
        _ => return None,
    };
    if extended_end > token_start + token_text.len() {
        Some((extended_end, closed))
    } else {
        None
    }
}

fn split_comment_token(token_text: &str, kind: TokenKind) -> (&str, &str, &str) {
    if matches!(kind, TokenKind::LineComment) {
        let marker = token_text.get(..2).unwrap_or(token_text);
        (marker, &token_text[marker.len()..], "")
    } else if token_text.len() >= 4 && token_text.ends_with("*/") {
        ("/*", &token_text[2..token_text.len() - 2], "*/")
    } else {
        let body = token_text.get(2..).unwrap_or("");
        (token_text.get(..2).unwrap_or(""), body, "")
    }
}

#[derive(Debug, Clone, Copy)]
struct MaskEdit {
    start: usize,
    end: usize,
}

fn push_mask_edit(edits: &mut Vec<MaskEdit>, start: usize, end: usize) {
    if start <= end {
        edits.push(MaskEdit { start, end });
    }
}

fn render_mask_edits(line: &str, edits: &[MaskEdit]) -> String {
    if edits.is_empty() {
        return line.to_string();
    }
    let mut ranges: Vec<(usize, usize)> = edits
        .iter()
        .filter(|edit| edit.end > edit.start)
        .map(|edit| (edit.start, edit.end))
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    let mut inserts: Vec<usize> = edits
        .iter()
        .filter(|edit| edit.start == edit.end)
        .map(|edit| edit.start)
        .collect();
    inserts.sort_unstable();
    inserts.dedup();
    inserts.retain(|&point| {
        !merged
            .iter()
            .any(|&(start, end)| point >= start && point <= end)
    });

    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    let mut range_idx = 0usize;
    let mut insert_idx = 0usize;
    while range_idx < merged.len() || insert_idx < inserts.len() {
        let next_range = merged
            .get(range_idx)
            .map(|&(start, _)| start)
            .unwrap_or(usize::MAX);
        let next_insert = inserts.get(insert_idx).copied().unwrap_or(usize::MAX);
        let pos = next_range.min(next_insert);
        if pos > cursor {
            out.push_str(&line[cursor..pos]);
            cursor = pos;
        }
        while insert_idx < inserts.len() && inserts[insert_idx] == pos {
            out.push_str("***");
            insert_idx += 1;
        }
        while range_idx < merged.len() && merged[range_idx].0 == pos {
            out.push_str("***");
            cursor = merged[range_idx].1;
            range_idx += 1;
        }
    }
    if cursor < line.len() {
        out.push_str(&line[cursor..]);
    }
    out
}

fn sql_redaction_dialect(mut dialect: DialectConfig) -> DialectConfig {
    // Mask `$tag$`/`$$` glued to an unquoted identifier, matching the previous
    // hand-written `$` scanner.
    dialect.dollar_in_ident_cont = false;
    dialect
}

#[derive(Clone, Copy)]
struct RedactContext<'a> {
    line_chars: &'a [char],
    dialect: DialectConfig,
    is_sql: bool,
    in_comment: bool,
}

struct FragView {
    base_byte: usize,
}

struct TokenSite<'a> {
    view: &'a FragView,
    start: usize,
    text: &'a str,
    char_start: usize,
    kind: TokenKind,
}

fn quoted_ident_inner_has_dollar(inner: &[char]) -> bool {
    (0..inner.len()).any(|k| dollar_quote_tag_end(inner, k).is_some())
}

fn quoted_ident_inner_has_single_literal(inner: &[char]) -> bool {
    inner.first() == Some(&'\'')
        || inner
            .iter()
            .enumerate()
            .filter(|(k, c)| **c == '\'' && !is_english_contraction(inner, *k))
            .count()
            >= 2
}

fn collect_quoted_ident_edits(
    site: &TokenSite<'_>,
    closed: bool,
    ctx: &RedactContext<'_>,
    edits: &mut Vec<MaskEdit>,
) {
    let token_text = site.text;
    let quote_idx = token_text.find('"').unwrap_or(0);
    let open_abs = site.view.base_byte + site.start + quote_idx;
    let token_end_abs = site.view.base_byte + site.start + token_text.len();
    if !closed || token_text.len() < quote_idx + 2 {
        push_mask_edit(edits, open_abs + 1, token_end_abs);
        return;
    }
    if ctx.is_sql && !ctx.in_comment {
        let quote_char_idx = site.char_start + token_text[..quote_idx].chars().count();
        let inner: Vec<char> = token_text[quote_idx + 1..token_text.len() - 1]
            .chars()
            .collect();
        if is_allowlisted_sql_identifier_position(ctx.line_chars, quote_char_idx)
            && !quoted_ident_inner_has_dollar(&inner)
            && !quoted_ident_inner_has_single_literal(&inner)
        {
            return;
        }
    }
    push_mask_edit(edits, open_abs + 1, token_end_abs - 1);
}

fn collect_token_edits(
    site: &TokenSite<'_>,
    ctx: &RedactContext<'_>,
    active_dollar_tag: &mut Option<String>,
    edits: &mut Vec<MaskEdit>,
) {
    let token_text = site.text;
    let kind = site.kind;
    let token_start_abs = site.view.base_byte + site.start;
    let token_end_abs = token_start_abs + token_text.len();
    if !ctx.is_sql {
        match kind {
            TokenKind::StringLit => {
                let quote = if token_text.starts_with('"') {
                    '"'
                } else {
                    '\''
                };
                let quote_idx = token_text.find(quote).unwrap_or(0);
                let open_abs = token_start_abs + quote_idx;
                let inner_end = if token_text.len() >= quote_idx + 2 {
                    token_end_abs - 1
                } else {
                    token_end_abs
                };
                push_mask_edit(edits, open_abs + 1, inner_end);
            }
            TokenKind::Error(LexErrorKind::UnterminatedString) => {
                let quote = if token_text.starts_with('"') {
                    '"'
                } else {
                    '\''
                };
                let quote_idx = token_text.find(quote).unwrap_or(0);
                let open_abs = token_start_abs + quote_idx;
                push_mask_edit(edits, open_abs + 1, token_end_abs);
            }
            _ => {}
        }
        return;
    }
    match kind {
        TokenKind::StringLit
        | TokenKind::EscapeStringLit
        | TokenKind::UnicodeStringLit
        | TokenKind::BitStringLit
        | TokenKind::HexStringLit
        | TokenKind::NationalStringLit => {
            let quote_idx = token_text.find('\'').unwrap_or(0);
            let open_abs = token_start_abs + quote_idx;
            let inner_end = if token_text.len() >= quote_idx + 2 {
                token_end_abs - 1
            } else {
                token_end_abs
            };
            push_mask_edit(edits, open_abs + 1, inner_end);
        }
        TokenKind::Error(LexErrorKind::UnterminatedString) => {
            let quote_idx = token_text.find('\'').unwrap_or(0);
            let open_abs = token_start_abs + quote_idx;
            push_mask_edit(edits, open_abs + 1, token_end_abs);
        }
        TokenKind::DollarStringLit { tag_len } => {
            let tag_len = tag_len as usize;
            if tag_len > 0 && token_text.len() >= 2 * tag_len {
                push_mask_edit(edits, token_start_abs + tag_len, token_end_abs - tag_len);
            }
        }
        TokenKind::Error(LexErrorKind::UnterminatedDollarQuote) => {
            let tag_len = unterminated_dollar_tag_len(token_text).unwrap_or(1);
            let open = token_text.get(..tag_len).unwrap_or("$");
            *active_dollar_tag = Some(open.to_string());
            push_mask_edit(edits, token_start_abs + tag_len, token_end_abs);
        }
        TokenKind::QuotedIdent => collect_quoted_ident_edits(site, true, ctx, edits),
        TokenKind::Error(LexErrorKind::UnterminatedQuotedIdent) => {
            collect_quoted_ident_edits(site, false, ctx, edits)
        }
        _ => {}
    }
}

fn redact_fragment_edits(
    frag: &str,
    base_byte: usize,
    base_char: usize,
    ctx: &RedactContext<'_>,
    active_dollar_tag: &mut Option<String>,
    edits: &mut Vec<MaskEdit>,
) {
    let view = FragView { base_byte };
    let mut pos = 0usize;
    'outer: while pos < frag.len() {
        let mut lexer = Lexer::new(&frag[pos..], ctx.dialect);
        while let Some(tok) = lexer.next_token() {
            let start = pos + tok.span.start as usize;
            let end = pos + tok.span.end as usize;
            let token_text = &frag[start..end];
            let token_char_start = base_char + frag[..start].chars().count();
            if matches!(
                tok.kind,
                TokenKind::StringLit | TokenKind::Error(LexErrorKind::UnterminatedString)
            ) && token_text.starts_with('\'')
                && is_english_contraction(ctx.line_chars, token_char_start)
            {
                pos = start + 1;
                continue 'outer;
            }
            if let Some((extended_end, closed)) =
                prefixed_literal_extension(frag, start, token_text, tok.kind, ctx.dialect)
            {
                let quote_idx = token_text.find('\'').unwrap_or(0);
                let open_quote_abs = base_byte + start + quote_idx;
                let extended_end_abs = base_byte + extended_end;
                let mask_end = if closed {
                    extended_end_abs.saturating_sub(1)
                } else {
                    extended_end_abs
                };
                push_mask_edit(edits, open_quote_abs + 1, mask_end);
                pos = extended_end;
                continue 'outer;
            }
            match tok.kind {
                TokenKind::LineComment
                | TokenKind::BlockComment { .. }
                | TokenKind::Error(LexErrorKind::UnterminatedBlockComment) => {
                    let (marker, inner, _suffix) = split_comment_token(token_text, tok.kind);
                    let inner_rel_start = start + marker.len();
                    let inner_base_byte = base_byte + inner_rel_start;
                    let inner_base_char = base_char + frag[..inner_rel_start].chars().count();
                    let inner_ctx = RedactContext {
                        in_comment: true,
                        ..*ctx
                    };
                    redact_fragment_edits(
                        inner,
                        inner_base_byte,
                        inner_base_char,
                        &inner_ctx,
                        active_dollar_tag,
                        edits,
                    );
                    if active_dollar_tag.is_some() {
                        // A dollar quote opened inside the comment consumes the rest of
                        // the line until its closing tag.
                        if ctx.is_sql {
                            let cont_rel_start = end;
                            let cont_base_byte = base_byte + cont_rel_start;
                            let cont_base_char = base_char + frag[..cont_rel_start].chars().count();
                            redact_sql_continuation_edits(
                                &frag[cont_rel_start..],
                                cont_base_byte,
                                cont_base_char,
                                &inner_ctx,
                                active_dollar_tag,
                                edits,
                            );
                        }
                        break 'outer;
                    }
                }
                _ => {
                    let site = TokenSite {
                        view: &view,
                        start,
                        text: token_text,
                        char_start: token_char_start,
                        kind: tok.kind,
                    };
                    collect_token_edits(&site, ctx, active_dollar_tag, edits);
                    if active_dollar_tag.is_some() {
                        break 'outer;
                    }
                }
            }
        }
        break 'outer;
    }
}

fn redact_sql_continuation_edits(
    line: &str,
    base_byte: usize,
    base_char: usize,
    ctx: &RedactContext<'_>,
    active_dollar_tag: &mut Option<String>,
    edits: &mut Vec<MaskEdit>,
) {
    let Some(tag) = active_dollar_tag.clone() else {
        redact_fragment_edits(line, base_byte, base_char, ctx, active_dollar_tag, edits);
        return;
    };
    let combined = format!("{tag}{line}");
    let mut lexer = Lexer::new(&combined, ctx.dialect);
    if let Some(tok) = lexer.next_token()
        && tok.span.start == 0
        && matches!(tok.kind, TokenKind::DollarStringLit { .. })
    {
        let end = tok.span.end as usize;
        let tag_len = tag.len();
        if end >= 2 * tag_len {
            let closing_start = end - 2 * tag_len;
            let remainder_start = end - tag_len;
            if remainder_start <= line.len() && closing_start <= remainder_start {
                if closing_start > 0 {
                    push_mask_edit(edits, base_byte, base_byte + closing_start);
                }
                *active_dollar_tag = None;
                let remainder_base_byte = base_byte + remainder_start;
                let remainder_base_char = base_char + line[..remainder_start].chars().count();
                redact_fragment_edits(
                    &line[remainder_start..],
                    remainder_base_byte,
                    remainder_base_char,
                    ctx,
                    active_dollar_tag,
                    edits,
                );
                return;
            }
        }
    }
    if !line.is_empty() {
        push_mask_edit(edits, base_byte, base_byte + line.len());
    }
}

#[derive(Default)]
struct SqlLexLineState {
    scs_off: Option<String>,
    scs_on: Option<String>,
}

fn dollar_quote_tag_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'$') {
        return None;
    }
    let len = chars.len();
    if start + 1 < len && chars[start + 1] == '$' {
        return Some(start + 2);
    }
    let end = (start + 2..len).find(|&i| chars[i] == '$')?;
    let tag: String = chars[start..=end].iter().collect();
    // Delegate tag recognition to the shared PostgreSQL lexer so non-ASCII tags
    // (`$é$`, `$täg$`) are accepted exactly as PostgreSQL accepts them.
    voyager_lex::is_pg_dollar_tag(&tag).then_some(end + 1)
}

// First stage: the previous hand-written redaction pipeline, kept equivalent to the previous
// release so its output (call it O) is exactly what callers saw before this change. The second
// stage masks additional lexer-visible literal spans in O and never restores anything, so every
// character visible in the final output is visible in O: nothing the previous pipeline masked
// can reappear.
fn redact_sql_span(
    chars: &[char],
    active_dollar_tag: &mut Option<Vec<char>>,
    allow_identifier_shapes: bool,
) -> String {
    let len = chars.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    if let Some(tag) = active_dollar_tag.clone() {
        let mut j = 0;
        let mut closed = false;
        while j < len {
            if chars[j..].starts_with(&tag) {
                for &t in &tag {
                    out.push(t);
                }
                i = j + tag.len();
                closed = true;
                *active_dollar_tag = None;
                break;
            }
            j += 1;
        }
        if !closed {
            return String::new();
        }
    }

    while i < len {
        let ch = chars[i];
        if ch == '\'' {
            if is_english_contraction(chars, i) {
                out.push(ch);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if chars[j] == '\'' {
                    if j + 1 < len && chars[j + 1] == '\'' {
                        j += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                j += 1;
            }
            out.push_str("'***");
            if closed {
                out.push('\'');
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        if ch == '$'
            && let Some(tag_end) = dollar_quote_tag_end(chars, i)
        {
            let tag: Vec<char> = chars[i..tag_end].to_vec();
            for &t in &tag {
                out.push(t);
            }
            out.push_str("***");
            let mut j = tag_end;
            let mut closed = false;
            while j < len {
                if chars[j..].starts_with(&tag) {
                    for &t in &tag {
                        out.push(t);
                    }
                    i = j + tag.len();
                    closed = true;
                    break;
                }
                j += 1;
            }
            if !closed {
                *active_dollar_tag = Some(tag);
                i = len;
            }
            continue;
        }
        if ch == '"' {
            // Keep SQL "..." tokens only when they appear in an identifier position of a known
            // PostgreSQL message shape (outside Detail:/Hint:); mask every other double-quoted token.
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '"' {
                    if j + 1 < len && chars[j + 1] == '"' {
                        j += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                j += 1;
            }
            let inner_end = if closed { j } else { len };
            let inner = &chars[i + 1..inner_end];
            let has_dollar = (0..inner.len()).any(|k| dollar_quote_tag_end(inner, k).is_some());
            let has_single_literal = inner.first() == Some(&'\'')
                || inner
                    .iter()
                    .enumerate()
                    .filter(|(k, c)| **c == '\'' && !is_english_contraction(inner, *k))
                    .count()
                    >= 2;
            let keep_identifier = allow_identifier_shapes
                && is_allowlisted_sql_identifier_position(chars, i)
                && !has_dollar
                && !has_single_literal;
            out.push('"');
            if keep_identifier {
                for &c in inner {
                    out.push(c);
                }
            } else {
                out.push_str("***");
            }
            if closed {
                out.push('"');
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn scan_balanced_paren_end(chars: &[char], open_idx: usize) -> usize {
    let len = chars.len();
    let mut depth = 0usize;
    let mut i = open_idx;
    let mut in_single_quote = false;
    while i < len {
        let ch = chars[i];
        if in_single_quote {
            if ch == '\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if ch == '\'' {
                if i + 1 < len && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' => in_single_quote = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    len
}

fn redact_pg_detail_or_hint_values(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < len {
        // Mask PostgreSQL `=(value, ...)` tuples while keeping `Key (col1, col2)` field names.
        if chars[i] == '=' {
            let mut ws = i + 1;
            while ws < len && chars[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if ws < len && chars[ws] == '(' {
                out.push('=');
                for &space in &chars[i + 1..ws] {
                    out.push(space);
                }
                out.push_str("(***)");
                i = scan_balanced_paren_end(&chars, ws);
                continue;
            }
        }
        // Mask `Failing row contains (...)` and `existing key (...)` value tuples.
        let rest_lower: String = chars[i..].iter().collect::<String>().to_ascii_lowercase();
        let matched_phrase = if rest_lower.starts_with("failing row contains") {
            Some("failing row contains".len())
        } else if rest_lower.starts_with("existing key") {
            Some("existing key".len())
        } else {
            None
        };
        if let Some(phrase_len) = matched_phrase
            && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        {
            let after_phrase = i + phrase_len;
            let mut ws = after_phrase;
            while ws < len && chars[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if ws < len && chars[ws] == '(' {
                for &c in &chars[i..ws] {
                    out.push(c);
                }
                out.push_str("(***)");
                i = scan_balanced_paren_end(&chars, ws);
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn redact_cypher_literals_on_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < len {
        let ch = chars[i];
        // Backtick-quoted Cypher identifiers (`label`, `prop`) and $param_names are kept intact.
        if ch == '`' {
            out.push(ch);
            let mut j = i + 1;
            while j < len {
                out.push(chars[j]);
                if chars[j] == '`' {
                    if j + 1 < len && chars[j + 1] == '`' {
                        out.push(chars[j + 1]);
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }
        if ch == '\'' || ch == '"' {
            if ch == '\'' && is_english_contraction(&chars, i) {
                out.push(ch);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if chars[j] == ch {
                    closed = true;
                    break;
                }
                j += 1;
            }
            out.push(ch);
            out.push_str("***");
            if closed {
                out.push(ch);
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn redact_statement_fragments_stage1_for_dialect(raw: &str, is_sql: bool) -> String {
    let cred_safe = redact_connection_credentials(raw);
    let mut kept = Vec::new();
    let mut active_dollar_tag: Option<Vec<char>> = None;
    let mut in_detail_or_hint = false;

    for line in cred_safe.lines() {
        let trimmed = line.trim_start();
        if is_pg_snippet_line(trimmed) {
            in_detail_or_hint = false;
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("DETAIL:") || upper.starts_with("HINT:") {
            in_detail_or_hint = true;
        } else if !line.starts_with(' ') && !line.starts_with('\t') {
            in_detail_or_hint = false;
        }

        let redacted = if is_sql {
            let chars: Vec<char> = line.chars().collect();
            let sql_redacted = redact_sql_span(&chars, &mut active_dollar_tag, !in_detail_or_hint);
            if in_detail_or_hint {
                redact_pg_detail_or_hint_values(&sql_redacted)
            } else {
                sql_redacted
            }
        } else {
            redact_cypher_literals_on_line(line)
        };
        let rtrim = redacted.trim();
        if rtrim.is_empty() || rtrim == "\"***\"" || rtrim == "'***'" {
            continue;
        }
        kept.push(redacted);
    }
    if kept.is_empty() {
        "Database statement execution failed (details redacted)".to_string()
    } else {
        kept.join("\n")
    }
}

fn trailing_sqlstate_range(line: &str) -> Option<(usize, usize)> {
    let trimmed = line.trim_end();
    let end = trimmed.len();
    if end < 16 {
        return None;
    }
    let bytes = line.as_bytes();
    let start = end - 16;
    let candidate = &bytes[start..end];
    if candidate[0] != b'(' || candidate[15] != b')' {
        return None;
    }
    if !candidate[1..9].eq_ignore_ascii_case(b"SQLSTATE") || candidate[9] != b' ' {
        return None;
    }
    if !candidate[10..15]
        .iter()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    {
        return None;
    }
    Some((start, end))
}

fn subtract_protected_ranges(edits: &mut Vec<MaskEdit>, protected: &[(usize, usize)]) {
    if protected.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(edits.len());
    for edit in edits.drain(..) {
        if edit.start == edit.end {
            let inside = protected
                .iter()
                .any(|&(start, end)| edit.start >= start && edit.start < end);
            if !inside {
                out.push(edit);
            }
            continue;
        }
        let mut pieces = vec![(edit.start, edit.end)];
        for &(protect_start, protect_end) in protected {
            if protect_end <= edit.start || protect_start >= edit.end {
                continue;
            }
            let mut next = Vec::new();
            for (piece_start, piece_end) in pieces {
                if protect_end <= piece_start || protect_start >= piece_end {
                    next.push((piece_start, piece_end));
                } else {
                    if protect_start > piece_start {
                        next.push((piece_start, protect_start));
                    }
                    if protect_end < piece_end {
                        next.push((protect_end, piece_end));
                    }
                }
            }
            pieces = next;
        }
        for (start, end) in pieces {
            if end > start {
                out.push(MaskEdit { start, end });
            }
        }
    }
    *edits = out;
}

// Second stage: run the shared lexer over the first-stage output O and mask additional literal
// spans still visible there. It only replaces spans with `***` (never restores text), so the
// final output is a subset of the characters visible in O. Closed allowlisted quoted identifiers
// outside comments and a trailing `(SQLSTATE XXXXX)` are left untouched because the first stage
// deliberately kept them; everything else a lexer literal span covers is masked.
fn mask_sql_literals_on_line(line: &str, state: &mut SqlLexLineState) -> String {
    let line_chars: Vec<char> = line.chars().collect();
    let dialects = [
        sql_redaction_dialect(DialectConfig::SQL_POSTGRES_SCS_OFF),
        sql_redaction_dialect(DialectConfig::SQL_POSTGRES),
    ];
    let mut edits = Vec::new();
    for (dialect, active) in dialects
        .into_iter()
        .zip([&mut state.scs_off, &mut state.scs_on])
    {
        let ctx = RedactContext {
            line_chars: &line_chars,
            dialect,
            is_sql: true,
            in_comment: false,
        };
        if active.is_some() {
            redact_sql_continuation_edits(line, 0, 0, &ctx, active, &mut edits);
        } else {
            redact_fragment_edits(line, 0, 0, &ctx, active, &mut edits);
        }
    }
    if let Some(range) = trailing_sqlstate_range(line) {
        subtract_protected_ranges(&mut edits, &[range]);
    }
    render_mask_edits(line, &edits)
}

fn mask_cypher_literals_on_line(line: &str) -> String {
    let line_chars: Vec<char> = line.chars().collect();
    let ctx = RedactContext {
        line_chars: &line_chars,
        dialect: DialectConfig::CYPHER_NEO4J,
        is_sql: false,
        in_comment: false,
    };
    let mut active_dollar_tag = None;
    let mut edits = Vec::new();
    redact_fragment_edits(line, 0, 0, &ctx, &mut active_dollar_tag, &mut edits);
    if let Some(range) = trailing_sqlstate_range(line) {
        subtract_protected_ranges(&mut edits, &[range]);
    }
    render_mask_edits(line, &edits)
}

fn looks_like_sql_error(raw: &str) -> bool {
    let upper = raw.to_ascii_uppercase();
    upper.contains("SQLSTATE ")
        || upper.contains("\nDETAIL:")
        || upper.starts_with("DETAIL:")
        || upper.contains("\nHINT:")
        || upper.starts_with("HINT:")
        || upper.contains("\nLINE ")
        || upper.starts_with("LINE ")
        || upper.contains("\nQUERY:")
        || upper.contains("\nCONTEXT:")
        || upper.starts_with("ERROR: RELATION ")
        || upper.starts_with("ERROR: SYNTAX ERROR")
        || raw.contains("$$")
}

/// Redacts statement fragments, PostgreSQL `LINE n:`/`QUERY:`/`CONTEXT:` snippets,
/// `Detail:`/`Hint:` tuples, and dialect-appropriate string literals. Literal interiors are
/// replaced with `***`.
///
/// Redaction has two stages. The first stage runs the previous hand-written scanners verbatim:
/// PostgreSQL strings, dollar quotes, quoted identifiers, comments handled as plain text, and
/// `Detail:`/`Hint:` value tuples; Cypher quotes and backtick identifiers. Its output (call it
/// O) is the same text callers saw before the lexer pass existed. The second stage runs the
/// shared lexer over O with the SQL `standard_conforming_strings` off and on parses (including
/// comments) or the Cypher parse, and masks additional literal spans that are still visible in O.
/// The second stage only replaces spans with `***` and never restores text, so every character
/// visible in the final output was visible in O: nothing the first stage masked can reappear.
///
/// Because the lexer runs on O rather than the raw message, it can only add masking where a
/// literal span remained visible after the first stage; it cannot recover quote pairing that the
/// first stage rewrote (for example `ERROR: invalid value 'a\' b 'secret' (SQLSTATE 22P02)` still
/// leaves `secret` visible, as before). A closed quoted identifier in an allowlisted SQL position
/// outside comments stays verbatim when it contains no dollar tag and no single-quote literal,
/// matching what the first stage kept; an unterminated allowlisted quoted identifier is masked
/// to the end of the line, and a trailing `(SQLSTATE XXXXX)` (five uppercase letters or digits at
/// the end of a line, with optional trailing whitespace) is left unmasked by the lexer pass.
/// Error codes outside masked spans, Cypher backtick identifiers, and parameter names are kept.
pub fn redact_statement_fragments_for_dialect(raw: &str, is_sql: bool) -> String {
    let first_stage = redact_statement_fragments_stage1_for_dialect(raw, is_sql);
    if is_sql {
        let mut state = SqlLexLineState::default();
        first_stage
            .lines()
            .map(|line| mask_sql_literals_on_line(line, &mut state))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        first_stage
            .lines()
            .map(mask_cypher_literals_on_line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Dialect-auto-detecting wrapper around [`redact_statement_fragments_for_dialect`].
pub fn redact_statement_fragments(raw: &str) -> String {
    redact_statement_fragments_for_dialect(raw, looks_like_sql_error(raw))
}

fn redact_migration_net_error(err: NetError, is_sql: bool) -> NetError {
    match err {
        NetError::ExecutionError(m) => {
            NetError::ExecutionError(redact_statement_fragments_for_dialect(&m, is_sql))
        }
        NetError::DatabaseError(mut details) => {
            details.message = redact_statement_fragments_for_dialect(&details.message, is_sql);
            if let Some(statement) = details.statement.take() {
                details.statement =
                    Some(redact_statement_fragments_for_dialect(&statement, is_sql));
            }
            if let Some(hint) = details.hint.take() {
                details.hint = Some(redact_statement_fragments_for_dialect(&hint, is_sql));
            }
            NetError::DatabaseError(details)
        }
        NetError::ProtocolError(m) => {
            NetError::ProtocolError(redact_statement_fragments_for_dialect(&m, is_sql))
        }
        NetError::TransactionError(m) => {
            NetError::TransactionError(redact_statement_fragments_for_dialect(&m, is_sql))
        }
        NetError::SchemaError(m) => {
            NetError::SchemaError(redact_statement_fragments_for_dialect(&m, is_sql))
        }
        NetError::ConnectionFailed(m) => {
            NetError::ConnectionFailed(redact_connection_credentials(&m))
        }
        NetError::AuthenticationFailed(m) => {
            NetError::AuthenticationFailed(redact_connection_credentials(&m))
        }
        NetError::Timeout(m) => NetError::Timeout(redact_connection_credentials(&m)),
        NetError::Closed(m) => NetError::Closed(redact_connection_credentials(&m)),
        other => other,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn default_owner_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("pid-{}-{nanos}", std::process::id())
}

fn new_fencing_token() -> String {
    static FENCE_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = FENCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("fence-{}-{nanos}-{seq}", std::process::id())
}

fn validate_lock_ttl(ttl_seconds: u64) -> Result<()> {
    if ttl_seconds < MIN_LOCK_TTL_SECONDS {
        return Err(NetError::CoreError(Error::MigrationError(format!(
            "Invalid lock_ttl_seconds {ttl_seconds}: must be at least {MIN_LOCK_TTL_SECONDS} seconds"
        ))));
    }
    Ok(())
}

fn apply_database_to_raw_uri(raw: &str, database: &str) -> Result<String> {
    let trimmed = raw.trim();
    let prefixes = [
        "voyager+native:",
        "voyager+bridge:",
        "voyager-drivers:",
        "voyager:",
        "vn:",
        "voy:",
    ];
    let mut prefix = "";
    let mut rest = trimmed;
    for candidate in prefixes {
        if let Some(after) = trimmed.strip_prefix(candidate) {
            prefix = candidate;
            rest = after.trim();
            break;
        }
    }
    let parse_target = crate::uri::rewrite_empty_pg_host_for_url(rest);
    let mut parsed = Url::parse(&parse_target).map_err(|e| {
        NetError::InvalidUri(format!(
            "Malformed URI '{}': {e}",
            redact_connection_credentials(rest)
        ))
    })?;
    let clean_db = database.trim().trim_start_matches('/');
    parsed.set_path(&format!("/{clean_db}"));
    if parsed.query().is_some() {
        let kept_pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("database"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept_pairs.is_empty() {
            parsed.set_query(None);
        } else {
            parsed.query_pairs_mut().clear().extend_pairs(kept_pairs);
        }
    }
    Ok(format!("{prefix}{parsed}"))
}

fn apply_uri_overrides(
    uri: &ParsedUri,
    graph_name_override: Option<&str>,
    database_override: Option<&str>,
) -> Result<ParsedUri> {
    let mut out = uri.clone();
    if let Some(db) = database_override.map(str::trim).filter(|s| !s.is_empty()) {
        out.database = Some(db.to_string());
        if matches!(
            out.protocol,
            DatabaseProtocol::Postgres | DatabaseProtocol::Bolt
        ) {
            out.raw = apply_database_to_raw_uri(&out.raw, db)?;
            out.params.remove("database");
        } else if out.protocol == DatabaseProtocol::Redis {
            out.params.insert("graph".to_string(), db.to_string());
            out.params.remove("graph_name");
            out.params.remove("database");
        }
    }
    if let Some(g) = graph_name_override.map(str::trim).filter(|s| !s.is_empty())
        && matches!(
            out.protocol,
            DatabaseProtocol::Redis | DatabaseProtocol::Postgres
        )
    {
        out.params.insert("graph".to_string(), g.to_string());
        out.params.remove("graph_name");
        if out.protocol == DatabaseProtocol::Redis {
            out.database = Some(g.to_string());
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendDialect {
    Neo4j,
    Memgraph,
    FalkorDb,
    PostgresPgq,
    Age,
}

impl BackendDialect {
    fn is_sql(self) -> bool {
        matches!(self, Self::PostgresPgq | Self::Age)
    }

    fn pg_table(self, base: &str) -> String {
        if self == Self::Age {
            format!("public.\"{base}\"")
        } else {
            format!("\"{base}\"")
        }
    }
}

fn ensure_supported_uri(uri: &ParsedUri) -> Result<()> {
    match uri.protocol {
        DatabaseProtocol::DuckDb => {
            return Err(NetError::CoreError(Error::UnsupportedFeature {
                dialect: "DuckDB".to_string(),
                feature:
                    "network schema migrations (embedded DuckDB has no network URI connection)"
                        .to_string(),
            }));
        }
        DatabaseProtocol::Relate => {
            return Err(NetError::CoreError(Error::UnsupportedFeature {
                dialect: "Relate".to_string(),
                feature:
                    "network schema migrations (embedded Relate has no network URI connection)"
                        .to_string(),
            }));
        }
        DatabaseProtocol::Mock => {
            return Err(NetError::CoreError(Error::UnsupportedFeature {
                dialect: "Mock".to_string(),
                feature: "network schema migrations (mock endpoint has no network URI connection)"
                    .to_string(),
            }));
        }
        _ => {}
    }
    uri.protocol.ensure_enabled()?;
    Ok(())
}

fn resolve_graph_name(
    uri: &ParsedUri,
    graph_name_override: Option<&str>,
    database_override: Option<&str>,
) -> Option<String> {
    if let Some(g) = graph_name_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(g.to_string());
    }
    if uri.protocol == DatabaseProtocol::Redis
        && let Some(db) = database_override.map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(db.to_string());
    }
    if let Some(g) = uri
        .params
        .get("graph")
        .or_else(|| uri.params.get("graph_name"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(g.to_string());
    }
    if uri.protocol == DatabaseProtocol::Redis {
        return uri.database.clone();
    }
    None
}

impl DriftOptions {
    /// Creates default drift detection options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the maximum entities sampled per label/relationship type.
    pub fn with_sample_size(mut self, sample_size: usize) -> Self {
        self.sample_size = sample_size;
        self
    }

    /// Sets the optional label/type prefix filter.
    pub fn with_label_prefix(mut self, label_prefix: Option<String>) -> Self {
        self.label_prefix = label_prefix;
        self
    }

    /// Sets the optional graph name override.
    pub fn with_graph_name(mut self, graph_name: Option<String>) -> Self {
        self.graph_name = graph_name;
        self
    }

    /// Sets the optional target database override.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }

    /// Sets the optional target dialect override.
    pub fn with_dialect(mut self, dialect: Option<String>) -> Self {
        self.dialect = dialect;
        self
    }

    /// Sets an explicit checksum manifest path.
    pub fn with_sum_file(mut self, sum_file: Option<PathBuf>) -> Self {
        self.sum_file = sum_file;
        self
    }
}

/// Resolved target identity used across offline `plan`, online `plan`, `apply`, `downgrade`,
/// `plan_hash`, and driver `ExecuteOptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedMigrationTarget {
    /// URI with `--database` and `--graph-name` overrides applied (`None` when offline without a URI).
    pub effective_uri: Option<ParsedUri>,
    /// Resolved engine target.
    pub target: EngineTarget,
    /// Target graph name bound into `plan_hash`.
    pub graph_name: Option<String>,
    /// Target database bound into `plan_hash`.
    pub database: Option<String>,
    /// Per-call `ExecuteOptions.database` passed to the driver.
    pub exec_database: Option<String>,
}

/// Single source of truth for resolving migration `(graph_name, database, exec_database)` identity
/// across offline `plan`, online `plan`, `apply`, `downgrade`, `plan_hash`, and `ExecuteOptions`.
pub fn resolve_migration_target_identity(
    uri: Option<&ParsedUri>,
    target: EngineTarget,
    graph_name_override: Option<&str>,
    database_override: Option<&str>,
) -> Result<ResolvedMigrationTarget> {
    let clean_graph = graph_name_override.map(str::trim).filter(|s| !s.is_empty());
    let clean_db = database_override.map(str::trim).filter(|s| !s.is_empty());

    let Some(parsed) = uri else {
        let id = resolve_target_identity_for_engine(target, clean_db, clean_graph);
        if target == EngineTarget::Memgraph
            && let Some(ref db) = id.database
            && db != "memgraph"
        {
            return Err(NetError::UnsupportedOption(format!(
                "Memgraph supports only the 'memgraph' database; got '{db}'"
            )));
        }
        return Ok(ResolvedMigrationTarget {
            effective_uri: None,
            target,
            graph_name: id.graph_name,
            database: id.database,
            exec_database: None,
        });
    };

    let effective_uri = apply_uri_overrides(parsed, clean_graph, clean_db)?;
    let effective_graph = resolve_graph_name(&effective_uri, clean_graph, clean_db);
    let id = resolve_target_identity_for_engine(
        target,
        effective_uri.database.as_deref(),
        effective_graph.as_deref(),
    );
    if target == EngineTarget::Memgraph
        && let Some(ref db) = id.database
        && db != "memgraph"
    {
        return Err(NetError::UnsupportedOption(format!(
            "Memgraph supports only the 'memgraph' database; got '{db}'"
        )));
    }
    let exec_database = match target {
        EngineTarget::FalkorDb => id.graph_name.clone(),
        EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise | EngineTarget::Memgraph => {
            effective_uri.database.clone()
        }
        EngineTarget::PostgresPgq | EngineTarget::Age | EngineTarget::DuckPgq => None,
        _ => None,
    };

    Ok(ResolvedMigrationTarget {
        effective_uri: Some(effective_uri),
        target,
        graph_name: id.graph_name,
        database: id.database,
        exec_database,
    })
}

struct OpenConnContext {
    conn: Box<dyn AsyncConnection>,
    target: EngineTarget,
    backend: BackendDialect,
    exec_opts: ExecuteOptions,
    effective_graph: Option<String>,
    effective_database: Option<String>,
    connect_uri: String,
    connect_opts: ConnectOptions,
}

async fn open_connection_full(
    uri: &ParsedUri,
    graph_name_override: Option<&str>,
    database_override: Option<&str>,
    dialect_override: Option<&str>,
) -> Result<OpenConnContext> {
    ensure_supported_uri(uri)?;
    let effective_uri = apply_uri_overrides(uri, graph_name_override, database_override)?;
    let is_age = effective_uri.uses_age()
        || (effective_uri.protocol == DatabaseProtocol::Postgres
            && crate::uri::dialect_requests_age(dialect_override));
    let connect_uri = match &effective_uri.auth {
        crate::config::Auth::Basic {
            username, password, ..
        } => {
            let pass_opt = if password.is_empty() {
                None
            } else {
                Some(password.as_str())
            };
            crate::uri::inject_uri_credentials(
                &effective_uri.raw,
                Some(username.as_str()),
                pass_opt,
            )?
        }
        _ => effective_uri.raw.clone(),
    };
    let connect_opts = ConnectOptions {
        age: is_age,
        prepared_statement_cache_size: None,
        database: effective_uri.database.clone(),
        ..Default::default()
    };
    let mut conn = connect_any_with_options(&connect_uri, connect_opts.clone()).await?;

    let mut exec_opts = ExecuteOptions::new();

    let (target, backend) = match effective_uri.protocol {
        DatabaseProtocol::Bolt => {
            let info = conn.server_info();
            let is_memgraph = info
                .product
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("memgraph"))
                || info
                    .agent
                    .as_deref()
                    .is_some_and(|a| a.to_ascii_lowercase().contains("memgraph"));
            if is_memgraph {
                (EngineTarget::Memgraph, BackendDialect::Memgraph)
            } else {
                let mut edition: Option<String> = None;
                match exec_query(
                    &mut conn,
                    "CALL dbms.components() YIELD edition RETURN edition",
                    &HashMap::new(),
                    &exec_opts,
                )
                .await
                {
                    Ok(res) => {
                        if let Some(rows) = res.result_rows.as_ref()
                            && let Some(first) = rows.first()
                            && let Some(val) = first.first()
                        {
                            edition = result_val_to_string(val);
                        }
                    }
                    Err(err) if err.to_string().contains("DatabaseNotFound") => {
                        let _ = conn.close().await;
                        return Err(err);
                    }
                    Err(_) => {}
                }
                let target = if edition
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case("enterprise"))
                {
                    EngineTarget::Neo4jEnterprise
                } else {
                    EngineTarget::Neo4jCommunity
                };
                (target, BackendDialect::Neo4j)
            }
        }
        DatabaseProtocol::Redis => (EngineTarget::FalkorDb, BackendDialect::FalkorDb),
        DatabaseProtocol::Postgres => {
            if is_age {
                (EngineTarget::Age, BackendDialect::Age)
            } else {
                (EngineTarget::PostgresPgq, BackendDialect::PostgresPgq)
            }
        }
        DatabaseProtocol::DuckDb | DatabaseProtocol::Relate | DatabaseProtocol::Mock => {
            unreachable!("handled in ensure_supported_uri")
        }
    };

    let identity = match resolve_migration_target_identity(
        Some(uri),
        target,
        graph_name_override,
        database_override,
    ) {
        Ok(id) => id,
        Err(err) => {
            let _ = conn.close().await;
            return Err(err);
        }
    };
    exec_opts.database = identity.exec_database;

    Ok(OpenConnContext {
        conn,
        target,
        backend,
        exec_opts,
        effective_graph: identity.graph_name,
        effective_database: identity.database,
        connect_uri,
        connect_opts,
    })
}

async fn open_connection(
    uri: &ParsedUri,
    graph_name_override: Option<&str>,
    database_override: Option<&str>,
    dialect_override: Option<&str>,
) -> Result<(
    Box<dyn AsyncConnection>,
    EngineTarget,
    BackendDialect,
    ExecuteOptions,
    Option<String>,
)> {
    let ctx = open_connection_full(
        uri,
        graph_name_override,
        database_override,
        dialect_override,
    )
    .await?;
    Ok((
        ctx.conn,
        ctx.target,
        ctx.backend,
        ctx.exec_opts,
        ctx.effective_graph,
    ))
}

async fn exec_query(
    conn: &mut Box<dyn AsyncConnection>,
    query: &str,
    params: &HashMap<String, ParamValue>,
    exec_opts: &ExecuteOptions,
) -> Result<QueryResult> {
    if exec_opts.is_empty() {
        conn.execute_with_mode(query, params, ResultMode::Rows)
            .await
    } else {
        conn.execute_with_options(query, params, ResultMode::Rows, exec_opts)
            .await
    }
}

fn result_val_to_string(val: &ResultValue) -> Option<String> {
    match val {
        ResultValue::Str(s) => Some(s.to_string()),
        ResultValue::Int(i) => Some(i.to_string()),
        ResultValue::Float(f) => Some(f.to_string()),
        ResultValue::Bool(b) => Some(b.to_string()),
        ResultValue::Null => None,
        _ => None,
    }
}

fn result_val_to_i64(val: &ResultValue) -> Option<i64> {
    match val {
        ResultValue::Int(i) => Some(*i),
        ResultValue::Float(f) => Some(*f as i64),
        ResultValue::Str(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn result_rows(res: &QueryResult) -> Vec<Vec<ResultValue>> {
    if let Some(ref rows) = res.result_rows {
        return (**rows).clone();
    }
    Vec::new()
}

fn statement_supports_idempotent_ddl(stmt: &str, is_drop: bool) -> bool {
    let upper = stmt.trim().to_ascii_uppercase();
    if upper.starts_with("ALTER PROPERTY GRAPH") {
        return true;
    }
    if is_drop {
        upper.starts_with("DROP CONSTRAINT")
            || upper.starts_with("DROP INDEX")
            || upper.starts_with("DROP TABLE IF EXISTS")
            || upper.starts_with("DROP PROPERTY GRAPH IF EXISTS")
            || upper.starts_with("GRAPH.CONSTRAINT DROP")
            || (upper.starts_with("ALTER TABLE")
                && (upper.contains("DROP CONSTRAINT") || upper.contains("DROP COLUMN IF EXISTS")))
    } else {
        upper.starts_with("CREATE CONSTRAINT")
            || upper.starts_with("CREATE INDEX")
            || upper.starts_with("CREATE UNIQUE INDEX")
            || upper.starts_with("CREATE TABLE IF NOT EXISTS")
            || upper.starts_with("GRAPH.CONSTRAINT CREATE")
            || (upper.starts_with("ALTER TABLE")
                && (upper.contains("ADD CONSTRAINT") || upper.contains("ADD COLUMN IF NOT EXISTS")))
    }
}

fn is_idempotent_ddl_error(
    err: &NetError,
    backend: BackendDialect,
    is_drop: bool,
    is_raw: bool,
    stmt: &str,
    replaying_revision: bool,
) -> bool {
    if is_raw || !statement_supports_idempotent_ddl(stmt, is_drop) {
        return false;
    }
    let msg = err.to_string().to_ascii_lowercase();
    let upper = stmt.trim().to_ascii_uppercase();
    if upper.starts_with("ALTER PROPERTY GRAPH") {
        // Only a replay of the revision that was interrupted may repeat a graph
        // element drop or add that already succeeded. A first execution must fail.
        if !replaying_revision {
            return false;
        }
        if upper.contains(" DROP ") {
            return msg.contains("sqlstate 42704")
                || ((msg.contains("vertex") || msg.contains("edge"))
                    && msg.contains("does not exist"));
        }
        if upper.contains(" ADD ") {
            return msg.contains("sqlstate 42710")
                || msg.contains("sqlstate 42p07")
                || msg.contains("already exists");
        }
        return false;
    }
    match backend {
        BackendDialect::Memgraph => {
            if is_drop {
                msg.contains("no such constraint")
                    || msg.contains("no such index")
                    || ((msg.contains("constraint") || msg.contains("index"))
                        && (msg.contains("does not exist") || msg.contains("cannot find")))
            } else {
                msg.contains("already exists")
                    || msg.contains("already constrained")
                    || msg.contains("already indexed")
                    || msg.contains("there is an existing")
            }
        }
        BackendDialect::FalkorDb => {
            if is_drop {
                msg.contains("no such constraint")
                    || msg.contains("no such index")
                    || ((msg.contains("constraint") || msg.contains("index"))
                        && msg.contains("does not exist"))
            } else {
                msg.contains("constraint already exists") || msg.contains("already indexed")
            }
        }
        BackendDialect::PostgresPgq | BackendDialect::Age => {
            // Never swallow undefined_table (42P01) on ALTER TABLE / CREATE INDEX.
            if msg.contains("42p01") {
                return false;
            }
            if is_drop {
                msg.contains("sqlstate 42704")
                    || ((msg.contains("constraint") || msg.contains("index"))
                        && msg.contains("does not exist"))
            } else {
                msg.contains("sqlstate 42710")
                    || msg.contains("sqlstate 42p07")
                    || ((msg.contains("constraint")
                        || msg.contains("index")
                        || msg.contains("relation"))
                        && msg.contains("already exists"))
            }
        }
        BackendDialect::Neo4j => false,
    }
}

async fn ensure_pg_tables(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
) -> Result<()> {
    if !backend.is_sql() {
        return Ok(());
    }
    let t_mig = backend.pg_table(MIGRATION_PG_TABLE);
    let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
    let t_prog = backend.pg_table(MIGRATION_PG_PROGRESS_TABLE);

    let stmts = [
        format!(
            "CREATE TABLE IF NOT EXISTS {t_mig} (\
             id TEXT PRIMARY KEY, \
             parent TEXT, \
             checksum TEXT NOT NULL, \
             applied_at_ms BIGINT NOT NULL, \
             seq BIGINT\
             );"
        ),
        format!("ALTER TABLE {t_mig} ADD COLUMN IF NOT EXISTS seq BIGINT;"),
        format!(
            "CREATE TABLE IF NOT EXISTS {t_lock} (\
             lock_id TEXT PRIMARY KEY, \
             owner TEXT NOT NULL, \
             fencing_token TEXT NOT NULL DEFAULT '', \
             acquired_at_ms BIGINT NOT NULL, \
             expires_at_ms BIGINT NOT NULL, \
             revision TEXT\
             );"
        ),
        format!(
            "ALTER TABLE {t_lock} ADD COLUMN IF NOT EXISTS fencing_token TEXT NOT NULL DEFAULT '';"
        ),
        format!(
            "CREATE TABLE IF NOT EXISTS {t_prog} (\
             revision_id TEXT PRIMARY KEY, \
             direction TEXT NOT NULL, \
             checksum TEXT NOT NULL DEFAULT '', \
             from_revision TEXT, \
             to_revision TEXT, \
             plan_hash TEXT NOT NULL, \
             completed_steps INTEGER NOT NULL, \
             total_steps INTEGER NOT NULL, \
             status TEXT NOT NULL, \
             last_error TEXT, \
             updated_at_ms BIGINT NOT NULL\
             );"
        ),
        format!("ALTER TABLE {t_prog} ADD COLUMN IF NOT EXISTS checksum TEXT NOT NULL DEFAULT '';"),
        format!("ALTER TABLE {t_prog} ADD COLUMN IF NOT EXISTS from_revision TEXT;"),
        format!("ALTER TABLE {t_prog} ADD COLUMN IF NOT EXISTS to_revision TEXT;"),
    ];

    for sql in stmts {
        if let Err(err) = exec_query(conn, &sql, &HashMap::new(), exec_opts).await {
            let lower = err.to_string().to_ascii_lowercase();
            // Concurrent CREATE TABLE IF NOT EXISTS in PostgreSQL can race on pg_type.
            if !(lower.contains("23505") || lower.contains("already exists")) {
                return Err(err);
            }
        }
    }
    Ok(())
}

async fn read_applied_migrations(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
) -> Result<Vec<AppliedMigration>> {
    let query = if backend.is_sql() {
        let t_mig = backend.pg_table(MIGRATION_PG_TABLE);
        // Check table existence first so read-only status does not mutate DB.
        let check_sql = format!(
            "SELECT to_regclass('{}')::text AS reg",
            t_mig.replace('"', "")
        );
        let check = exec_query(conn, &check_sql, &HashMap::new(), exec_opts).await?;
        let exists = result_rows(&check)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_string)
            .is_some();
        if !exists {
            return Ok(Vec::new());
        }
        format!(
            "SELECT id, parent, checksum, applied_at_ms, (to_jsonb(m)->>'seq')::bigint AS seq \
             FROM {t_mig} AS m \
             ORDER BY COALESCE((to_jsonb(m)->>'seq')::bigint, 0) ASC, applied_at_ms ASC, id ASC"
        )
    } else {
        format!(
            "MATCH (m:{MIGRATION_NODE_LABEL}) \
             RETURN m.id AS id, m.parent AS parent, m.checksum AS checksum, m.applied_at_ms AS applied_at_ms, m.seq AS seq \
             ORDER BY coalesce(m.seq, 0) ASC, m.applied_at_ms ASC, m.id ASC"
        )
    };

    let res = exec_query(conn, &query, &HashMap::new(), exec_opts).await?;
    let mut applied = Vec::new();
    for row in result_rows(&res) {
        let Some(id) = row.first().and_then(result_val_to_string) else {
            continue;
        };
        let parent = row.get(1).and_then(result_val_to_string);
        let checksum = row
            .get(2)
            .and_then(result_val_to_string)
            .unwrap_or_default();
        let applied_at_ms = row.get(3).and_then(result_val_to_i64).unwrap_or(0);
        let seq = row.get(4).and_then(result_val_to_i64);
        applied.push(AppliedMigration {
            id,
            parent,
            checksum,
            applied_at_ms,
            seq,
        });
    }
    sort_applied_migrations(&mut applied);
    Ok(applied)
}

fn is_empty_falkordb_graph(uri: &ParsedUri, err: &NetError) -> bool {
    uri.protocol == DatabaseProtocol::Redis
        && err.to_string().to_ascii_lowercase().contains("empty key")
}

fn sort_applied_migrations(applied: &mut [AppliedMigration]) {
    applied.sort_by(|a, b| {
        a.seq
            .unwrap_or(0)
            .cmp(&b.seq.unwrap_or(0))
            .then(a.applied_at_ms.cmp(&b.applied_at_ms))
            .then(a.id.cmp(&b.id))
    });
}

async fn read_progress(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
) -> Result<Option<MigrationProgress>> {
    let query = if backend.is_sql() {
        let t_prog = backend.pg_table(MIGRATION_PG_PROGRESS_TABLE);
        let check_sql = format!(
            "SELECT to_regclass('{}')::text AS reg",
            t_prog.replace('"', "")
        );
        let check = exec_query(conn, &check_sql, &HashMap::new(), exec_opts).await?;
        let exists = result_rows(&check)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_string)
            .is_some();
        if !exists {
            return Ok(None);
        }
        format!(
            "SELECT revision_id, direction, plan_hash, completed_steps, total_steps, status, last_error, updated_at_ms, \
                    to_jsonb(p)->>'checksum' AS checksum, \
                    to_jsonb(p)->>'from_revision' AS from_revision, \
                    to_jsonb(p)->>'to_revision' AS to_revision \
             FROM {t_prog} AS p ORDER BY updated_at_ms DESC LIMIT 1"
        )
    } else {
        format!(
            "MATCH (p:{MIGRATION_PROGRESS_LABEL}) \
             RETURN p.revision_id AS revision_id, p.direction AS direction, p.plan_hash AS plan_hash, \
                    p.completed_steps AS completed_steps, p.total_steps AS total_steps, \
                    p.status AS status, p.last_error AS last_error, p.updated_at_ms AS updated_at_ms, \
                    p.checksum AS checksum, p.from_revision AS from_revision, p.to_revision AS to_revision \
             ORDER BY p.updated_at_ms DESC LIMIT 1"
        )
    };

    let res = exec_query(conn, &query, &HashMap::new(), exec_opts).await?;
    let Some(row) = result_rows(&res).into_iter().next() else {
        return Ok(None);
    };
    let Some(revision_id) = row.first().and_then(result_val_to_string) else {
        return Ok(None);
    };
    let dir_str = row
        .get(1)
        .and_then(result_val_to_string)
        .unwrap_or_else(|| "upgrade".to_string());
    let direction = if dir_str.eq_ignore_ascii_case("downgrade") {
        MigrationDirection::Downgrade
    } else {
        MigrationDirection::Upgrade
    };
    let plan_hash = row
        .get(2)
        .and_then(result_val_to_string)
        .unwrap_or_default();
    let completed_steps = row.get(3).and_then(result_val_to_i64).unwrap_or(0).max(0) as usize;
    let total_steps = row.get(4).and_then(result_val_to_i64).unwrap_or(0).max(0) as usize;
    let status = row
        .get(5)
        .and_then(result_val_to_string)
        .unwrap_or_else(|| "in_progress".to_string());
    let last_error = row.get(6).and_then(result_val_to_string);
    let updated_at_ms = row.get(7).and_then(result_val_to_i64).unwrap_or(0);
    let checksum = row
        .get(8)
        .and_then(result_val_to_string)
        .unwrap_or_default();
    let from_revision = row.get(9).and_then(result_val_to_string);
    let to_revision = row.get(10).and_then(result_val_to_string);

    Ok(Some(MigrationProgress {
        revision_id,
        direction,
        checksum,
        from_revision,
        to_revision,
        plan_hash,
        completed_steps,
        total_steps,
        status,
        last_error,
        updated_at_ms,
    }))
}

async fn write_progress(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    progress: &MigrationProgress,
) -> Result<()> {
    let mut params = HashMap::new();
    params.insert(
        "revision_id".to_string(),
        ParamValue::Json(serde_json::Value::String(progress.revision_id.clone())),
    );
    params.insert(
        "direction".to_string(),
        ParamValue::Json(serde_json::Value::String(
            progress.direction.as_str().to_string(),
        )),
    );
    params.insert(
        "checksum".to_string(),
        ParamValue::Json(serde_json::Value::String(progress.checksum.clone())),
    );
    params.insert(
        "from_revision".to_string(),
        match &progress.from_revision {
            Some(r) => ParamValue::Json(serde_json::Value::String(r.clone())),
            None => ParamValue::Json(serde_json::Value::Null),
        },
    );
    params.insert(
        "to_revision".to_string(),
        match &progress.to_revision {
            Some(r) => ParamValue::Json(serde_json::Value::String(r.clone())),
            None => ParamValue::Json(serde_json::Value::Null),
        },
    );
    params.insert(
        "plan_hash".to_string(),
        ParamValue::Json(serde_json::Value::String(progress.plan_hash.clone())),
    );
    params.insert(
        "completed_steps".to_string(),
        ParamValue::Json(serde_json::json!(progress.completed_steps as i64)),
    );
    params.insert(
        "total_steps".to_string(),
        ParamValue::Json(serde_json::json!(progress.total_steps as i64)),
    );
    params.insert(
        "status".to_string(),
        ParamValue::Json(serde_json::Value::String(progress.status.clone())),
    );
    params.insert(
        "last_error".to_string(),
        match &progress.last_error {
            Some(err) => ParamValue::Json(serde_json::Value::String(err.clone())),
            None => ParamValue::Json(serde_json::Value::Null),
        },
    );
    params.insert(
        "updated_at_ms".to_string(),
        ParamValue::Json(serde_json::json!(progress.updated_at_ms)),
    );

    let query = if backend.is_sql() {
        let t_prog = backend.pg_table(MIGRATION_PG_PROGRESS_TABLE);
        format!(
            "INSERT INTO {t_prog} \
             (revision_id, direction, checksum, from_revision, to_revision, plan_hash, completed_steps, total_steps, status, last_error, updated_at_ms) \
             VALUES ($revision_id, $direction, $checksum, $from_revision, $to_revision, $plan_hash, $completed_steps, $total_steps, $status, $last_error, $updated_at_ms) \
             ON CONFLICT (revision_id) DO UPDATE SET \
               direction = EXCLUDED.direction, \
               checksum = EXCLUDED.checksum, \
               from_revision = EXCLUDED.from_revision, \
               to_revision = EXCLUDED.to_revision, \
               plan_hash = EXCLUDED.plan_hash, \
               completed_steps = EXCLUDED.completed_steps, \
               total_steps = EXCLUDED.total_steps, \
               status = EXCLUDED.status, \
               last_error = EXCLUDED.last_error, \
               updated_at_ms = EXCLUDED.updated_at_ms;"
        )
    } else {
        format!(
            "MERGE (p:{MIGRATION_PROGRESS_LABEL} {{revision_id: $revision_id}}) \
             SET p.direction = $direction, \
                 p.checksum = $checksum, \
                 p.from_revision = $from_revision, \
                 p.to_revision = $to_revision, \
                 p.plan_hash = $plan_hash, \
                 p.completed_steps = $completed_steps, \
                 p.total_steps = $total_steps, \
                 p.status = $status, \
                 p.last_error = $last_error, \
                 p.updated_at_ms = $updated_at_ms"
        )
    };
    exec_query(conn, &query, &params, exec_opts).await?;
    Ok(())
}

async fn clear_progress(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    revision_id: &str,
) -> Result<()> {
    let mut params = HashMap::new();
    params.insert(
        "revision_id".to_string(),
        ParamValue::Json(serde_json::Value::String(revision_id.to_string())),
    );
    let query = if backend.is_sql() {
        let t_prog = backend.pg_table(MIGRATION_PG_PROGRESS_TABLE);
        format!("DELETE FROM {t_prog} WHERE revision_id = $revision_id;")
    } else {
        format!("MATCH (p:{MIGRATION_PROGRESS_LABEL} {{revision_id: $revision_id}}) DELETE p")
    };
    exec_query(conn, &query, &params, exec_opts).await?;
    Ok(())
}

async fn record_applied_revision(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    id: &str,
    parent: Option<&str>,
    checksum: &str,
    seq: i64,
) -> Result<()> {
    let applied_at = db_now_ms(conn, backend, exec_opts).await;
    let mut params = HashMap::new();
    params.insert(
        "id".to_string(),
        ParamValue::Json(serde_json::Value::String(id.to_string())),
    );
    params.insert(
        "parent".to_string(),
        match parent {
            Some(p) => ParamValue::Json(serde_json::Value::String(p.to_string())),
            None => ParamValue::Json(serde_json::Value::Null),
        },
    );
    params.insert(
        "checksum".to_string(),
        ParamValue::Json(serde_json::Value::String(checksum.to_string())),
    );
    params.insert(
        "applied_at_ms".to_string(),
        ParamValue::Json(serde_json::json!(applied_at)),
    );
    params.insert("seq".to_string(), ParamValue::Json(serde_json::json!(seq)));

    let query = if backend.is_sql() {
        let t_mig = backend.pg_table(MIGRATION_PG_TABLE);
        format!(
            "INSERT INTO {t_mig} (id, parent, checksum, applied_at_ms, seq) \
             VALUES ($id, $parent, $checksum, $applied_at_ms, $seq) \
             ON CONFLICT (id) DO UPDATE SET \
               parent = EXCLUDED.parent, \
               checksum = EXCLUDED.checksum, \
               applied_at_ms = EXCLUDED.applied_at_ms, \
               seq = EXCLUDED.seq;"
        )
    } else {
        format!(
            "MERGE (m:{MIGRATION_NODE_LABEL} {{id: $id}}) \
             SET m.parent = $parent, m.checksum = $checksum, m.applied_at_ms = $applied_at_ms, m.seq = $seq"
        )
    };
    exec_query(conn, &query, &params, exec_opts).await?;
    Ok(())
}

async fn remove_applied_revision(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    id: &str,
) -> Result<()> {
    let mut params = HashMap::new();
    params.insert(
        "id".to_string(),
        ParamValue::Json(serde_json::Value::String(id.to_string())),
    );
    let query = if backend.is_sql() {
        let t_mig = backend.pg_table(MIGRATION_PG_TABLE);
        format!("DELETE FROM {t_mig} WHERE id = $id;")
    } else {
        format!("MATCH (m:{MIGRATION_NODE_LABEL} {{id: $id}}) DELETE m")
    };
    exec_query(conn, &query, &params, exec_opts).await?;
    Ok(())
}

async fn db_now_ms(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
) -> i64 {
    let query = if backend.is_sql() {
        "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now_ms"
    } else {
        "RETURN timestamp() AS now_ms"
    };
    if let Ok(res) = exec_query(conn, query, &HashMap::new(), exec_opts).await
        && let Some(val) = result_rows(&res)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_i64)
        && val > 0
    {
        // Memgraph's `timestamp()` returns microseconds rather than milliseconds.
        return if backend == BackendDialect::Memgraph || val > 100_000_000_000_000 {
            val / 1000
        } else {
            val
        };
    }
    now_ms()
}

async fn ensure_graph_lock_constraint(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    graph_name: Option<&str>,
) -> Result<()> {
    match backend {
        BackendDialect::Neo4j => {
            let stmt = format!(
                "CREATE CONSTRAINT __voyager_migration_lock_id IF NOT EXISTS \
                 FOR (l:{MIGRATION_LOCK_LABEL}) REQUIRE l.lock_id IS UNIQUE"
            );
            exec_query(conn, &stmt, &HashMap::new(), exec_opts).await?;
        }
        BackendDialect::Memgraph => {
            let stmt = format!(
                "CREATE CONSTRAINT ON (l:{MIGRATION_LOCK_LABEL}) ASSERT l.lock_id IS UNIQUE;"
            );
            if let Err(err) = exec_query(conn, &stmt, &HashMap::new(), exec_opts).await
                && !is_idempotent_ddl_error(&err, backend, false, false, &stmt, false)
            {
                return Err(err);
            }
        }
        BackendDialect::FalkorDb => {
            let idx_stmt = format!("CREATE INDEX FOR (l:{MIGRATION_LOCK_LABEL}) ON (l.lock_id)");
            if let Err(err) = exec_query(conn, &idx_stmt, &HashMap::new(), exec_opts).await
                && !is_idempotent_ddl_error(&err, backend, false, false, &idx_stmt, false)
            {
                return Err(err);
            }
            let target_graph = graph_name
                .or(exec_opts.database.as_deref())
                .unwrap_or(voyager_ogm::DEFAULT_FALKORDB_GRAPH);
            let cmd = format!(
                "GRAPH.CONSTRAINT CREATE {target_graph} UNIQUE NODE {MIGRATION_LOCK_LABEL} PROPERTIES 1 lock_id"
            );
            if let Err(err) = exec_query(conn, &cmd, &HashMap::new(), exec_opts).await
                && !is_idempotent_ddl_error(&err, backend, false, false, &cmd, false)
            {
                return Err(err);
            }
        }
        BackendDialect::PostgresPgq | BackendDialect::Age => {}
    }
    Ok(())
}

struct LeaseRequest<'a> {
    graph_name: Option<&'a str>,
    owner: &'a str,
    fencing_token: &'a str,
    ttl_seconds: u64,
    target_revision: Option<&'a str>,
}

async fn acquire_lock(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    lease: &LeaseRequest<'_>,
) -> Result<()> {
    let graph_name = lease.graph_name;
    let owner = lease.owner;
    let fencing_token = lease.fencing_token;
    let ttl_seconds = lease.ttl_seconds;
    let target_revision = lease.target_revision;
    validate_lock_ttl(ttl_seconds)?;
    let now = db_now_ms(conn, backend, exec_opts).await;
    let expires = now.saturating_add((ttl_seconds as i64).saturating_mul(1000));
    let mut params = HashMap::new();
    params.insert(
        "owner".to_string(),
        ParamValue::Json(serde_json::Value::String(owner.to_string())),
    );
    params.insert(
        "fencing_token".to_string(),
        ParamValue::Json(serde_json::Value::String(fencing_token.to_string())),
    );
    params.insert(
        "now_ms".to_string(),
        ParamValue::Json(serde_json::json!(now)),
    );
    params.insert(
        "expires_at_ms".to_string(),
        ParamValue::Json(serde_json::json!(expires)),
    );
    params.insert(
        "revision".to_string(),
        match target_revision {
            Some(r) => ParamValue::Json(serde_json::Value::String(r.to_string())),
            None => ParamValue::Json(serde_json::Value::Null),
        },
    );

    if backend.is_sql() {
        let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
        let sql = format!(
            "INSERT INTO {t_lock} (lock_id, owner, fencing_token, acquired_at_ms, expires_at_ms, revision) \
             VALUES ('default', $owner, $fencing_token, $now_ms, $expires_at_ms, $revision) \
             ON CONFLICT (lock_id) DO UPDATE SET \
               owner = EXCLUDED.owner, \
               fencing_token = EXCLUDED.fencing_token, \
               acquired_at_ms = EXCLUDED.acquired_at_ms, \
               expires_at_ms = EXCLUDED.expires_at_ms, \
               revision = EXCLUDED.revision \
             WHERE {t_lock}.expires_at_ms < $now_ms \
             RETURNING owner;"
        );
        let res = exec_query(conn, &sql, &params, exec_opts).await?;
        if result_rows(&res).is_empty() {
            let holder_res = exec_query(
                conn,
                &format!("SELECT owner, expires_at_ms FROM {t_lock} WHERE lock_id = 'default';"),
                &HashMap::new(),
                exec_opts,
            )
            .await;
            let holder = holder_res
                .ok()
                .and_then(|r| result_rows(&r).into_iter().next())
                .and_then(|row| row.first().and_then(result_val_to_string))
                .unwrap_or_else(|| "unknown".to_string());
            tracing::warn!(holder = %holder, "Migration lock contention: lock already held");
            return Err(NetError::CoreError(Error::MigrationLocked(format!(
                "Migration lock is held by '{holder}'"
            ))));
        }
        tracing::info!(owner = %owner, ttl_seconds, "Acquired migration lock");
        return Ok(());
    }

    ensure_graph_lock_constraint(conn, backend, exec_opts, graph_name).await?;

    // Clear any expired lease before trying atomic CREATE.
    let expire_q = format!(
        "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default'}}) \
         WHERE l.expires_at_ms < $now_ms DELETE l"
    );
    let _ = exec_query(conn, &expire_q, &params, exec_opts).await;

    let create_q = format!(
        "CREATE (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner, fencing_token: $fencing_token, acquired_at_ms: $now_ms, expires_at_ms: $expires_at_ms, revision: $revision}}) \
         RETURN l.owner AS owner"
    );
    match exec_query(conn, &create_q, &params, exec_opts).await {
        Ok(_) => {
            tracing::info!(owner = %owner, ttl_seconds, "Acquired migration lock");
            Ok(())
        }
        Err(err) => {
            let holder_q = format!(
                "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default'}}) \
                 RETURN l.owner AS owner, l.expires_at_ms AS expires_at_ms"
            );
            let holder_res = exec_query(conn, &holder_q, &HashMap::new(), exec_opts).await;
            if let Ok(ref hr) = holder_res
                && let Some(row) = result_rows(hr).into_iter().next()
            {
                let holder = row
                    .first()
                    .and_then(result_val_to_string)
                    .unwrap_or_else(|| "unknown".to_string());
                tracing::warn!(holder = %holder, "Migration lock contention: lock already held");
                return Err(NetError::CoreError(Error::MigrationLocked(format!(
                    "Migration lock is held by '{holder}'"
                ))));
            }
            Err(err)
        }
    }
}

async fn renew_lock(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    owner: &str,
    fencing_token: &str,
    ttl_seconds: u64,
) -> Result<()> {
    let now = db_now_ms(conn, backend, exec_opts).await;
    let expires = now.saturating_add((ttl_seconds as i64).saturating_mul(1000));
    let mut params = HashMap::new();
    params.insert(
        "owner".to_string(),
        ParamValue::Json(serde_json::Value::String(owner.to_string())),
    );
    params.insert(
        "fencing_token".to_string(),
        ParamValue::Json(serde_json::Value::String(fencing_token.to_string())),
    );
    params.insert(
        "expires_at_ms".to_string(),
        ParamValue::Json(serde_json::json!(expires)),
    );

    let query = if backend.is_sql() {
        let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
        format!(
            "UPDATE {t_lock} SET expires_at_ms = $expires_at_ms \
             WHERE lock_id = 'default' AND owner = $owner AND fencing_token = $fencing_token \
             RETURNING owner;"
        )
    } else {
        format!(
            "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner, fencing_token: $fencing_token}}) \
             SET l.expires_at_ms = $expires_at_ms \
             RETURN l.owner AS owner"
        )
    };
    let res = exec_query(conn, &query, &params, exec_opts).await?;
    if result_rows(&res).is_empty() {
        return Err(NetError::CoreError(Error::MigrationLocked(format!(
            "Migration lock for owner '{owner}' was lost or fenced out by another runner"
        ))));
    }
    tracing::debug!(owner = %owner, ttl_seconds, "Renewed migration lock lease");
    Ok(())
}

async fn release_lock(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    owner: &str,
    fencing_token: Option<&str>,
) {
    let mut params = HashMap::new();
    params.insert(
        "owner".to_string(),
        ParamValue::Json(serde_json::Value::String(owner.to_string())),
    );
    let query = match (backend.is_sql(), fencing_token) {
        (true, Some(tok)) => {
            params.insert(
                "fencing_token".to_string(),
                ParamValue::Json(serde_json::Value::String(tok.to_string())),
            );
            let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
            format!(
                "DELETE FROM {t_lock} WHERE lock_id = 'default' AND owner = $owner AND fencing_token = $fencing_token;"
            )
        }
        (true, None) => {
            let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
            format!("DELETE FROM {t_lock} WHERE lock_id = 'default' AND owner = $owner;")
        }
        (false, Some(tok)) => {
            params.insert(
                "fencing_token".to_string(),
                ParamValue::Json(serde_json::Value::String(tok.to_string())),
            );
            format!(
                "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner, fencing_token: $fencing_token}}) DELETE l"
            )
        }
        (false, None) => {
            format!(
                "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner}}) DELETE l"
            )
        }
    };
    let _ = exec_query(conn, &query, &params, exec_opts).await;
    tracing::info!(owner = %owner, "Released migration lock");
}

fn validate_applied_chain(
    chain: &MigrationChain,
    applied: &[AppliedMigration],
) -> (Option<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut head: Option<String> = None;

    for (idx, app) in applied.iter().enumerate() {
        match chain.get(&app.id) {
            None => {
                errors.push(format!(
                    "Database records applied revision '{}' which is missing from disk",
                    app.id
                ));
            }
            Some(disk_rev) => {
                if !app.checksum.is_empty() && app.checksum != disk_rev.checksum {
                    errors.push(format!(
                        "Checksum mismatch for applied revision '{}': database has {}, disk has {}",
                        app.id, app.checksum, disk_rev.checksum
                    ));
                }
                if idx < chain.revisions.len() && chain.revisions[idx].revision.id != app.id {
                    errors.push(format!(
                        "Applied revision order mismatch at index {idx}: database has '{}', disk has '{}'",
                        app.id, chain.revisions[idx].revision.id
                    ));
                }
                head = Some(app.id.clone());
            }
        }
    }

    (head, errors)
}

fn resolve_current_head(
    chain: &MigrationChain,
    applied: &[AppliedMigration],
) -> Result<Option<String>> {
    if applied.is_empty() {
        return Ok(None);
    }
    let applied_ids: std::collections::HashSet<&str> =
        applied.iter().map(|a| a.id.as_str()).collect();
    let mut head: Option<String> = None;
    let mut seen_gap = false;
    for rev in &chain.revisions {
        if applied_ids.contains(rev.revision.id.as_str()) {
            if seen_gap {
                return Err(Error::MigrationError(format!(
                    "Non-contiguous migration history: '{}' is applied after an unapplied revision",
                    rev.revision.id
                ))
                .into());
            }
            head = Some(rev.revision.id.clone());
        } else {
            seen_gap = true;
        }
    }
    for app in applied {
        if chain.get(&app.id).is_none() {
            return Err(Error::MigrationError(format!(
                "Database records applied revision '{}' which does not exist in migrations directory",
                app.id
            ))
            .into());
        }
    }
    Ok(head)
}

fn verify_applied_checksums(chain: &MigrationChain, applied: &[AppliedMigration]) -> Result<()> {
    for app in applied {
        let Some(disk_rev) = chain.get(&app.id) else {
            return Err(Error::MigrationError(format!(
                "Database records applied revision '{}' missing from disk",
                app.id
            ))
            .into());
        };
        if !app.checksum.is_empty() && app.checksum != disk_rev.checksum {
            return Err(Error::MigrationChecksumMismatch(format!(
                "Applied revision '{}' was edited on disk (database has {}, disk has {})",
                app.id, app.checksum, disk_rev.checksum
            ))
            .into());
        }
    }
    Ok(())
}

async fn verify_lock_fence(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    owner: &str,
    fencing_token: &str,
) -> Result<()> {
    let mut params = HashMap::new();
    params.insert(
        "owner".to_string(),
        ParamValue::Json(serde_json::Value::String(owner.to_string())),
    );
    params.insert(
        "fencing_token".to_string(),
        ParamValue::Json(serde_json::Value::String(fencing_token.to_string())),
    );
    let query = if backend.is_sql() {
        let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
        format!(
            "SELECT owner FROM {t_lock} WHERE lock_id = 'default' AND owner = $owner AND fencing_token = $fencing_token;"
        )
    } else {
        format!(
            "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner, fencing_token: $fencing_token}}) RETURN l.owner AS owner"
        )
    };
    let res = exec_query(conn, &query, &params, exec_opts).await?;
    if result_rows(&res).is_empty() {
        return Err(NetError::CoreError(Error::MigrationLocked(format!(
            "Migration lock for owner '{owner}' was lost or fenced out by another runner"
        ))));
    }
    Ok(())
}

struct LockFence<'a> {
    owner: &'a str,
    token: &'a str,
    ttl_seconds: u64,
    fence_lost: Arc<AtomicBool>,
    last_renew: Instant,
}

impl<'a> LockFence<'a> {
    fn check_not_lost(&self) -> Result<()> {
        if self.fence_lost.load(Ordering::SeqCst) {
            return Err(NetError::CoreError(Error::MigrationLocked(format!(
                "Migration lock for owner '{}' was lost or fenced out by another runner",
                self.owner
            ))));
        }
        Ok(())
    }

    async fn ensure_valid(
        &mut self,
        conn: &mut Box<dyn AsyncConnection>,
        backend: BackendDialect,
        exec_opts: &ExecuteOptions,
    ) -> Result<()> {
        self.check_not_lost()?;
        let renew_every =
            Duration::from_millis((self.ttl_seconds.saturating_mul(1000) / 3).max(250));
        if self.last_renew.elapsed() >= renew_every {
            if let Err(err) = renew_lock(
                conn,
                backend,
                exec_opts,
                self.owner,
                self.token,
                self.ttl_seconds,
            )
            .await
            {
                if err.code() == voyager_ogm::ErrorCode::MigrationLocked {
                    self.fence_lost.store(true, Ordering::SeqCst);
                }
                return Err(err);
            }
            self.last_renew = Instant::now();
        } else if let Err(err) =
            verify_lock_fence(conn, backend, exec_opts, self.owner, self.token).await
        {
            if err.code() == voyager_ogm::ErrorCode::MigrationLocked {
                self.fence_lost.store(true, Ordering::SeqCst);
            }
            return Err(err);
        }
        Ok(())
    }
}

struct HeartbeatTask {
    stop: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct HeartbeatConfig {
    connect_uri: String,
    connect_opts: ConnectOptions,
    backend: BackendDialect,
    exec_opts: ExecuteOptions,
    owner: String,
    token: String,
    ttl_seconds: u64,
    fence_lost: Arc<AtomicBool>,
}

impl Drop for HeartbeatTask {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify.notify_one();
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

struct LockReleaseDropGuard {
    connect_uri: String,
    connect_opts: ConnectOptions,
    backend: BackendDialect,
    exec_opts: ExecuteOptions,
    owner: String,
    token: String,
    armed: bool,
}

impl LockReleaseDropGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LockReleaseDropGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let connect_uri = self.connect_uri.clone();
            let connect_opts = self.connect_opts.clone();
            let backend = self.backend;
            let exec_opts = self.exec_opts.clone();
            let owner = self.owner.clone();
            let token = self.token.clone();
            handle.spawn(async move {
                if let Ok(mut conn) = connect_any_with_options(&connect_uri, connect_opts).await {
                    release_lock(&mut conn, backend, &exec_opts, &owner, Some(&token)).await;
                    let _ = conn.close().await;
                }
            });
        }
    }
}

struct CatchUnwindFuture<F>(Pin<Box<F>>);

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let res =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.0.as_mut().poll(cx)));
        match res {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(val)) => Poll::Ready(Ok(val)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

impl HeartbeatTask {
    fn spawn(cfg: HeartbeatConfig) -> Self {
        let HeartbeatConfig {
            connect_uri,
            connect_opts,
            backend,
            exec_opts,
            owner,
            token,
            ttl_seconds,
            fence_lost,
        } = cfg;
        let stop = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let stop_bg = Arc::clone(&stop);
        let notify_bg = Arc::clone(&notify);
        let interval = Duration::from_millis((ttl_seconds.saturating_mul(1000) / 3).max(250));
        let dispatch = tracing::dispatcher::get_default(|d| d.clone());
        let handle = tokio::spawn(
            async move {
                let mut hb_conn: Option<Box<dyn AsyncConnection>> = None;
                loop {
                    tokio::select! {
                        _ = notify_bg.notified() => {
                            if stop_bg.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(interval) => {}
                    }
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    if hb_conn.is_none() {
                        match connect_any_with_options(&connect_uri, connect_opts.clone()).await {
                            Ok(c) => hb_conn = Some(c),
                            Err(err) => {
                                tracing::debug!(error = %redact_connection_credentials(&err.to_string()), "Migration lock heartbeat failed to open auxiliary connection");
                                continue;
                            }
                        }
                    }
                    if let Some(ref mut c) = hb_conn {
                        match renew_lock(c, backend, &exec_opts, &owner, &token, ttl_seconds).await {
                            Ok(()) => {}
                            Err(err) => {
                                if err.code() == voyager_ogm::ErrorCode::MigrationLocked {
                                    tracing::warn!(owner = %owner, "Background heartbeat detected migration lock loss");
                                    fence_lost.store(true, Ordering::SeqCst);
                                    break;
                                }
                                tracing::debug!(error = %redact_connection_credentials(&err.to_string()), "Background heartbeat renew_lock failed; reconnecting next interval");
                                if let Some(mut old) = hb_conn.take() {
                                    let _ = old.close().await;
                                }
                            }
                        }
                    }
                }
                if let Some(mut c) = hb_conn {
                    let _ = c.close().await;
                }
            }
            .with_subscriber(dispatch),
        );
        Self {
            stop,
            notify,
            handle: Some(handle),
        }
    }

    async fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify.notify_one();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

async fn write_progress_fenced(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    fence: &mut LockFence<'_>,
    progress: &MigrationProgress,
) -> Result<()> {
    fence.ensure_valid(conn, backend, exec_opts).await?;
    write_progress(conn, backend, exec_opts, progress).await
}

async fn clear_progress_fenced(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    fence: &mut LockFence<'_>,
    revision_id: &str,
) -> Result<()> {
    fence.ensure_valid(conn, backend, exec_opts).await?;
    clear_progress(conn, backend, exec_opts, revision_id).await
}

struct RevisionBookkeeping<'a> {
    direction: MigrationDirection,
    rev_id: &'a str,
    rev_parent: Option<&'a str>,
    rev_checksum: &'a str,
    seq: i64,
}

async fn finalize_revision_bookkeeping(
    ctx: &mut LockedRunTarget<'_>,
    fence: &mut LockFence<'_>,
    rev: &RevisionBookkeeping<'_>,
) -> Result<()> {
    fence
        .ensure_valid(ctx.conn, ctx.backend, ctx.exec_opts)
        .await?;
    if ctx.backend.is_sql() {
        ctx.conn.begin_transaction().await?;
        let tx_res = async {
            verify_lock_fence(
                ctx.conn,
                ctx.backend,
                ctx.exec_opts,
                fence.owner,
                fence.token,
            )
            .await?;
            match rev.direction {
                MigrationDirection::Upgrade => {
                    record_applied_revision(
                        ctx.conn,
                        ctx.backend,
                        ctx.exec_opts,
                        rev.rev_id,
                        rev.rev_parent,
                        rev.rev_checksum,
                        rev.seq,
                    )
                    .await?;
                }
                MigrationDirection::Downgrade => {
                    remove_applied_revision(ctx.conn, ctx.backend, ctx.exec_opts, rev.rev_id)
                        .await?;
                }
            }
            clear_progress(ctx.conn, ctx.backend, ctx.exec_opts, rev.rev_id).await?;
            Ok::<(), NetError>(())
        }
        .await;
        match tx_res {
            Ok(()) => {
                ctx.conn.commit_transaction().await?;
                Ok(())
            }
            Err(err) => {
                let _ = ctx.conn.rollback_transaction().await;
                Err(err)
            }
        }
    } else {
        // Graph engines execute applied-record mutation + progress cleanup as a single Cypher
        // write so transient failures cannot split them.
        match rev.direction {
            MigrationDirection::Upgrade => {
                let applied_at = db_now_ms(ctx.conn, ctx.backend, ctx.exec_opts).await;
                let mut params = HashMap::new();
                params.insert(
                    "id".to_string(),
                    ParamValue::Json(serde_json::Value::String(rev.rev_id.to_string())),
                );
                params.insert(
                    "parent".to_string(),
                    match rev.rev_parent {
                        Some(p) => ParamValue::Json(serde_json::Value::String(p.to_string())),
                        None => ParamValue::Json(serde_json::Value::Null),
                    },
                );
                params.insert(
                    "checksum".to_string(),
                    ParamValue::Json(serde_json::Value::String(rev.rev_checksum.to_string())),
                );
                params.insert(
                    "applied_at_ms".to_string(),
                    ParamValue::Json(serde_json::json!(applied_at)),
                );
                params.insert(
                    "seq".to_string(),
                    ParamValue::Json(serde_json::json!(rev.seq)),
                );
                let query = format!(
                    "MERGE (m:{MIGRATION_NODE_LABEL} {{id: $id}}) \
                     SET m.parent = $parent, m.checksum = $checksum, m.applied_at_ms = $applied_at_ms, m.seq = $seq \
                     WITH m \
                     OPTIONAL MATCH (p:{MIGRATION_PROGRESS_LABEL} {{revision_id: $id}}) \
                     DELETE p"
                );
                exec_query(ctx.conn, &query, &params, ctx.exec_opts).await?;
            }
            MigrationDirection::Downgrade => {
                let mut params = HashMap::new();
                params.insert(
                    "id".to_string(),
                    ParamValue::Json(serde_json::Value::String(rev.rev_id.to_string())),
                );
                let query = format!(
                    "OPTIONAL MATCH (m:{MIGRATION_NODE_LABEL} {{id: $id}}) \
                     OPTIONAL MATCH (p:{MIGRATION_PROGRESS_LABEL} {{revision_id: $id}}) \
                     DELETE m, p"
                );
                exec_query(ctx.conn, &query, &params, ctx.exec_opts).await?;
            }
        }
        Ok(())
    }
}

/// Reads current migration status (and optional drift report if `declared_schema` is given).
pub async fn status(
    uri: &ParsedUri,
    migrations_dir: &std::path::Path,
    declared_schema: Option<&SchemaDocument>,
    drift_options: Option<&DriftOptions>,
) -> Result<MigrationStatus> {
    let chain = load_migrations_dir(migrations_dir)?;
    let sum_path = resolve_sum_path(
        migrations_dir,
        drift_options.and_then(|d| d.sum_file.as_deref()),
    );
    let mut checksum_errors = Vec::new();
    let manifest_present = match load_voyager_sum_at(&sum_path)? {
        Some(manifest) => {
            if let Err(err) = manifest.verify(&chain.checksum_map(), true) {
                checksum_errors.push(err.to_string());
            }
            true
        }
        None => false,
    };

    let graph_override = drift_options.and_then(|d| d.graph_name.as_deref());
    let db_override = drift_options.and_then(|d| d.database.as_deref());
    let dialect_override = drift_options.and_then(|d| d.dialect.as_deref());
    let (mut conn, target, backend, mut exec_opts, _) =
        open_connection(uri, graph_override, db_override, dialect_override).await?;
    // Status is read-only: route FalkorDB reads through GRAPH.RO_QUERY so a
    // missing graph is not created as a side effect of checking migrations.
    exec_opts.read_only = Some(true);
    let applied = match read_applied_migrations(&mut conn, backend, &exec_opts).await {
        Ok(applied) => applied,
        Err(err) if is_empty_falkordb_graph(uri, &err) => Vec::new(),
        Err(err) => return Err(err),
    };
    let in_progress = match read_progress(&mut conn, backend, &exec_opts).await {
        Ok(progress) => progress,
        Err(err) if is_empty_falkordb_graph(uri, &err) => None,
        Err(err) => return Err(err),
    };
    let _ = conn.close().await;

    let (current_revision, db_errs) = validate_applied_chain(&chain, &applied);
    checksum_errors.extend(db_errs);

    let applied_set: std::collections::HashSet<&str> =
        applied.iter().map(|a| a.id.as_str()).collect();
    let pending: Vec<String> = chain
        .revisions
        .iter()
        .filter(|r| !applied_set.contains(r.revision.id.as_str()))
        .map(|r| r.revision.id.clone())
        .collect();

    let drift = if let Some(declared) = declared_schema {
        let d_opts = drift_options.cloned().unwrap_or_default();
        Some(drift_report(uri, declared, &d_opts).await?)
    } else {
        None
    };

    Ok(MigrationStatus {
        engine: target,
        applied,
        current_revision,
        pending,
        head_revision: chain.head().map(|r| r.revision.id.clone()),
        in_progress,
        checksum_manifest_present: manifest_present,
        checksum_errors,
        drift,
    })
}

/// Computes an upgrade or downgrade plan against the live database without mutating anything.
pub async fn plan(
    uri: &ParsedUri,
    direction: MigrationDirection,
    options: &MigrationRunOptions,
) -> Result<MigrationPlan> {
    let chain = load_migrations_dir(&options.migrations_dir)?;
    let sum_path = resolve_sum_path(&options.migrations_dir, options.sum_file.as_deref());
    verify_voyager_sum_at_if_present(&sum_path, &chain)?;

    let mut ctx = open_connection_full(
        uri,
        options.graph_name.as_deref(),
        options.database.as_deref(),
        options.dialect.as_deref(),
    )
    .await?;
    let scs = ctx.conn.standard_conforming_strings();
    let applied = read_applied_migrations(&mut ctx.conn, ctx.backend, &ctx.exec_opts).await?;
    let _ = ctx.conn.close().await;

    verify_applied_checksums(&chain, &applied)?;
    let from_rev = resolve_current_head(&chain, &applied)?;
    let effective_to = default_downgrade_target(
        direction,
        &chain,
        from_rev.as_deref(),
        options.to.as_deref(),
    );

    let compile_opts = CompileMigrationOptions::new()
        .with_graph_name(ctx.effective_graph)
        .with_database(ctx.effective_database)
        .with_allow_unsupported(options.allow_unsupported)
        .with_read_only(options.read_only)
        .with_protected(options.protected)
        .with_allow_destructive(options.allow_destructive)
        .with_allowed_destructive_steps(options.allow_destructive_steps.clone())
        .with_expected_plan_hash(options.plan_hash.clone());
    let mut compiled = compile_plan(
        &chain,
        direction,
        from_rev.as_deref(),
        effective_to.as_deref(),
        ctx.target,
        &compile_opts,
    )?;
    reclassify_plan_for_scs(&mut compiled, &chain, direction, scs, &compile_opts)?;
    check_plan_guardrails(&compiled, &compile_opts)?;
    Ok(compiled)
}

fn normalize_target_sentinel(
    direction: MigrationDirection,
    target: Option<&str>,
) -> Option<String> {
    match direction {
        MigrationDirection::Upgrade => target
            .filter(|t| !t.eq_ignore_ascii_case("head"))
            .map(str::to_string),
        MigrationDirection::Downgrade => match target {
            None => Some("base".to_string()),
            Some(t) if t.eq_ignore_ascii_case("base") => Some("base".to_string()),
            Some(t) => Some(t.to_string()),
        },
    }
}

fn progress_already_settled(prog: &MigrationProgress, applied: &[AppliedMigration]) -> bool {
    match prog.direction {
        MigrationDirection::Upgrade => applied.iter().any(|a| a.id == prog.revision_id),
        MigrationDirection::Downgrade => !applied.iter().any(|a| a.id == prog.revision_id),
    }
}

async fn has_active_lock(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
) -> Result<bool> {
    let now = db_now_ms(conn, backend, exec_opts).await;
    let mut params = HashMap::new();
    params.insert(
        "now_ms".to_string(),
        ParamValue::Json(serde_json::json!(now)),
    );
    let query = if backend.is_sql() {
        let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
        let check_sql = format!(
            "SELECT to_regclass('{}')::text AS reg",
            t_lock.replace('"', "")
        );
        let check = exec_query(conn, &check_sql, &HashMap::new(), exec_opts).await?;
        let exists = result_rows(&check)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_string)
            .is_some();
        if !exists {
            return Ok(false);
        }
        format!(
            "SELECT owner FROM {t_lock} WHERE lock_id = 'default' AND expires_at_ms >= $now_ms;"
        )
    } else {
        format!(
            "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default'}}) WHERE l.expires_at_ms >= $now_ms RETURN l.owner AS owner"
        )
    };
    let res = exec_query(conn, &query, &params, exec_opts).await?;
    Ok(!result_rows(&res).is_empty())
}

fn default_downgrade_target(
    direction: MigrationDirection,
    chain: &MigrationChain,
    from_rev: Option<&str>,
    requested_to: Option<&str>,
) -> Option<String> {
    if direction == MigrationDirection::Upgrade {
        return requested_to.map(str::to_string);
    }
    if let Some(to) = requested_to {
        return Some(to.to_string());
    }
    // Default downgrade rolls back 1 revision (to its parent, or "base" if root).
    let Some(head_id) = from_rev else {
        return Some("base".to_string());
    };
    let parent = chain
        .get(head_id)
        .and_then(|r| r.revision.parent.as_deref())
        .unwrap_or("base");
    Some(parent.to_string())
}

struct PreLockCheckTarget<'a> {
    conn: &'a mut Box<dyn AsyncConnection>,
    target: EngineTarget,
    backend: BackendDialect,
    exec_opts: &'a ExecuteOptions,
    effective_graph: Option<&'a str>,
    effective_database: Option<&'a str>,
    run_span: &'a tracing::Span,
}

async fn check_pre_lock_guardrails_and_noop(
    ctx: PreLockCheckTarget<'_>,
    chain: &MigrationChain,
    direction: MigrationDirection,
    options: &MigrationRunOptions,
) -> Result<Option<MigrationApplyResult>> {
    let pre_applied = read_applied_migrations(ctx.conn, ctx.backend, ctx.exec_opts).await?;
    let pre_progress = read_progress(ctx.conn, ctx.backend, ctx.exec_opts).await?;
    verify_applied_checksums(chain, &pre_applied)?;

    let pre_from = resolve_current_head(chain, &pre_applied)?;
    let pre_settled = pre_progress
        .as_ref()
        .is_some_and(|p| progress_already_settled(p, &pre_applied));
    let pre_effective_progress = if pre_settled {
        None
    } else {
        pre_progress.as_ref()
    };
    let pre_resume_to = options.to.clone().or_else(|| {
        options
            .resume
            .then_some(())
            .and_then(|()| pre_effective_progress.and_then(|p| p.to_revision.clone()))
    });
    let pre_effective_to = default_downgrade_target(
        direction,
        chain,
        pre_from.as_deref(),
        pre_resume_to.as_deref(),
    );
    let pre_compile_opts = CompileMigrationOptions::new()
        .with_graph_name(ctx.effective_graph.map(str::to_string))
        .with_database(ctx.effective_database.map(str::to_string))
        .with_allow_unsupported(options.allow_unsupported)
        .with_read_only(options.read_only)
        .with_protected(options.protected)
        .with_allow_destructive(options.allow_destructive)
        .with_allowed_destructive_steps(options.allow_destructive_steps.clone())
        .with_expected_plan_hash(options.plan_hash.clone());
    let pre_needs_guardrail_check = match pre_effective_progress {
        None => true,
        Some(prog) => !options.resume || prog.status != "bookkeeping_pending",
    };
    let mut pre_plan = compile_plan(
        chain,
        direction,
        pre_from.as_deref(),
        pre_effective_to.as_deref(),
        ctx.target,
        &pre_compile_opts,
    )?;
    let scs = ctx.conn.standard_conforming_strings();
    reclassify_plan_for_scs(&mut pre_plan, chain, direction, scs, &pre_compile_opts)?;
    validate_pg_plan_single_statements(&pre_plan, ctx.backend, scs)?;
    if pre_needs_guardrail_check {
        check_plan_guardrails(&pre_plan, &pre_compile_opts)?;
        if pre_progress.is_none()
            && pre_plan.is_empty()
            && !has_active_lock(ctx.conn, ctx.backend, ctx.exec_opts).await?
        {
            ctx.run_span
                .record("from", pre_from.as_deref().unwrap_or("base"));
            ctx.run_span.record(
                "to",
                pre_effective_to.as_deref().unwrap_or(
                    if direction == MigrationDirection::Upgrade {
                        "head"
                    } else {
                        "base"
                    },
                ),
            );
            return Ok(Some(MigrationApplyResult {
                direction,
                engine: ctx.target,
                dry_run: false,
                plan: pre_plan,
                applied_revisions: Vec::new(),
                revision_durations: Vec::new(),
                executed_statements: 0,
                resumed_from_step: None,
                current_revision: pre_from,
            }));
        }
    }
    Ok(None)
}

/// Applies forward migrations (`upgrade`).
pub async fn upgrade(
    uri: &ParsedUri,
    options: &MigrationRunOptions,
) -> Result<MigrationApplyResult> {
    run_migration(uri, MigrationDirection::Upgrade, options).await
}

/// Rolls back applied migrations (`downgrade`).
pub async fn downgrade(
    uri: &ParsedUri,
    options: &MigrationRunOptions,
) -> Result<MigrationApplyResult> {
    run_migration(uri, MigrationDirection::Downgrade, options).await
}

async fn run_migration(
    uri: &ParsedUri,
    direction: MigrationDirection,
    options: &MigrationRunOptions,
) -> Result<MigrationApplyResult> {
    ensure_supported_uri(uri)?;
    if !options.dry_run {
        validate_lock_ttl(options.lock_ttl_seconds)?;
        if options.read_only {
            return Err(NetError::CoreError(Error::MigrationGuardrailBlocked(
                "Operation refused: connection/runner is in read-only mode (--read-only)"
                    .to_string(),
            )));
        }
    }
    let chain = load_migrations_dir(&options.migrations_dir)?;
    let sum_path = resolve_sum_path(&options.migrations_dir, options.sum_file.as_deref());
    verify_voyager_sum_at_if_present(&sum_path, &chain)?;

    let mut ctx = open_connection_full(
        uri,
        options.graph_name.as_deref(),
        options.database.as_deref(),
        options.dialect.as_deref(),
    )
    .await?;

    let span = tracing::info_span!(
        "migration_run",
        engine = %ctx.target.as_str(),
        direction = %direction.as_str(),
        dry_run = options.dry_run,
        from = tracing::field::Empty,
        to = tracing::field::Empty,
    );
    let run_span_handle = span.clone();

    async move {
        if options.dry_run {
            let scs = ctx.conn.standard_conforming_strings();
            let applied =
                read_applied_migrations(&mut ctx.conn, ctx.backend, &ctx.exec_opts).await?;
            let _ = ctx.conn.close().await;

            verify_applied_checksums(&chain, &applied)?;
            let from_rev = resolve_current_head(&chain, &applied)?;
            let effective_to = default_downgrade_target(
                direction,
                &chain,
                from_rev.as_deref(),
                options.to.as_deref(),
            );
            run_span_handle.record("from", from_rev.as_deref().unwrap_or("base"));
            run_span_handle.record(
                "to",
                effective_to
                    .as_deref()
                    .unwrap_or(if direction == MigrationDirection::Upgrade {
                        "head"
                    } else {
                        "base"
                    }),
            );
            let compile_opts = CompileMigrationOptions::new()
                .with_graph_name(ctx.effective_graph.clone())
                .with_database(ctx.effective_database.clone())
                .with_allow_unsupported(options.allow_unsupported)
                // A dry run executes nothing, so a read-only runner can still preview the plan.
                .with_read_only(false)
                .with_protected(options.protected)
                .with_allow_destructive(options.allow_destructive)
                .with_allowed_destructive_steps(options.allow_destructive_steps.clone())
                .with_expected_plan_hash(options.plan_hash.clone());
            let mut compiled_plan = compile_plan(
                &chain,
                direction,
                from_rev.as_deref(),
                effective_to.as_deref(),
                ctx.target,
                &compile_opts,
            )?;
            reclassify_plan_for_scs(&mut compiled_plan, &chain, direction, scs, &compile_opts)?;
            check_plan_guardrails(&compiled_plan, &compile_opts)?;
            return Ok(MigrationApplyResult {
                direction,
                engine: ctx.target,
                dry_run: true,
                plan: compiled_plan,
                applied_revisions: Vec::new(),
                revision_durations: Vec::new(),
                executed_statements: 0,
                resumed_from_step: None,
                current_revision: from_rev,
            });
        }

        // Pre-lock read-only guardrail and no-op check so refused or up-to-date runs do not
        // create bookkeeping tables, constraints, or lock rows (F3/F8).
        match check_pre_lock_guardrails_and_noop(
            PreLockCheckTarget {
                conn: &mut ctx.conn,
                target: ctx.target,
                backend: ctx.backend,
                exec_opts: &ctx.exec_opts,
                effective_graph: ctx.effective_graph.as_deref(),
                effective_database: ctx.effective_database.as_deref(),
                run_span: &run_span_handle,
            },
            &chain,
            direction,
            options,
        )
        .await
        {
            Ok(Some(noop_res)) => {
                let _ = ctx.conn.close().await;
                return Ok(noop_res);
            }
            Ok(None) => {}
            Err(err) => {
                let _ = ctx.conn.close().await;
                return Err(err);
            }
        }

        ensure_pg_tables(&mut ctx.conn, ctx.backend, &ctx.exec_opts).await?;
        let owner = options.owner_id.clone().unwrap_or_else(default_owner_id);
        let fencing_token = new_fencing_token();
        if let Err(err) = acquire_lock(
            &mut ctx.conn,
            ctx.backend,
            &ctx.exec_opts,
            &LeaseRequest {
                graph_name: ctx.effective_graph.as_deref(),
                owner: &owner,
                fencing_token: &fencing_token,
                ttl_seconds: options.lock_ttl_seconds,
                target_revision: options.to.as_deref(),
            },
        )
        .await
        {
            let _ = ctx.conn.close().await;
            return Err(err);
        }

        let mut release_guard = LockReleaseDropGuard {
            connect_uri: ctx.connect_uri.clone(),
            connect_opts: ctx.connect_opts.clone(),
            backend: ctx.backend,
            exec_opts: ctx.exec_opts.clone(),
            owner: owner.clone(),
            token: fencing_token.clone(),
            armed: true,
        };

        let fence_lost = Arc::new(AtomicBool::new(false));
        let heartbeat = HeartbeatTask::spawn(HeartbeatConfig {
            connect_uri: ctx.connect_uri.clone(),
            connect_opts: ctx.connect_opts.clone(),
            backend: ctx.backend,
            exec_opts: ctx.exec_opts.clone(),
            owner: owner.clone(),
            token: fencing_token.clone(),
            ttl_seconds: options.lock_ttl_seconds,
            fence_lost: Arc::clone(&fence_lost),
        });

        let mut fence = LockFence {
            owner: &owner,
            token: &fencing_token,
            ttl_seconds: options.lock_ttl_seconds,
            fence_lost,
            last_renew: Instant::now(),
        };

        let exec_outcome = {
            let mut locked_target = LockedRunTarget {
                conn: &mut ctx.conn,
                target: ctx.target,
                backend: ctx.backend,
                exec_opts: &ctx.exec_opts,
                effective_graph: ctx.effective_graph.as_deref(),
                effective_database: ctx.effective_database.as_deref(),
                run_span: run_span_handle.clone(),
            };
            CatchUnwindFuture(Box::pin(execute_under_lock(
                &mut locked_target,
                &chain,
                direction,
                options,
                &mut fence,
            )))
            .await
        };

        heartbeat.shutdown().await;
        release_lock(
            &mut ctx.conn,
            ctx.backend,
            &ctx.exec_opts,
            &owner,
            Some(&fencing_token),
        )
        .await;
        release_guard.disarm();
        let _ = ctx.conn.close().await;

        match exec_outcome {
            Ok(locked_result) => locked_result,
            Err(panic_payload) => std::panic::resume_unwind(panic_payload),
        }
    }
    .instrument(span)
    .await
}

struct LockedRunTarget<'a> {
    conn: &'a mut Box<dyn AsyncConnection>,
    target: EngineTarget,
    backend: BackendDialect,
    exec_opts: &'a ExecuteOptions,
    effective_graph: Option<&'a str>,
    effective_database: Option<&'a str>,
    run_span: tracing::Span,
}

async fn execute_under_lock(
    ctx: &mut LockedRunTarget<'_>,
    chain: &MigrationChain,
    direction: MigrationDirection,
    options: &MigrationRunOptions,
    fence: &mut LockFence<'_>,
) -> Result<MigrationApplyResult> {
    let mut applied = read_applied_migrations(ctx.conn, ctx.backend, ctx.exec_opts).await?;
    let mut in_progress = read_progress(ctx.conn, ctx.backend, ctx.exec_opts).await?;
    verify_applied_checksums(chain, &applied)?;

    let mut finalized_revs = Vec::new();
    let mut finalized_timings = Vec::new();
    let mut resumed_from_finalized: Option<usize> = None;

    if let Some(ref prog) = in_progress
        && progress_already_settled(prog, &applied)
    {
        tracing::warn!(
            revision = %prog.revision_id,
            direction = %prog.direction,
            status = %prog.status,
            "Clearing stale progress record because revision is already settled"
        );
        clear_progress_fenced(
            ctx.conn,
            ctx.backend,
            ctx.exec_opts,
            fence,
            &prog.revision_id,
        )
        .await?;
        in_progress = None;
    }

    if let Some(ref prog) = in_progress
        && prog.status == "bookkeeping_pending"
    {
        if !options.resume {
            return Err(NetError::CoreError(Error::MigrationInProgress(format!(
                "Revision '{}' completed DDL execution but bookkeeping failed ({}); run with --resume to finalize bookkeeping without replaying DDL",
                prog.revision_id,
                prog.last_error.as_deref().unwrap_or("unknown error")
            ))));
        }
        if prog.direction != direction {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume {} run: recorded bookkeeping-pending run for '{}' has direction '{}'",
                direction, prog.revision_id, prog.direction
            ))));
        }
        if prog.checksum.is_empty() || prog.plan_hash.is_empty() {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': progress record has an empty checksum or plan hash (legacy/incomplete record); clear progress and re-run",
                prog.revision_id
            ))));
        }
        let disk_rev = chain.get(&prog.revision_id).ok_or_else(|| {
            NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume bookkeeping for revision '{}': revision missing from disk",
                prog.revision_id
            )))
        })?;
        if prog.checksum != disk_rev.checksum {
            return Err(NetError::CoreError(Error::MigrationChecksumMismatch(
                format!(
                    "Cannot resume revision '{}': migration file was edited after execution (recorded {}, disk {})",
                    prog.revision_id, prog.checksum, disk_rev.checksum
                ),
            )));
        }
        let from_rev_now = resolve_current_head(chain, &applied)?;
        if prog.from_revision != from_rev_now {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': database head changed from {:?} to {:?}",
                prog.revision_id, prog.from_revision, from_rev_now
            ))));
        }
        if let Some(ref requested_to) = options.to {
            let norm_req = normalize_target_sentinel(direction, Some(requested_to.as_str()));
            let norm_rec = normalize_target_sentinel(direction, prog.to_revision.as_deref());
            if norm_rec != norm_req {
                return Err(NetError::CoreError(Error::MigrationError(format!(
                    "Cannot resume revision '{}': target {:?} differs from original target {:?}",
                    prog.revision_id, requested_to, prog.to_revision
                ))));
            }
        }
        let effective_prog_to = default_downgrade_target(
            direction,
            chain,
            from_rev_now.as_deref(),
            options.to.as_deref().or(prog.to_revision.as_deref()),
        );
        let prog_compile_opts = CompileMigrationOptions::new()
            .with_graph_name(ctx.effective_graph.map(str::to_string))
            .with_database(ctx.effective_database.map(str::to_string))
            .with_allow_unsupported(options.allow_unsupported)
            .with_read_only(options.read_only)
            .with_protected(options.protected)
            .with_allow_destructive(options.allow_destructive)
            .with_allowed_destructive_steps(options.allow_destructive_steps.clone())
            .with_expected_plan_hash(options.plan_hash.clone());
        let mut prog_plan = compile_plan(
            chain,
            direction,
            from_rev_now.as_deref(),
            effective_prog_to.as_deref(),
            ctx.target,
            &prog_compile_opts,
        )?;
        let scs = ctx.conn.standard_conforming_strings();
        reclassify_plan_for_scs(&mut prog_plan, chain, direction, scs, &prog_compile_opts)?;
        if prog_plan.plan_hash != prog.plan_hash {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': compiled plan hash '{}' differs from recorded plan hash '{}'",
                prog.revision_id, prog_plan.plan_hash, prog.plan_hash
            ))));
        }

        let next_seq = applied
            .iter()
            .filter_map(|a| a.seq)
            .max()
            .unwrap_or(applied.len() as i64)
            + 1;
        let t0 = Instant::now();
        tracing::info!(
            revision = %prog.revision_id,
            direction = %prog.direction,
            "Resuming bookkeeping_pending checkpoint without replaying DDL"
        );
        finalize_revision_bookkeeping(
            ctx,
            fence,
            &RevisionBookkeeping {
                direction: prog.direction,
                rev_id: &prog.revision_id,
                rev_parent: disk_rev.revision.parent.as_deref(),
                rev_checksum: &disk_rev.checksum,
                seq: next_seq,
            },
        )
        .await?;
        resumed_from_finalized = Some(prog.completed_steps);
        finalized_revs.push(prog.revision_id.clone());
        finalized_timings.push(AppliedRevisionTiming {
            id: prog.revision_id.clone(),
            duration_ms: t0.elapsed().as_millis() as u64,
        });
        applied = read_applied_migrations(ctx.conn, ctx.backend, ctx.exec_opts).await?;
        in_progress = None;
    }

    let from_rev = resolve_current_head(chain, &applied)?;

    if let Some(ref prog) = in_progress {
        if !options.resume {
            return Err(NetError::CoreError(Error::MigrationInProgress(format!(
                "Revision '{}' has an interrupted {} run at step {}/{}; pass --resume to continue",
                prog.revision_id, prog.direction, prog.completed_steps, prog.total_steps
            ))));
        }
        if prog.direction != direction {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume {} run: recorded in-progress run for '{}' has direction '{}'",
                direction, prog.revision_id, prog.direction
            ))));
        }
        if prog.checksum.is_empty() || prog.plan_hash.is_empty() {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': progress record has an empty checksum or plan hash (legacy/incomplete record); clear progress and re-run",
                prog.revision_id
            ))));
        }
        let disk_rev = chain.get(&prog.revision_id).ok_or_else(|| {
            NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': revision no longer exists on disk",
                prog.revision_id
            )))
        })?;
        if prog.checksum != disk_rev.checksum {
            return Err(NetError::CoreError(Error::MigrationChecksumMismatch(
                format!(
                    "Cannot resume revision '{}': migration file was modified on disk (recorded {}, disk {})",
                    prog.revision_id, prog.checksum, disk_rev.checksum
                ),
            )));
        }
        if prog.from_revision != from_rev {
            return Err(NetError::CoreError(Error::MigrationError(format!(
                "Cannot resume revision '{}': database head changed from {:?} to {:?}",
                prog.revision_id, prog.from_revision, from_rev
            ))));
        }
        if let Some(ref requested_to) = options.to {
            let norm_req = normalize_target_sentinel(direction, Some(requested_to.as_str()));
            let norm_rec = normalize_target_sentinel(direction, prog.to_revision.as_deref());
            if norm_rec != norm_req {
                return Err(NetError::CoreError(Error::MigrationError(format!(
                    "Cannot resume revision '{}': requested target '{}' differs from recorded target {:?}",
                    prog.revision_id, requested_to, prog.to_revision
                ))));
            }
        }
        tracing::info!(
            revision = %prog.revision_id,
            completed_steps = prog.completed_steps,
            total_steps = prog.total_steps,
            "Resuming interrupted migration revision"
        );
    }

    let resume_to = options
        .to
        .clone()
        .or_else(|| in_progress.as_ref().and_then(|p| p.to_revision.clone()));
    let effective_to =
        default_downgrade_target(direction, chain, from_rev.as_deref(), resume_to.as_deref());
    ctx.run_span
        .record("from", from_rev.as_deref().unwrap_or("base"));
    ctx.run_span.record(
        "to",
        effective_to
            .as_deref()
            .unwrap_or(if direction == MigrationDirection::Upgrade {
                "head"
            } else {
                "base"
            }),
    );

    let compile_opts = CompileMigrationOptions::new()
        .with_graph_name(ctx.effective_graph.map(str::to_string))
        .with_database(ctx.effective_database.map(str::to_string))
        .with_allow_unsupported(options.allow_unsupported)
        .with_read_only(options.read_only)
        .with_protected(options.protected)
        .with_allow_destructive(options.allow_destructive)
        .with_allowed_destructive_steps(options.allow_destructive_steps.clone())
        .with_expected_plan_hash(options.plan_hash.clone());
    let mut compiled_plan = compile_plan(
        chain,
        direction,
        from_rev.as_deref(),
        effective_to.as_deref(),
        ctx.target,
        &compile_opts,
    )?;
    let scs = ctx.conn.standard_conforming_strings();
    reclassify_plan_for_scs(&mut compiled_plan, chain, direction, scs, &compile_opts)?;

    if let Some(ref prog) = in_progress
        && compiled_plan.plan_hash != prog.plan_hash
    {
        return Err(NetError::CoreError(Error::MigrationError(format!(
            "Cannot resume revision '{}': compiled plan hash '{}' differs from recorded plan hash '{}'",
            prog.revision_id, compiled_plan.plan_hash, prog.plan_hash
        ))));
    }

    check_plan_guardrails(&compiled_plan, &compile_opts)?;
    validate_pg_plan_single_statements(&compiled_plan, ctx.backend, scs)?;
    let repair_statements = ensure_graph_repair(ctx, &compiled_plan, fence).await?;

    if compiled_plan.is_empty() && in_progress.is_none() {
        tracing::info!(
            current_revision = ?from_rev,
            finalized = !finalized_revs.is_empty(),
            "No pending migration steps to execute"
        );
        return Ok(MigrationApplyResult {
            direction,
            engine: ctx.target,
            dry_run: false,
            plan: compiled_plan,
            applied_revisions: finalized_revs,
            revision_durations: finalized_timings,
            executed_statements: repair_statements,
            resumed_from_step: resumed_from_finalized,
            current_revision: from_rev,
        });
    }

    let mut next_seq: i64 = applied
        .iter()
        .filter_map(|a| a.seq)
        .max()
        .unwrap_or(applied.len() as i64);

    let mut result = execute_plan_locked(
        ctx,
        &compiled_plan,
        in_progress.as_ref(),
        options.resume,
        fence,
        &mut next_seq,
    )
    .await?;
    result.executed_statements += repair_statements;

    if !finalized_revs.is_empty() {
        let mut combined_revs = finalized_revs;
        combined_revs.extend(result.applied_revisions);
        result.applied_revisions = combined_revs;
        let mut combined_timings = finalized_timings;
        combined_timings.extend(result.revision_durations);
        result.revision_durations = combined_timings;
        if result.resumed_from_step.is_none() {
            result.resumed_from_step = resumed_from_finalized;
        }
    }
    Ok(result)
}

/// Returns the query that checks whether a PostgreSQL SQL/PGQ graph exists.
///
/// `to_regclass` resolves the name the same way PostgreSQL resolves the unquoted
/// graph name in `CREATE PROPERTY GRAPH`: it obeys `search_path` and folds
/// unquoted identifiers, and it also accepts schema-qualified names.
fn pgq_graph_exists_sql() -> &'static str {
    "SELECT 1 FROM pg_class c WHERE c.oid = to_regclass($graph) AND c.relkind = 'g' LIMIT 1;"
}

/// Verifies that a single PostgreSQL migration DDL string contains exactly one SQL statement.
fn ensure_single_pg_migration_statement(
    stmt: &str,
    backend: BackendDialect,
    standard_conforming_strings: bool,
) -> Result<()> {
    let cfg = match backend {
        BackendDialect::PostgresPgq => DialectConfig::sql_postgres(standard_conforming_strings),
        BackendDialect::Age => DialectConfig::sql_postgres_age(standard_conforming_strings),
        _ => return Ok(()),
    };
    let mut code_statements = 0usize;
    let mut has_error = false;
    for span in voyager_lex::split_statements(stmt, cfg) {
        has_error |= span.has_error;
        if span.has_code {
            code_statements += 1;
        }
    }
    if has_error {
        return Err(NetError::CoreError(Error::MigrationError(
            "Refusing PostgreSQL migration statement with unterminated or invalid lexical syntax"
                .to_string(),
        )));
    }
    if code_statements != 1 {
        return Err(NetError::CoreError(Error::MigrationError(format!(
            "PostgreSQL migration DDL steps must contain exactly one SQL statement per step entry (found {code_statements} statements)"
        ))));
    }
    Ok(())
}

/// Validates every statement in a PostgreSQL migration plan before any DDL is sent.
fn validate_pg_plan_single_statements(
    plan: &MigrationPlan,
    backend: BackendDialect,
    standard_conforming_strings: bool,
) -> Result<()> {
    if !backend.is_sql() {
        return Ok(());
    }
    for stmt in &plan.graph_repair_ddl {
        ensure_single_pg_migration_statement(stmt, backend, standard_conforming_strings)?;
    }
    for rev in &plan.revisions {
        for step in &rev.steps {
            for stmt in &step.statements {
                ensure_single_pg_migration_statement(stmt, backend, standard_conforming_strings)?;
            }
        }
    }
    Ok(())
}

/// Recreates a missing PostgreSQL SQL/PGQ graph before in-place graph changes run.
async fn ensure_graph_repair(
    ctx: &mut LockedRunTarget<'_>,
    plan: &MigrationPlan,
    fence: &mut LockFence<'_>,
) -> Result<usize> {
    if ctx.backend != BackendDialect::PostgresPgq || plan.graph_repair_ddl.is_empty() {
        return Ok(0);
    }
    let Some(graph) = ctx.effective_graph else {
        return Ok(0);
    };
    let mut params = HashMap::new();
    params.insert(
        "graph".to_string(),
        ParamValue::Json(serde_json::Value::String(graph.to_string())),
    );
    let exists = exec_query(ctx.conn, pgq_graph_exists_sql(), &params, ctx.exec_opts)
        .await?
        .result_rows
        .as_ref()
        .is_some_and(|rows| !rows.is_empty());
    if exists {
        return Ok(0);
    }
    tracing::warn!(
        graph = %graph,
        "Property graph is missing before an in-place migration; rebuilding it from the recorded schema"
    );
    let mut executed = 0;
    for stmt in &plan.graph_repair_ddl {
        fence
            .ensure_valid(ctx.conn, ctx.backend, ctx.exec_opts)
            .await?;
        tracing::info!(
            graph = %graph,
            statement = %stmt,
            "Executing property graph repair statement"
        );
        ensure_single_pg_migration_statement(
            stmt,
            ctx.backend,
            ctx.conn.standard_conforming_strings(),
        )?;
        exec_query(ctx.conn, stmt, &HashMap::new(), ctx.exec_opts).await?;
        executed += 1;
    }
    Ok(executed)
}

async fn execute_plan_locked(
    ctx: &mut LockedRunTarget<'_>,
    plan: &MigrationPlan,
    in_progress: Option<&MigrationProgress>,
    resume: bool,
    fence: &mut LockFence<'_>,
    next_seq: &mut i64,
) -> Result<MigrationApplyResult> {
    let mut executed_revs = Vec::new();
    let mut revision_durations = Vec::new();
    let mut executed_stmts = 0usize;
    let mut resumed_from_step = None;
    let mut current_head = plan.from_revision.clone();
    let is_drop = plan.direction == MigrationDirection::Downgrade;

    for (rev_idx, rev) in plan.revisions.iter().enumerate() {
        let rev_span = tracing::info_span!(
            "migration_revision",
            revision = %rev.id,
            direction = %plan.direction.as_str(),
            duration_ms = tracing::field::Empty,
        );
        let rev_span_handle = rev_span.clone();
        let rev_out = async {
            let rev_start = Instant::now();
            let start_step = if resume
                && let Some(prog) = in_progress
                && prog.revision_id == rev.id
            {
                let s = prog.completed_steps.min(rev.steps.len());
                resumed_from_step = Some(s);
                s
            } else {
                0
            };
            let replaying_revision =
                resume && in_progress.is_some_and(|prog| prog.revision_id == rev.id);

            let remaining_plan_hash = if rev_idx == 0 {
                plan.plan_hash.clone()
            } else {
                compute_plan_hash(
                    plan.direction,
                    plan.engine,
                    current_head.as_deref(),
                    plan.to_revision.as_deref(),
                    ctx.effective_graph,
                    plan.database.as_deref().or(ctx.effective_database),
                    &plan.revisions[rev_idx..],
                )
            };

            let mut progress = MigrationProgress {
                revision_id: rev.id.clone(),
                direction: plan.direction,
                checksum: rev.checksum.clone(),
                from_revision: current_head.clone(),
                to_revision: normalize_target_sentinel(plan.direction, plan.to_revision.as_deref()),
                plan_hash: remaining_plan_hash,
                completed_steps: start_step,
                total_steps: rev.steps.len(),
                status: "applying".to_string(),
                last_error: None,
                updated_at_ms: now_ms(),
            };
            write_progress_fenced(ctx.conn, ctx.backend, ctx.exec_opts, fence, &progress).await?;

            for step in rev.steps.iter().skip(start_step) {
                fence
                    .ensure_valid(ctx.conn, ctx.backend, ctx.exec_opts)
                    .await?;
                for warning in &step.warnings {
                    tracing::warn!(
                        revision = %rev.id,
                        step = step.step_index,
                        "{warning}"
                    );
                }
                for (stmt_index, stmt) in step.statements.iter().enumerate() {
                    fence
                        .ensure_valid(ctx.conn, ctx.backend, ctx.exec_opts)
                        .await?;
                    let stmt_hash = &sha256_hex(stmt.as_bytes())[..12];
                    tracing::debug!(
                        revision = %rev.id,
                        step = step.step_index,
                        stmt_index,
                        stmt_len = stmt.len(),
                        stmt_hash = %stmt_hash,
                        "Executing migration statement"
                    );
                    if !step.is_raw {
                        tracing::trace!(
                            revision = %rev.id,
                            step = step.step_index,
                            stmt_index,
                            statement = %redact_connection_credentials(stmt),
                            "Compiled migration statement text"
                        );
                    }
                    ensure_single_pg_migration_statement(
                        stmt,
                        ctx.backend,
                        ctx.conn.standard_conforming_strings(),
                    )?;
                    let res = exec_query(ctx.conn, stmt, &HashMap::new(), ctx.exec_opts).await;
                    if let Err(err) = res {
                        if is_idempotent_ddl_error(
                            &err,
                            ctx.backend,
                            is_drop,
                            step.is_raw,
                            stmt,
                            replaying_revision,
                        ) {
                            tracing::debug!(
                                revision = %rev.id,
                                step = step.step_index,
                                stmt_index,
                                error = %redact_statement_fragments_for_dialect(&err.to_string(), ctx.backend.is_sql()),
                                "Ignoring idempotent DDL error"
                            );
                            continue;
                        }
                        let safe_err = redact_migration_net_error(err, ctx.backend.is_sql());
                        tracing::debug!(
                            revision = %rev.id,
                            step = step.step_index,
                            stmt_index,
                            code = %safe_err.code(),
                            error = %safe_err,
                            "Migration statement failed"
                        );
                        progress.status = "failed".to_string();
                        progress.last_error = Some(describe_error(&safe_err));
                        progress.updated_at_ms = now_ms();
                        let _ = write_progress_fenced(
                            ctx.conn,
                            ctx.backend,
                            ctx.exec_opts,
                            fence,
                            &progress,
                        )
                        .await;
                        return Err(safe_err);
                    }
                    executed_stmts += 1;
                }
                progress.completed_steps = step.step_index + 1;
                progress.status = if progress.completed_steps >= rev.steps.len() {
                    "bookkeeping_pending".to_string()
                } else {
                    "in_progress".to_string()
                };
                progress.updated_at_ms = now_ms();
                write_progress_fenced(ctx.conn, ctx.backend, ctx.exec_opts, fence, &progress)
                    .await?;
            }

            if progress.status != "bookkeeping_pending" {
                progress.status = "bookkeeping_pending".to_string();
                progress.updated_at_ms = now_ms();
                write_progress_fenced(ctx.conn, ctx.backend, ctx.exec_opts, fence, &progress)
                    .await?;
            }

            *next_seq += 1;
            let seq = *next_seq;
            if let Err(err) = finalize_revision_bookkeeping(
                ctx,
                fence,
                &RevisionBookkeeping {
                    direction: plan.direction,
                    rev_id: &rev.id,
                    rev_parent: rev.parent.as_deref(),
                    rev_checksum: &rev.checksum,
                    seq,
                },
            )
            .await
            {
                let safe_err = redact_migration_net_error(err, ctx.backend.is_sql());
                tracing::debug!(
                    revision = %rev.id,
                    code = %safe_err.code(),
                    error = %safe_err,
                    "Migration bookkeeping finalization failed"
                );
                progress.status = "bookkeeping_pending".to_string();
                progress.last_error = Some(describe_error(&safe_err));
                progress.updated_at_ms = now_ms();
                let _ =
                    write_progress_fenced(ctx.conn, ctx.backend, ctx.exec_opts, fence, &progress)
                        .await;
                return Err(safe_err);
            }

            match plan.direction {
                MigrationDirection::Upgrade => {
                    current_head = Some(rev.id.clone());
                }
                MigrationDirection::Downgrade => {
                    current_head = rev.parent.clone();
                }
            }
            let duration_ms = rev_start.elapsed().as_millis() as u64;
            rev_span_handle.record("duration_ms", duration_ms);
            tracing::info!(
                revision = %rev.id,
                direction = %plan.direction.as_str(),
                duration_ms,
                "Completed migration revision"
            );
            revision_durations.push(AppliedRevisionTiming {
                id: rev.id.clone(),
                duration_ms,
            });
            executed_revs.push(rev.id.clone());
            Ok::<(), NetError>(())
        }
        .instrument(rev_span)
        .await;
        rev_out?;
    }

    Ok(MigrationApplyResult {
        direction: plan.direction,
        engine: plan.engine,
        dry_run: false,
        plan: plan.clone(),
        applied_revisions: executed_revs,
        revision_durations,
        executed_statements: executed_stmts,
        resumed_from_step,
        current_revision: current_head,
    })
}

/// Acquires a migration lease lock explicitly.
/// Useful for tooling and concurrent-lock verification.
pub async fn acquire_migration_lock(
    uri: &ParsedUri,
    graph_name: Option<&str>,
    owner: &str,
    ttl_seconds: u64,
) -> Result<()> {
    validate_lock_ttl(ttl_seconds)?;
    let (mut conn, _, backend, exec_opts, effective_graph) =
        open_connection(uri, graph_name, None, None).await?;
    ensure_pg_tables(&mut conn, backend, &exec_opts).await?;
    let token = new_fencing_token();
    let res = acquire_lock(
        &mut conn,
        backend,
        &exec_opts,
        &LeaseRequest {
            graph_name: effective_graph.as_deref(),
            owner,
            fencing_token: &token,
            ttl_seconds,
            target_revision: None,
        },
    )
    .await;
    let _ = conn.close().await;
    res
}

/// Releases a migration lease lock held by `owner`.
pub async fn release_migration_lock(
    uri: &ParsedUri,
    graph_name: Option<&str>,
    owner: &str,
) -> Result<()> {
    let (mut conn, _, backend, exec_opts, _) = open_connection(uri, graph_name, None, None).await?;
    ensure_pg_tables(&mut conn, backend, &exec_opts).await?;
    release_lock(&mut conn, backend, &exec_opts, owner, None).await;
    let _ = conn.close().await;
    Ok(())
}

/// Clears migration progress checkpoint row(s) without creating bookkeeping tables.
///
/// When `revision_id` is `Some`, deletes only that revision's checkpoint; when `None`, deletes
/// all recorded progress checkpoints. Returns the number of rows cleared (`0` or `1`+).
pub async fn clear_migration_progress(
    uri: &ParsedUri,
    graph_name: Option<&str>,
    database: Option<&str>,
    dialect: Option<&str>,
    revision_id: Option<&str>,
) -> Result<usize> {
    let (mut conn, _, backend, exec_opts, _) =
        open_connection(uri, graph_name, database, dialect).await?;
    let res = clear_migration_progress_on_conn(&mut conn, backend, &exec_opts, revision_id).await;
    let _ = conn.close().await;
    res
}

async fn clear_migration_progress_on_conn(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    revision_id: Option<&str>,
) -> Result<usize> {
    if backend.is_sql() {
        let t_prog = backend.pg_table(MIGRATION_PG_PROGRESS_TABLE);
        let check_sql = format!(
            "SELECT to_regclass('{}')::text AS reg",
            t_prog.replace('"', "")
        );
        let check = exec_query(conn, &check_sql, &HashMap::new(), exec_opts).await?;
        let exists = result_rows(&check)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_string)
            .is_some();
        if !exists {
            return Ok(0);
        }
        let mut params = HashMap::new();
        let query = if let Some(rev) = revision_id {
            params.insert(
                "revision_id".to_string(),
                ParamValue::Json(serde_json::Value::String(rev.to_string())),
            );
            format!("DELETE FROM {t_prog} WHERE revision_id = $revision_id RETURNING 1;")
        } else {
            format!("DELETE FROM {t_prog} RETURNING 1;")
        };
        let res = exec_query(conn, &query, &params, exec_opts).await?;
        return Ok(result_rows(&res).len());
    }

    let mut params = HashMap::new();
    let query = if let Some(rev) = revision_id {
        params.insert(
            "revision_id".to_string(),
            ParamValue::Json(serde_json::Value::String(rev.to_string())),
        );
        format!(
            "MATCH (p:{MIGRATION_PROGRESS_LABEL} {{revision_id: $revision_id}}) \
             WITH p, 1 AS one DELETE p RETURN count(one) AS deleted"
        )
    } else {
        format!(
            "MATCH (p:{MIGRATION_PROGRESS_LABEL}) \
             WITH p, 1 AS one DELETE p RETURN count(one) AS deleted"
        )
    };
    let res = exec_query(conn, &query, &params, exec_opts).await?;
    let deleted = result_rows(&res)
        .first()
        .and_then(|r| r.first())
        .and_then(result_val_to_i64)
        .unwrap_or(0)
        .max(0) as usize;
    Ok(deleted)
}

/// Test-only entrypoint exercising `finalize_revision_bookkeeping` against a live URI.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub async fn __test_finalize_revision_bookkeeping(
    uri: &ParsedUri,
    graph_name: Option<&str>,
    direction: MigrationDirection,
    rev_id: &str,
    rev_parent: Option<&str>,
    rev_checksum: &str,
    seq: i64,
) -> Result<()> {
    let mut ctx = open_connection_full(uri, graph_name, None, None).await?;
    let owner = default_owner_id();
    let token = new_fencing_token();
    ensure_pg_tables(&mut ctx.conn, ctx.backend, &ctx.exec_opts).await?;
    acquire_lock(
        &mut ctx.conn,
        ctx.backend,
        &ctx.exec_opts,
        &LeaseRequest {
            graph_name: ctx.effective_graph.as_deref(),
            owner: &owner,
            fencing_token: &token,
            ttl_seconds: 30,
            target_revision: None,
        },
    )
    .await?;
    let mut fence = LockFence {
        owner: &owner,
        token: &token,
        ttl_seconds: 30,
        fence_lost: Arc::new(AtomicBool::new(false)),
        last_renew: Instant::now(),
    };
    let span = tracing::Span::none();
    let mut target = LockedRunTarget {
        conn: &mut ctx.conn,
        target: ctx.target,
        backend: ctx.backend,
        exec_opts: &ctx.exec_opts,
        effective_graph: ctx.effective_graph.as_deref(),
        effective_database: ctx.effective_database.as_deref(),
        run_span: span,
    };
    let res = finalize_revision_bookkeeping(
        &mut target,
        &mut fence,
        &RevisionBookkeeping {
            direction,
            rev_id,
            rev_parent,
            rev_checksum,
            seq,
        },
    )
    .await;
    release_lock(
        &mut ctx.conn,
        ctx.backend,
        &ctx.exec_opts,
        &owner,
        Some(&token),
    )
    .await;
    let _ = ctx.conn.close().await;
    res
}

/// Forcibly releases any stuck migration lease lock (or the lock held by `owner` if specified)
/// without creating bookkeeping tables. Returns `true` if an active lock row existed.
pub async fn force_release_migration_lock(
    uri: &ParsedUri,
    graph_name: Option<&str>,
    database: Option<&str>,
    dialect: Option<&str>,
    owner: Option<&str>,
) -> Result<bool> {
    let (mut conn, _, backend, exec_opts, _) =
        open_connection(uri, graph_name, database, dialect).await?;
    let res = force_release_lock_on_conn(&mut conn, backend, &exec_opts, owner).await;
    let _ = conn.close().await;
    res
}

async fn force_release_lock_on_conn(
    conn: &mut Box<dyn AsyncConnection>,
    backend: BackendDialect,
    exec_opts: &ExecuteOptions,
    owner: Option<&str>,
) -> Result<bool> {
    let mut params = HashMap::new();
    let check_query = if backend.is_sql() {
        let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
        let check_sql = format!(
            "SELECT to_regclass('{}')::text AS reg",
            t_lock.replace('"', "")
        );
        let check = exec_query(conn, &check_sql, &HashMap::new(), exec_opts).await?;
        let exists = result_rows(&check)
            .first()
            .and_then(|r| r.first())
            .and_then(result_val_to_string)
            .is_some();
        if !exists {
            return Ok(false);
        }
        if let Some(o) = owner {
            params.insert(
                "owner".to_string(),
                ParamValue::Json(serde_json::Value::String(o.to_string())),
            );
            format!("SELECT owner FROM {t_lock} WHERE lock_id = 'default' AND owner = $owner;")
        } else {
            format!("SELECT owner FROM {t_lock} WHERE lock_id = 'default';")
        }
    } else if let Some(o) = owner {
        params.insert(
            "owner".to_string(),
            ParamValue::Json(serde_json::Value::String(o.to_string())),
        );
        format!(
            "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner}}) RETURN l.owner AS owner"
        )
    } else {
        format!("MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default'}}) RETURN l.owner AS owner")
    };
    let present =
        !result_rows(&exec_query(conn, &check_query, &params, exec_opts).await?).is_empty();
    if !present {
        return Ok(false);
    }

    let del_query = match (backend.is_sql(), owner) {
        (true, Some(_)) => {
            let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
            format!("DELETE FROM {t_lock} WHERE lock_id = 'default' AND owner = $owner;")
        }
        (true, None) => {
            let t_lock = backend.pg_table(MIGRATION_PG_LOCK_TABLE);
            format!("DELETE FROM {t_lock} WHERE lock_id = 'default';")
        }
        (false, Some(_)) => {
            format!(
                "MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default', owner: $owner}}) DELETE l"
            )
        }
        (false, None) => {
            format!("MATCH (l:{MIGRATION_LOCK_LABEL} {{lock_id: 'default'}}) DELETE l")
        }
    };
    exec_query(conn, &del_query, &params, exec_opts).await?;
    Ok(true)
}

/// Generates a [`DriftReport`] comparing `declared` models against the live database at `uri`.
pub async fn drift_report(
    uri: &ParsedUri,
    declared: &SchemaDocument,
    options: &DriftOptions,
) -> Result<DriftReport> {
    ensure_supported_uri(uri)?;
    let mut effective_uri = apply_uri_overrides(
        uri,
        options.graph_name.as_deref(),
        options.database.as_deref(),
    )?;
    if effective_uri.protocol == DatabaseProtocol::Postgres
        && crate::uri::dialect_requests_age(options.dialect.as_deref())
    {
        effective_uri
            .params
            .insert("dialect".to_string(), "age".to_string());
    }

    let introspect_opts = IntrospectOptions {
        sample_size: options.sample_size,
    };

    let observed = match introspect(&effective_uri, &introspect_opts).await {
        Ok(doc) => doc,
        Err(err) => {
            let lower = err.to_string().to_ascii_lowercase();
            // Empty FalkorDB graph or uncreated PG19 property graph behaves as an empty observed schema.
            if effective_uri.protocol == DatabaseProtocol::Redis && lower.contains("empty key") {
                let mut doc = SchemaDocument::new_declared();
                doc.source = SchemaSource::observed("falkordb");
                doc.confidence = Confidence::Sampled;
                doc
            } else if effective_uri.protocol == DatabaseProtocol::Postgres
                && !effective_uri.uses_age()
                && lower.contains("property graph")
                && lower.contains("does not exist")
            {
                let mut doc = SchemaDocument::new_declared();
                doc.source = SchemaSource::observed("postgresql");
                doc.confidence = Confidence::Catalog;
                doc
            } else {
                return Err(err);
            }
        }
    };

    let engine_name = observed.source.engine.as_deref().unwrap_or("neo4j");
    let target = EngineTarget::parse(engine_name, observed.source.edition.as_deref())?;
    Ok(DriftReport::from_documents(
        declared,
        &observed,
        target,
        options.label_prefix.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use voyager_ogm::ErrorCode;

    #[cfg(test)]
    mod redaction_stage1_oracle_tests {
        use crate::migrations::{
            looks_like_sql_error as migration_looks_like_sql_error,
            redact_statement_fragments_stage1_for_dialect,
        };

        mod voyager_drivers {
            pub mod redact {
                pub use crate::redact::redact_connection_credentials;
            }
        }

        include!("../../tests/support/migration_redaction_legacy.rs");
        include!("../../tests/migration_redaction_probes.inc");
        include!("../../tests/support/migration_redaction_review2_probes.inc");
        include!("../../tests/support/migration_redaction_review3_probes.inc");

        #[test]
        fn stage1_matches_legacy_oracle_for_all_probes() {
            let mut probes = probe_set();
            probes.extend(review2_probe_set());
            probes.extend(review3_probe_set());
            assert!(!probes.is_empty());
            for probe in &probes {
                let _ = (probe.secrets, probe.keeps);
                let production =
                    redact_statement_fragments_stage1_for_dialect(probe.input, probe.is_sql);
                let oracle = redact_statement_fragments_for_dialect(probe.input, probe.is_sql);
                assert_eq!(
                    production, oracle,
                    "probe {} [{}]",
                    probe.name, probe.surface
                );
                let production_auto = redact_statement_fragments_stage1_for_dialect(
                    probe.input,
                    migration_looks_like_sql_error(probe.input),
                );
                let oracle_auto = redact_statement_fragments(probe.input);
                assert_eq!(
                    production_auto, oracle_auto,
                    "auto probe {} [{}]",
                    probe.name, probe.surface
                );
            }
            for probe in &mask_probe_set() {
                let _ = (
                    probe.name,
                    probe.is_sql,
                    probe.input,
                    probe.must_mask,
                    probe.keeps,
                );
                let production =
                    redact_statement_fragments_stage1_for_dialect(probe.input, probe.is_sql);
                let oracle = redact_statement_fragments_for_dialect(probe.input, probe.is_sql);
                assert_eq!(production, oracle, "mask probe {}", probe.name);
            }
        }
    }

    #[test]
    fn backend_dialect_pg_table_prefixes_public_only_on_age() {
        assert_eq!(
            BackendDialect::PostgresPgq.pg_table(MIGRATION_PG_TABLE),
            "\"__voyager_migrations\""
        );
        assert_eq!(
            BackendDialect::Age.pg_table(MIGRATION_PG_TABLE),
            "public.\"__voyager_migrations\""
        );
    }

    #[test]
    fn idempotent_ddl_matcher_handles_engine_specific_phrases_and_rejects_broad_errors() {
        let mg_exists = NetError::ExecutionError("Constraint already exists on :User".into());
        assert!(is_idempotent_ddl_error(
            &mg_exists,
            BackendDialect::Memgraph,
            false,
            false,
            "CREATE CONSTRAINT ON (u:User) ASSERT u.id IS UNIQUE;",
            false
        ));
        let mg_drop = NetError::ExecutionError("No such constraint".into());
        assert!(is_idempotent_ddl_error(
            &mg_drop,
            BackendDialect::Memgraph,
            true,
            false,
            "DROP CONSTRAINT ON (u:User) ASSERT u.id IS UNIQUE;",
            false
        ));

        let fk_exists = NetError::ExecutionError("Constraint already exists".into());
        assert!(is_idempotent_ddl_error(
            &fk_exists,
            BackendDialect::FalkorDb,
            false,
            false,
            "GRAPH.CONSTRAINT CREATE g UNIQUE NODE User PROPERTIES 1 id",
            false
        ));

        let pg_exists = NetError::ExecutionError("SQLSTATE 42710: object already exists".into());
        assert!(is_idempotent_ddl_error(
            &pg_exists,
            BackendDialect::PostgresPgq,
            false,
            false,
            "ALTER TABLE users ADD CONSTRAINT uk UNIQUE (id)",
            false
        ));
        assert!(!is_idempotent_ddl_error(
            &pg_exists,
            BackendDialect::Neo4j,
            false,
            false,
            "CREATE CONSTRAINT c FOR (u:User) REQUIRE u.id IS UNIQUE",
            false
        ));

        // Finding #11: raw steps, non-idempotent DDL, PG 42P01, and broad "not found" must NOT match.
        assert!(!is_idempotent_ddl_error(
            &pg_exists,
            BackendDialect::PostgresPgq,
            false,
            true,
            "ALTER TABLE users ADD CONSTRAINT uk UNIQUE (id)",
            false
        ));
        let pg_undef_table =
            NetError::ExecutionError("SQLSTATE 42P01: relation \"users\" does not exist".into());
        assert!(!is_idempotent_ddl_error(
            &pg_undef_table,
            BackendDialect::PostgresPgq,
            true,
            false,
            "DROP INDEX users_email_idx",
            false
        ));
        let neo_not_found =
            NetError::ExecutionError("Procedure or function not found in registry".into());
        assert!(!is_idempotent_ddl_error(
            &neo_not_found,
            BackendDialect::Neo4j,
            true,
            false,
            "DROP CONSTRAINT foo",
            false
        ));
    }

    #[test]
    fn alter_property_graph_errors_are_only_swallowed_while_replaying_the_interrupted_revision() {
        let drop_err = NetError::ExecutionError(
            "SQLSTATE 42704: property graph element does not exist".into(),
        );
        let drop_stmt = "ALTER PROPERTY GRAPH g DROP VERTEX TABLES (\"users\");";
        assert!(!is_idempotent_ddl_error(
            &drop_err,
            BackendDialect::PostgresPgq,
            true,
            false,
            drop_stmt,
            false
        ));
        assert!(is_idempotent_ddl_error(
            &drop_err,
            BackendDialect::PostgresPgq,
            true,
            false,
            drop_stmt,
            true
        ));

        let add_err = NetError::ExecutionError(
            "SQLSTATE 42710: property graph element already exists".into(),
        );
        let add_stmt =
            "ALTER PROPERTY GRAPH g ADD VERTEX TABLES (\"users\" KEY (\"id\") LABEL \"User\");";
        assert!(!is_idempotent_ddl_error(
            &add_err,
            BackendDialect::PostgresPgq,
            false,
            false,
            add_stmt,
            false
        ));
        assert!(is_idempotent_ddl_error(
            &add_err,
            BackendDialect::PostgresPgq,
            false,
            false,
            add_stmt,
            true
        ));

        // A user raw graph statement stays non-idempotent even during a replay.
        assert!(!is_idempotent_ddl_error(
            &add_err,
            BackendDialect::PostgresPgq,
            false,
            true,
            add_stmt,
            true
        ));
    }

    #[test]
    fn pgq_graph_exists_query_uses_search_path_aware_regclass_lookup() {
        let query = pgq_graph_exists_sql();
        assert!(query.contains("to_regclass($graph)"));
        assert!(query.contains("relkind = 'g'"));
        assert!(!query.contains("relname"));
    }

    #[tokio::test]
    async fn lock_ttl_zero_or_one_is_rejected() {
        let parsed = ParsedUri::parse("neo4j://127.0.0.1:7687").unwrap();
        let err0 = acquire_migration_lock(&parsed, None, "owner-a", 0)
            .await
            .expect_err("ttl=0 rejected");
        assert_eq!(err0.code(), ErrorCode::MigrationError);
        let err1 = acquire_migration_lock(&parsed, None, "owner-a", 1)
            .await
            .expect_err("ttl=1 rejected");
        assert_eq!(err1.code(), ErrorCode::MigrationError);
    }

    #[tokio::test]
    async fn duckdb_is_rejected_with_coded_unsupported_feature() {
        let parsed = ParsedUri::parse("duckdb:///local.db").expect("parse");
        let dir = std::env::temp_dir().join(format!("voyager-mig-drv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let status_err = status(&parsed, &dir, None, None)
            .await
            .expect_err("duckdb status unsupported");
        assert_eq!(status_err.code(), ErrorCode::UnsupportedFeature);

        let drift_err = drift_report(
            &parsed,
            &SchemaDocument::new_declared(),
            &DriftOptions::default(),
        )
        .await
        .expect_err("duckdb drift unsupported");
        assert_eq!(drift_err.code(), ErrorCode::UnsupportedFeature);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_graph_name_reads_pg_query_and_redis_db() {
        let pg_with_graph =
            ParsedUri::parse("postgresql://postgres:pass@127.0.0.1:5456/voyager_graph?graph=g1")
                .unwrap();
        assert_eq!(
            resolve_graph_name(&pg_with_graph, None, None).as_deref(),
            Some("g1")
        );

        let pg_no_graph =
            ParsedUri::parse("postgresql://postgres:pass@127.0.0.1:5456/voyager_graph").unwrap();
        assert_eq!(resolve_graph_name(&pg_no_graph, None, None), None);
        assert_eq!(
            resolve_graph_name(&pg_no_graph, Some("override"), None).as_deref(),
            Some("override")
        );

        let redis_db = ParsedUri::parse("falkordb://127.0.0.1:6379/fk_g").unwrap();
        assert_eq!(
            resolve_graph_name(&redis_db, None, None).as_deref(),
            Some("fk_g")
        );

        // F3: --database overrides ?graph=g on Redis/FalkorDB while --graph-name stays highest.
        let redis_query = ParsedUri::parse("redis://127.0.0.1:6379?graph=g").unwrap();
        assert_eq!(
            resolve_graph_name(&redis_query, None, Some("h")).as_deref(),
            Some("h")
        );
        assert_eq!(
            resolve_graph_name(&redis_query, Some("top"), Some("h")).as_deref(),
            Some("top")
        );
    }

    #[test]
    fn apply_uri_overrides_updates_pg_database_and_dialect() {
        let pg =
            ParsedUri::parse("postgresql://postgres:secret@127.0.0.1:5456/voyager_graph").unwrap();
        let updated = apply_uri_overrides(&pg, Some("my_graph"), Some("other_db")).unwrap();
        assert_eq!(updated.database.as_deref(), Some("other_db"));
        assert!(updated.raw.contains("/other_db"));
        assert_eq!(
            updated.params.get("graph").map(String::as_str),
            Some("my_graph")
        );

        // F3: database_override updates Redis params["graph"] too so it cannot diverge from database,
        // and preserves the Redis logical database index (/3 or ?db=N).
        let redis_query = ParsedUri::parse("redis://127.0.0.1:6379/3?graph=g").unwrap();
        let fk_retargeted = apply_uri_overrides(&redis_query, None, Some("h")).unwrap();
        assert_eq!(fk_retargeted.database.as_deref(), Some("h"));
        assert_eq!(
            fk_retargeted.params.get("graph").map(String::as_str),
            Some("h")
        );
        assert_eq!(fk_retargeted.logical_database(), Some(3));
        let reparsed_fk = ParsedUri::parse(&fk_retargeted.raw).unwrap();
        assert_eq!(reparsed_fk.logical_database(), Some(3));

        // N2: database_override updates Bolt raw URI and removes stale ?database= query params.
        let bolt_uri =
            ParsedUri::parse("bolt://127.0.0.1:7687/neo4j?database=old_db&ssl=false").unwrap();
        let bolt_retargeted = apply_uri_overrides(&bolt_uri, None, Some("custom_db")).unwrap();
        assert_eq!(bolt_retargeted.database.as_deref(), Some("custom_db"));
        assert!(!bolt_retargeted.params.contains_key("database"));
        let reparsed_bolt = ParsedUri::parse(&bolt_retargeted.raw).unwrap();
        assert_eq!(reparsed_bolt.database.as_deref(), Some("custom_db"));
        assert_eq!(
            reparsed_bolt.params.get("ssl").map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn resolve_migration_target_identity_consistent_across_all_engines() {
        // Neo4j & Memgraph
        let neo = ParsedUri::parse("bolt://127.0.0.1:7687/custom_db").unwrap();
        let neo_id =
            resolve_migration_target_identity(Some(&neo), EngineTarget::Neo4jCommunity, None, None)
                .unwrap();
        assert_eq!(neo_id.database.as_deref(), Some("custom_db"));
        assert_eq!(neo_id.exec_database.as_deref(), Some("custom_db"));
        assert_eq!(neo_id.graph_name, None);

        let neo_override = resolve_migration_target_identity(
            Some(&neo),
            EngineTarget::Neo4jCommunity,
            None,
            Some("override_db"),
        )
        .unwrap();
        assert_eq!(neo_override.database.as_deref(), Some("override_db"));
        assert_eq!(neo_override.exec_database.as_deref(), Some("override_db"));
        assert_eq!(
            neo_override
                .effective_uri
                .as_ref()
                .and_then(|u| u.database.as_deref()),
            Some("override_db")
        );

        let mg = ParsedUri::parse("bolt://127.0.0.1:7688").unwrap();
        let mg_id =
            resolve_migration_target_identity(Some(&mg), EngineTarget::Memgraph, None, None)
                .unwrap();
        assert_eq!(mg_id.database.as_deref(), Some("memgraph"));
        assert_eq!(mg_id.exec_database, None);
        assert_eq!(mg_id.graph_name, None);

        // N2: Memgraph refuses any database other than 'memgraph', both online (URI/flag) and offline.
        let mg_bad_flag = resolve_migration_target_identity(
            Some(&mg),
            EngineTarget::Memgraph,
            None,
            Some("other_db"),
        )
        .expect_err("Memgraph must refuse non-memgraph database override");
        assert!(
            mg_bad_flag.to_string().contains("Memgraph supports only"),
            "{mg_bad_flag}"
        );
        let mg_bad_offline =
            resolve_migration_target_identity(None, EngineTarget::Memgraph, None, Some("other_db"))
                .expect_err("Memgraph offline plan must refuse non-memgraph database");
        assert!(
            mg_bad_offline
                .to_string()
                .contains("Memgraph supports only"),
            "{mg_bad_offline}"
        );

        // FalkorDB path, ?graph=, and --database retargeting on ?graph=g
        let fk_path = ParsedUri::parse("redis://127.0.0.1:6379/zz_path").unwrap();
        let fk_path_id =
            resolve_migration_target_identity(Some(&fk_path), EngineTarget::FalkorDb, None, None)
                .unwrap();
        assert_eq!(fk_path_id.graph_name.as_deref(), Some("zz_path"));
        assert_eq!(fk_path_id.database.as_deref(), Some("zz_path"));
        assert_eq!(fk_path_id.exec_database.as_deref(), Some("zz_path"));

        let fk_query = ParsedUri::parse("redis://127.0.0.1:6379?graph=zz_g").unwrap();
        let fk_query_id =
            resolve_migration_target_identity(Some(&fk_query), EngineTarget::FalkorDb, None, None)
                .unwrap();
        assert_eq!(fk_query_id.graph_name.as_deref(), Some("zz_g"));
        assert_eq!(fk_query_id.database.as_deref(), Some("zz_g"));
        assert_eq!(fk_query_id.exec_database.as_deref(), Some("zz_g"));

        let fk_retarget = resolve_migration_target_identity(
            Some(&fk_query),
            EngineTarget::FalkorDb,
            None,
            Some("zz_h"),
        )
        .unwrap();
        assert_eq!(fk_retarget.graph_name.as_deref(), Some("zz_h"));
        assert_eq!(fk_retarget.database.as_deref(), Some("zz_h"));
        assert_eq!(fk_retarget.exec_database.as_deref(), Some("zz_h"));

        // PG19 & AGE ?graph=
        let pg_g =
            ParsedUri::parse("postgresql://127.0.0.1:5456/voyager_db?graph=zz_pg_g").unwrap();
        let pg_id =
            resolve_migration_target_identity(Some(&pg_g), EngineTarget::PostgresPgq, None, None)
                .unwrap();
        assert_eq!(pg_id.database.as_deref(), Some("voyager_db"));
        assert_eq!(pg_id.graph_name.as_deref(), Some("zz_pg_g"));

        let age_g = ParsedUri::parse("age://127.0.0.1:5455/voyager_graph?graph=zz_age_g").unwrap();
        let age_id =
            resolve_migration_target_identity(Some(&age_g), EngineTarget::Age, None, None).unwrap();
        assert_eq!(age_id.database.as_deref(), Some("voyager_graph"));
        assert_eq!(age_id.graph_name.as_deref(), Some("zz_age_g"));
    }

    /// Minimal scripted in-memory AsyncConnection for testing lock fencing,
    /// resume refusal/finalization, stale progress cleanup, and seq sorting offline.
    struct MockScriptedConn {
        info: crate::engine::ServerInfo,
        executed: Arc<Mutex<Vec<String>>>,
        lock_holder: Arc<Mutex<(String, String)>>,
        applied_rows: Arc<Mutex<Vec<Vec<ResultValue>>>>,
        progress_row: Arc<Mutex<Option<Vec<ResultValue>>>>,
        fail_next_matching: Arc<Mutex<VecDeque<(String, String)>>>,
        closed: Arc<AtomicBool>,
        scs: bool,
    }

    impl MockScriptedConn {
        fn new(owner: &str, token: &str) -> Self {
            Self {
                info: crate::engine::ServerInfo::default(),
                executed: Arc::new(Mutex::new(Vec::new())),
                lock_holder: Arc::new(Mutex::new((owner.to_string(), token.to_string()))),
                applied_rows: Arc::new(Mutex::new(Vec::new())),
                progress_row: Arc::new(Mutex::new(None)),
                fail_next_matching: Arc::new(Mutex::new(VecDeque::new())),
                closed: Arc::new(AtomicBool::new(false)),
                scs: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl AsyncConnection for MockScriptedConn {
        async fn execute(
            &mut self,
            query: &str,
            params: &HashMap<String, ParamValue>,
        ) -> Result<QueryResult> {
            self.execute_with_mode(query, params, ResultMode::Rows)
                .await
        }

        async fn execute_with_mode(
            &mut self,
            query: &str,
            params: &HashMap<String, ParamValue>,
            _mode: ResultMode,
        ) -> Result<QueryResult> {
            self.executed.lock().unwrap().push(query.to_string());
            let mut fails = self.fail_next_matching.lock().unwrap();
            if let Some(pos) = fails
                .iter()
                .position(|(pat, _)| query.contains(pat.as_str()))
            {
                let (_, msg) = fails.remove(pos).unwrap();
                return Err(NetError::ExecutionError(msg));
            }
            drop(fails);

            let param_str = |k: &str| -> Option<String> {
                match params.get(k) {
                    Some(ParamValue::Json(serde_json::Value::String(s))) => Some(s.clone()),
                    _ => None,
                }
            };
            let param_i64 = |k: &str| -> Option<i64> {
                match params.get(k) {
                    Some(ParamValue::Json(v)) => v.as_i64(),
                    _ => None,
                }
            };

            let empty = || QueryResult::empty(crate::engine::QuerySummary::default());
            let from_rows = |cols: Vec<String>, rows: Vec<Vec<ResultValue>>| {
                QueryResult::from_rows(cols, rows, vec![], crate::engine::QuerySummary::default())
            };

            if query.contains("RETURN timestamp()")
                || query.contains("extract(epoch FROM clock_timestamp())")
            {
                return Ok(from_rows(
                    vec!["now_ms".into()],
                    vec![vec![ResultValue::Int(now_ms())]],
                ));
            }
            if query.contains("SELECT to_regclass(") {
                return Ok(from_rows(
                    vec!["reg".into()],
                    vec![vec![ResultValue::Str("__voyager".into())]],
                ));
            }
            if (query.contains("RETURN l.owner AS owner") && query.contains("fencing_token:"))
                || (query.contains("SELECT owner FROM")
                    && query.contains("fencing_token = $fencing_token"))
            {
                let holder = self.lock_holder.lock().unwrap();
                let o = param_str("owner").unwrap_or_default();
                let t = param_str("fencing_token").unwrap_or_default();
                let rows = if holder.0 == o && holder.1 == t {
                    vec![vec![ResultValue::Str(o.into())]]
                } else {
                    vec![]
                };
                return Ok(from_rows(vec!["owner".into()], rows));
            }
            if (query.contains("MATCH (m:__VoyagerMigration)") && query.contains("RETURN m.id"))
                || (query.contains("SELECT id, parent, checksum")
                    && query.contains("__voyager_migrations"))
            {
                let rows = self.applied_rows.lock().unwrap().clone();
                return Ok(from_rows(vec![], rows));
            }
            if (query.contains("MATCH (p:__VoyagerMigrationProgress)")
                && query.contains("RETURN p.revision_id"))
                || (query.contains("SELECT revision_id, direction, plan_hash")
                    && query.contains("__voyager_migration_progress"))
            {
                let rows = self
                    .progress_row
                    .lock()
                    .unwrap()
                    .clone()
                    .map(|r| vec![r])
                    .unwrap_or_default();
                return Ok(from_rows(vec![], rows));
            }
            if query.contains("MERGE (p:__VoyagerMigrationProgress")
                || query.contains("INSERT INTO \"__voyager_migration_progress\"")
                || query.contains("INSERT INTO public.\"__voyager_migration_progress\"")
            {
                let row = vec![
                    ResultValue::Str(param_str("revision_id").unwrap_or_default().into()),
                    ResultValue::Str(param_str("direction").unwrap_or_default().into()),
                    ResultValue::Str(param_str("plan_hash").unwrap_or_default().into()),
                    ResultValue::Int(param_i64("completed_steps").unwrap_or(0)),
                    ResultValue::Int(param_i64("total_steps").unwrap_or(0)),
                    ResultValue::Str(param_str("status").unwrap_or_default().into()),
                    param_str("last_error")
                        .map(|s| ResultValue::Str(s.into()))
                        .unwrap_or(ResultValue::Null),
                    ResultValue::Int(param_i64("updated_at_ms").unwrap_or(0)),
                    ResultValue::Str(param_str("checksum").unwrap_or_default().into()),
                    param_str("from_revision")
                        .map(|s| ResultValue::Str(s.into()))
                        .unwrap_or(ResultValue::Null),
                    param_str("to_revision")
                        .map(|s| ResultValue::Str(s.into()))
                        .unwrap_or(ResultValue::Null),
                ];
                *self.progress_row.lock().unwrap() = Some(row);
                return Ok(empty());
            }
            if query.contains("MERGE (m:__VoyagerMigration")
                || query.contains("INSERT INTO \"__voyager_migrations\"")
                || query.contains("INSERT INTO public.\"__voyager_migrations\"")
            {
                let id = param_str("id").unwrap_or_default();
                let mut rows = self.applied_rows.lock().unwrap();
                rows.retain(|r| result_val_to_string(&r[0]).as_deref() != Some(id.as_str()));
                rows.push(vec![
                    ResultValue::Str(id.into()),
                    param_str("parent")
                        .map(|s| ResultValue::Str(s.into()))
                        .unwrap_or(ResultValue::Null),
                    ResultValue::Str(param_str("checksum").unwrap_or_default().into()),
                    ResultValue::Int(param_i64("applied_at_ms").unwrap_or(0)),
                    ResultValue::Int(param_i64("seq").unwrap_or(0)),
                ]);
                drop(rows);
                if query.contains("__VoyagerMigrationProgress") && query.contains("DELETE p") {
                    *self.progress_row.lock().unwrap() = None;
                }
                return Ok(empty());
            }
            if query.contains("OPTIONAL MATCH (m:__VoyagerMigration")
                && query.contains("DELETE m, p")
            {
                let id = param_str("id").unwrap_or_default();
                let mut rows = self.applied_rows.lock().unwrap();
                rows.retain(|r| result_val_to_string(&r[0]).as_deref() != Some(id.as_str()));
                *self.progress_row.lock().unwrap() = None;
                return Ok(empty());
            }
            if query.contains("DELETE FROM \"__voyager_migrations\"")
                || query.contains("DELETE FROM public.\"__voyager_migrations\"")
                || (query.contains("MATCH (m:__VoyagerMigration") && query.contains("DELETE m"))
            {
                let id = param_str("id").unwrap_or_default();
                let mut rows = self.applied_rows.lock().unwrap();
                rows.retain(|r| result_val_to_string(&r[0]).as_deref() != Some(id.as_str()));
                return Ok(empty());
            }
            if (query.contains("DELETE p") && query.contains("__VoyagerMigrationProgress"))
                || query.contains("DELETE FROM \"__voyager_migration_progress\"")
                || query.contains("DELETE FROM public.\"__voyager_migration_progress\"")
            {
                *self.progress_row.lock().unwrap() = None;
                return Ok(empty());
            }
            Ok(empty())
        }

        async fn ping(&mut self) -> Result<()> {
            Ok(())
        }

        async fn reset(&mut self) -> Result<()> {
            Ok(())
        }

        fn is_valid(&self) -> bool {
            !self.closed.load(Ordering::SeqCst)
        }

        fn is_in_transaction(&self) -> bool {
            false
        }

        async fn begin_transaction(&mut self) -> Result<()> {
            Ok(())
        }

        async fn commit_transaction(&mut self) -> Result<()> {
            Ok(())
        }

        async fn rollback_transaction(&mut self) -> Result<()> {
            Ok(())
        }

        fn server_info(&self) -> crate::engine::ServerInfo {
            self.info.clone()
        }

        fn standard_conforming_strings(&self) -> bool {
            self.scs
        }

        async fn close(&mut self) -> Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn write_test_rev(
        dir: &std::path::Path,
        rev_name: &str,
        parent: Option<&str>,
        prop_name: &str,
    ) {
        let rev = voyager_ogm::migrations::MigrationRevision::new(rev_name)
            .with_parent(parent.map(str::to_string))
            .with_description(Some("test".to_string()))
            .with_upgrade(vec![voyager_ogm::migrations::MigrationStep::AddIndex {
                entity: voyager_ogm::EntityKind::Node,
                labels_or_types: vec!["ZzUser".to_string()],
                properties: vec![prop_name.to_string()],
                index_type: "BTREE".to_string(),
                name: None,
                options: None,
            }]);
        std::fs::write(
            dir.join(format!("{rev_name}.json")),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
    }

    static MOCK_EXEC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn fenced_runner_clears_stale_progress_refuses_tampered_resume_and_finalizes_bookkeeping_pending()
     {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("voyager-mig-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_test_rev(&dir, "0001_init", None, "uid");
        write_test_rev(&dir, "0002_second", Some("0001_init"), "name");

        let chain = load_migrations_dir(&dir).unwrap();
        let mock = MockScriptedConn::new("runner-1", "tok-1");
        let applied_ref = Arc::clone(&mock.applied_rows);
        let prog_ref = Arc::clone(&mock.progress_row);
        let fail_ref = Arc::clone(&mock.fail_next_matching);
        let lock_ref = Arc::clone(&mock.lock_holder);
        let executed_ref = Arc::clone(&mock.executed);
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);

        // 1) Stale progress for already-applied 0001_init is cleared automatically (#4).
        applied_ref.lock().unwrap().push(vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Null,
            ResultValue::Str(chain.revisions[0].checksum.clone().into()),
            ResultValue::Int(1000),
            ResultValue::Int(1),
        ]);
        *prog_ref.lock().unwrap() = Some(vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Str("upgrade".into()),
            ResultValue::Str("plan_old".into()),
            ResultValue::Int(1),
            ResultValue::Int(1),
            ResultValue::Str("in_progress".into()),
            ResultValue::Null,
            ResultValue::Int(1000),
            ResultValue::Str(chain.revisions[0].checksum.clone().into()),
            ResultValue::Null,
            ResultValue::Str("0001_init".into()),
        ]);

        // Fail bookkeeping write AFTER DDL of 0002_second (#10).
        fail_ref.lock().unwrap().push_back((
            "MERGE (m:__VoyagerMigration".into(),
            "transient bookkeeping fail".into(),
        ));

        let mut fence = LockFence {
            owner: "runner-1",
            token: "tok-1",
            ttl_seconds: 60,
            fence_lost: Arc::new(AtomicBool::new(false)),
            last_renew: Instant::now(),
        };
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            ..Default::default()
        };
        let exec_opts = ExecuteOptions::new();
        let err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect_err("bookkeeping failure returns Err")
        };
        assert!(err.to_string().contains("transient bookkeeping fail"));
        // 0002 progress must be left as `bookkeeping_pending`, NOT cleared!
        let left_prog = read_progress(&mut boxed, BackendDialect::Neo4j, &exec_opts)
            .await
            .unwrap()
            .expect("bookkeeping_pending recorded");
        assert_eq!(left_prog.revision_id, "0002_second");
        assert_eq!(left_prog.status, "bookkeeping_pending");

        // 2) Normal run without --resume refuses `bookkeeping_pending` clearly (#10).
        let blocked = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect_err("non-resume blocked on bookkeeping_pending")
        };
        assert_eq!(blocked.code(), ErrorCode::MigrationInProgress);
        assert!(blocked.to_string().contains("bookkeeping"));

        // 3) Modifying 0002 on disk must refuse `--resume` with `MigrationChecksumMismatch` (#2).
        write_test_rev(&dir, "0002_second", Some("0001_init"), "age");
        let mutated_chain = load_migrations_dir(&dir).unwrap();
        let resume_opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            resume: true,
            ..Default::default()
        };
        let mismatch = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &mutated_chain,
                MigrationDirection::Upgrade,
                &resume_opts,
                &mut fence,
            )
            .await
            .expect_err("edited revision refused on resume")
        };
        assert_eq!(mismatch.code(), ErrorCode::MigrationChecksumMismatch);

        // 4) With unmodified chain and mismatched --to target, `--resume` refuses (#2).
        let wrong_to_opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            resume: true,
            to: Some("0001_init".into()),
            ..Default::default()
        };
        let to_err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &wrong_to_opts,
                &mut fence,
            )
            .await
            .expect_err("different --to refused on resume")
        };
        assert_eq!(to_err.code(), ErrorCode::MigrationError);

        // 5) Valid `--resume` finalizes `bookkeeping_pending` WITHOUT replaying DDL (#10).
        let count_before = executed_ref.lock().unwrap().len();
        let ok = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &resume_opts,
                &mut fence,
            )
            .await
            .expect("valid resume finalizes bookkeeping")
        };
        assert_eq!(ok.applied_revisions, vec!["0002_second"]);
        assert_eq!(ok.executed_statements, 0);
        let ddls_after: Vec<_> = executed_ref.lock().unwrap()[count_before..]
            .iter()
            .filter(|q| q.contains("CREATE INDEX"))
            .cloned()
            .collect();
        assert!(ddls_after.is_empty(), "DDL must NOT replay on finalize");
        assert_eq!(ok.current_revision.as_deref(), Some("0002_second"));

        // 6) Fenced lock rejection when another owner steals expired lock (#3).
        *lock_ref.lock().unwrap() = ("other-runner".into(), "tok-2".into());
        let fence_err = fence
            .ensure_valid(&mut boxed, BackendDialect::Neo4j, &ExecuteOptions::new())
            .await
            .expect_err("stale token fenced out");
        assert_eq!(fence_err.code(), ErrorCode::MigrationLocked);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn applied_migrations_sort_by_seq_when_timestamps_tie() {
        let mock = MockScriptedConn::new("owner", "tok");
        let executed_ref = Arc::clone(&mock.executed);
        *mock.applied_rows.lock().unwrap() = vec![
            vec![
                ResultValue::Str("0002_b".into()),
                ResultValue::Str("0001_a".into()),
                ResultValue::Str("sha256:2".into()),
                ResultValue::Int(5000),
                ResultValue::Int(2),
            ],
            vec![
                ResultValue::Str("0000_legacy".into()),
                ResultValue::Null,
                ResultValue::Str("sha256:0".into()),
                ResultValue::Int(4000),
                ResultValue::Null,
            ],
            vec![
                ResultValue::Str("0001_a".into()),
                ResultValue::Null,
                ResultValue::Str("sha256:1".into()),
                ResultValue::Int(5000),
                ResultValue::Int(1),
            ],
        ];
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();

        let neo_sorted = read_applied_migrations(&mut boxed, BackendDialect::Neo4j, &exec_opts)
            .await
            .expect("read neo4j applied");
        assert_eq!(
            neo_sorted.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["0000_legacy", "0001_a", "0002_b"]
        );

        let pg_sorted =
            read_applied_migrations(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
                .await
                .expect("read pg applied");
        assert_eq!(
            pg_sorted.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["0000_legacy", "0001_a", "0002_b"]
        );

        let queries = executed_ref.lock().unwrap();
        assert!(
            queries
                .iter()
                .any(|q| q
                    .contains("ORDER BY coalesce(m.seq, 0) ASC, m.applied_at_ms ASC, m.id ASC"))
        );
        assert!(queries.iter().any(|q| q.contains(
            "ORDER BY COALESCE((to_jsonb(m)->>'seq')::bigint, 0) ASC, applied_at_ms ASC, id ASC"
        )));
    }

    #[tokio::test]
    async fn recovery_handles_applied_recorded_with_leftover_progress_and_downgrade_base_resume() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("voyager-mig-f1f2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rev1 = voyager_ogm::migrations::MigrationRevision::new("0001_init")
            .with_description(Some("r1".to_string()))
            .with_upgrade(vec![voyager_ogm::migrations::MigrationStep::Raw {
                dialect: Some("sql".to_string()),
                statement: Some("SELECT 1".to_string()),
                statements: Vec::new(),
                statements_by_dialect: std::collections::BTreeMap::new(),
                safety: None,
            }])
            .with_downgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("sql".to_string()),
                    statement: Some("SELECT 10".to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("sql".to_string()),
                    statement: Some("SELECT 11".to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&rev1).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        // 1) F1: Inject failure AFTER applied record (on progress DELETE), verify recovery WITHOUT and WITH --resume.
        let mock = MockScriptedConn::new("runner-1", "tok-1");
        let applied_ref = Arc::clone(&mock.applied_rows);
        let prog_ref = Arc::clone(&mock.progress_row);
        let fail_ref = Arc::clone(&mock.fail_next_matching);
        let lock_ref = Arc::clone(&mock.lock_holder);
        fail_ref.lock().unwrap().push_back((
            "DELETE FROM \"__voyager_migration_progress\"".into(),
            "post-record clear failed".into(),
        ));
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let mut fence = LockFence {
            owner: "runner-1",
            token: "tok-1",
            ttl_seconds: 60,
            fence_lost: Arc::new(AtomicBool::new(false)),
            last_renew: Instant::now(),
        };
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            ..Default::default()
        };
        let err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect_err("clear_progress failure surfaces")
        };
        assert!(
            err.to_string().contains("post-record clear failed"),
            "{err}"
        );
        // Applied row IS present AND progress row is STILL present as `bookkeeping_pending`!
        assert_eq!(applied_ref.lock().unwrap().len(), 1);
        assert_eq!(
            read_progress(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
                .await
                .unwrap()
                .unwrap()
                .status,
            "bookkeeping_pending"
        );

        // Next run WITHOUT --resume recovers cleanly instead of wedging!
        let recovered = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect("recovery without --resume clears leftover progress")
        };
        assert_eq!(recovered.current_revision.as_deref(), Some("0001_init"));
        assert!(
            read_progress(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
                .await
                .unwrap()
                .is_none()
        );

        // 2) F2: Downgrade --to base interrupted at step 1 -> stores explicit "base" target and resumes!
        fail_ref
            .lock()
            .unwrap()
            .push_back(("SELECT 11".into(), "step 1 fail".into()));
        let down_opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            to: Some("base".to_string()),
            allow_destructive: true,
            ..Default::default()
        };
        let down_err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Downgrade,
                &down_opts,
                &mut fence,
            )
            .await
            .expect_err("step 1 fails")
        };
        assert!(down_err.to_string().contains("step 1 fail"));
        let down_prog = read_progress(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(down_prog.to_revision.as_deref(), Some("base"));

        // Resume with `--to base` succeeds and reaches base!
        let down_resume_opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            to: Some("base".to_string()),
            resume: true,
            allow_destructive: true,
            ..Default::default()
        };
        let resumed_down = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Downgrade,
                &down_resume_opts,
                &mut fence,
            )
            .await
            .expect("downgrade --to base --resume succeeds")
        };
        assert_eq!(resumed_down.current_revision, None);
        assert_eq!(resumed_down.resumed_from_step, Some(1));

        // 3) F2: Legacy empty checksum row is non-resumable (refused with clear error).
        *prog_ref.lock().unwrap() = Some(vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Str("upgrade".into()),
            ResultValue::Str("sha256:old".into()),
            ResultValue::Int(0),
            ResultValue::Int(1),
            ResultValue::Str("in_progress".into()),
            ResultValue::Null,
            ResultValue::Int(1000),
            ResultValue::Str("".into()),
            ResultValue::Null,
            ResultValue::Str("0001_init".into()),
        ]);
        let legacy_err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &MigrationRunOptions {
                    migrations_dir: dir.clone(),
                    resume: true,
                    ..Default::default()
                },
                &mut fence,
            )
            .await
            .expect_err("legacy empty checksum refused")
        };
        assert_eq!(legacy_err.code(), ErrorCode::MigrationError);
        assert!(
            legacy_err.to_string().contains("empty checksum"),
            "{legacy_err}"
        );
        *prog_ref.lock().unwrap() = None;

        // 4) F6: Fenced error-path write in finalize_revision_bookkeeping does NOT overwrite another runner's progress.
        let other_prog = vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Str("upgrade".into()),
            ResultValue::Str("other_runner_plan".into()),
            ResultValue::Int(0),
            ResultValue::Int(1),
            ResultValue::Str("applying".into()),
            ResultValue::Null,
            ResultValue::Int(9999),
            ResultValue::Str(chain.revisions[0].checksum.clone().into()),
            ResultValue::Null,
            ResultValue::Str("0001_init".into()),
        ];
        *lock_ref.lock().unwrap() = ("other-owner".into(), "other-tok".into());
        *prog_ref.lock().unwrap() = Some(other_prog.clone());
        let lost_err = {
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            // Simulate lock loss right before finalizing revision bookkeeping, as happens when
            // lease expires mid-step and another runner steals the lock and writes progress.
            finalize_revision_bookkeeping(
                &mut target,
                &mut fence,
                &RevisionBookkeeping {
                    direction: MigrationDirection::Upgrade,
                    rev_id: "0001_init",
                    rev_parent: None,
                    rev_checksum: &chain.revisions[0].checksum,
                    seq: 1,
                },
            )
            .await
            .expect_err("fenced out runner fails")
        };
        assert_eq!(lost_err.code(), ErrorCode::MigrationLocked);
        // Simulate the execute_plan_locked error-path fenced write: must NOT overwrite `other_runner_plan`!
        let stale_progress = MigrationProgress {
            revision_id: "0001_init".to_string(),
            direction: MigrationDirection::Upgrade,
            checksum: chain.revisions[0].checksum.clone(),
            from_revision: None,
            to_revision: Some("0001_init".to_string()),
            plan_hash: "stale_runner_plan".to_string(),
            completed_steps: 1,
            total_steps: 1,
            status: "bookkeeping_pending".to_string(),
            last_error: Some(lost_err.to_string()),
            updated_at_ms: now_ms(),
        };
        let write_err = write_progress_fenced(
            &mut boxed,
            BackendDialect::Neo4j,
            &exec_opts,
            &mut fence,
            &stale_progress,
        )
        .await
        .expect_err("fenced write must refuse");
        assert_eq!(write_err.code(), ErrorCode::MigrationLocked);
        assert_eq!(prog_ref.lock().unwrap().as_ref().unwrap()[2], other_prog[2]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn heartbeat_drop_aborts_task_and_catch_unwind_runs_cleanup() {
        // F5: Dropping HeartbeatTask sets stop flag and aborts background task immediately.
        let fence_lost = Arc::new(AtomicBool::new(false));
        let hb = HeartbeatTask::spawn(HeartbeatConfig {
            connect_uri: "bolt://127.0.0.1:1".to_string(),
            connect_opts: ConnectOptions::default(),
            backend: BackendDialect::Neo4j,
            exec_opts: ExecuteOptions::new(),
            owner: "owner".to_string(),
            token: "tok".to_string(),
            ttl_seconds: 2,
            fence_lost,
        });
        let stop_flag = Arc::clone(&hb.stop);
        assert!(!stop_flag.load(Ordering::SeqCst));
        drop(hb);
        assert!(stop_flag.load(Ordering::SeqCst));

        // F5: CatchUnwindFuture catches panics inside async work so release_lock can run.
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleaned_ref = Arc::clone(&cleaned);
        let panicking = async move {
            panic!("simulated step panic");
        };
        let res = CatchUnwindFuture(Box::pin(panicking)).await;
        assert!(res.is_err());
        cleaned_ref.store(true, Ordering::SeqCst);
        assert!(cleaned.load(Ordering::SeqCst));

        // F3: read_only refuses before opening connection / touching DB.
        let parsed = ParsedUri::parse("neo4j://127.0.0.1:1").unwrap();
        let ro_err = upgrade(
            &parsed,
            &MigrationRunOptions {
                read_only: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("read_only must fail before connecting");
        assert_eq!(ro_err.code(), ErrorCode::MigrationGuardrailBlocked);
    }

    #[tokio::test]
    async fn statement_debug_logs_omit_raw_secrets_and_spans_record_fields() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        use std::sync::Mutex as StdMutex;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        type CapturedSpanMap = HashMap<u64, (&'static Metadata<'static>, Vec<(String, String)>)>;
        struct CaptureSub {
            logs: Arc<StdMutex<Vec<String>>>,
            spans: Arc<StdMutex<CapturedSpanMap>>,
            next_id: AtomicU64,
        }
        #[derive(Default)]
        struct V(Vec<(String, String)>);
        impl Visit for V {
            fn record_str(&mut self, f: &Field, v: &str) {
                self.0.push((f.name().to_string(), v.to_string()));
            }
            fn record_u64(&mut self, f: &Field, v: u64) {
                self.0.push((f.name().to_string(), v.to_string()));
            }
            fn record_bool(&mut self, f: &Field, v: bool) {
                self.0.push((f.name().to_string(), v.to_string()));
            }
            fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
                self.0.push((f.name().to_string(), format!("{v:?}")));
            }
        }
        impl Subscriber for CaptureSub {
            fn enabled(&self, _m: &Metadata<'_>) -> bool {
                true
            }
            fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
                Some(tracing::metadata::LevelFilter::TRACE)
            }
            fn new_span(&self, attrs: &Attributes<'_>) -> Id {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let mut v = V::default();
                attrs.record(&mut v);
                self.spans
                    .lock()
                    .unwrap()
                    .insert(id, (attrs.metadata(), v.0));
                Id::from_u64(id)
            }
            fn record(&self, span: &Id, values: &Record<'_>) {
                let mut v = V::default();
                values.record(&mut v);
                if let Some(entry) = self.spans.lock().unwrap().get_mut(&span.into_u64()) {
                    entry.1.extend(v.0);
                }
            }
            fn record_follows_from(&self, _s: &Id, _f: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut v = V::default();
                event.record(&mut v);
                let joined =
                    v.0.into_iter()
                        .map(|(k, val)| format!("{k}={val}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                self.logs
                    .lock()
                    .unwrap()
                    .push(format!("{}: {joined}", event.metadata().level()));
            }
            fn enter(&self, _span: &Id) {}
            fn exit(&self, _span: &Id) {}
        }

        let logs = Arc::new(StdMutex::new(Vec::new()));
        let spans = Arc::new(StdMutex::new(HashMap::new()));
        let dispatch = tracing::Dispatch::new(CaptureSub {
            logs: Arc::clone(&logs),
            spans: Arc::clone(&spans),
            next_id: AtomicU64::new(1),
        });

        let dir = std::env::temp_dir().join(format!("voyager-mig-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_secret").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("cypher".to_string()),
                    statement: Some("RETURN 'RAW_SECRET_TOKEN_XYZ' AS x".to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_secret.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();
        let mock = MockScriptedConn::new("owner", "tok");
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let mut fence = LockFence {
            owner: "owner",
            token: "tok",
            ttl_seconds: 60,
            fence_lost: Arc::new(AtomicBool::new(false)),
            last_renew: Instant::now(),
        };
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            ..Default::default()
        };

        async {
            tracing::callsite::rebuild_interest_cache();
            let run_span = tracing::info_span!(
                "migration_run",
                engine = "neo4j_community",
                direction = "upgrade",
                dry_run = false,
                from = tracing::field::Empty,
                to = tracing::field::Empty,
            );
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::Neo4jCommunity,
                backend: BackendDialect::Neo4j,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: run_span.clone(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .instrument(run_span)
            .await
            .expect("execute succeeds");
        }
        .with_subscriber(dispatch)
        .await;

        let captured_logs = logs.lock().unwrap().join("\n");
        assert!(
            !captured_logs.contains("RAW_SECRET_TOKEN_XYZ"),
            "raw statement text leaked in logs: {captured_logs}"
        );
        assert!(captured_logs.contains("stmt_hash="), "{captured_logs}");
        assert!(captured_logs.contains("stmt_len="), "{captured_logs}");

        let captured_spans = spans.lock().unwrap();
        let has_run_from_to = captured_spans.values().any(|(meta, fields)| {
            meta.name() == "migration_run"
                && fields.iter().any(|(k, v)| k == "from" && v == "base")
                && fields.iter().any(|(k, v)| k == "to" && v == "head")
        });
        assert!(has_run_from_to, "{captured_spans:?}");
        let has_rev_duration = captured_spans.values().any(|(meta, fields)| {
            meta.name() == "migration_revision" && fields.iter().any(|(k, _)| k == "duration_ms")
        });
        assert!(has_rev_duration, "{captured_spans:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn database_error_details_are_redacted_for_progress_logs() {
        let details = NetError::DatabaseError(Box::new(
            crate::error::DatabaseErrorDetails::new(
                "ERROR: insert failed for 'SUPER_SECRET_PW_999' (SQLSTATE 23505)",
            )
            .with_statement("INSERT INTO t VALUES ('SUPER_SECRET_PW_999')")
            .with_hint("check 'SUPER_SECRET_PW_999'"),
        ));
        let redacted = redact_migration_net_error(details, true);
        let text = redacted.to_string();
        assert!(!text.contains("SUPER_SECRET_PW_999"), "{text}");
        let details = redacted.database_details().expect("details");
        assert!(
            !details
                .statement
                .as_deref()
                .unwrap_or_default()
                .contains("SUPER_SECRET_PW_999")
        );
        assert!(
            !details
                .hint
                .as_deref()
                .unwrap_or_default()
                .contains("SUPER_SECRET_PW_999")
        );
    }

    #[test]
    fn redact_statement_fragments_strips_pg_lines_and_quoted_literals_while_preserving_codes() {
        let pg_err = "ERROR: syntax error at or near \"'SUPER_SECRET_PW_999'\" (SQLSTATE 42601)\nLINE 1: CREATE USER app WITH PASSWORD 'SUPER_SECRET_PW_999'\n                                      ^";
        let redacted_pg = redact_statement_fragments(pg_err);
        assert!(
            !redacted_pg.contains("SUPER_SECRET_PW_999"),
            "{redacted_pg}"
        );
        assert!(!redacted_pg.contains("LINE 1:"), "{redacted_pg}");
        assert!(redacted_pg.contains("SQLSTATE 42601"), "{redacted_pg}");
        assert!(
            redacted_pg.contains("syntax error at or near"),
            "{redacted_pg}"
        );

        let neo_err = "Neo.ClientError.Statement.SyntaxError: Invalid input 'NEO_SECRET_XYZ': expected expression (line 1, column 10)\n\"RETURN 'NEO_SECRET_XYZ' +\"\n        ^";
        let redacted_neo = redact_statement_fragments(neo_err);
        assert!(!redacted_neo.contains("NEO_SECRET_XYZ"), "{redacted_neo}");
        assert!(
            redacted_neo.contains("Neo.ClientError.Statement.SyntaxError"),
            "{redacted_neo}"
        );

        let pg_missing = "ERROR: relation \"zz_missing_tbl\" does not exist (SQLSTATE 42P01)";
        let redacted_missing = redact_statement_fragments(pg_missing);
        assert!(
            redacted_missing.contains("does not exist"),
            "{redacted_missing}"
        );
        assert!(
            redacted_missing.contains("SQLSTATE 42P01"),
            "{redacted_missing}"
        );
        assert!(
            redacted_missing.contains("zz_missing_tbl"),
            "SQL missing-table identifier must be preserved: {redacted_missing}"
        );
        assert_eq!(
            NetError::ExecutionError(redacted_missing).code(),
            ErrorCode::UnknownNodeLabel
        );

        // F4 + N1: PG Detail/Hint drop data values and any double-quoted tokens while keeping
        // primary-message constraint identifiers and SQLSTATE.
        let pg_unique = "ERROR: duplicate key value violates unique constraint \"uq_users_email\" (SQLSTATE 23505)\nDetail: Key (email)=(secret@example.com) already exists.\nHint: Check input for \"HINT_SECRET_USERS\".";
        let redacted_unique = redact_statement_fragments(pg_unique);
        assert!(
            !redacted_unique.contains("secret@example.com"),
            "{redacted_unique}"
        );
        assert!(
            !redacted_unique.contains("HINT_SECRET_USERS"),
            "{redacted_unique}"
        );
        assert!(redacted_unique.contains("Detail:"), "{redacted_unique}");
        assert!(
            redacted_unique.contains("Key (email)=(***)"),
            "{redacted_unique}"
        );
        assert!(
            redacted_unique.contains("uq_users_email"),
            "{redacted_unique}"
        );
        assert!(redacted_unique.contains("\"***\""), "{redacted_unique}");
        assert!(
            redacted_unique.contains("SQLSTATE 23505"),
            "{redacted_unique}"
        );

        let pg_failing_row = "ERROR: new row for relation \"orders\" violates check constraint \"chk_amt\" (SQLSTATE 23514)\nDetail: Failing row contains (42, secret@example.com, 'a)b').";
        let redacted_row = redact_statement_fragments(pg_failing_row);
        assert!(
            !redacted_row.contains("secret@example.com"),
            "{redacted_row}"
        );
        assert!(!redacted_row.contains("42"), "{redacted_row}");
        assert!(
            redacted_row.contains("Detail: Failing row contains (***)."),
            "{redacted_row}"
        );
        assert!(redacted_row.contains("\"orders\""), "{redacted_row}");

        // F5 + N1: SQL masks '…' literals, dollar-quoted bodies, and non-identifier "…" values,
        // while keeping primary-message allowlisted identifier shapes; Hint/Detail mask all "…".
        let sql_dollar = "ERROR: unterminated dollar-quoted string at $$SECRET_SQL_BODY$$ (SQLSTATE 42601)\nHint: Value 'RAW_SECRET' in table \"HINT_TBL_SECRET\" is invalid.";
        let redacted_dollar = redact_statement_fragments_for_dialect(sql_dollar, true);
        assert!(
            !redacted_dollar.contains("SECRET_SQL_BODY"),
            "{redacted_dollar}"
        );
        assert!(!redacted_dollar.contains("RAW_SECRET"), "{redacted_dollar}");
        assert!(
            !redacted_dollar.contains("HINT_TBL_SECRET"),
            "{redacted_dollar}"
        );
        assert!(redacted_dollar.contains("$$***$$"), "{redacted_dollar}");
        assert!(redacted_dollar.contains("'***'"), "{redacted_dollar}");
        assert!(
            redacted_dollar.contains("table \"***\""),
            "{redacted_dollar}"
        );

        let cypher_err = "Neo.ClientError.Schema.ConstraintValidationFailed: Node(1) already exists with label `ZzUser` and property `email` = \"secret_double\" for $user_id and 'secret_single'";
        let redacted_cypher = redact_statement_fragments_for_dialect(cypher_err, false);
        assert!(
            !redacted_cypher.contains("secret_double"),
            "{redacted_cypher}"
        );
        assert!(
            !redacted_cypher.contains("secret_single"),
            "{redacted_cypher}"
        );
        assert!(redacted_cypher.contains("`ZzUser`"), "{redacted_cypher}");
        assert!(redacted_cypher.contains("`email`"), "{redacted_cypher}");
        assert!(redacted_cypher.contains("$user_id"), "{redacted_cypher}");
        assert!(redacted_cypher.contains("\"***\""), "{redacted_cypher}");
        assert!(redacted_cypher.contains("'***'"), "{redacted_cypher}");

        let contraction = "Server doesn't support 'SECRET_VAL'";
        let redacted_contr = redact_statement_fragments(contraction);
        assert!(
            redacted_contr.contains("doesn't support"),
            "{redacted_contr}"
        );
        assert!(!redacted_contr.contains("SECRET_VAL"), "{redacted_contr}");
    }

    #[test]
    fn sql_redaction_masks_non_ascii_dollar_quote_tags() {
        let closed = "ERROR: syntax error at $täg$SECRET_BODY$täg$ (SQLSTATE 42601)";
        let redacted = redact_statement_fragments_for_dialect(closed, true);
        assert!(!redacted.contains("SECRET_BODY"), "{redacted}");
        assert!(redacted.contains("$täg$***$täg$"), "{redacted}");

        let unterminated =
            "ERROR: unterminated dollar-quoted string at $é$SECRET_TAIL (SQLSTATE 42601)";
        let redacted = redact_statement_fragments_for_dialect(unterminated, true);
        assert!(!redacted.contains("SECRET_TAIL"), "{redacted}");
        assert!(redacted.contains("$é$***"), "{redacted}");
    }

    #[test]
    fn sql_redaction_uses_lexer_tokens_for_prefixed_literals_and_comments() {
        let escaped = "ERROR: invalid value E'SECRET_E\\'STILL_E' (SQLSTATE 22P02)";
        let redacted = redact_statement_fragments_for_dialect(escaped, true);
        assert!(!redacted.contains("SECRET_E"), "{redacted}");
        assert!(!redacted.contains("STILL_E"), "{redacted}");
        assert!(redacted.contains("E'***'"), "{redacted}");

        let unicode = "ERROR: invalid value U&'SECRET_U' UESCAPE '!' (SQLSTATE 22P02)";
        let redacted = redact_statement_fragments_for_dialect(unicode, true);
        assert!(!redacted.contains("SECRET_U"), "{redacted}");
        assert!(redacted.contains("U&'***'"), "{redacted}");
        assert!(redacted.contains("UESCAPE '***'"), "{redacted}");

        let unicode_backslash = "ERROR: invalid value U&'SECRET_UB\\'STILL_UB' (SQLSTATE 22P02)";
        let redacted = redact_statement_fragments_for_dialect(unicode_backslash, true);
        assert!(!redacted.contains("SECRET_UB"), "{redacted}");
        assert!(!redacted.contains("STILL_UB"), "{redacted}");

        let comments = "ERROR: /* outer /* 'SECRET_C' */ still 'SECRET_C2' */ (SQLSTATE 42601)";
        let redacted = redact_statement_fragments_for_dialect(comments, true);
        assert!(!redacted.contains("SECRET_C"), "{redacted}");
        assert!(!redacted.contains("SECRET_C2"), "{redacted}");
        assert!(redacted.contains("SQLSTATE 42601"), "{redacted}");

        let line_comment = "ERROR: -- don't 'SECRET_LC' (SQLSTATE 42601)";
        let redacted = redact_statement_fragments_for_dialect(line_comment, true);
        assert!(!redacted.contains("SECRET_LC"), "{redacted}");
        assert!(redacted.contains("don't"), "{redacted}");

        let ident = "ERROR: relation \"SECRET_DOLLAR$tag$x\" does not exist (SQLSTATE 42P01)";
        let redacted = redact_statement_fragments_for_dialect(ident, true);
        assert!(!redacted.contains("SECRET_DOLLAR"), "{redacted}");
        assert!(
            redacted.contains("relation \"***\" does not exist"),
            "{redacted}"
        );
    }

    #[test]
    fn sql_redaction_tracks_multiline_dollar_quotes_and_detail_tuples() {
        let multiline =
            "ERROR: syntax error at $tag$SECRET_ML\nSECRET_ML2$tag$ 'SECRET_TAIL' (SQLSTATE 42601)";
        let redacted = redact_statement_fragments_for_dialect(multiline, true);
        assert!(!redacted.contains("SECRET_ML"), "{redacted}");
        assert!(!redacted.contains("SECRET_ML2"), "{redacted}");
        assert!(!redacted.contains("SECRET_TAIL"), "{redacted}");
        assert!(redacted.contains("$tag$"), "{redacted}");
        assert!(redacted.contains("SQLSTATE 42601"), "{redacted}");

        let detail = "ERROR: duplicate key value violates unique constraint \"uq_email\" (SQLSTATE 23505)\nDETAIL:  Key (email)=(SECRET_DETAIL@example.com) already exists.";
        let redacted = redact_statement_fragments_for_dialect(detail, true);
        assert!(!redacted.contains("SECRET_DETAIL"), "{redacted}");
        assert!(redacted.contains("Key (email)=(***)"), "{redacted}");
    }

    #[test]
    fn cypher_redaction_uses_lexer_tokens_for_escapes_backticks_and_comments() {
        let escaped = "Invalid input: 'SECRET_CY\\'STILL_CY' and \"SECRET_DQ\\\"STILL_DQ\"";
        let redacted = redact_statement_fragments_for_dialect(escaped, false);
        assert!(!redacted.contains("SECRET_CY"), "{redacted}");
        assert!(!redacted.contains("STILL_CY"), "{redacted}");
        assert!(!redacted.contains("SECRET_DQ"), "{redacted}");
        assert!(!redacted.contains("STILL_DQ"), "{redacted}");

        let backtick = "Invalid label `ZzLabel``Quote` in query with 'SECRET_BT'";
        let redacted = redact_statement_fragments_for_dialect(backtick, false);
        assert!(redacted.contains("`ZzLabel``Quote`"), "{redacted}");
        assert!(!redacted.contains("SECRET_BT"), "{redacted}");

        let line_comment = "Syntax error // don't 'SECRET_CC' at line 1";
        let redacted = redact_statement_fragments_for_dialect(line_comment, false);
        assert!(!redacted.contains("SECRET_CC"), "{redacted}");
        assert!(redacted.contains("//"), "{redacted}");
        assert!(redacted.contains("don't"), "{redacted}");

        let block_comment = "Syntax error /* 'SECRET_BC' */ at line 1";
        let redacted = redact_statement_fragments_for_dialect(block_comment, false);
        assert!(!redacted.contains("SECRET_BC"), "{redacted}");
        assert!(
            redacted.contains("/*") && redacted.contains("*/"),
            "{redacted}"
        );

        let param = "MATCH (n) WHERE n.id = $user_id AND n.email = 'SECRET_PARAM' RETURN n";
        let redacted = redact_statement_fragments_for_dialect(param, false);
        assert!(redacted.contains("$user_id"), "{redacted}");
        assert!(!redacted.contains("SECRET_PARAM"), "{redacted}");
    }

    #[test]
    fn sql_error_redaction_allowlists_identifier_shapes_and_masks_values() {
        let shapes = [
            (
                "relation",
                "ERROR: relation \"zz_id_rel\" does not exist (SQLSTATE 42P01)",
            ),
            (
                "column",
                "ERROR: column \"zz_id_col\" does not exist (SQLSTATE 42703)",
            ),
            (
                "table",
                "ERROR: table \"zz_id_tbl\" does not exist (SQLSTATE 42P01)",
            ),
            (
                "constraint",
                "ERROR: constraint \"zz_id_chk\" does not exist (SQLSTATE 42704)",
            ),
            (
                "index",
                "ERROR: index \"zz_id_idx\" does not exist (SQLSTATE 42704)",
            ),
            (
                "schema",
                "ERROR: schema \"zz_id_sch\" does not exist (SQLSTATE 3F000)",
            ),
            (
                "function_quoted",
                "ERROR: function \"zz_id_fn\"(integer) does not exist (SQLSTATE 42883)",
            ),
            (
                "function_unquoted",
                "ERROR: function zz_id_fn_bare(integer) does not exist (SQLSTATE 42883)",
            ),
            (
                "type",
                "ERROR: type \"zz_id_typ\" does not exist (SQLSTATE 42704)",
            ),
            (
                "database",
                "ERROR: database \"zz_id_db\" does not exist (SQLSTATE 3D000)",
            ),
            (
                "role",
                "ERROR: role \"zz_id_role\" does not exist (SQLSTATE 28000)",
            ),
            (
                "graph",
                "ERROR: graph \"zz_id_graph\" does not exist (SQLSTATE 3F000)",
            ),
            (
                "label",
                "ERROR: label \"zz_id_label\" does not exist (SQLSTATE 42P01)",
            ),
        ];
        for (kind, msg) in shapes {
            let expected_ident = match kind {
                "function_quoted" => "zz_id_fn",
                "function_unquoted" => "zz_id_fn_bare",
                _ => msg.split('"').nth(1).unwrap(),
            };
            let redacted = redact_statement_fragments_for_dialect(msg, true);
            assert!(
                redacted.contains(expected_ident),
                "{kind}: expected identifier '{expected_ident}' kept in '{redacted}'"
            );
            assert!(
                !redacted.contains("\"***\""),
                "{kind}: unexpected redaction in '{redacted}'"
            );

            // Corresponding value-position secret must be masked, including inside Detail:/Hint:.
            let secret = format!("PLANTED_SECRET_{kind}");
            let value_msg = format!(
                "ERROR: invalid input syntax for type integer: \"{secret}\" near \"{secret}\" (SQLSTATE 22P02)\n\
                 Detail: Failing row contains {kind} \"{secret}\".\n\
                 Hint: Check {kind} \"{secret}\"."
            );
            let value_redacted = redact_statement_fragments_for_dialect(&value_msg, true);
            assert!(
                !value_redacted.contains(&secret),
                "{kind}: planted secret leaked in '{value_redacted}'"
            );
            assert!(
                value_redacted.contains("SQLSTATE 22P02"),
                "{kind}: SQLSTATE missing in '{value_redacted}'"
            );
        }

        // Mixed message: identifier kept, value masked.
        let mixed = "ERROR: invalid input syntax for type \"zz_custom_int\": \"SECRET_VALUE_42\" at or near \"SECRET_TOK_99\" (SQLSTATE 22P02)";
        let mixed_redacted = redact_statement_fragments(mixed);
        assert!(
            mixed_redacted.contains("type \"zz_custom_int\""),
            "{mixed_redacted}"
        );
        assert!(
            !mixed_redacted.contains("SECRET_VALUE_42"),
            "{mixed_redacted}"
        );
        assert!(
            !mixed_redacted.contains("SECRET_TOK_99"),
            "{mixed_redacted}"
        );
        assert!(
            mixed_redacted.contains("type \"zz_custom_int\": \"***\" at or near \"***\""),
            "{mixed_redacted}"
        );

        // Function with secret argument value keeps function name and masks quoted argument.
        let fn_arg =
            "ERROR: function \"zz_my_fn\"(\"SECRET_FN_ARG\") does not exist (SQLSTATE 42883)";
        let fn_arg_redacted = redact_statement_fragments(fn_arg);
        assert!(
            fn_arg_redacted.contains("\"zz_my_fn\""),
            "{fn_arg_redacted}"
        );
        assert!(
            !fn_arg_redacted.contains("SECRET_FN_ARG"),
            "{fn_arg_redacted}"
        );
        assert!(
            fn_arg_redacted.contains("\"zz_my_fn\"(\"***\")"),
            "{fn_arg_redacted}"
        );
    }

    #[tokio::test]
    async fn failing_raw_statement_redacts_secret_from_debug_logs_and_progress_last_error() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        use std::sync::Mutex as StdMutex;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        struct DebugCollector {
            logs: Arc<StdMutex<Vec<String>>>,
        }
        struct MsgVisit(Vec<String>);
        impl Visit for MsgVisit {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.push(format!("{}={value}", field.name()));
            }
        }
        impl Subscriber for DebugCollector {
            fn enabled(&self, meta: &Metadata<'_>) -> bool {
                *meta.level() <= tracing::Level::DEBUG
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut v = MsgVisit(Vec::new());
                event.record(&mut v);
                self.logs.lock().unwrap().push(v.0.join(" "));
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }

        let dir = std::env::temp_dir().join(format!("voyager-mig-n3-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_fail_secret").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("sql".to_string()),
                    statement: Some(
                        "CREATE USER bad PASSWORD 'PLANTED_MOCK_SECRET_777'".to_string(),
                    ),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_fail_secret.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        let mock = MockScriptedConn::new("owner", "tok");
        mock.fail_next_matching.lock().unwrap().push_back((
            "PLANTED_MOCK_SECRET_777".into(),
            "ERROR: syntax error at or near \"'PLANTED_MOCK_SECRET_777'\" (SQLSTATE 42601)\nLINE 1: CREATE USER bad PASSWORD 'PLANTED_MOCK_SECRET_777'\n                                 ^".into(),
        ));
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let mut fence = LockFence {
            owner: "owner",
            token: "tok",
            ttl_seconds: 60,
            fence_lost: Arc::new(AtomicBool::new(false)),
            last_renew: Instant::now(),
        };
        let logs = Arc::new(StdMutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(DebugCollector {
            logs: Arc::clone(&logs),
        });
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            ..Default::default()
        };

        let err = async {
            tracing::callsite::rebuild_interest_cache();
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: tracing::Span::none(),
            };
            execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect_err("raw step failure must surface")
        }
        .with_subscriber(dispatch)
        .await;

        let err_str = err.to_string();
        assert!(!err_str.contains("PLANTED_MOCK_SECRET_777"), "{err_str}");
        assert!(err_str.contains("SQLSTATE 42601"), "{err_str}");

        let captured = logs.lock().unwrap().join("\n");
        assert!(!captured.contains("PLANTED_MOCK_SECRET_777"), "{captured}");
        assert!(captured.contains("SQLSTATE 42601"), "{captured}");

        let prog = read_progress(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
            .await
            .unwrap()
            .expect("progress row saved");
        let last_err = prog.last_error.expect("last_error recorded");
        assert!(!last_err.contains("PLANTED_MOCK_SECRET_777"), "{last_err}");
        assert!(!last_err.contains("LINE 1:"), "{last_err}");
        assert!(last_err.contains("SQLSTATE 42601"), "{last_err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failing_unique_violation_detail_is_masked_in_error_logs_and_progress() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("voyager-mig-f4-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_uq_fail").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("sql".to_string()),
                    statement: Some(
                        "ALTER TABLE \"users\" ADD CONSTRAINT \"uq_email\" UNIQUE (\"email\")"
                            .to_string(),
                    ),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_uq_fail.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        let mock = MockScriptedConn::new("owner", "tok");
        mock.fail_next_matching.lock().unwrap().push_back((
            "ADD CONSTRAINT".into(),
            "ERROR: could not create unique index \"uq_email\" (SQLSTATE 23505)\nDetail: Key (email)=(leaked.person@example.com) is duplicated.".into(),
        ));
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let mut fence = LockFence {
            owner: "owner",
            token: "tok",
            ttl_seconds: 60,
            fence_lost: Arc::new(AtomicBool::new(false)),
            last_renew: Instant::now(),
        };
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            ..Default::default()
        };

        let mut target = LockedRunTarget {
            conn: &mut boxed,
            target: EngineTarget::PostgresPgq,
            backend: BackendDialect::PostgresPgq,
            exec_opts: &exec_opts,
            effective_graph: None,
            effective_database: None,
            run_span: tracing::Span::none(),
        };
        let err = execute_under_lock(
            &mut target,
            &chain,
            MigrationDirection::Upgrade,
            &opts,
            &mut fence,
        )
        .await
        .expect_err("unique violation must fail");

        let err_str = err.to_string();
        assert!(!err_str.contains("leaked.person@example.com"), "{err_str}");
        assert!(err_str.contains("Detail: Key (email)=(***)"), "{err_str}");
        assert!(err_str.contains("\"uq_email\""), "{err_str}");

        let prog = read_progress(&mut boxed, BackendDialect::PostgresPgq, &exec_opts)
            .await
            .unwrap()
            .expect("progress row saved");
        let last_err = prog.last_error.expect("last_error recorded");
        assert!(
            !last_err.contains("leaked.person@example.com"),
            "{last_err}"
        );
        assert!(last_err.contains("Detail: Key (email)=(***)"), "{last_err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pre_lock_guardrail_refuses_protected_downgrade_even_with_non_settled_progress() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("voyager-mig-f8-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev = voyager_ogm::migrations::MigrationRevision::new("0001_init")
            .with_upgrade(vec![voyager_ogm::migrations::MigrationStep::Raw {
                dialect: Some("sql".to_string()),
                statement: Some("SELECT 1".to_string()),
                statements: Vec::new(),
                statements_by_dialect: std::collections::BTreeMap::new(),
                safety: None,
            }])
            .with_downgrade(vec![voyager_ogm::migrations::MigrationStep::Raw {
                dialect: Some("sql".to_string()),
                statement: Some("DROP TABLE \"zz_tmp\"".to_string()),
                statements: Vec::new(),
                statements_by_dialect: std::collections::BTreeMap::new(),
                safety: Some(voyager_ogm::migrations::StepSafety::Destructive),
            }]);
        std::fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        let mock = MockScriptedConn::new("owner", "tok");
        let executed_ref = Arc::clone(&mock.executed);
        mock.applied_rows.lock().unwrap().push(vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Null,
            ResultValue::Str(chain.revisions[0].checksum.clone().into()),
            ResultValue::Int(1000),
            ResultValue::Int(1),
        ]);
        // Non-settled progress row (`applying`).
        *mock.progress_row.lock().unwrap() = Some(vec![
            ResultValue::Str("0001_init".into()),
            ResultValue::Str("downgrade".into()),
            ResultValue::Str(chain.revisions[0].checksum.clone().into()),
            ResultValue::Str("stale_hash".into()),
            ResultValue::Int(0),
            ResultValue::Int(1),
            ResultValue::Str("applying".into()),
            ResultValue::Null,
            ResultValue::Int(2000),
            ResultValue::Str("base".into()),
        ]);

        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let span = tracing::Span::none();
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            protected: true,
            allow_destructive: false,
            resume: false,
            to: Some("base".to_string()),
            ..Default::default()
        };

        let err = check_pre_lock_guardrails_and_noop(
            PreLockCheckTarget {
                conn: &mut boxed,
                target: EngineTarget::PostgresPgq,
                backend: BackendDialect::PostgresPgq,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: &span,
            },
            &chain,
            MigrationDirection::Downgrade,
            &opts,
        )
        .await
        .expect_err("protected downgrade must be refused pre-lock even with non-settled progress");
        assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked);

        let queries = executed_ref.lock().unwrap();
        assert!(
            !queries
                .iter()
                .any(|q| q.contains("CREATE TABLE") || q.contains("__voyager_migration_lock")),
            "pre-lock guardrail must not touch lock/bookkeeping tables: {queries:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clear_migration_progress_returns_actual_deleted_count() {
        struct CountConn {
            sql_rows: Vec<String>,
        }
        #[async_trait::async_trait]
        impl AsyncConnection for CountConn {
            async fn execute(
                &mut self,
                query: &str,
                params: &HashMap<String, ParamValue>,
            ) -> Result<QueryResult> {
                self.execute_with_mode(query, params, ResultMode::Rows)
                    .await
            }
            async fn execute_with_mode(
                &mut self,
                query: &str,
                params: &HashMap<String, ParamValue>,
                _mode: ResultMode,
            ) -> Result<QueryResult> {
                let from_rows = |cols: Vec<String>, rows: Vec<Vec<ResultValue>>| {
                    QueryResult::from_rows(
                        cols,
                        rows,
                        vec![],
                        crate::engine::QuerySummary::default(),
                    )
                };
                if query.contains("SELECT to_regclass") {
                    return Ok(from_rows(
                        vec!["reg".into()],
                        vec![vec![ResultValue::Str(
                            "__voyager_migration_progress".into(),
                        )]],
                    ));
                }
                if query.contains("DELETE FROM") && query.contains("RETURNING 1") {
                    let rev = params.get("revision_id").and_then(|v| match v {
                        ParamValue::Json(serde_json::Value::String(s)) => Some(s.clone()),
                        _ => None,
                    });
                    let before = self.sql_rows.len();
                    if let Some(target) = rev {
                        self.sql_rows.retain(|r| r != &target);
                    } else {
                        self.sql_rows.clear();
                    }
                    let deleted = before - self.sql_rows.len();
                    return Ok(from_rows(
                        vec!["1".into()],
                        vec![vec![ResultValue::Int(1)]; deleted],
                    ));
                }
                if query.contains("DELETE p RETURN count(one) AS deleted") {
                    let rev = params.get("revision_id").and_then(|v| match v {
                        ParamValue::Json(serde_json::Value::String(s)) => Some(s.clone()),
                        _ => None,
                    });
                    let before = self.sql_rows.len();
                    if let Some(target) = rev {
                        self.sql_rows.retain(|r| r != &target);
                    } else {
                        self.sql_rows.clear();
                    }
                    let deleted = (before - self.sql_rows.len()) as i64;
                    return Ok(from_rows(
                        vec!["deleted".into()],
                        vec![vec![ResultValue::Int(deleted)]],
                    ));
                }
                Ok(QueryResult::empty(crate::engine::QuerySummary::default()))
            }
            async fn ping(&mut self) -> Result<()> {
                Ok(())
            }
            async fn reset(&mut self) -> Result<()> {
                Ok(())
            }
            fn is_valid(&self) -> bool {
                true
            }
            fn is_in_transaction(&self) -> bool {
                false
            }
            async fn begin_transaction(&mut self) -> Result<()> {
                Ok(())
            }
            async fn commit_transaction(&mut self) -> Result<()> {
                Ok(())
            }
            async fn rollback_transaction(&mut self) -> Result<()> {
                Ok(())
            }
            fn server_info(&self) -> crate::engine::ServerInfo {
                crate::engine::ServerInfo::default()
            }
            async fn close(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let exec_opts = ExecuteOptions::new();
        let mut pg_conn: Box<dyn AsyncConnection> = Box::new(CountConn {
            sql_rows: vec!["0001_a".into(), "0002_b".into(), "0003_c".into()],
        });
        assert_eq!(
            clear_migration_progress_on_conn(
                &mut pg_conn,
                BackendDialect::PostgresPgq,
                &exec_opts,
                Some("0001_a"),
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            clear_migration_progress_on_conn(
                &mut pg_conn,
                BackendDialect::PostgresPgq,
                &exec_opts,
                Some("0001_a"),
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            clear_migration_progress_on_conn(
                &mut pg_conn,
                BackendDialect::PostgresPgq,
                &exec_opts,
                None,
            )
            .await
            .unwrap(),
            2
        );

        let mut neo_conn: Box<dyn AsyncConnection> = Box::new(CountConn {
            sql_rows: vec!["0001_a".into(), "0002_b".into()],
        });
        assert_eq!(
            clear_migration_progress_on_conn(
                &mut neo_conn,
                BackendDialect::Neo4j,
                &exec_opts,
                Some("0001_a"),
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            clear_migration_progress_on_conn(
                &mut neo_conn,
                BackendDialect::Neo4j,
                &exec_opts,
                None,
            )
            .await
            .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn post_connect_scs_off_reclassifies_plan_and_blocks_protected_apply() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("voyager-mig-scs-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stmt = "SELECT 'a\\' || ' , ag_catalog.drop_graph($$zz_g$$, true) -- '";
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_scs_raw").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: Some("age".to_string()),
                    statement: Some(stmt.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_scs_raw.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        let mut mock = MockScriptedConn::new("owner", "tok");
        mock.scs = false;
        let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
        let exec_opts = ExecuteOptions::new();
        let span = tracing::Span::none();
        let opts = MigrationRunOptions {
            migrations_dir: dir.clone(),
            protected: true,
            allow_destructive: false,
            ..Default::default()
        };

        // 1. Offline compile (scs=on) says Caution, then post-connect scs=false re-classifies Destructive.
        let compile_opts = CompileMigrationOptions::new()
            .with_protected(true)
            .with_allow_destructive(false);
        let mut planned = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Age,
            &compile_opts,
        )
        .unwrap();
        assert_eq!(
            planned.revisions[0].steps[0].safety,
            voyager_ogm::migrations::StepSafety::Caution
        );
        reclassify_plan_for_scs(
            &mut planned,
            &chain,
            MigrationDirection::Upgrade,
            boxed.standard_conforming_strings(),
            &compile_opts,
        )
        .unwrap();
        assert_eq!(
            planned.revisions[0].steps[0].safety,
            voyager_ogm::migrations::StepSafety::Destructive
        );

        // 2. Pre-lock guardrails refuse protected apply under scs = false.
        let err = check_pre_lock_guardrails_and_noop(
            PreLockCheckTarget {
                conn: &mut boxed,
                target: EngineTarget::Age,
                backend: BackendDialect::Age,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: &span,
            },
            &chain,
            MigrationDirection::Upgrade,
            &opts,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked);

        // 3. Per-step digest approval unlocks the scs = false raw step pre-lock.
        let digest = voyager_ogm::migrations::step_statements_digest(
            &planned.revisions[0].steps[0].statements,
        );
        let approved_opts = MigrationRunOptions {
            allow_destructive_steps: vec![format!("0001_scs_raw:0:{digest}")],
            ..opts
        };
        let outcome = check_pre_lock_guardrails_and_noop(
            PreLockCheckTarget {
                conn: &mut boxed,
                target: EngineTarget::Age,
                backend: BackendDialect::Age,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: &span,
            },
            &chain,
            MigrationDirection::Upgrade,
            &approved_opts,
        )
        .await
        .unwrap();
        assert!(outcome.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_pg_statement_validator_accepts_declarative_emitter_steps_and_refuses_multi_statement()
    {
        use std::collections::BTreeMap;
        use voyager_ogm::EntityKind;
        use voyager_ogm::migrations::{
            MigrationRevision, MigrationStep, NodeStepSpec, PropertyStepSpec, RelationshipStepSpec,
        };
        use voyager_ogm::schema_ir::ConstraintKind;

        let mut props = BTreeMap::new();
        props.insert(
            "id".to_string(),
            PropertyStepSpec::new()
                .with_type_name("INTEGER")
                .with_nullable(false)
                .with_primary_key(true),
        );
        props.insert(
            "email".to_string(),
            PropertyStepSpec::new()
                .with_type_name("STRING")
                .with_nullable(false)
                .with_unique(true)
                .with_indexed(true),
        );
        let node = NodeStepSpec::new("ZzSingleStmtUser")
            .with_primary_key(Some("id".to_string()))
            .with_properties(props);
        let rel = RelationshipStepSpec::new("ZZ_SINGLE_REL").with_endpoints(
            vec!["ZzSingleStmtUser".to_string()],
            vec!["ZzSingleStmtUser".to_string()],
        );

        let rev = MigrationRevision::new("0001_decl")
            .with_upgrade(vec![
                MigrationStep::CreateNode(node.clone()),
                MigrationStep::CreateRelationship(rel.clone()),
                MigrationStep::AddProperty {
                    entity: EntityKind::Node,
                    label_or_type: "ZzSingleStmtUser".to_string(),
                    property: "bio".to_string(),
                    spec: PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_unique(true)
                        .with_indexed(true),
                },
                MigrationStep::AddConstraint {
                    entity: EntityKind::Node,
                    label_or_type: "ZzSingleStmtUser".to_string(),
                    properties: vec!["email".to_string()],
                    constraint_kind: ConstraintKind::Exists,
                    property_type: None,
                    name: None,
                },
                MigrationStep::AddIndex {
                    entity: EntityKind::Node,
                    labels_or_types: vec!["ZzSingleStmtUser".to_string()],
                    properties: vec!["email".to_string()],
                    index_type: "FULLTEXT".to_string(),
                    name: None,
                    options: None,
                },
            ])
            .with_downgrade(vec![
                MigrationStep::DropIndex {
                    entity: EntityKind::Node,
                    labels_or_types: vec!["ZzSingleStmtUser".to_string()],
                    properties: vec!["email".to_string()],
                    index_type: "FULLTEXT".to_string(),
                    name: None,
                },
                MigrationStep::DropConstraint {
                    entity: EntityKind::Node,
                    label_or_type: "ZzSingleStmtUser".to_string(),
                    properties: vec!["email".to_string()],
                    constraint_kind: ConstraintKind::Exists,
                    name: None,
                },
                MigrationStep::DropProperty {
                    entity: EntityKind::Node,
                    label_or_type: "ZzSingleStmtUser".to_string(),
                    property: "bio".to_string(),
                },
                MigrationStep::DropRelationship(rel),
                MigrationStep::DropNode(node),
            ]);

        let dir = std::env::temp_dir().join(format!(
            "voyager-mig-single-stmt-decl-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("0001_decl.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();
        let opts = CompileMigrationOptions::new().with_graph_name(Some("zz_single_g".to_string()));
        for direction in [MigrationDirection::Upgrade, MigrationDirection::Downgrade] {
            let (from_rev, to_rev) = match direction {
                MigrationDirection::Upgrade => (None, None),
                MigrationDirection::Downgrade => (Some("0001_decl"), None),
            };
            let plan = compile_plan(
                &chain,
                direction,
                from_rev,
                to_rev,
                EngineTarget::PostgresPgq,
                &opts,
            )
            .unwrap();
            validate_pg_plan_single_statements(&plan, BackendDialect::PostgresPgq, true)
                .expect("declarative PostgresPgq steps must pass single-statement check");
        }
        let _ = std::fs::remove_dir_all(&dir);

        // Multi-statement raw entries must be refused for both PostgresPgq and Age.
        for backend in [BackendDialect::PostgresPgq, BackendDialect::Age] {
            for bad in [
                "CREATE TABLE zz_a (id INT); CREATE TABLE zz_b (id INT);",
                "SELECT 1; DROP TABLE zz_c;",
                "",
                "-- comment only",
                "SELECT 'unterminated",
            ] {
                let err = ensure_single_pg_migration_statement(bad, backend, true)
                    .expect_err("invalid/multi-statement entry must be refused");
                assert_eq!(err.code(), ErrorCode::MigrationError, "{bad:?}");
            }
            ensure_single_pg_migration_statement("SELECT 1;", backend, true).unwrap();
            ensure_single_pg_migration_statement(
                "DO $voyager$ BEGIN PERFORM 1; END $voyager$;",
                backend,
                true,
            )
            .unwrap();
        }
        // standard_conforming_strings = false treats \' as escaped inside '...'
        ensure_single_pg_migration_statement(
            "SELECT 'a\\' ; DROP TABLE b';",
            BackendDialect::Age,
            false,
        )
        .expect("single string literal with escaped quote under scs=false");
        assert_eq!(
            ensure_single_pg_migration_statement(
                "SELECT 'a\\' ; DROP TABLE b;",
                BackendDialect::Age,
                true,
            )
            .unwrap_err()
            .code(),
            ErrorCode::MigrationError
        );
    }

    #[tokio::test]
    async fn pre_lock_and_locked_refuse_multi_statement_pg_raw_step_before_sending_anything() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "voyager-mig-multi-stmt-mock-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_multi_raw").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: None,
                    statement: None,
                    statements: vec!["SELECT 1".to_string()],
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: None,
                    statement: None,
                    statements: vec![
                        "CREATE TABLE zz_a (id INT); CREATE TABLE zz_b (id INT);".to_string(),
                    ],
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_multi_raw.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();

        for (engine, backend) in [
            (EngineTarget::PostgresPgq, BackendDialect::PostgresPgq),
            (EngineTarget::Age, BackendDialect::Age),
        ] {
            let mock = MockScriptedConn::new("owner", "tok");
            let executed_ref = Arc::clone(&mock.executed);
            let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
            let exec_opts = ExecuteOptions::new();
            let span = tracing::Span::none();
            let opts = MigrationRunOptions {
                migrations_dir: dir.clone(),
                ..Default::default()
            };

            let err = check_pre_lock_guardrails_and_noop(
                PreLockCheckTarget {
                    conn: &mut boxed,
                    target: engine,
                    backend,
                    exec_opts: &exec_opts,
                    effective_graph: None,
                    effective_database: None,
                    run_span: &span,
                },
                &chain,
                MigrationDirection::Upgrade,
                &opts,
            )
            .await
            .expect_err("multi-statement step must be refused pre-lock");
            assert_eq!(err.code(), ErrorCode::MigrationError);
            let pre_queries = executed_ref.lock().unwrap().clone();
            assert!(
                !pre_queries.iter().any(|q| {
                    q.contains("SELECT 1")
                        || q.contains("CREATE TABLE zz_a")
                        || q.contains("__voyager_migration_lock")
                }),
                "nothing may be sent before refusal: {pre_queries:?}"
            );

            // Also verify execute_under_lock refuses before sending step 0 (`SELECT 1`).
            let mut fence = LockFence {
                owner: "owner",
                token: "tok",
                ttl_seconds: 60,
                fence_lost: Arc::new(AtomicBool::new(false)),
                last_renew: Instant::now(),
            };
            let mut target = LockedRunTarget {
                conn: &mut boxed,
                target: engine,
                backend,
                exec_opts: &exec_opts,
                effective_graph: None,
                effective_database: None,
                run_span: span.clone(),
            };
            let locked_err = execute_under_lock(
                &mut target,
                &chain,
                MigrationDirection::Upgrade,
                &opts,
                &mut fence,
            )
            .await
            .expect_err("execute_under_lock must also refuse before sending step 0");
            assert_eq!(locked_err.code(), ErrorCode::MigrationError);
            let locked_queries = executed_ref.lock().unwrap().clone();
            assert!(
                !locked_queries
                    .iter()
                    .any(|q| q.contains("SELECT 1") || q.contains("CREATE TABLE zz_a")),
                "step 0 must not execute when step 1 has multiple statements: {locked_queries:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pre_lock_refuses_multi_statement_pg_raw_step_on_resume_bookkeeping_pending() {
        let _exec_guard = MOCK_EXEC_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "voyager-mig-multi-stmt-resume-mock-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rev =
            voyager_ogm::migrations::MigrationRevision::new("0001_multi_raw").with_upgrade(vec![
                voyager_ogm::migrations::MigrationStep::Raw {
                    dialect: None,
                    statement: None,
                    statements: vec![
                        "CREATE TABLE zz_a (id INT); CREATE TABLE zz_b (id INT);".to_string(),
                    ],
                    statements_by_dialect: std::collections::BTreeMap::new(),
                    safety: None,
                },
            ]);
        std::fs::write(
            dir.join("0001_multi_raw.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(&dir).unwrap();
        let checksum = chain.get("0001_multi_raw").unwrap().checksum.clone();

        for (engine, backend) in [
            (EngineTarget::PostgresPgq, BackendDialect::PostgresPgq),
            (EngineTarget::Age, BackendDialect::Age),
        ] {
            let mock = MockScriptedConn::new("owner", "tok");
            *mock.progress_row.lock().unwrap() = Some(vec![
                ResultValue::Str("0001_multi_raw".into()),
                ResultValue::Str("upgrade".into()),
                ResultValue::Str("stale_hash".into()),
                ResultValue::Int(1),
                ResultValue::Int(1),
                ResultValue::Str("bookkeeping_pending".into()),
                ResultValue::Str("transient bookkeeping failure".into()),
                ResultValue::Int(1000),
                ResultValue::Str(checksum.clone().into()),
                ResultValue::Null,
                ResultValue::Null,
            ]);
            let executed_ref = Arc::clone(&mock.executed);
            let mut boxed: Box<dyn AsyncConnection> = Box::new(mock);
            let exec_opts = ExecuteOptions::new();
            let span = tracing::Span::none();
            let opts = MigrationRunOptions {
                migrations_dir: dir.clone(),
                resume: true,
                ..Default::default()
            };

            let err = check_pre_lock_guardrails_and_noop(
                PreLockCheckTarget {
                    conn: &mut boxed,
                    target: engine,
                    backend,
                    exec_opts: &exec_opts,
                    effective_graph: None,
                    effective_database: None,
                    run_span: &span,
                },
                &chain,
                MigrationDirection::Upgrade,
                &opts,
            )
            .await
            .expect_err(
                "multi-statement step must be refused pre-lock even on bookkeeping_pending resume",
            );
            assert_eq!(err.code(), ErrorCode::MigrationError);
            let pre_queries = executed_ref.lock().unwrap().clone();
            assert!(
                !pre_queries.iter().any(|q| {
                    q.contains("__voyager_migration_lock")
                        || q.contains("INSERT INTO")
                        || q.contains("CREATE TABLE zz_a")
                }),
                "no lock or write may be sent before refusal: {pre_queries:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "lock_diff_tests.rs"]
mod lock_diff_tests;
