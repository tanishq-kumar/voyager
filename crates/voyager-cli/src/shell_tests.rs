use super::*;
use crate::OutputFormat;
use crate::output::{ColorChoice, OutputSettings};
use voyager_drivers::{AsyncConnection as _, ResultValue};

fn test_out() -> OutputWriter {
    OutputWriter::new(OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Never,
        true,
        false,
        true,
        Some(false),
    ))
}

#[test]
fn statement_terminator_ignores_strings_comments_and_dollar_quotes() {
    assert!(statement_terminated("RETURN 1;"));
    assert!(statement_terminated("RETURN 1;   "));
    assert!(statement_terminated("RETURN 1; // done"));
    assert!(statement_terminated("RETURN 1; /* done */"));
    assert!(!statement_terminated("RETURN ';'"));
    assert!(!statement_terminated("MATCH (n) WHERE n.name = 'x;"));
    assert!(!statement_terminated("RETURN 1 // ; not a terminator"));
    assert!(!statement_terminated("/* ; */ RETURN 1"));
    assert!(!statement_terminated("RETURN 1"));
    assert!(statement_terminated(
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype);"
    ));
}

#[test]
fn dollar_quote_scanner_matches_the_opening_tag_and_identifier_dollars() {
    assert!(statement_terminated("SELECT $$a$x$b$$ AS v;"));
    assert_eq!(
        strip_terminator("SELECT $$a$x$;$$ AS v;"),
        "SELECT $$a$x$;$$ AS v"
    );
    assert!(!statement_terminated("SELECT $tag$..$other$..$tag$"));
    assert!(statement_terminated("SELECT $tag$..$other$..$tag$;"));
    assert_eq!(statement_count("SELECT $$a$x$b$$ AS v"), 1);
    assert!(!statement_terminated("RETURN foo$tag$bar"));
    assert!(statement_terminated("RETURN foo$tag$bar;"));
    assert_eq!(statement_count("RETURN foo$tag$bar"), 1);
}

#[test]
fn scanner_handles_escape_strings_and_nested_block_comments() {
    assert!(statement_terminated(r"SELECT E'a\';';"));
    assert!(statement_terminated(
        "SELECT 1 /* outer /* inner */ still outer */;"
    ));
    assert!(!statement_terminated(
        "SELECT 1 /* outer /* inner */ still outer */"
    ));
}

#[test]
fn scanner_counts_top_level_statements_and_ignores_trailing_comments() {
    assert_eq!(statement_count("SELECT 1; SELECT 2"), 2);
    assert_eq!(statement_count("SELECT 1; -- trailing"), 1);
    assert_eq!(statement_count("SELECT 1; /* trailing */"), 1);
    assert_eq!(statement_count("-- only a comment\n;"), 0);
    assert_eq!(statement_count("SELECT 1;; SELECT 2;"), 2);
}

#[test]
fn strip_terminator_removes_only_the_submitting_semicolon() {
    assert_eq!(strip_terminator("RETURN 1;"), "RETURN 1");
    assert_eq!(strip_terminator("RETURN 1; // done"), "RETURN 1 // done");
    assert_eq!(strip_terminator("RETURN ';';"), "RETURN ';'");
    assert_eq!(
        strip_terminator("SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype);"),
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype)"
    );
}

#[test]
fn statement_buffer_accumulates_until_a_terminator() {
    let mut buffer = StatementBuffer::new();
    assert_eq!(buffer.push("MATCH (n)"), None);
    assert_eq!(
        buffer.push("RETURN n.name;"),
        Some("MATCH (n)\nRETURN n.name".into())
    );
    assert!(buffer.is_empty());
    assert_eq!(buffer.push(";"), None);
    assert!(buffer.is_empty());
    assert_eq!(buffer.push("RETURN 1;"), Some("RETURN 1".into()));
}

