use super::*;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

mod legacy_5cd7a72 {
    use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Token, TokenKind, pg_params};

    struct GuardStatement {
        tokens: Vec<Token>,
    }

    struct ScannedStatements {
        statements: Vec<GuardStatement>,
        first_error: Option<(LexErrorKind, u32)>,
    }

    fn scan_guard_statements(query: &str, dialect: DialectConfig) -> ScannedStatements {
        let mut statements = Vec::new();
        let mut current = Vec::new();
        let mut first_error = None;
        for token in Lexer::new(query, dialect).non_trivia() {
            if let TokenKind::Error(kind) = token.kind {
                first_error.get_or_insert((kind, token.span.start));
                break;
            }
            if token.kind == TokenKind::Semicolon {
                if !current.is_empty() {
                    statements.push(GuardStatement {
                        tokens: std::mem::take(&mut current),
                    });
                }
                continue;
            }
            current.push(token);
        }
        if !current.is_empty() {
            statements.push(GuardStatement { tokens: current });
        }
        ScannedStatements {
            statements,
            first_error,
        }
    }

    fn unwrap_explain_tokens<'a>(tokens: &'a [Token], source: &str) -> &'a [Token] {
        let Some(first) = tokens.first() else {
            return tokens;
        };
        if first.kind != TokenKind::Ident || !first.text(source).eq_ignore_ascii_case("EXPLAIN") {
            return tokens;
        }
        let mut i = 1usize;
        while i < tokens.len() {
            let token = tokens[i];
            if token.kind == TokenKind::LParen {
                let mut depth = 1usize;
                i += 1;
                while i < tokens.len() && depth > 0 {
                    match tokens[i].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                continue;
            }
            if token.kind == TokenKind::Ident {
                let upper = token.text(source).to_ascii_uppercase();
                if upper == "FORMAT" {
                    i = (i + 2).min(tokens.len());
                    continue;
                }
                if matches!(
                    upper.as_str(),
                    "ANALYZE"
                        | "ANALYSE"
                        | "VERBOSE"
                        | "COSTS"
                        | "SETTINGS"
                        | "GENERIC_PLAN"
                        | "BUFFERS"
                        | "SERIALIZE"
                        | "WAL"
                        | "TIMING"
                        | "SUMMARY"
                        | "MEMORY"
                ) {
                    i += 1;
                    continue;
                }
            }
            break;
        }
        &tokens[i..]
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum SqlGuardViolation {
        UnterminatedQueryText(String),
        CopyStreaming(String),
        ReadOnly(String),
    }

    fn copy_streaming_reason(scanned: &ScannedStatements, source: &str) -> Option<String> {
        for statement in &scanned.statements {
            let effective = unwrap_explain_tokens(&statement.tokens, source);
            let Some(first) = effective.first() else {
                continue;
            };
            if first.kind != TokenKind::Ident || !first.text(source).eq_ignore_ascii_case("COPY") {
                continue;
            }
            let mut depth = 0usize;
            let mut i = 1usize;
            while i < effective.len() {
                match effective[i].kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth = depth.saturating_sub(1),
                    TokenKind::Ident if depth == 0 => {
                        let word = effective[i].text(source);
                        let next = effective
                            .get(i + 1)
                            .filter(|next| next.kind == TokenKind::Ident)
                            .map(|next| next.text(source));
                        if word.eq_ignore_ascii_case("FROM")
                            && next.is_some_and(|next| next.eq_ignore_ascii_case("STDIN"))
                        {
                            return Some(
                                "COPY ... FROM STDIN streaming is not supported by the PostgreSQL driver; use SELECT or parameterized queries instead"
                                    .to_string(),
                            );
                        }
                        if word.eq_ignore_ascii_case("TO")
                            && next.is_some_and(|next| next.eq_ignore_ascii_case("STDOUT"))
                        {
                            return Some(
                                "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead"
                                    .to_string(),
                            );
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        None
    }

    fn read_only_unsafe_reason(scanned: &ScannedStatements, source: &str) -> Option<String> {
        for statement in &scanned.statements {
            let effective = unwrap_explain_tokens(&statement.tokens, source);
            let Some(first) = effective.first() else {
                continue;
            };
            if first.kind != TokenKind::Ident {
                continue;
            }
            let word = first.text(source);
            if word.eq_ignore_ascii_case("DO") {
                return Some(
                    "DO statements are refused on a read-only connection because DO bodies can call functions with side effects; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                        .to_string(),
                );
            }
            if word.eq_ignore_ascii_case("COPY") {
                return Some(
                    "COPY statements with FROM, PROGRAM, or file targets are refused on a read-only connection; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                        .to_string(),
                );
            }
        }
        None
    }

    pub(super) fn sql_guard_violation(
        query: &str,
        standard_conforming_strings: bool,
        check_read_only: bool,
    ) -> Option<SqlGuardViolation> {
        let dialect = DialectConfig::sql_postgres(standard_conforming_strings);
        let scanned = scan_guard_statements(query, dialect);
        if let Some((kind, offset)) = scanned.first_error {
            return Some(SqlGuardViolation::UnterminatedQueryText(
                pg_params::unterminated_message(kind, offset),
            ));
        }
        if let Some(reason) = copy_streaming_reason(&scanned, query) {
            return Some(SqlGuardViolation::CopyStreaming(reason));
        }
        if check_read_only && let Some(reason) = read_only_unsafe_reason(&scanned, query) {
            return Some(SqlGuardViolation::ReadOnly(reason));
        }
        None
    }
}

#[derive(Deserialize)]
struct CorpusEntry {
    id: String,
    kind: String,
    #[serde(default)]
    statement: Option<String>,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    target: Option<String>,
}

fn corpus_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut dirs = vec![root.join("test_data/governance_corpus")];
    if let Ok(extra) = std::env::var("VOYAGER_EXTRA_CORPUS_DIR")
        && !extra.trim().is_empty()
    {
        dirs.push(PathBuf::from(extra));
    }
    let mut files = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        entries.sort();
        files.extend(entries);
    }
    files
}

fn verdict_kind(v: Option<&SqlGuardViolation>) -> &'static str {
    match v {
        None => "Allowed",
        Some(SqlGuardViolation::UnterminatedQueryText(_)) => "Unterminated",
        Some(SqlGuardViolation::CopyStreaming(_)) => "CopyStreaming",
        Some(SqlGuardViolation::ReadOnly(_)) => "ReadOnly",
    }
}

fn legacy_kind(v: Option<&legacy_5cd7a72::SqlGuardViolation>) -> &'static str {
    match v {
        None => "Allowed",
        Some(legacy_5cd7a72::SqlGuardViolation::UnterminatedQueryText(_)) => "Unterminated",
        Some(legacy_5cd7a72::SqlGuardViolation::CopyStreaming(_)) => "CopyStreaming",
        Some(legacy_5cd7a72::SqlGuardViolation::ReadOnly(_)) => "ReadOnly",
    }
}

