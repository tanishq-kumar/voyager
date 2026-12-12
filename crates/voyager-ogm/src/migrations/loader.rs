//! Loading, ordering, checksum verification, and linting of migration directories.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::schema_diff::EngineTarget;
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, TokenKind, byte_offset_to_line_col};

use super::checksum::{ChecksumManifest, normalize_lf, sha256_prefixed};
use super::compiler::{CompileMigrationOptions, compile_plan};
use super::model::{
    LintIssue, LintReport, LintSeverity, LoadedRevision, MIGRATION_SCHEMA_VERSION, MigrationChain,
    MigrationDirection, MigrationRevision, MigrationStep, StepSafety,
};

/// File name of the migration checksum manifest.
pub const VOYAGER_SUM_FILENAME: &str = "voyager.sum";

/// Byte-order mark that some editors prepend to UTF-8 text files.
const UTF8_BOM: char = '\u{FEFF}';

/// Strips at most one leading UTF-8 BOM, so a BOM-prefixed file behaves exactly like the
/// same file without one: the marker is removed before header parsing, statement splitting,
/// and checksumming, so it never reaches the engine or changes the checksum.
fn strip_utf8_bom(content: &str) -> &str {
    content.strip_prefix(UTF8_BOM).unwrap_or(content)
}

fn validate_revision_id(id: &str) -> Result<()> {
    if id.is_empty() || id.eq_ignore_ascii_case("base") || id.eq_ignore_ascii_case("head") {
        return Err(Error::MigrationError(format!(
            "Invalid revision id '{id}': must be non-empty and not reserved ('base', 'head')"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::MigrationError(format!(
            "Invalid revision id '{id}': only ASCII alphanumeric characters, '_', '-', and '.' are allowed"
        )));
    }
    Ok(())
}

fn display_relative(dir: &Path, path: &Path) -> String {
    path.strip_prefix(dir).unwrap_or(path).display().to_string()
}

/// Canonicalizes a migration file and requires it to stay inside `canonical_dir` as a regular file.
///
/// The error names only the path relative to the migrations directory, never the file body.
fn canonical_file_inside(
    dir: &Path,
    canonical_dir: &Path,
    path: &Path,
    label: &str,
    context: &str,
) -> Result<PathBuf> {
    let rel = display_relative(dir, path);
    let canonical = fs::canonicalize(path).map_err(|err| {
        Error::MigrationError(format!(
            "Cannot read {label} '{rel}'{context}: path cannot be resolved ({err})"
        ))
    })?;
    if !canonical.starts_with(canonical_dir) {
        return Err(Error::MigrationError(format!(
            "Refusing to read {label} '{rel}'{context}: path resolves outside the migrations directory"
        )));
    }
    let metadata = fs::metadata(&canonical).map_err(|err| {
        Error::MigrationError(format!("Cannot read {label} '{rel}'{context}: {err}"))
    })?;
    if !metadata.is_file() {
        return Err(Error::MigrationError(format!(
            "Refusing to read {label} '{rel}'{context}: not a regular file"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Err(Error::MigrationError(format!(
                "Refusing to read {label} '{rel}'{context}: file has multiple hard links"
            )));
        }
    }
    Ok(canonical)
}

fn validate_relative_path(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(Error::MigrationError(format!(
            "Raw migration file path '{rel}' must be relative to the migrations directory"
        )));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(Error::MigrationError(format!(
                "Raw migration file path '{rel}' must not escape the migrations directory"
            )));
        }
    }
    Ok(())
}

fn collect_raw_file_paths(steps: &[MigrationStep], out: &mut Vec<String>) {
    for step in steps {
        if let MigrationStep::RawFile { path, .. } = step {
            out.push(path.clone());
        }
    }
}

fn compute_revision_checksum(
    primary_content: &str,
    raw_files: &BTreeMap<String, String>,
) -> String {
    let mut material = String::new();
    material.push_str(&normalize_lf(primary_content));
    for (rel_path, body) in raw_files {
        material.push_str("\n---raw:");
        material.push_str(rel_path);
        material.push('\n');
        material.push_str(&normalize_lf(strip_utf8_bom(body)));
    }
    sha256_prefixed(material.as_bytes())
}

/// Metadata parsed from header comments (`// @voyager ...` or `-- @voyager ...`) of standalone raw files.
struct RawFileHeader {
    id: String,
    parent: Option<String>,
    direction: String,
    dialect: Option<String>,
    description: Option<String>,
    safety: Option<StepSafety>,
    body: String,
    /// Maps `(body_line_start_byte, file_line_start_byte)` so errors in `body`
    /// can be reported at their exact offset, line, and column in the source file.
    line_map: Vec<(usize, usize)>,
}

impl RawFileHeader {
    fn body_to_file_offset(&self, body_offset: usize) -> usize {
        match self
            .line_map
            .iter()
            .rfind(|(body_start, _)| *body_start <= body_offset)
        {
            Some(&(body_start, file_start)) => file_start + (body_offset - body_start),
            None => body_offset,
        }
    }
}

fn parse_raw_header(content: &str, bom_bytes: usize, path: &Path) -> Result<Option<RawFileHeader>> {
    let content = strip_utf8_bom(content);
    let mut id: Option<String> = None;
    let mut parent: Option<String> = None;
    let mut direction = "upgrade".to_string();
    let mut dialect: Option<String> = None;
    let mut description: Option<String> = None;
    let mut safety: Option<StepSafety> = None;
    let mut found_marker = false;
    let mut marker_line = None;
    let mut body = String::new();
    let mut line_map: Vec<(usize, usize)> = Vec::new();

    let bytes = content.as_bytes();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while cursor < bytes.len() {
        let line_end = bytes[cursor..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |rel| cursor + rel);
        let raw_line = &content[cursor..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let file_line_start = bom_bytes + cursor;
        cursor = if line_end < bytes.len() {
            line_end + 1
        } else {
            line_end
        };

        let trimmed = line.trim();
        let comment_rest = trimmed
            .strip_prefix("//")
            .or_else(|| trimmed.strip_prefix("--"))
            .map(str::trim);
        if let Some(rest) = comment_rest
            && let Some(tag_rest) = rest.strip_prefix("@voyager")
        {
            found_marker = true;
            if marker_line.is_none() {
                marker_line = Some(index + 1);
            }
            let kv = tag_rest.trim();
            if let Some((k, v)) = kv.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "id" => id = Some(val.to_string()),
                    "parent" => {
                        if !val.is_empty() && !val.eq_ignore_ascii_case("none") && val != "null" {
                            parent = Some(val.to_string());
                        }
                    }
                    "direction" => direction = val.to_ascii_lowercase(),
                    "dialect" => {
                        if !val.is_empty() {
                            dialect = Some(val.to_string());
                        }
                    }
                    "description" => description = Some(val.to_string()),
                    "safety" => {
                        safety = match val.to_ascii_lowercase().as_str() {
                            "safe" => {
                                return Err(Error::MigrationError(format!(
                                    "Invalid @voyager safety 'safe' in '{}'; raw migrations cannot be 'safe', expected 'caution' or 'destructive'",
                                    path.display()
                                )));
                            }
                            "caution" => Some(StepSafety::Caution),
                            "destructive" => Some(StepSafety::Destructive),
                            other => {
                                return Err(Error::MigrationError(format!(
                                    "Invalid @voyager safety '{other}' in '{}'; expected 'caution' or 'destructive'",
                                    path.display()
                                )));
                            }
                        };
                    }
                    _ => {}
                }
            }
            index += 1;
            continue;
        }
        if !line_map.is_empty() {
            body.push('\n');
        }
        line_map.push((body.len(), file_line_start));
        body.push_str(line);
        index += 1;
    }

    if !found_marker {
        return Ok(None);
    }
    let line = marker_line.unwrap_or(1);
    let Some(id) = id else {
        return Err(Error::MigrationError(format!(
            "Malformed @voyager header in '{}' at line {line}: no 'id: <revision-id>' field was parsed; fix the header or remove the marker",
            path.display()
        )));
    };
    if let Err(err) = validate_revision_id(&id) {
        let detail = match err {
            Error::MigrationError(message) => message,
            other => other.to_string(),
        };
        return Err(Error::MigrationError(format!(
            "Malformed @voyager header in '{}' at line {line}: {detail}",
            path.display()
        )));
    }
    Ok(Some(RawFileHeader {
        id,
        parent,
        direction,
        dialect,
        description,
        safety,
        body,
        line_map,
    }))
}

/// Lexical category of a token returned by [`scan_sql_statements`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlTokenKind {
    /// Unquoted identifier or keyword.
    Ident,
    /// Double-quoted identifier (`"..."` or `U&"..."`).
    QuotedIdent,
    /// Single-quoted or dollar-quoted string literal (`'...'`, `E'...'`, `U&'...'`, `$$...$$`, ...).
    StringLiteral,
    /// Opening parenthesis `(`.
    LParen,
    /// Closing parenthesis `)`.
    RParen,
    /// Any other non-whitespace, non-comment token.
    Other,
}