#[test]
fn every_meta_command_is_parsed() {
    assert_eq!(parse_command(":schema"), Some(ShellCommand::Schema));
    assert_eq!(parse_command(":labels"), Some(ShellCommand::Labels));
    assert_eq!(parse_command(":rels"), Some(ShellCommand::Rels));
    assert_eq!(parse_command(":indexes"), Some(ShellCommand::Indexes));
    assert_eq!(parse_command(":profile"), Some(ShellCommand::Profile));
    assert_eq!(
        parse_command(":format json"),
        Some(ShellCommand::Format(Some("json".into())))
    );
    assert_eq!(
        parse_command(":params {\"n\": 1}"),
        Some(ShellCommand::Params(Some("{\"n\": 1}".into())))
    );
    assert_eq!(parse_command(":begin"), Some(ShellCommand::Begin));
    assert_eq!(parse_command(":commit"), Some(ShellCommand::Commit));
    assert_eq!(parse_command(":rollback"), Some(ShellCommand::Rollback));
    assert_eq!(
        parse_command(":compile spec.json"),
        Some(ShellCommand::Compile("spec.json".into()))
    );
    assert_eq!(
        parse_command(":explain MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: false,
            query: "MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":explain --analyze MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: true,
            query: "MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":explain --analyzeXYZ MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: false,
            query: "--analyzeXYZ MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":schema extra"),
        Some(ShellCommand::Usage(
            ":schema does not take arguments; got `extra`".into()
        ))
    );
    assert_eq!(
        parse_command(":quit now"),
        Some(ShellCommand::Usage(
            ":quit does not take arguments; got `now`".into()
        ))
    );
    assert_eq!(
        parse_command(":timing on"),
        Some(ShellCommand::Timing(Some("on".into())))
    );
    assert_eq!(
        parse_command(":limit 0"),
        Some(ShellCommand::Limit(Some("0".into())))
    );
    assert_eq!(
        parse_command(":export out.csv"),
        Some(ShellCommand::Export("out.csv".into()))
    );
    assert_eq!(parse_command(":refresh"), Some(ShellCommand::Refresh));
    assert_eq!(parse_command(":help"), Some(ShellCommand::Help));
    assert_eq!(parse_command(":quit"), Some(ShellCommand::Quit));
    assert_eq!(
        parse_command(":nope"),
        Some(ShellCommand::Unknown(":nope".into()))
    );
    assert_eq!(parse_command("RETURN 1;"), None);
}

#[test]
fn history_filter_drops_credentials_but_keeps_queries() {
    assert!(should_record_history("MATCH (n:Person) RETURN n.name;"));
    assert!(should_record_history(":begin"));
    assert!(should_record_history(":params {\"n\": 1}"));
    assert!(should_record_history(
        "MATCH (n) WHERE n.bio CONTAINS 'password' RETURN n;"
    ));
    assert!(should_record_history(
        "RETURN 'https://example.com/path' AS url;"
    ));
    assert!(!should_record_history(
        ":connect bolt://neo4j:secret@host:7687"
    ));
    assert!(!should_record_history(
        "CREATE (n:User {password: 'x'}) RETURN n;"
    ));
    assert!(!should_record_history("CREATE (n:User {pwd: 'x'})"));
    assert!(!should_record_history(":params {\"api_key\": \"x\"}"));
    assert!(!should_record_history(":params {\"pwd\": \"hunter2\"}"));
    assert!(!should_record_history(":params {\"private\": true}"));
    assert!(!should_record_history(":params {\"key\": \"x\"}"));
    assert!(!should_record_history(":quit"));
    assert!(!should_record_history(":exit"));
    assert!(!should_record_history("  "));
}

#[test]
fn history_path_stays_under_the_data_directory() {
    let base = Path::new("/home/example/.local/share");
    assert_eq!(
        history_path(base, "default"),
        base.join("voyager").join("history-default.txt")
    );
    let parsed = ParsedUri::parse("bolt://neo4j:secret@example:7687").expect("uri");
    let key = history_key(None, &parsed, None);
    assert!(!key.contains("secret"));
    assert!(key.starts_with("default-"));
    let key = history_key(Some("my profile/one"), &parsed, None);
    assert!(key.starts_with("my_profile_one-"));
    let one = history_key(Some("local"), &parsed, Some(Path::new("/project/one")));
    let two = history_key(Some("local"), &parsed, Some(Path::new("/project/two")));
    assert_ne!(one, two);
    assert!(!one.contains("secret"));
}

#[cfg(unix)]
#[test]
fn history_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let base = std::env::temp_dir().join(format!("voyager-shell495-hist-{}", unique("h")));
    let path = history_path(&base, "test");
    let history = create_history(&path).expect("create history");
    let mode = fs::metadata(&path)
        .expect("history metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(history);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn completion_candidates_include_schema_and_meta_commands() {
    let data = CompletionData {
        labels: vec!["Person".into(), "Company".into()],
        relationship_types: vec!["WORKS_AT".into()],
        properties: vec!["name".into(), "age".into()],
        meta_commands: META_COMMANDS.iter().map(|item| (*item).into()).collect(),
    };
    assert_eq!(
        data.candidates("MATCH (n:Per", "MATCH (n:Per".len()),
        vec!["Person".to_string()]
    );
    assert_eq!(
        data.candidates("MATCH (n)-[:WOR", 16),
        vec!["WORKS_AT".to_string()]
    );
    assert_eq!(data.candidates("RETURN n.na", 11), vec!["name".to_string()]);
    assert_eq!(data.candidates(":refr", 5), vec![":refresh".to_string()]);
}

#[test]
fn completer_returns_a_suggestion_span_and_value() {
    let data = CompletionData {
        labels: vec!["Person".into()],
        relationship_types: Vec::new(),
        properties: vec!["name".into()],
        meta_commands: META_COMMANDS.iter().map(|item| (*item).into()).collect(),
    };
    let mut completer = ShellCompleter::new(Arc::new(RwLock::new(data)));
    let suggestions = completer.complete("MATCH (n:Per", "MATCH (n:Per".len());
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].value, "Person");
    assert_eq!(suggestions[0].span, Span::new(9, 12));
    let meta = completer.complete(":refr", 5);
    assert_eq!(meta[0].value, ":refresh");
    assert_eq!(meta[0].span, Span::new(0, 5));
}