#[test]
fn postgres_sql_guard_matches_frozen_base_corpus() {
    let files = corpus_files();
    assert!(!files.is_empty(), "corpus files must exist");
    let mut checked = 0usize;
    let mut checked_migration = 0usize;
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: CorpusEntry = serde_json::from_str(trimmed).unwrap();
            if !matches!(entry.kind.as_str(), "statement" | "migration_raw") {
                continue;
            }
            let Some(stmt) = entry.statement.as_deref() else {
                continue;
            };
            let is_sql_target = if entry.kind == "migration_raw" {
                entry.target.as_deref().is_some_and(|t| {
                    matches!(t, "postgres19" | "postgres_pgq" | "age" | "duck_pgq")
                })
            } else {
                entry
                    .targets
                    .iter()
                    .any(|t| matches!(t.as_str(), "postgres_pgq" | "age" | "duck_pgq" | "unknown"))
            };
            if !is_sql_target {
                continue;
            }
            for scs in [true, false] {
                for check_ro in [true, false] {
                    let cur = sql_guard_violation(stmt, scs, check_ro);
                    let base = legacy_5cd7a72::sql_guard_violation(stmt, scs, check_ro);
                    assert_eq!(
                        verdict_kind(cur.as_ref()),
                        legacy_kind(base.as_ref()),
                        "mismatch for {} (kind={}, scs={scs}, check_ro={check_ro})",
                        entry.id,
                        entry.kind
                    );
                    checked += 1;
                    if entry.kind == "migration_raw" && !scs {
                        checked_migration += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 0, "must have checked at least one case");
    assert!(
        checked_migration > 0,
        "must have checked at least one scs=off migration_raw case"
    );
}
