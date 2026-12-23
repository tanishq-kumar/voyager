//! Reporting-only [`StatementClass`] and [`VerdictReason`] for raw statements.
//!
//! The refinement reads the flags and clause keywords the statement classifier
//! already computed, plus the leading keyword of the statement. It never changes
//! the mutation, destructive or recognized flags, and [`super::evaluate_policy`]
//! does not read its output.

use voyager_lex::{
    DialectConfig, ExplainPrefix, LexErrorKind, Token, TokenKind, unwrap_cypher_prefix,
    unwrap_sql_explain,
};

use super::cypher::{
    READ_STATEMENT_KEYWORDS, parse_statement_procedure, procedure_is_destructive,
    procedure_is_known_read, procedure_is_mutating,
};
use super::dialect::lex_statement_tokens;
use super::legacy::{GovernanceSyntax, StatementMutationInfo};
use super::sql::{sql_data_modifying_cte_clause, sql_insert_on_conflict_do_update};
use super::{StatementClass, VerdictReason};

/// Leading keywords of schema, administrative and session-configuration
/// statements: DDL, privileges, maintenance, database attachment, engine
/// settings and extension management.
const SCHEMA_LEADING_KEYWORDS: &[&str] = &[
    "ALTER",
    "GRANT",
    "REVOKE",
    "COMMENT",
    "SET",
    "RESET",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "REFRESH",
    "ATTACH",
    "DETACH",
    "PRAGMA",
    "CHECKPOINT",
    "INSTALL",
    "EXPORT",
    "IMPORT",
    "STORAGE",
    "FREE",
];

/// Leading keywords of standalone (not read-prefixed) data writes.
const STANDALONE_WRITE_LEADING_KEYWORDS: &[&str] =
    &["UPDATE", "UPSERT", "INSERT", "COPY", "FOREACH"];

/// Leading keywords of dynamic execution blocks and prepared statements.
const DYNAMIC_BLOCK_LEADING_KEYWORDS: &[&str] = &["DO", "EXECUTE", "PREPARE"];

struct Lexed {
    tokens: Vec<Token>,
    is_sql: bool,
}

/// Lexes `statement` in the dialect `syntax` selects; on a lexer error returns
/// the error kind and byte offset of the first dialect tried.
fn lex_for_report(statement: &str, syntax: GovernanceSyntax) -> Result<Lexed, (LexErrorKind, u32)> {
    let order: &[(DialectConfig, bool)] = match syntax {
        GovernanceSyntax::Sql => &[(DialectConfig::SQL_POSTGRES, true)],
        GovernanceSyntax::Cypher => &[(DialectConfig::CYPHER_NEO4J, false)],
        GovernanceSyntax::Unknown => &[
            (DialectConfig::SQL_POSTGRES, true),
            (DialectConfig::CYPHER_NEO4J, false),
        ],
    };
    let mut first_error = None;
    for &(dialect, is_sql) in order {
        let lexed = lex_statement_tokens(statement, dialect, false);
        if !lexed.saw_error {
            return Ok(Lexed {
                tokens: lexed.tokens,
                is_sql,
            });
        }
        if first_error.is_none() {
            first_error = Some(first_lex_error(statement, dialect));
        }
    }
    Err(first_error.unwrap_or((LexErrorKind::UnterminatedString, 0)))
}

fn first_lex_error(statement: &str, dialect: DialectConfig) -> (LexErrorKind, u32) {
    voyager_lex::Lexer::new(statement, dialect)
        .find_map(|tok| match tok.kind {
            TokenKind::Error(kind) => Some((kind, tok.span.start)),
            _ => None,
        })
        .unwrap_or((LexErrorKind::UnterminatedString, 0))
}

fn unwrap_prefix<'a>(
    lexed: &'a Lexed,
    statement: &str,
    syntax: GovernanceSyntax,
) -> ExplainPrefix<'a> {
    match syntax {
        GovernanceSyntax::Sql => unwrap_sql_explain(&lexed.tokens, statement),
        GovernanceSyntax::Cypher => unwrap_cypher_prefix(&lexed.tokens, statement),
        GovernanceSyntax::Unknown => {
            let sql = unwrap_sql_explain(&lexed.tokens, statement);
            if sql.had_explain {
                sql
            } else {
                unwrap_cypher_prefix(&lexed.tokens, statement)
            }
        }
    }
}