#[test]
fn keyword_sets_depend_on_the_dialect() {
    let cypher = keywords_for("cypher", voyager_drivers::DatabaseProtocol::Bolt);
    assert!(cypher.iter().any(|word| word == "MATCH"));
    assert!(!cypher.iter().any(|word| word == "SELECT"));
    let sql = keywords_for("sql_pgq", voyager_drivers::DatabaseProtocol::Postgres);
    assert!(sql.iter().any(|word| word == "SELECT"));
    assert!(sql.iter().any(|word| word == "MATCH"));
}

#[test]
fn ansi_follows_the_resolved_color_settings() {
    let plain = test_out();
    assert!(!ansi_enabled(&plain));
    let colored = OutputWriter::new(OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Always,
        false,
        false,
        false,
        None,
    ));
    assert!(ansi_enabled(&colored));
}

#[test]
fn highlighter_preserves_the_input_text() {
    let highlighter = KeywordHighlighter::new(keywords_for(
        "cypher",
        voyager_drivers::DatabaseProtocol::Bolt,
    ));
    for line in [
        "MATCH (n:Person) WHERE n.name = 'Ada' RETURN n",
        "// comment with RETURN",
        "/* block */ RETURN 1",
    ] {
        let styled = highlighter.highlight(line, 0);
        let rendered = styled
            .buffer
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<String>();
        assert_eq!(rendered, line);
    }
}

#[test]
fn buffered_rows_use_the_shared_row_cap_and_warning() {
    let out = test_out();
    let columns = vec!["name".to_string()];
    let rows = vec![
        vec![ResultValue::Str("a".into())],
        vec![ResultValue::Str("b".into())],
        vec![ResultValue::Str("c".into())],
    ];
    let rendered = render_buffered_rows(&columns, &rows, QueryFormat::Table, Some(2), &out);
    assert!(rendered.text.contains('a'));
    assert!(rendered.text.contains('b'));
    assert!(!rendered.text.contains('c'));
    assert!(
        out.warning_values()
            .iter()
            .any(|warning| warning["code"] == "ROW_LIMIT_REACHED")
    );
}

#[test]
fn table_output_escapes_terminal_control_and_renders_cell_newlines() {
    let out = test_out();
    let headers = ["h\u{1b}]0;title\u{7}"];
    let rows = vec![
        vec!["\u{1b}]52;c;YQ==\u{7}".to_string()],
        vec!["\u{1b}[31mRED\u{1b}[0m".to_string()],
        vec!["\u{9b}31mC1\u{9b}0m".to_string()],
        vec!["line1\nline2".to_string()],
    ];
    let text = out.render_table_plain(&headers, &rows);
    assert!(!text.contains('\u{1b}'), "raw escape: {text:?}");
    assert!(!text.contains('\u{7}'), "raw bell: {text:?}");
    assert!(!text.contains('\u{9b}'), "raw C1 CSI: {text:?}");
    assert!(text.contains("\\u{1b}"), "{text:?}");
    assert!(text.contains("\\u{7}"), "{text:?}");
    assert!(text.contains("\\u{9b}"), "{text:?}");
    assert!(text.contains("line1\\nline2"), "{text:?}");
}