/// One lexical token within a scanned statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlToken<'a> {
    /// Lexical category of the token.
    pub kind: SqlTokenKind,
    /// Slice of the original input text for this token.
    pub text: &'a str,
}

fn unterminated_construct_label(kind: LexErrorKind) -> &'static str {
    match kind {
        LexErrorKind::UnterminatedString => "string literal",
        LexErrorKind::UnterminatedQuotedIdent => "quoted identifier",
        LexErrorKind::UnterminatedDollarQuote => "dollar-quoted string",
        LexErrorKind::UnterminatedBlockComment => "block comment",
        LexErrorKind::InputTooLarge => "oversized input",
        _ => "query construct",
    }
}

fn unterminated_migration_error(src: &str, kind: LexErrorKind, offset: u32) -> Error {
    let (line, col) = byte_offset_to_line_col(src, offset as usize);
    if kind == LexErrorKind::InputTooLarge {
        return Error::MigrationError(format!(
            "Raw migration text exceeds maximum supported size ({}) at byte offset {offset} (line {line}, column {col})",
            unterminated_construct_label(kind)
        ));
    }
    Error::MigrationError(format!(
        "Unterminated {} in raw migration text at byte offset {offset} (line {line}, column {col})",
        unterminated_construct_label(kind)
    ))
}