fn word_at<'a>(tokens: &[Token], index: usize, src: &'a str) -> Option<&'a str> {
    tokens
        .get(index)
        .filter(|tok| tok.kind == TokenKind::Ident)
        .map(|tok| tok.text(src))
}

fn static_keyword(word: &str, list: &[&'static str]) -> Option<&'static str> {
    list.iter()
        .copied()
        .find(|kw| word.eq_ignore_ascii_case(kw))
}

/// Returns the name of the first `CALL`ed procedure matching `pred`.
fn find_called_procedure(
    tokens: &[Token],
    src: &str,
    pred: impl Fn(&str) -> bool,
) -> Option<String> {
    tokens.iter().enumerate().find_map(|(index, tok)| {
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
            return None;
        }
        let (name, _) = parse_statement_procedure(tokens, index + 1, src);
        (!name.is_empty() && pred(&name)).then_some(name)
    })
}

fn destructive_reason(
    clause: &'static str,
    lexed: Option<&Lexed>,
    statement: &str,
) -> VerdictReason {
    match clause {
        "SET" => VerdictReason::DestructiveSetErasure,
        "CALL" => lexed
            .and_then(|l| {
                find_called_procedure(&l.tokens, statement, |name| {
                    procedure_is_destructive(None, name)
                })
            })
            .map_or(
                VerdictReason::DestructiveClause("CALL"),
                VerdictReason::DestructiveProcedure,
            ),
        "UPDATE" | "DELETE" | "MERGE" => {
            let main_verb = lexed.filter(|l| l.is_sql).is_some_and(|l| {
                sql_data_modifying_cte_clause(&l.tokens, statement) == Some(clause)
                    || (clause == "UPDATE"
                        && sql_insert_on_conflict_do_update(&l.tokens, statement))
            });
            if main_verb {
                VerdictReason::DestructiveCteOrMainVerb(clause)
            } else {
                VerdictReason::DestructiveClause(clause)
            }
        }
        _ => VerdictReason::DestructiveClause(clause),
    }
}

/// Class and reason for a statement with a mutation flag but no destructive flag.
fn write_class(
    info: &StatementMutationInfo,
    head: &[Token],
    statement: &str,
) -> (StatementClass, VerdictReason) {
    let clause = info.mutation_clause.unwrap_or("mutation");
    if clause == "CALL" {
        let name = find_called_procedure(head, statement, |name| procedure_is_mutating(None, name))
            .unwrap_or_default();
        return (
            StatementClass::Procedure,
            VerdictReason::MutatingProcedure(name),
        );
    }
    if info.recognized {
        return (
            StatementClass::ReadPrefixedWrite,
            VerdictReason::ReadPrefixedMutation(clause),
        );
    }
    let Some(leading) = word_at(head, 0, statement) else {
        return (
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    };
    if leading.eq_ignore_ascii_case("CREATE") {
        let pattern = head.get(1).is_some_and(|t| t.kind == TokenKind::LParen)
            || (head.get(1).is_some_and(|t| t.kind == TokenKind::Ident)
                && head.get(2).is_some_and(|t| t.kind == TokenKind::Eq));
        return if pattern {
            (
                StatementClass::GraphPatternWrite,
                VerdictReason::GraphPatternMutation("CREATE"),
            )
        } else {
            (
                StatementClass::Schema,
                VerdictReason::SchemaClause("CREATE"),
            )
        };
    }
    if leading.eq_ignore_ascii_case("MERGE") {
        return if word_at(head, 1, statement).is_some_and(|w| w.eq_ignore_ascii_case("INTO")) {
            (
                StatementClass::StandaloneWrite,
                VerdictReason::StandaloneMutation("MERGE"),
            )
        } else {
            (
                StatementClass::GraphPatternWrite,
                VerdictReason::GraphPatternMutation("MERGE"),
            )
        };
    }
    non_write_leading_class(head, statement)
}

/// Class and reason from the leading keyword of a statement the classifier did
/// not recognize as a read: a standalone write, a procedure or dynamic block,
/// a schema or administrative statement, or `Unknown`. Used with or without a
/// mutation flag, so `COPY ...` or `PRAGMA ...` report their class even when
/// the classifier found no mutating clause keyword.
fn non_write_leading_class(head: &[Token], statement: &str) -> (StatementClass, VerdictReason) {
    let Some(leading) = word_at(head, 0, statement) else {
        return (
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    };
    if leading.eq_ignore_ascii_case("CALL") {
        let (name, _) = parse_statement_procedure(head, 1, statement);
        if !name.is_empty() && !procedure_is_known_read(&name) {
            return (
                StatementClass::Procedure,
                VerdictReason::UnknownProcedure(name),
            );
        }
        return (
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    }
    if leading.eq_ignore_ascii_case("LOAD") {
        // Cypher `LOAD CSV` imports rows; any other `LOAD` loads an extension
        // or library.
        return if word_at(head, 1, statement).is_some_and(|w| w.eq_ignore_ascii_case("CSV")) {
            (
                StatementClass::StandaloneWrite,
                VerdictReason::StandaloneMutation("LOAD"),
            )
        } else {
            (StatementClass::Schema, VerdictReason::SchemaClause("LOAD"))
        };
    }
    if let Some(kw) = static_keyword(leading, STANDALONE_WRITE_LEADING_KEYWORDS) {
        return (
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation(kw),
        );
    }
    if let Some(kw) = static_keyword(leading, DYNAMIC_BLOCK_LEADING_KEYWORDS) {
        return (
            StatementClass::Procedure,
            VerdictReason::DynamicExecutionBlock(kw),
        );
    }
    if let Some(kw) = static_keyword(leading, SCHEMA_LEADING_KEYWORDS) {
        return (StatementClass::Schema, VerdictReason::SchemaClause(kw));
    }
    (
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    )
}

/// Class and reason for a statement the classifier recognized as a read.
fn read_class(prefix: &ExplainPrefix<'_>, statement: &str) -> (StatementClass, VerdictReason) {
    if prefix.had_explain && !prefix.has_analyze {
        return (StatementClass::Read, VerdictReason::PlanOnlyExplain);
    }
    let head = prefix.unwrapped;
    let Some(leading) = word_at(head, 0, statement) else {
        return (
            StatementClass::Read,
            VerdictReason::KnownReadKeyword("READ"),
        );
    };
    if leading.eq_ignore_ascii_case("CALL") {
        let (name, _) = parse_statement_procedure(head, 1, statement);
        if !name.is_empty() {
            return (
                StatementClass::Read,
                VerdictReason::KnownReadProcedure(name),
            );
        }
        return (
            StatementClass::Read,
            VerdictReason::KnownReadKeyword("CALL"),
        );
    }
    let keyword = static_keyword(leading, READ_STATEMENT_KEYWORDS).unwrap_or("READ");
    (
        StatementClass::Read,
        VerdictReason::KnownReadKeyword(keyword),
    )
}

/// Derives the reported class and reason of a raw statement from the flags in
/// `info` and the statement's leading keyword under `syntax`.
pub(crate) fn report_class_and_reason(
    statement: &str,
    syntax: GovernanceSyntax,
    info: &StatementMutationInfo,
) -> (StatementClass, VerdictReason) {
    let lexed = lex_for_report(statement, syntax);
    if info.contains_destructive_mutation {
        let clause = info.destructive_clause.unwrap_or("destructive clause");
        return (
            StatementClass::Destructive,
            destructive_reason(clause, lexed.as_ref().ok(), statement),
        );
    }
    let lexed = match lexed {
        Ok(lexed) => lexed,
        Err((kind, offset)) => {
            return (
                StatementClass::Unknown,
                VerdictReason::LexicalError { kind, offset },
            );
        }
    };
    let prefix = unwrap_prefix(&lexed, statement, syntax);
    if info.contains_mutation {
        let (class, reason) = write_class(info, prefix.unwrapped, statement);
        if prefix.has_analyze {
            let clause = info.mutation_clause.unwrap_or("mutation");
            return (class, VerdictReason::ExplainAnalyzeMutation(clause));
        }
        return (class, reason);
    }
    if info.recognized {
        return read_class(&prefix, statement);
    }
    non_write_leading_class(prefix.unwrapped, statement)
}