#[test]
fn table_width_uses_unicode_display_cells() {
    use unicode_width::UnicodeWidthStr as _;
    let mut settings = OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Never,
        true,
        false,
        true,
        Some(false),
    );
    settings.stdout_tty = true;
    let out = OutputWriter::new(settings);
    let text = out.render_table(
        &["cjk", "emoji", "combining"],
        &[vec!["日本語".into(), "😀🎉".into(), "e\u{301}".into()]],
    );
    let widths = text.lines().map(|line| line.width()).collect::<Vec<_>>();
    assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{text}");
}

#[test]
fn multiple_top_level_statements_use_the_execution_error() {
    assert_eq!(statement_count("SELECT 1; SELECT 2"), 2);
    let error = multiple_statement_error("SELECT 1; SELECT 2", 2);
    assert_eq!(error.error_code, voyager_ogm::ErrorCode::ExecutionError);
    assert!(error.format_text().contains("EXECUTION_ERROR"), "{error:?}");
    assert!(
        error.format_text().contains("multiple statements"),
        "{error:?}"
    );
}

#[test]
fn shell_governance_refuses_a_destructive_statement_on_a_protected_profile() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("bolt://localhost".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("bolt://localhost").expect("uri"),
        read_only: false,
    };
    for statement in [
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) SET n += {p: null}",
        "MATCH (n) SET n += {p: null + 0}",
        "MATCH (n) SET n += $map",
        "MATCH (n) SET n.p = null + 0",
        "MATCH (n) SET n.p = $val",
    ] {
        let error = enforce_raw_governance(&resolved, "shell", statement)
            .expect_err("protected shell must refuse destructive statements");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked,
            "{statement}: {error:?}"
        );
        assert!(
            error.format_text().starts_with("error: shell: "),
            "{statement}: {error:?}"
        );
        assert!(
            error
                .format_text()
                .contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement}: {error:?}"
        );
    }
    for statement in [
        "MATCH (n) SET n.p = 1 RETURN n",
        "MATCH (n) SET n += {p: 1} RETURN n",
    ] {
        enforce_raw_governance(&resolved, "shell", statement)
            .expect("non-destructive writes must stay allowed in the shell");
    }
}

#[test]
fn shell_governance_refuses_data_modifying_sql_ctes_on_a_protected_profile() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("age://localhost/voyager_graph".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("age://localhost/voyager_graph").expect("uri"),
        read_only: false,
    };
    for statement in [
        "WITH u AS (UPDATE zz_fix576_t SET email = NULL WHERE id = 1 RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (DELETE FROM zz_fix576_t RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET email = NULL RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (MERGE INTO zz_fix576_t USING zz_fix576_s ON zz_fix576_t.id = zz_fix576_s.id WHEN MATCHED THEN UPDATE SET email = NULL RETURNING *) SELECT 1",
    ] {
        let error = enforce_raw_governance(&resolved, "shell", statement)
            .expect_err("protected shell must refuse data-modifying CTEs");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked,
            "{statement}: {error:?}"
        );
    }
}

#[test]
fn shell_analyze_governance_uses_the_shell_command_label() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("bolt://localhost".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("bolt://localhost").expect("uri"),
        read_only: false,
    };
    let input = ResolvedInput {
        statement: "CREATE (n)".to_string(),
        params: std::collections::HashMap::new(),
        compiled: None,
    };
    let error = enforce_analyze_governance(&resolved, "shell", &input, true)
        .expect_err("protected shell must refuse raw --analyze");
    assert_eq!(
        error.error_code,
        voyager_ogm::ErrorCode::DestructiveOperationBlocked
    );
    assert!(
        error.format_text().starts_with("error: shell: "),
        "{error:?}"
    );
}

#[test]
fn warnings_can_be_scoped_to_one_result() {
    use crate::output::CodedWarning;
    let out = test_out();
    out.record_warning(CodedWarning::coded("OLD", "from an earlier result"));
    assert_eq!(out.warning_values().len(), 1);
    out.clear_warnings();
    assert!(out.warning_values().is_empty());
}

#[test]
fn format_names_round_trip() {
    for format in [
        QueryFormat::Table,
        QueryFormat::Json,
        QueryFormat::Jsonl,
        QueryFormat::Csv,
    ] {
        assert_eq!(format_from_name(format_name(format)), Some(format));
    }
}