pub(super) fn dialect_config_for_raw(dialect: Option<&str>) -> DialectConfig {
    match dialect.and_then(|raw| EngineTarget::parse(raw, None).ok()) {
        Some(EngineTarget::FalkorDb) => DialectConfig::CYPHER_FALKORDB,
        Some(EngineTarget::Memgraph) => DialectConfig::CYPHER_MEMGRAPH,
        Some(EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise) => {
            DialectConfig::CYPHER_NEO4J
        }
        Some(EngineTarget::DuckPgq) => DialectConfig::SQL_DUCKDB,
        Some(EngineTarget::Postgres19 | EngineTarget::Age) | None => DialectConfig::SQL_POSTGRES,
    }
}

fn push_legacy_sql_tokens<'a>(text: &'a str, tok: voyager_lex::Token, out: &mut Vec<SqlToken<'a>>) {
    let slice = tok.text(text);
    match tok.kind {
        TokenKind::Ident => out.push(SqlToken {
            kind: SqlTokenKind::Ident,
            text: slice,
        }),
        TokenKind::QuotedIdent => out.push(SqlToken {
            kind: SqlTokenKind::QuotedIdent,
            text: slice,
        }),
        TokenKind::StringLit
        | TokenKind::EscapeStringLit
        | TokenKind::UnicodeStringLit
        | TokenKind::BitStringLit
        | TokenKind::HexStringLit
        | TokenKind::NationalStringLit
        | TokenKind::DollarStringLit { .. } => out.push(SqlToken {
            kind: SqlTokenKind::StringLiteral,
            text: slice,
        }),
        TokenKind::LParen => out.push(SqlToken {
            kind: SqlTokenKind::LParen,
            text: slice,
        }),
        TokenKind::RParen => out.push(SqlToken {
            kind: SqlTokenKind::RParen,
            text: slice,
        }),
        // Keep the historical `SqlToken` stream boundaries exact: `$` outside a
        // dollar-quoted literal is its own `Other` token, followed by an `Ident`
        // (`$__v0` -> `"$"` + `"__v0"`) or `Other` digit run (`$1` -> `"$"` + `"1"`).
        TokenKind::NamedParam => {
            out.push(SqlToken {
                kind: SqlTokenKind::Other,
                text: &slice[..1],
            });
            if slice.len() > 1 {
                out.push(SqlToken {
                    kind: SqlTokenKind::Ident,
                    text: &slice[1..],
                });
            }
        }
        TokenKind::PositionalParam => {
            out.push(SqlToken {
                kind: SqlTokenKind::Other,
                text: &slice[..1],
            });
            if slice.len() > 1 {
                out.push(SqlToken {
                    kind: SqlTokenKind::Other,
                    text: &slice[1..],
                });
            }
        }
        // Historical SQL token stream coalesced ASCII digit runs into `Other`,
        // emitted `.` / `+` / `-` as 1-byte `Other`, and emitted alphabetic tails
        // (`0x1f`, `1e5`) as `Ident`.
        TokenKind::IntLit | TokenKind::FloatLit => {
            let mut chars = slice.char_indices().peekable();
            while let Some(&(start, ch)) = chars.peek() {
                if ch.is_ascii_digit() {
                    let mut end = start + ch.len_utf8();
                    chars.next();
                    while let Some(&(idx, next_ch)) = chars.peek() {
                        if !next_ch.is_ascii_digit() {
                            break;
                        }
                        end = idx + next_ch.len_utf8();
                        chars.next();
                    }
                    out.push(SqlToken {
                        kind: SqlTokenKind::Other,
                        text: &slice[start..end],
                    });
                } else if ch.is_ascii_alphabetic() {
                    let mut end = start + ch.len_utf8();
                    chars.next();
                    while let Some(&(idx, next_ch)) = chars.peek() {
                        if !next_ch.is_ascii_alphanumeric() {
                            break;
                        }
                        end = idx + next_ch.len_utf8();
                        chars.next();
                    }
                    out.push(SqlToken {
                        kind: SqlTokenKind::Ident,
                        text: &slice[start..end],
                    });
                } else {
                    let end = start + ch.len_utf8();
                    chars.next();
                    out.push(SqlToken {
                        kind: SqlTokenKind::Other,
                        text: &slice[start..end],
                    });
                }
            }
        }
        // Multi-character operators/punctuation (`->`, `<-`, `>=`, `..`, etc.)
        // are emitted as 1-character `Other` tokens so callers observe no new coalescing.
        _ => {
            for (idx, ch) in slice.char_indices() {
                out.push(SqlToken {
                    kind: SqlTokenKind::Other,
                    text: &slice[idx..idx + ch.len_utf8()],
                });
            }
        }
    }
}

