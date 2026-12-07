//! Regression tests for the canonical text failure line and JSON error message shape.
//!
//! Every triggerable failure is checked for a doubled command prefix
//! (`error: exec: exec: ...`) and a doubled diagnostic suffix (`(CODE) (CODE)`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

/// `(args, extra environment, exit code, diagnostic code, supports -f json)`.
type FailureCase<'a> = (Vec<&'a str>, Vec<(&'a str, &'a str)>, i32, &'a str, bool);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "voyager-error-format-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn run_in(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(envs.iter().copied())
        .output()
        .expect("run voyager binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn has_adjacent_same_code(text: &str) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    tokens.windows(2).any(|pair| {
        let token = pair[0];
        pair[1] == token
            && token.starts_with('(')
            && token.ends_with(')')
            && token[1..token.len() - 1]
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
    })
}

fn assert_text_failure(stderr: &str, expected_code: &str) {
    assert!(!stderr.is_empty(), "expected a text failure line");
    let first = stderr.lines().next().expect("first stderr line");
    let rest = first
        .strip_prefix("error: ")
        .unwrap_or_else(|| panic!("missing 'error: ' prefix: {stderr}"));
    if let Some((label, tail)) = rest.split_once(": ") {
        assert!(
            !tail.starts_with(&format!("{label}: ")),
            "doubled command prefix in {stderr}"
        );
    }
    let code_marker = format!("({expected_code})");
    assert!(
        first.trim_end().ends_with(&code_marker),
        "missing {code_marker} suffix on the first line: {stderr}"
    );
    assert!(
        !has_adjacent_same_code(stderr),
        "doubled diagnostic code in {stderr}"
    );
}

fn assert_json_failure(stderr: &str, expected_code: &str) {
    let payload: Value = serde_json::from_str(stderr).expect("stderr is one JSON object");
    assert_eq!(payload["code"], expected_code, "{payload}");
    assert_eq!(payload["severity"], "error", "{payload}");
    let message = payload["message"].as_str().expect("message string");
    assert!(
        !message.ends_with(&format!(" ({expected_code})")),
        "JSON message embeds its diagnostic code: {message}"
    );
    for command in [
        "doctor",
        "introspect",
        "exec",
        "explain",
        "shell",
        "compile",
        "validate",
        "fmt",
        "completions",
        "errors",
        "migrate",
        "init",
        "config",
        "trust",
    ] {
        assert!(
            !message.starts_with(&format!("{command}: ")),
            "JSON message starts with a command prefix: {message}"
        );
    }
    assert!(!has_adjacent_same_code(message), "{message}");
}

fn prepare_fixtures(dir: &Path) {
    let vector: Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root().join("spec/vectors/valid/basic-match-return.json"))
            .expect("read valid vector"),
    )
    .expect("valid vector JSON");
    let compact = serde_json::to_string(&vector["spec"]).expect("serialize spec");
    std::fs::write(dir.join("compact-subset.json"), compact).expect("write compact spec");
    std::fs::write(
        dir.join("no-expected.json"),
        r#"{"spec": {"spec_version": 1}}"#,
    )
    .expect("write no-expected envelope");
}