// ---------------------------------------------------------------------------
// Live processor tests. Every test skips when its database port is unreachable.
// Objects are prefixed with `zz_shell495_` / `ZzShell495` and removed at the end.
// ---------------------------------------------------------------------------

fn live_host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn reachable(port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let host = live_host();
    let Ok(addresses) = (host.as_str(), port).to_socket_addrs() else {
        return false;
    };
    addresses.into_iter().any(|address| {
        TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500)).is_ok()
    })
}

fn unique(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("{tag}{}x{nanos}", std::process::id())
}

async fn live_session(uri: &str) -> ShellSession {
    let start = std::env::temp_dir().join(format!("voyager-shell495-{}", unique("cfg")));
    let _ = fs::create_dir_all(&start);
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(start.clone()),
        ignore_process_env: true,
        uri: Some(uri.to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("load isolated project config");
    let parsed = ParsedUri::parse(uri).expect("parse live URI");
    let resolved = ResolvedConnection {
        cfg,
        parsed,
        read_only: false,
    };
    let args = ShellArgs {
        connection: crate::exec_cmd::ConnectionArgs::default(),
        guardrails: crate::exec_cmd::GuardrailArgs::default(),
        format: Some(QueryFormat::Json),
        limit: Some(50),
        timeout: Some("30s".to_string()),
    };
    ShellSession::connect(resolved, &args, &test_out())
        .await
        .expect("connect live shell session")
}

/// Live shell tests share the process-wide Ctrl-C cancel handle, so run them
/// one at a time. Without this a cancellation test could abort another engine's
/// query, and parallel catalog work makes slow-query cancellation flaky.
async fn lock_live_shell() -> tokio::sync::SemaphorePermit<'static> {
    static LOCK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    LOCK.acquire().await.expect("live shell lock")
}

async fn submit(session: &mut ShellSession, line: &str) -> ShellReply {
    session.submit_line(line).await
}

fn assert_ok(reply: &ShellReply, what: &str) {
    assert!(
        reply.stderr.is_empty(),
        "{what} failed: {}\nstdout: {}",
        reply.stderr,
        reply.stdout
    );
}