fn scan_sql_statements_inner<'a>(
    text: &'a str,
    fail_on_error: bool,
) -> Result<Vec<Vec<SqlToken<'a>>>> {
    let mut stmts_tokens: Vec<Vec<SqlToken<'a>>> = Vec::new();
    let mut current_tokens: Vec<SqlToken<'a>> = Vec::new();

    for tok in Lexer::new(text, DialectConfig::SQL_POSTGRES) {
        match tok.kind {
            TokenKind::Whitespace
            | TokenKind::Newline
            | TokenKind::LineComment
            | TokenKind::BlockComment { .. } => {}
            TokenKind::Error(kind) => {
                if fail_on_error {
                    return Err(unterminated_migration_error(text, kind, tok.span.start));
                }
            }
            TokenKind::Semicolon => {
                if !current_tokens.is_empty() {
                    stmts_tokens.push(std::mem::take(&mut current_tokens));
                }
            }
            _ => push_legacy_sql_tokens(text, tok, &mut current_tokens),
        }
    }

    if !current_tokens.is_empty() {
        stmts_tokens.push(current_tokens);
    }

    Ok(stmts_tokens)
}

/// Scans SQL text into per-statement token vectors using PostgreSQL lexical rules
/// (`standard_conforming_strings = on`), failing closed on unterminated strings,
/// quoted identifiers, dollar quotes, or comments.
pub fn scan_sql_statements_checked(text: &str) -> Result<Vec<Vec<SqlToken<'_>>>> {
    scan_sql_statements_inner(text, true)
}

/// Best-effort SQL tokenizer using PostgreSQL lexical rules (`standard_conforming_strings = on`).
///
/// Fails open by dropping any unterminated tail on lexical error and returning a
/// truncated statement list. Callers that must refuse malformed or unterminated
/// SQL should use [`scan_sql_statements_checked`] instead.
pub fn scan_sql_statements(text: &str) -> Vec<Vec<SqlToken<'_>>> {
    scan_sql_statements_inner(text, false).unwrap_or_default()
}

enum FileOffsetOrigin<'a> {
    Header(&'a str, &'a RawFileHeader),
    Bom(&'a str, usize),
}

fn split_raw_statements_for_dialect_with_offset(
    text: &str,
    dialect: Option<&str>,
    offset_map: Option<FileOffsetOrigin<'_>>,
) -> Result<Vec<String>> {
    let cfg = dialect_config_for_raw(dialect);
    let mut stmts_text = Vec::new();
    let mut current_text = String::new();

    for tok in Lexer::new(text, cfg) {
        match tok.kind {
            TokenKind::Error(kind) => {
                return Err(match offset_map {
                    Some(FileOffsetOrigin::Header(file_src, header)) => {
                        let file_offset = header.body_to_file_offset(tok.span.start as usize);
                        unterminated_migration_error(file_src, kind, file_offset as u32)
                    }
                    Some(FileOffsetOrigin::Bom(file_src, bom_bytes)) => {
                        let file_offset = bom_bytes + tok.span.start as usize;
                        unterminated_migration_error(file_src, kind, file_offset as u32)
                    }
                    None => unterminated_migration_error(text, kind, tok.span.start),
                });
            }
            TokenKind::Semicolon => {
                let trimmed = current_text.trim();
                if !trimmed.is_empty() {
                    stmts_text.push(trimmed.to_string());
                }
                current_text.clear();
            }
            TokenKind::Whitespace | TokenKind::Newline => {
                if !current_text.is_empty() {
                    current_text.push_str(tok.text(text));
                }
            }
            TokenKind::LineComment | TokenKind::BlockComment { .. } => {
                if !current_text.is_empty() && !current_text.ends_with(char::is_whitespace) {
                    current_text.push(' ');
                }
            }
            _ => {
                current_text.push_str(tok.text(text));
            }
        }
    }

    let tail = current_text.trim();
    if !tail.is_empty() {
        stmts_text.push(tail.to_string());
    }

    Ok(stmts_text)
}