#[test]
fn triggerable_failures_have_one_command_prefix_and_one_code() {
    let dir = scratch_dir("matrix");
    prepare_fixtures(&dir);
    let valid_spec = repo_root().join("spec/vectors/valid/basic-match-return.json");
    let valid_spec = valid_spec.to_str().expect("valid spec path");
    let invalid_spec = repo_root().join("spec/vectors/invalid/unknown-root-key.json");
    let invalid_spec = invalid_spec.to_str().expect("invalid spec path");

    let cases: Vec<FailureCase<'_>> = vec![
        (
            vec!["compile", "-d", "bogus"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["compile", "definitely_missing_spec.json"],
            vec![],
            4,
            "INVALID_PATH",
            true,
        ),
        (
            vec!["compile", "--bogus"],
            vec![],
            2,
            "INVALID_INPUT",
            false,
        ),
        (
            vec!["validate", invalid_spec],
            vec![],
            1,
            "INVALID_SPEC",
            true,
        ),
        (
            vec!["validate", "--check-expected", "no-expected.json"],
            vec![],
            1,
            "INVALID_SPEC",
            true,
        ),
        (
            vec!["fmt", "--check", "compact-subset.json"],
            vec![],
            1,
            "FMT_CHECK_FAILED",
            true,
        ),
        (
            vec!["errors", "NO_SUCH_CODE_XYZ"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["exec", "--uri", "bolt://127.0.0.1:1", "  "],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec![
                "exec",
                "--uri",
                "bolt://127.0.0.1:1",
                "--params",
                "[]",
                "RETURN 1",
            ],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["exec", "--uri", "bolt://127.0.0.1:1"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["exec", "--uri", "bolt://127.0.0.1:1", "--spec", valid_spec],
            vec![("VOYAGER_DIALECT", "bogus")],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec![
                "explain",
                "--uri",
                "bolt://127.0.0.1:1",
                "--spec",
                valid_spec,
            ],
            vec![("VOYAGER_DIALECT", "bogus")],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["doctor", "--uri", "not-a-uri"],
            vec![],
            2,
            "INVALID_URI",
            true,
        ),
        (
            vec!["doctor", "--uri", "duckdb://memory"],
            vec![],
            5,
            "UNSUPPORTED_FEATURE",
            true,
        ),
        (
            vec!["introspect", "--uri", "duckdb://memory"],
            vec![],
            5,
            "UNSUPPORTED_FEATURE",
            true,
        ),
        (
            vec!["exec", "--uri", "duckdb://memory", "RETURN 1"],
            vec![],
            5,
            "UNSUPPORTED_FEATURE",
            true,
        ),
        (vec!["migrate", "plan"], vec![], 2, "INVALID_INPUT", true),
        (
            vec![
                "migrate",
                "plan",
                "--uri",
                "bolt://127.0.0.1:1",
                "--dialect",
                "cypher",
            ],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec![
                "migrate",
                "plan",
                "--dialect",
                "cypher",
                "--direction",
                "sideways",
            ],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["migrate", "unlock", "--uri", "bolt://127.0.0.1:1"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["migrate", "drift", "--uri", "bolt://127.0.0.1:1"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["migrate", "lint", "--dialect", "bogus"],
            vec![],
            2,
            "INVALID_INPUT",
            true,
        ),
        (
            vec!["config", "show", "--profile", "nope"],
            vec![],
            2,
            "CONFIG_ERROR",
            true,
        ),
        (vec!["trust"], vec![], 2, "CONFIG_ERROR", true),
        (vec!["completions"], vec![], 2, "INVALID_INPUT", false),
        (
            vec!["completions", "nope"],
            vec![],
            2,
            "INVALID_INPUT",
            false,
        ),
        (vec!["--bogus"], vec![], 2, "INVALID_INPUT", false),
        (
            vec!["migrate", "status", "--bogus"],
            vec![],
            2,
            "INVALID_INPUT",
            false,
        ),
    ];

    for (args, envs, expected_exit, expected_code, supports_json) in cases {
        let text = run_in(&dir, &args, &envs);
        assert_eq!(
            text.status.code(),
            Some(expected_exit),
            "text {args:?}: {}",
            stderr(&text)
        );
        assert!(
            stdout(&text).is_empty(),
            "text {args:?} wrote stdout: {}",
            stdout(&text)
        );
        assert_text_failure(&stderr(&text), expected_code);

        if supports_json {
            let mut json_args = args.clone();
            json_args.extend(["-f", "json"]);
            let json = run_in(&dir, &json_args, &envs);
            assert_eq!(
                json.status.code(),
                Some(expected_exit),
                "json {json_args:?}: {}",
                stderr(&json)
            );
            assert!(
                stdout(&json).is_empty(),
                "json {json_args:?} wrote stdout: {}",
                stdout(&json)
            );
            assert_json_failure(&stderr(&json), expected_code);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn broken_env_file_honours_project_json_format() {
    let dir = scratch_dir("env-file-json");
    std::fs::write(dir.join("voyager.toml"), "[ui]\nformat = \"json\"\n")
        .expect("write project config");
    let missing = dir.join("missing.env");
    let missing = missing.to_str().expect("missing env path");

    let output = run_in(&dir, &["compile", "--env-file", missing], &[]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_json_failure(&stderr(&output), "INVALID_PATH");

    let malformed = dir.join("malformed.env");
    std::fs::write(&malformed, "NOT A VALID LINE\n").expect("write malformed env file");
    let malformed = malformed.to_str().expect("malformed env path");
    let output = run_in(&dir, &["compile", "--env-file", malformed], &[]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_json_failure(&stderr(&output), "CONFIG_ERROR");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_rejects_an_unknown_dialect_before_writing() {
    let dir = scratch_dir("init-dialect");
    let output = run_in(
        &dir,
        &["init", "--dialect", "bogus", "--non-interactive", "--force"],
        &[],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_text_failure(&stderr(&output), "INVALID_INPUT");
    assert!(
        stderr(&output).starts_with("error: init: "),
        "{}",
        stderr(&output)
    );
    assert!(!dir.join("voyager.toml").exists(), "config was written");

    let json = run_in(
        &dir,
        &[
            "init",
            "--dialect",
            "bogus",
            "--non-interactive",
            "--force",
            "-f",
            "json",
        ],
        &[],
    );
    assert_eq!(json.status.code(), Some(2), "{}", stderr(&json));
    assert_json_failure(&stderr(&json), "INVALID_INPUT");
    assert!(!dir.join("voyager.toml").exists(), "config was written");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bare_voyager_prints_clap_help_and_other_clap_errors_keep_the_code_on_the_first_line() {
    let dir = scratch_dir("clap");

    let bare = run_in(&dir, &[], &[]);
    assert_eq!(bare.status.code(), Some(2), "{}", stderr(&bare));
    assert!(stdout(&bare).is_empty(), "{}", stdout(&bare));
    let bare_err = stderr(&bare);
    assert!(!bare_err.starts_with("error:"), "{bare_err}");
    assert!(!bare_err.contains("(INVALID_INPUT)"), "{bare_err}");
    assert!(
        // `voyager.exe` on Windows.
        bare_err.contains("Usage: voyager") && bare_err.contains("[OPTIONS] <COMMAND>"),
        "{bare_err}"
    );

    let bad = run_in(&dir, &["compile", "--bogus"], &[]);
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
    let bad_err = stderr(&bad);
    let mut lines = bad_err.lines();
    let first = lines.next().expect("first line");
    assert!(
        first.starts_with("error: compile: unexpected argument '--bogus' found"),
        "{bad_err}"
    );
    assert!(first.ends_with("(INVALID_INPUT)"), "{bad_err}");
    let rest = lines.collect::<Vec<_>>().join("\n");
    assert!(
        rest.contains("Usage: voyager") && rest.contains(" compile"),
        "{bad_err}"
    );
    assert!(!rest.ends_with("(INVALID_INPUT)"), "{bad_err}");

    let json = run_in(&dir, &["compile", "--bogus", "-f", "json"], &[]);
    assert_eq!(json.status.code(), Some(2), "{}", stderr(&json));
    let payload: Value = serde_json::from_str(&stderr(&json)).expect("one JSON object");
    assert_eq!(payload["code"], "INVALID_INPUT");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|message| message.contains("unexpected argument '--bogus' found")),
        "{payload}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pre_dispatch_failures_use_leaf_command_labels() {
    let dir = scratch_dir("labels");
    let missing = dir.join("missing.env");
    let missing = missing.to_str().expect("missing env path");

    for (args, label) in [
        (
            vec!["migrate", "lint", "--env-file", missing],
            "migrate lint",
        ),
        (vec!["config", "show", "--env-file", missing], "config show"),
    ] {
        let output = run_in(&dir, &args, &[]);
        assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
        assert!(
            stderr(&output).starts_with(&format!("error: {label}: ")),
            "{}",
            stderr(&output)
        );
    }

    for (args, label) in [
        (vec!["config", "show", "--bogus"], "config show"),
        (
            vec!["migrate", "progress", "clear", "--dir", "migrations"],
            "migrate progress clear",
        ),
        (
            vec!["migrate", "lint", "--dir", "migrations", "--bogus"],
            "migrate lint",
        ),
    ] {
        let output = run_in(&dir, &args, &[]);
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(
            stderr(&output).starts_with(&format!("error: {label}: ")),
            "{}",
            stderr(&output)
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrate_unknown_dialect_reports_an_unknown_dialect() {
    let dir = scratch_dir("migrate-dialect");
    for subcommand in ["plan", "lint"] {
        let output = run_in(&dir, &["migrate", subcommand, "--dialect", "bogus"], &[]);
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        let text = stderr(&output);
        assert!(text.contains("unknown dialect 'bogus'"), "{text}");
        assert!(!text.contains("does not support schema"), "{text}");
        assert_text_failure(&text, "INVALID_INPUT");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_env_file_is_an_invalid_path_for_every_command() {
    let dir = scratch_dir("env-file");
    let missing = dir.join("missing.env");
    let missing = missing.to_str().expect("missing env path");

    let cases: Vec<Vec<&str>> = vec![
        vec!["doctor"],
        vec!["introspect"],
        vec!["exec", "RETURN 1"],
        vec!["explain", "RETURN 1"],
        vec!["shell"],
        vec!["compile"],
        vec!["validate"],
        vec!["fmt"],
        vec!["errors"],
        vec!["completions", "bash"],
        vec!["migrate", "lint"],
        vec!["init"],
        vec!["config", "show"],
        vec!["trust"],
    ];

    for mut args in cases {
        args.extend(["--env-file", missing]);
        let output = run_in(&dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(4),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).is_empty(),
            "{args:?} wrote stdout: {}",
            stdout(&output)
        );
        let text = stderr(&output);
        assert_text_failure(&text, "INVALID_PATH");
        assert!(text.contains("missing.env"), "{text}");
    }

    let json = run_in(&dir, &["compile", "--env-file", missing, "-f", "json"], &[]);
    assert_eq!(json.status.code(), Some(4), "{}", stderr(&json));
    assert_json_failure(&stderr(&json), "INVALID_PATH");
    assert!(stdout(&json).is_empty(), "{}", stdout(&json));

    let malformed = dir.join("malformed.env");
    std::fs::write(&malformed, "NOT A VALID LINE\n").expect("write malformed env file");
    let malformed = malformed.to_str().expect("malformed env path");
    let bad = run_in(
        &dir,
        &["compile", "--env-file", malformed, "-f", "json"],
        &[],
    );
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
    assert_json_failure(&stderr(&bad), "CONFIG_ERROR");
    assert!(stdout(&bad).is_empty(), "{}", stdout(&bad));

    let _ = std::fs::remove_dir_all(&dir);
}