#[tokio::test]
async fn live_shell_neo4j_query_explain_and_begin_rollback() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let label = unique("ZzShell495Neo");
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    assert!(
        created.stdout.contains("\"name\":\"a\""),
        "{}",
        created.stdout
    );
    let refresh = submit(&mut session, ":refresh").await;
    assert_ok(&refresh, ":refresh");
    assert!(
        session
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .labels
            .contains(&label),
        "schema autocomplete did not pick up {label}"
    );

    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let schema = submit(&mut session, ":schema").await;
    assert_ok(&schema, ":schema");
    assert!(schema.stdout.contains(&label), "{}", schema.stdout);
    let labels = submit(&mut session, ":labels").await;
    assert_ok(&labels, ":labels");
    assert!(labels.stdout.contains(&label), "{}", labels.stdout);
    let rels = submit(&mut session, ":rels").await;
    assert_ok(&rels, ":rels");
    let indexes = submit(&mut session, ":indexes").await;
    assert_ok(&indexes, ":indexes");
    let profile = submit(&mut session, ":profile").await;
    assert_ok(&profile, ":profile");
    assert!(profile.stdout.contains("profile:"), "{}", profile.stdout);
    let help = submit(&mut session, ":help").await;
    assert_ok(&help, ":help");
    assert!(help.stdout.contains(":begin"), "{}", help.stdout);

    let params = submit(&mut session, ":params {\"n\": 1}").await;
    assert_ok(&params, ":params");
    let param_query = submit(&mut session, "RETURN $n AS n;").await;
    assert_ok(&param_query, "parameter query");
    assert!(
        param_query.stdout.contains("\"n\":1"),
        "{}",
        param_query.stdout
    );
    let params_clear = submit(&mut session, ":params clear").await;
    assert_ok(&params_clear, ":params clear");

    let timing = submit(&mut session, ":timing on").await;
    assert_ok(&timing, ":timing on");
    let timed = submit(&mut session, "RETURN 1 AS n;").await;
    assert!(timed.stdout.contains("\"n\":1"), "{}", timed.stdout);
    assert!(timed.stderr.contains("time:"), "{}", timed.stderr);
    let timing_off = submit(&mut session, ":timing off").await;
    assert_ok(&timing_off, ":timing off");

    let limit = submit(&mut session, ":limit 1").await;
    assert_ok(&limit, ":limit 1");
    let limited = submit(&mut session, "UNWIND range(1, 3) AS x RETURN x;").await;
    assert_ok(&limited, "limited query");
    assert!(
        limited.stdout.contains("\"truncated\":true"),
        "{}",
        limited.stdout
    );
    let unlimited = submit(&mut session, ":limit 0").await;
    assert_ok(&unlimited, ":limit 0");

    let spec = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../spec/vectors/valid/basic-match-return.json");
    let compile = submit(&mut session, &format!(":compile {}", spec.display())).await;
    assert_ok(&compile, ":compile");
    assert!(compile.stdout.contains("MATCH"), "{}", compile.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    assert!(begin.stdout.contains("open"), "{}", begin.stdout);
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'rolled'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");
    assert!(
        rollback.stdout.contains("rolled back"),
        "{}",
        rollback.stdout
    );
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after rollback");
    assert!(count.stdout.contains("\"c\":1"), "{}", count.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin again");
    let committed = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'committed'}});"),
    )
    .await;
    assert_ok(&committed, "transaction create for commit");
    let commit = submit(&mut session, ":commit").await;
    assert_ok(&commit, ":commit");
    assert!(commit.stdout.contains("committed"), "{}", commit.stdout);
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after commit");
    assert!(count.stdout.contains("\"c\":2"), "{}", count.stdout);

    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty(), "explain printed no plan");

    let table = submit(&mut session, ":format table").await;
    assert_ok(&table, ":format table");
    let table_query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name ORDER BY name;"),
    )
    .await;
    assert_ok(&table_query, "table query");
    assert!(table_query.stdout.contains('a'), "{}", table_query.stdout);
    let export_path = std::env::temp_dir().join(unique("shell495-export"));
    let export = submit(&mut session, &format!(":export {}", export_path.display())).await;
    assert_ok(&export, ":export");
    let exported = fs::read_to_string(&export_path).expect("read exported result");
    assert!(exported.contains('a'), "{exported}");
    assert!(!exported.contains('\u{1b}'), "export must be plain text");
    let _ = fs::remove_file(&export_path);
    let json = submit(&mut session, ":format json").await;
    assert_ok(&json, ":format json");

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin before quit");
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'quit-rollback'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create before quit");
    let quit = submit(&mut session, ":quit").await;
    assert!(quit.quit, "{quit:?}");
    assert!(quit.stderr.contains("rolling back"), "{quit:?}");
    session.shutdown().await;
    let mut verify = live_session(&uri).await;
    let count = submit(
        &mut verify,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after quit rollback");
    assert!(count.stdout.contains("\"c\":0"), "{}", count.stdout);
    let cleanup = submit(&mut verify, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup after quit");
    verify.shutdown().await;
}

#[tokio::test]
async fn live_shell_meta_command_errors_use_the_shared_renderer() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;

    let cases = [
        ("format xml", "format must be table, json, jsonl or csv"),
        (
            "limit nope",
            "limit expects a non-negative integer, not `nope`",
        ),
        (
            "bogus",
            "unknown meta-command `:bogus`; type :help for the list",
        ),
        ("timing maybe", "timing expects on or off, not `maybe`"),
        ("commit", "no open transaction"),
        ("rollback", "no open transaction"),
        ("export", "export expects a file path"),
        ("explain", "explain expects a query or a previous statement"),
    ];
    for (line, message) in cases {
        let reply = submit(&mut session, &format!(":{line}")).await;
        assert!(reply.stdout.is_empty(), "{line}: {reply:?}");
        assert_eq!(
            reply.stderr,
            format!("error: shell: {message} (INVALID_INPUT)"),
            "{line}: {reply:?}"
        );
    }

    let params = submit(&mut session, ":params nope").await;
    assert!(params.stdout.is_empty(), "{params:?}");
    assert!(
        params
            .stderr
            .starts_with("error: shell: params expects a JSON object: "),
        "{params:?}"
    );
    assert!(params.stderr.ends_with(" (INVALID_INPUT)"), "{params:?}");

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let again = submit(&mut session, ":begin").await;
    assert_eq!(
        again.stderr, "error: shell: a transaction is already open (INVALID_INPUT)",
        "{again:?}"
    );
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_memgraph_query_explain_and_begin_rollback() {
    if !reachable(7688) {
        eprintln!("[SKIP] Memgraph is not reachable on {}:7688", live_host());
        return;
    }
    let label = unique("ZzShell495Mem");
    let uri = format!("bolt://{}:7688", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'rolled'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after rollback");
    assert!(count.stdout.contains("\"c\":1"), "{}", count.stdout);

    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_falkordb_query_explain_and_transaction_error() {
    if !reachable(6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {}:6379", live_host());
        return;
    }
    let graph = unique("zz_shell495_falk");
    let label = unique("ZzShell495Falk");
    let uri = format!("falkordb://{}:6379?graph={graph}", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert!(
        !begin.stderr.is_empty() && begin.stdout.is_empty(),
        "FalkorDB :begin must report a coded error, got {begin:?}"
    );
    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
    if let Ok(parsed) = ParsedUri::parse(&uri)
        && let Ok(mut connection) = voyager_drivers::RedisConnection::connect(&parsed).await
    {
        let _ = connection.execute_raw(&["GRAPH.DELETE", &graph]).await;
        let _ = connection.close().await;
    }
}

#[tokio::test]
async fn live_shell_age_query_explain_and_begin_rollback() {
    if !reachable(5455) {
        eprintln!("[SKIP] Apache AGE is not reachable on {}:5455", live_host());
        return;
    }
    let graph = unique("zz_shell495_age");
    let label = unique("ZzShell495Age");
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let setup = submit(&mut session, &format!("SELECT create_graph('{graph}');")).await;
    assert_ok(&setup, "create graph");
    let create = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ CREATE (n:{label} {{name: 'a'}}) RETURN n $$) AS (n agtype);"
        ),
    )
    .await;
    assert_ok(&create, "create vertex");
    let query = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n.name $$) AS (name agtype);"
        ),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("a"), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inside = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n.name $$) AS (name agtype);"
        ),
    )
    .await;
    assert_ok(&inside, "query in transaction");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    let explain = submit(
        &mut session,
        &format!(
            ":explain SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n $$) AS (n agtype)"
        ),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(
        &mut session,
        &format!("SELECT drop_graph('{graph}', true);"),
    )
    .await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_pg19_query_explain_and_begin_rollback() {
    if !reachable(5456) {
        eprintln!(
            "[SKIP] PostgreSQL 19 is not reachable on {}:5456",
            live_host()
        );
        return;
    }
    let graph = unique("zz_shell495_pg");
    let table = unique("zz_shell495_pg_t");
    let label = unique("ZzShell495Pg");
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph?graph={graph}",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    for statement in [
        format!("DROP PROPERTY GRAPH IF EXISTS {graph};"),
        format!("DROP TABLE IF EXISTS {table};"),
        format!("CREATE TABLE {table} (id int primary key, name text);"),
        format!("INSERT INTO {table} VALUES (1, 'a');"),
        format!(
            "CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL \"{label}\" PROPERTIES (id, name));"
        ),
    ] {
        let reply = submit(&mut session, &statement).await;
        assert_ok(&reply, &statement);
    }
    let query = submit(
        &mut session,
        &format!("SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name));"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains('a'), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inside = submit(
        &mut session,
        &format!("SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name));"),
    )
    .await;
    assert_ok(&inside, "query in transaction");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    let explain = submit(
        &mut session,
        &format!(
            ":explain SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name))"
        ),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    for statement in [
        format!("DROP PROPERTY GRAPH IF EXISTS {graph};"),
        format!("DROP TABLE IF EXISTS {table};"),
    ] {
        let reply = submit(&mut session, &statement).await;
        assert_ok(&reply, &statement);
    }
    session.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_shell_ctrl_c_cancels_a_slow_neo4j_query() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let cancellable = std::thread::spawn(|| {
        // The guard is installed just before the query is sent; poll until the
        // processor owns it so a loaded CI host cannot race the first attempt.
        for _ in 0..600 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if crate::exec_cmd::request_active_cancel() {
                return true;
            }
        }
        false
    });
    let reply = submit(
        &mut session,
        "UNWIND range(1, 1000000000) AS x WITH x WHERE x % 10000 = 0 RETURN x;",
    )
    .await;
    let signalled = cancellable.join().expect("cancel thread");
    assert!(signalled, "no active query handle was installed");
    assert!(
        reply.stderr.to_ascii_uppercase().contains("CANCELLED"),
        "slow query was not cancelled: {:?}",
        reply
    );
    session.shutdown().await;
}