/// Splits written text on top-level `;` separators while keeping comments in
/// each piece.
///
/// This only gives each written piece its own decoded reading when a whole raw
/// step does not decode. It never decides what the plan stores.
pub(super) fn written_statement_segments(text: &str, dialect: Option<&str>) -> Vec<String> {
    let cfg = dialect_config_for_raw(dialect);
    let mut segments = Vec::new();
    let mut start = 0usize;
    for tok in Lexer::new(text, cfg) {
        match tok.kind {
            TokenKind::Error(_) => return vec![text.trim().to_string()],
            TokenKind::Semicolon => {
                let segment = text[start..tok.span.start as usize].trim();
                if !segment.is_empty() {
                    segments.push(segment.to_string());
                }
                start = tok.span.end as usize;
            }
            _ => {}
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        segments.push(tail.to_string());
    }
    segments
}

/// Checked variant for a `RawFile` body that may start with a UTF-8 BOM, preserving
/// file-relative byte offsets in lexical errors while stripping the BOM before lexing.
pub(super) fn split_raw_statements_for_dialect_raw_file_checked(
    file_src: &str,
    dialect: Option<&str>,
) -> Result<Vec<String>> {
    let stripped = strip_utf8_bom(file_src);
    let bom_bytes = file_src.len() - stripped.len();
    let origin = (bom_bytes > 0).then_some(FileOffsetOrigin::Bom(file_src, bom_bytes));
    split_raw_statements_for_dialect_with_offset(stripped, dialect, origin)
}

/// Splits raw SQL or Cypher text on `;` outside quotes, dollar-quoted strings, line comments,
/// and block comments using the target dialect's lexical rules, failing closed on unterminated
/// strings, quoted identifiers, dollar quotes, or block comments.
///
/// Limitation: PostgreSQL and Apache AGE SQL splitting assumes
/// `standard_conforming_strings = on` (the default on both PostgreSQL 19 and
/// Apache AGE); migration files must not rely on `standard_conforming_strings = off`
/// backslash escapes outside `E'...'` literals.
pub fn split_raw_statements_for_dialect_checked(
    text: &str,
    dialect: Option<&str>,
) -> Result<Vec<String>> {
    split_raw_statements_for_dialect_with_offset(text, dialect, None)
}

/// Checked version of [`split_raw_statements`] using PostgreSQL SQL lexical rules
/// (`standard_conforming_strings = on`).
pub fn split_raw_statements_checked(text: &str) -> Result<Vec<String>> {
    split_raw_statements_for_dialect_checked(text, None)
}

/// Splits raw SQL or Cypher text on `;` outside quotes, dollar-quoted strings, line comments, and block comments.
///
/// Uses standard-conforming SQL string rules (`standard_conforming_strings = on`, where `\'`
/// is only an escape inside `E'...'` literals), while allowing backslash escapes in
/// Cypher-family dialects. Returns an empty vector if an unterminated construct is
/// encountered; use [`split_raw_statements_checked`] to surface the error.
pub fn split_raw_statements(text: &str) -> Vec<String> {
    split_raw_statements_for_dialect(text, None)
}

/// Dialect-aware version of [`split_raw_statements`].
///
/// PostgreSQL and Apache AGE splitting assumes `standard_conforming_strings = on`.
/// Returns an empty vector if an unterminated construct is encountered; use
/// [`split_raw_statements_for_dialect_checked`] to surface the error.
pub fn split_raw_statements_for_dialect(text: &str, dialect: Option<&str>) -> Vec<String> {
    split_raw_statements_for_dialect_checked(text, dialect).unwrap_or_default()
}

/// Loads and validates a linear revision chain from `dir`.
pub fn load_migrations_dir(dir: &Path) -> Result<MigrationChain> {
    if !dir.exists() {
        return Err(Error::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Migrations directory '{}' does not exist", dir.display()),
        )));
    }
    if !dir.is_dir() {
        return Err(Error::MigrationError(format!(
            "Migrations path '{}' is not a directory",
            dir.display()
        )));
    }

    let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut json_paths = Vec::new();
    let mut raw_paths = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Real directories are not migration files; symlinks (including links to
        // directories) are still checked below so a link cannot hide an escape.
        if fs::symlink_metadata(&path)?.is_dir() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("json") {
            json_paths.push(path);
        } else if ext.eq_ignore_ascii_case("cypher") || ext.eq_ignore_ascii_case("sql") {
            raw_paths.push(path);
        }
    }
    json_paths.sort();
    raw_paths.sort();

    let mut loaded: Vec<LoadedRevision> = Vec::new();
    let mut claimed_raw_files: HashSet<PathBuf> = HashSet::new();

    for path in json_paths {
        let canonical =
            canonical_file_inside(dir, &canonical_dir, &path, "migration revision file", "")?;
        let content = fs::read_to_string(&canonical)?;
        let rev: MigrationRevision = serde_json::from_str(&content).map_err(|err| {
            Error::MigrationError(format!(
                "Invalid migration JSON in '{}': {err}",
                path.display()
            ))
        })?;
        if rev.schema_version != MIGRATION_SCHEMA_VERSION {
            return Err(Error::MigrationError(format!(
                "Unsupported migration schema_version {} in '{}' (expected {MIGRATION_SCHEMA_VERSION})",
                rev.schema_version,
                path.display()
            )));
        }
        validate_revision_id(&rev.id)?;

        let mut rel_raw_paths = Vec::new();
        collect_raw_file_paths(&rev.upgrade, &mut rel_raw_paths);
        collect_raw_file_paths(&rev.downgrade, &mut rel_raw_paths);
        let mut raw_files = BTreeMap::new();
        for rel in rel_raw_paths {
            validate_relative_path(&rel)?;
            let target = dir.join(&rel);
            let context = format!(" referenced by '{}'", rev.id);
            let canonical = canonical_file_inside(
                dir,
                &canonical_dir,
                &target,
                "raw migration file",
                &context,
            )?;
            let body = fs::read_to_string(&canonical).map_err(|err| {
                Error::MigrationError(format!(
                    "Cannot read raw migration file '{rel}' referenced by '{}': {err}",
                    rev.id
                ))
            })?;
            claimed_raw_files.insert(canonical);
            raw_files.insert(rel, body);
        }

        let checksum = compute_revision_checksum(&content, &raw_files);
        loaded.push(LoadedRevision {
            revision: rev,
            checksum,
            source_path: path,
            raw_files,
        });
    }

    // Standalone opt-in raw `.cypher` / `.sql` revisions (not already claimed by a JSON revision).
    struct PendingRaw {
        header: RawFileHeader,
        file_content: String,
        raw_content: String,
        path: PathBuf,
        default_dialect: String,
    }
    let mut standalone_by_id: BTreeMap<String, Vec<PendingRaw>> = BTreeMap::new();
    for path in raw_paths {
        let canonical =
            canonical_file_inside(dir, &canonical_dir, &path, "migration revision file", "")?;
        if claimed_raw_files.contains(&canonical) {
            continue;
        }
        let file_content = fs::read_to_string(&canonical)?;
        let raw_content = strip_utf8_bom(&file_content).to_string();
        let bom_bytes = file_content.len() - raw_content.len();
        let Some(header) = parse_raw_header(&raw_content, bom_bytes, &path)? else {
            continue;
        };
        validate_revision_id(&header.id)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("cypher")
            .to_ascii_lowercase();
        let default_dialect = if ext == "sql" { "sql" } else { "cypher" }.to_string();
        standalone_by_id
            .entry(header.id.clone())
            .or_default()
            .push(PendingRaw {
                header,
                file_content,
                raw_content,
                path,
                default_dialect,
            });
    }

    for (id, parts) in standalone_by_id {
        let mut parent = None;
        let mut description = None;
        let mut upgrade = Vec::new();
        let mut downgrade = Vec::new();
        let mut combined_content = String::new();
        let mut first_path = None;

        for part in parts {
            if first_path.is_none() {
                first_path = Some(part.path.clone());
            }
            if part.header.parent.is_some() {
                if parent.is_some() && parent != part.header.parent {
                    return Err(Error::MigrationError(format!(
                        "Conflicting parent declarations across raw files for revision '{id}'"
                    )));
                }
                parent = part.header.parent.clone();
            }
            if description.is_none() {
                description = part.header.description.clone();
            }
            let resolved_dialect = part
                .header
                .dialect
                .clone()
                .unwrap_or_else(|| part.default_dialect.clone());
            let safety_dialect = Some(resolved_dialect.as_str());
            // A standalone raw file becomes a statement list, so the full body is
            // only available here. Record a destructive whole-body reading on the
            // step; the compiler still classifies every stored statement.
            let whole_destructive = super::compiler::raw_cypher_text_looks_destructive(
                &part.header.body,
                safety_dialect,
            );
            let split_result = split_raw_statements_for_dialect_with_offset(
                &part.header.body,
                safety_dialect,
                Some(FileOffsetOrigin::Header(&part.file_content, &part.header)),
            );
            let (statement, stmts) = match split_result {
                Ok(stmts) => (None, stmts),
                Err(Error::MigrationError(_)) if whole_destructive => {
                    // The written body does not split, but its decoded reading is
                    // destructive. Keep the body on the step so the compiler can
                    // apply the same protected/non-protected decision as an inline
                    // raw step: a protected plan stores no statements, while a
                    // non-protected plan keeps the base `MIGRATION_ERROR`.
                    (Some(part.header.body.clone()), Vec::new())
                }
                Err(err) => {
                    return Err(match err {
                        Error::MigrationError(msg) => {
                            Error::MigrationError(format!("In '{}': {msg}", part.path.display()))
                        }
                        other => other,
                    });
                }
            };
            let step = MigrationStep::Raw {
                dialect: Some(resolved_dialect),
                statement,
                statements: stmts,
                statements_by_dialect: BTreeMap::new(),
                safety: if whole_destructive {
                    Some(StepSafety::Destructive)
                } else {
                    part.header.safety
                },
            };
            match part.header.direction.as_str() {
                "upgrade" | "up" => upgrade.push(step),
                "downgrade" | "down" => downgrade.push(step),
                other => {
                    return Err(Error::MigrationError(format!(
                        "Invalid @voyager direction '{other}' in '{}'; expected upgrade or downgrade",
                        part.path.display()
                    )));
                }
            }
            combined_content.push_str(&normalize_lf(&part.raw_content));
            combined_content.push('\n');
        }

        let checksum = sha256_prefixed(combined_content.as_bytes());
        loaded.push(LoadedRevision {
            revision: MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id,
                parent,
                description,
                upgrade,
                downgrade,
            },
            checksum,
            source_path: first_path.unwrap_or_default(),
            raw_files: BTreeMap::new(),
        });
    }

    order_revisions(loaded)
}

