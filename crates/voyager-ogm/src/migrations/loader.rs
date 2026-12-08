//! Loading, ordering, checksum verification, and linting of migration directories.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::schema_diff::EngineTarget;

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
        material.push_str(&normalize_lf(body));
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
}

fn parse_raw_header(content: &str, path: &Path) -> Result<Option<RawFileHeader>> {
    let content = strip_utf8_bom(content);
    let mut id: Option<String> = None;
    let mut parent: Option<String> = None;
    let mut direction = "upgrade".to_string();
    let mut dialect: Option<String> = None;
    let mut description: Option<String> = None;
    let mut safety: Option<StepSafety> = None;
    let mut found_marker = false;
    let mut marker_line = None;
    let mut body_lines = Vec::new();

    for (index, line) in content.lines().enumerate() {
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
            continue;
        }
        body_lines.push(line);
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
        body: body_lines.join("\n"),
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

#[inline]
fn is_pg_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

#[inline]
fn is_pg_ident_cont(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

#[inline]
fn is_dollar_tag_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

#[inline]
fn is_dollar_tag_cont(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

fn parse_dollar_quote_tag_bytes(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let len = bytes.len();
    if start + 1 < len && bytes[start + 1] == b'$' {
        return Some(start + 2);
    }
    let first = *bytes.get(start + 1)?;
    if !is_dollar_tag_start(first) {
        return None;
    }
    let mut i = start + 2;
    while i < len {
        let byte = bytes[i];
        if byte == b'$' {
            return Some(i + 1);
        }
        if !is_dollar_tag_cont(byte) {
            return None;
        }
        i += 1;
    }
    None
}

fn scan_quoted_literal(
    bytes: &[u8],
    content_start: usize,
    quote: u8,
    allow_backslash: bool,
) -> usize {
    let mut i = content_start;
    let len = bytes.len();
    while i < len {
        let byte = bytes[i];
        if allow_backslash && byte == b'\\' {
            if i + 1 < len {
                // Skip the backslash and the full UTF-8 character it escapes.
                i += 2;
                while i < len && (bytes[i] & 0xC0) == 0x80 {
                    i += 1;
                }
                continue;
            }
            return len;
        }
        if byte == quote {
            if (quote == b'\'' || quote == b'"' || quote == b'`')
                && bytes.get(i + 1) == Some(&quote)
            {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    len
}

#[inline]
fn is_pg_whitespace(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0B
}

fn scan_statements_core<'a>(
    text: &'a str,
    cypher_escapes: bool,
    collect_text: bool,
) -> (Vec<String>, Vec<Vec<SqlToken<'a>>>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let mut stmts_text = Vec::new();
    let mut current_text = String::new();
    let mut stmts_tokens: Vec<Vec<SqlToken<'a>>> = Vec::new();
    let mut current_tokens: Vec<SqlToken<'a>> = Vec::new();

    while i < len {
        let byte = bytes[i];

        if is_pg_whitespace(byte) {
            if collect_text && !current_text.is_empty() {
                current_text.push(byte as char);
            }
            i += 1;
            continue;
        }

        // Line comments: `-- ...` (and `// ...` in Cypher-family dialects).
        // PostgreSQL `scan.l` terminates `--` comments at either `\n` or `\r`.
        if (byte == b'-' && bytes.get(i + 1) == Some(&b'-'))
            || (cypher_escapes && byte == b'/' && bytes.get(i + 1) == Some(&b'/'))
        {
            i += 2;
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            if collect_text
                && !current_text.ends_with(char::is_whitespace)
                && !current_text.is_empty()
            {
                current_text.push(' ');
            }
            continue;
        }

        // Nested block comments: `/* ... */`
        if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if collect_text
                && !current_text.ends_with(char::is_whitespace)
                && !current_text.is_empty()
            {
                current_text.push(' ');
            }
            continue;
        }

        // Statement delimiter
        if byte == b';' {
            if collect_text {
                let trimmed = current_text.trim();
                if !trimmed.is_empty() {
                    stmts_text.push(trimmed.to_string());
                }
                current_text.clear();
            } else if !current_tokens.is_empty() {
                stmts_tokens.push(std::mem::take(&mut current_tokens));
            }
            i += 1;
            continue;
        }

        // Prefixed string/identifier literals and unquoted identifiers (`$` continues identifiers).
        if is_pg_ident_start(byte) {
            if !cypher_escapes {
                // `E'...'` / `e'...'`: escape string literal (honours backslash escapes).
                if matches!(byte, b'E' | b'e') && bytes.get(i + 1) == Some(&b'\'') {
                    let end = scan_quoted_literal(bytes, i + 2, b'\'', true);
                    if collect_text {
                        current_text.push_str(&text[i..end]);
                    } else {
                        current_tokens.push(SqlToken {
                            kind: SqlTokenKind::StringLiteral,
                            text: &text[i..end],
                        });
                    }
                    i = end;
                    continue;
                }
                // `U&'...'` / `u&'...'` and `U&"..."` / `u&"..."`: Unicode escape literals/idents.
                if matches!(byte, b'U' | b'u')
                    && bytes.get(i + 1) == Some(&b'&')
                    && matches!(bytes.get(i + 2), Some(&b'\'' | &b'"'))
                {
                    let quote = bytes[i + 2];
                    let end = scan_quoted_literal(bytes, i + 3, quote, false);
                    let kind = if quote == b'\'' {
                        SqlTokenKind::StringLiteral
                    } else {
                        SqlTokenKind::QuotedIdent
                    };
                    if collect_text {
                        current_text.push_str(&text[i..end]);
                    } else {
                        current_tokens.push(SqlToken {
                            kind,
                            text: &text[i..end],
                        });
                    }
                    i = end;
                    continue;
                }
                // `B'...'`, `X'...'`, `N'...'`
                if matches!(byte, b'B' | b'b' | b'X' | b'x' | b'N' | b'n')
                    && bytes.get(i + 1) == Some(&b'\'')
                {
                    let end = scan_quoted_literal(bytes, i + 2, b'\'', false);
                    if collect_text {
                        current_text.push_str(&text[i..end]);
                    } else {
                        current_tokens.push(SqlToken {
                            kind: SqlTokenKind::StringLiteral,
                            text: &text[i..end],
                        });
                    }
                    i = end;
                    continue;
                }
            }

            let start = i;
            i += 1;
            while i < len && is_pg_ident_cont(bytes[i]) {
                i += 1;
            }
            if collect_text {
                current_text.push_str(&text[start..i]);
            } else {
                current_tokens.push(SqlToken {
                    kind: SqlTokenKind::Ident,
                    text: &text[start..i],
                });
            }
            continue;
        }

        // Dollar-quoted strings (`$$...$$` or `$tag$...$tag$`), only when `$` is not
        // part of a preceding identifier (already consumed above).
        if byte == b'$'
            && let Some(tag_end) = parse_dollar_quote_tag_bytes(bytes, i)
        {
            let tag = &bytes[i..tag_end];
            let tag_len = tag.len();
            let mut scan = tag_end;
            let mut end = len;
            while scan + tag_len <= len {
                if &bytes[scan..scan + tag_len] == tag {
                    end = scan + tag_len;
                    break;
                }
                scan += 1;
            }
            if collect_text {
                current_text.push_str(&text[i..end]);
            } else {
                current_tokens.push(SqlToken {
                    kind: SqlTokenKind::StringLiteral,
                    text: &text[i..end],
                });
            }
            i = end;
            continue;
        }

        // Standard single-quoted string, double-quoted identifier, or Cypher backtick identifier.
        if byte == b'\'' || byte == b'"' || (cypher_escapes && byte == b'`') {
            let allow_backslash = cypher_escapes && (byte == b'\'' || byte == b'"');
            let end = scan_quoted_literal(bytes, i + 1, byte, allow_backslash);
            let kind = if byte == b'\'' {
                SqlTokenKind::StringLiteral
            } else {
                SqlTokenKind::QuotedIdent
            };
            if collect_text {
                current_text.push_str(&text[i..end]);
            } else {
                current_tokens.push(SqlToken {
                    kind,
                    text: &text[i..end],
                });
            }
            i = end;
            continue;
        }

        if byte == b'(' || byte == b')' {
            let kind = if byte == b'(' {
                SqlTokenKind::LParen
            } else {
                SqlTokenKind::RParen
            };
            if collect_text {
                current_text.push(byte as char);
            } else {
                current_tokens.push(SqlToken {
                    kind,
                    text: &text[i..i + 1],
                });
            }
            i += 1;
            continue;
        }

        // Numbers and remaining punctuation/operators (only ASCII reaches here because
        // bytes >= 0x80 are handled by `is_pg_ident_start`).
        let start = i;
        if byte.is_ascii_digit() {
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            i += 1;
        }
        if collect_text {
            current_text.push_str(&text[start..i]);
        } else {
            current_tokens.push(SqlToken {
                kind: SqlTokenKind::Other,
                text: &text[start..i],
            });
        }
    }

    if collect_text {
        let tail = current_text.trim();
        if !tail.is_empty() {
            stmts_text.push(tail.to_string());
        }
    } else if !current_tokens.is_empty() {
        stmts_tokens.push(current_tokens);
    }

    (stmts_text, stmts_tokens)
}

/// Scans SQL text into per-statement token vectors using PostgreSQL lexical rules.
pub fn scan_sql_statements(text: &str) -> Vec<Vec<SqlToken<'_>>> {
    scan_statements_core(text, false, false).1
}

fn is_cypher_family_dialect(dialect: Option<&str>) -> bool {
    dialect
        .and_then(|raw| EngineTarget::parse(raw, None).ok())
        .is_some_and(EngineTarget::is_cypher_family)
}

/// Splits raw SQL or Cypher text on `;` outside quotes, dollar-quoted strings, line comments, and block comments.
///
/// Uses standard-conforming SQL string rules by default (`\'` is only an escape inside `E'...'`
/// literals), while allowing backslash escapes in Cypher-family dialects.
pub fn split_raw_statements(text: &str) -> Vec<String> {
    split_raw_statements_for_dialect(text, None)
}

/// Dialect-aware version of [`split_raw_statements`].
pub fn split_raw_statements_for_dialect(text: &str, dialect: Option<&str>) -> Vec<String> {
    let cypher_escapes = is_cypher_family_dialect(dialect);
    scan_statements_core(text, cypher_escapes, true).0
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
            let body = strip_utf8_bom(&body).to_string();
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
        let content = fs::read_to_string(&canonical)?;
        let content = strip_utf8_bom(&content).to_string();
        let Some(header) = parse_raw_header(&content, &path)? else {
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
                raw_content: content,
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
            let stmts = split_raw_statements_for_dialect(
                &part.header.body,
                Some(resolved_dialect.as_str()),
            );
            let step = MigrationStep::Raw {
                dialect: Some(resolved_dialect),
                statement: None,
                statements: stmts,
                statements_by_dialect: BTreeMap::new(),
                safety: part.header.safety,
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
/// The write is atomic (sibling temporary file plus rename) and refuses a target that is a
/// symbolic link, not a regular file, or has multiple hard links on Unix.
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
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(".voyager.sum.tmp.{}.{nanos}", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(manifest.render().as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, sum_path)
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(Error::IoError(err));
    }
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