/// Validates and topologically orders a linear chain of revisions (`id`, `parent`).
pub fn order_revisions(items: Vec<LoadedRevision>) -> Result<MigrationChain> {
    if items.is_empty() {
        return Ok(MigrationChain {
            revisions: Vec::new(),
        });
    }

    let mut by_id: BTreeMap<String, LoadedRevision> = BTreeMap::new();
    for item in items {
        let id = item.revision.id.clone();
        if by_id.contains_key(&id) {
            return Err(Error::MigrationError(format!(
                "Duplicate migration revision id '{id}'"
            )));
        }
        if item.revision.parent.as_deref() == Some(id.as_str()) {
            return Err(Error::MigrationError(format!(
                "Revision '{id}' cannot have itself as parent"
            )));
        }
        by_id.insert(id, item);
    }

    let mut roots = Vec::new();
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (id, item) in &by_id {
        match &item.revision.parent {
            None => roots.push(id.clone()),
            Some(parent_id) => {
                if !by_id.contains_key(parent_id) {
                    return Err(Error::MigrationError(format!(
                        "Revision '{id}' references missing parent '{parent_id}'"
                    )));
                }
                children
                    .entry(parent_id.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
    }

    if roots.is_empty() {
        return Err(Error::MigrationError(
            "Migration cycle detected: no root revision with parent=null found".to_string(),
        ));
    }
    if roots.len() > 1 {
        return Err(Error::MigrationError(format!(
            "Multiple root revisions with parent=null found: {}",
            roots.join(", ")
        )));
    }

    for (parent, kids) in &children {
        if kids.len() > 1 {
            return Err(Error::MigrationError(format!(
                "Branched migration history at parent '{parent}': multiple children ({}); linear chain required",
                kids.join(", ")
            )));
        }
    }

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut visited = BTreeSet::new();
    let mut cursor = Some(roots[0].clone());

    while let Some(current_id) = cursor {
        if !visited.insert(current_id.clone()) {
            return Err(Error::MigrationError(format!(
                "Cycle detected at revision '{current_id}'"
            )));
        }
        let rev = by_id.remove(&current_id).ok_or_else(|| {
            Error::MigrationError(format!("Internal ordering error for '{current_id}'"))
        })?;
        cursor = children
            .get(&current_id)
            .and_then(|kids| kids.first().cloned());
        ordered.push(rev);
    }

    if !by_id.is_empty() {
        let remaining: Vec<String> = by_id.keys().cloned().collect();
        return Err(Error::MigrationError(format!(
            "Disconnected cycle or unreachable revisions: {}",
            remaining.join(", ")
        )));
    }

    Ok(MigrationChain { revisions: ordered })
}

/// Resolves the manifest path given a migrations directory and optional explicit sum file.
pub fn resolve_sum_path(dir: &Path, sum_file: Option<&Path>) -> PathBuf {
    match sum_file {
        Some(path) => path.to_path_buf(),
        None => dir.join(VOYAGER_SUM_FILENAME),
    }
}

/// Validates a checksum manifest path against symlink, file-type, hardlink, and containment rules.
fn validate_sum_target(
    sum_path: &Path,
    action: &str,
    enclosing_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let meta = match fs::symlink_metadata(sum_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::IoError(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(Error::MigrationError(format!(
            "Refusing to {action} checksum manifest '{}': target is a symbolic link",
            sum_path.display()
        )));
    }
    if !meta.is_file() {
        return Err(Error::MigrationError(format!(
            "Refusing to {action} checksum manifest '{}': target is not a regular file",
            sum_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(Error::MigrationError(format!(
                "Refusing to {action} checksum manifest '{}': file has multiple hard links",
                sum_path.display()
            )));
        }
    }
    let canonical = fs::canonicalize(sum_path).map_err(|err| {
        Error::MigrationError(format!(
            "Cannot {action} checksum manifest '{}': path cannot be resolved ({err})",
            sum_path.display()
        ))
    })?;
    let canonical_meta = fs::metadata(&canonical)?;
    if !canonical_meta.is_file() {
        return Err(Error::MigrationError(format!(
            "Refusing to {action} checksum manifest '{}': target is not a regular file",
            sum_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if canonical_meta.nlink() > 1 {
            return Err(Error::MigrationError(format!(
                "Refusing to {action} checksum manifest '{}': file has multiple hard links",
                sum_path.display()
            )));
        }
    }
    if let Some(dir) = enclosing_dir {
        let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !canonical.starts_with(&canonical_dir) {
            return Err(Error::MigrationError(format!(
                "Refusing to {action} checksum manifest '{}': path resolves outside the migrations directory",
                sum_path.display()
            )));
        }
    } else if let Some(parent) = sum_path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(canonical_parent) = fs::canonicalize(parent)
        && !canonical.starts_with(&canonical_parent)
    {
        return Err(Error::MigrationError(format!(
            "Refusing to {action} checksum manifest '{}': path resolves outside its parent directory",
            sum_path.display()
        )));
    }
    Ok(Some(canonical))
}

/// Loads `voyager.sum` from `dir` if it exists (`None` when absent).
pub fn load_voyager_sum(dir: &Path) -> Result<Option<ChecksumManifest>> {
    let sum_path = dir.join(VOYAGER_SUM_FILENAME);
    let Some(canonical) = validate_sum_target(&sum_path, "read", Some(dir))? else {
        return Ok(None);
    };
    let text = fs::read_to_string(canonical)?;
    Ok(Some(ChecksumManifest::parse(&text)?))
}

/// Loads a checksum manifest from an explicit `sum_path` if it exists (`None` when absent).
pub fn load_voyager_sum_at(sum_path: &Path) -> Result<Option<ChecksumManifest>> {
    let Some(canonical) = validate_sum_target(sum_path, "read", None)? else {
        return Ok(None);
    };
    let text = fs::read_to_string(canonical)?;
    Ok(Some(ChecksumManifest::parse(&text)?))
}

/// Verifies `voyager.sum` against `chain` if `voyager.sum` is present.
pub fn verify_voyager_sum_if_present(dir: &Path, chain: &MigrationChain) -> Result<bool> {
    let Some(manifest) = load_voyager_sum(dir)? else {
        return Ok(false);
    };
    manifest.verify(&chain.checksum_map(), true)?;
    Ok(true)
}

/// Verifies an explicit checksum manifest against `chain` if present.
pub fn verify_voyager_sum_at_if_present(sum_path: &Path, chain: &MigrationChain) -> Result<bool> {
    let Some(manifest) = load_voyager_sum_at(sum_path)? else {
        return Ok(false);
    };
    manifest.verify(&chain.checksum_map(), true)?;
    Ok(true)
}

/// Writes `voyager.sum` for `chain` in `dir`.
pub fn write_voyager_sum(dir: &Path, chain: &MigrationChain) -> Result<PathBuf> {
    write_voyager_sum_at(&dir.join(VOYAGER_SUM_FILENAME), chain)
}

/// Writes a checksum manifest for `chain` to `sum_path`.
///
/// The write goes through the shared atomic writer, so a failed or interrupted write leaves
/// any existing manifest untouched, and it refuses a target that is a symbolic link, not a
/// regular file, or has multiple hard links on Unix.
pub fn write_voyager_sum_at(sum_path: &Path, chain: &MigrationChain) -> Result<PathBuf> {
    let manifest = ChecksumManifest {
        entries: chain.checksum_map(),
    };
    let _ = validate_sum_target(sum_path, "write", None)?;
    let parent = sum_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    crate::config::write_file_atomic(sum_path, manifest.render().as_bytes(), None)
        .map_err(Error::IoError)?;
    Ok(sum_path.to_path_buf())
}

/// Lints and validates a migrations directory (chain ordering, `voyager.sum`, downgrade presence,
/// safety, and optional target-engine compilation).
pub fn lint_migrations(dir: &Path, target: Option<EngineTarget>) -> Result<LintReport> {
    lint_migrations_with_sum(dir, None, target)
}

/// Lints and validates a migrations directory using an optional custom checksum manifest path.
pub fn lint_migrations_with_sum(
    dir: &Path,
    sum_file: Option<&Path>,
    target: Option<EngineTarget>,
) -> Result<LintReport> {
    let chain = load_migrations_dir(dir)?;
    let mut issues = Vec::new();
    let mut has_error = false;

    let sum_path = resolve_sum_path(dir, sum_file);
    let loaded_sum = if sum_file.is_none() {
        load_voyager_sum(dir)?
    } else {
        load_voyager_sum_at(&sum_path)?
    };
    let checksum_manifest_present = match loaded_sum {
        Some(manifest) => {
            if let Err(err) = manifest.verify(&chain.checksum_map(), true) {
                has_error = true;
                issues.push(LintIssue {
                    severity: LintSeverity::Error,
                    revision_id: None,
                    code: err.code().as_str().to_string(),
                    message: err.to_string(),
                });
            }
            true
        }
        None => {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: None,
                code: "MISSING_CHECKSUM_MANIFEST".to_string(),
                message: format!(
                    "Checksum manifest '{}' is missing; run `voyager migrate validate --write-sum`",
                    sum_path.display()
                ),
            });
            false
        }
    };

    for loaded in &chain.revisions {
        let rev = &loaded.revision;
        if rev.upgrade.is_empty() && rev.downgrade.is_empty() {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: Some(rev.id.clone()),
                code: "EMPTY_REVISION".to_string(),
                message: format!("Revision '{}' has no upgrade or downgrade steps", rev.id),
            });
        } else if !rev.upgrade.is_empty() && rev.downgrade.is_empty() {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: Some(rev.id.clone()),
                code: "MISSING_DOWNGRADE".to_string(),
                message: format!("Revision '{}' defines no downgrade steps", rev.id),
            });
        }
    }

    if let Some(engine) = target {
        let opts = CompileMigrationOptions {
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        };
        match compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            engine,
            &opts,
        ) {
            Ok(plan) => {
                for planned_rev in &plan.revisions {
                    for step in &planned_rev.steps {
                        if step.safety == StepSafety::Destructive {
                            issues.push(LintIssue {
                                severity: LintSeverity::Warning,
                                revision_id: Some(planned_rev.id.clone()),
                                code: "DESTRUCTIVE_UPGRADE_STEP".to_string(),
                                message: format!(
                                    "Upgrade step {} in '{}' is destructive: {}",
                                    step.step_index, planned_rev.id, step.description
                                ),
                            });
                        }
                        for msg in &step.unsupported {
                            issues.push(LintIssue {
                                severity: LintSeverity::Warning,
                                revision_id: Some(planned_rev.id.clone()),
                                code: "UNSUPPORTED_BY_ENGINE".to_string(),
                                message: msg.clone(),
                            });
                        }
                    }
                }
            }
            Err(err) => {
                has_error = true;
                issues.push(LintIssue {
                    severity: LintSeverity::Error,
                    revision_id: None,
                    code: err.code().as_str().to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    Ok(LintReport {
        valid: !has_error,
        revision_ids: chain
            .revisions
            .iter()
            .map(|r| r.revision.id.clone())
            .collect(),
        head: chain.head().map(|r| r.revision.id.clone()),
        checksum_manifest_present,
        issues,
    })
}
