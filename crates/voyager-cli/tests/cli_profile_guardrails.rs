//! Offline and live CLI tests for profile guardrails, credential routing, output targets,
//! and URI redaction.

use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn is_reachable(port: u16) -> bool {
    let Ok(addresses) = (host().as_str(), port).to_socket_addrs() else {
        return false;
    };
    addresses
        .into_iter()
        .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok())
}

fn unique_suffix() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}_{nanos}_{seq}", std::process::id())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("voyager-profile-guardrails-{}", unique_suffix()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command
        .current_dir(dir)
        .args(args)
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run voyager")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_config(dir: &Path, body: &str) {
    fs::write(dir.join("voyager.toml"), body).expect("write voyager.toml");
}

#[test]
fn exec_refuses_directory_output_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    let target = dir.join("existing-output");
    fs::create_dir(&target).expect("create output directory");
    let output = run(
        dir,
        &[
            "exec",
            "--uri",
            "bolt://127.0.0.1:1",
            "RETURN 1",
            "--output",
            target.to_str().expect("utf-8 path"),
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("not a regular file"),
        "expected an output-target error before connecting: {message}"
    );
    assert!(
        !message.contains("CONNECTION_FAILED"),
        "the output target must be checked before connecting: {message}"
    );
}

#[test]
fn exec_output_with_missing_parent_fails_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    let target = dir.join("missing").join("out.json");
    let output = run(
        dir,
        &[
            "exec",
            "--uri",
            "bolt://127.0.0.1:1",
            "RETURN 1",
            "--output",
            target.to_str().expect("utf-8 path"),
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("not a usable output directory"),
        "expected a parent-directory error before connecting: {message}"
    );
    assert!(
        !message.contains("CONNECTION_FAILED"),
        "the output target must be checked before connecting: {message}"
    );
}

#[test]
fn protected_profile_refuses_raw_destructive_exec_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n",
    );
    let output = run(
        dir,
        &[
            "exec",
            "--profile",
            "prot",
            "MATCH (n:ZzFix540Offline) DETACH DELETE n RETURN count(*) AS c",
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
        "raw destructive exec must be blocked on a protected profile: {message}"
    );
    assert!(
        !message.contains("CONNECTION_FAILED"),
        "the guardrail must run before connecting: {message}"
    );
}

#[test]
fn protected_profile_refuses_clause_after_identifier_named_call() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    // `call` used as an alias must not consume the clause that follows it.
    for statement in [
        "MATCH (n:ZzClsOffline) WITH n AS call SET call.p = null RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call SET call = {id: 1} RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call SET call += {p: null} RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call SET `call`.p = null RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call SET `call` = {id: 1} RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call DELETE call",
        "MATCH (n:ZzClsOffline) WITH n AS Call DETACH DELETE `call`",
        "MATCH (n:ZzClsOffline) WITH n AS CALL REMOVE call.p",
        "MATCH (n:ZzClsOffline) WITH n AS call CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
    ] {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement} must be blocked on a protected profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }

    // The clause after the alias is mutating even when the `SET` target is spelled
    // `call`, so a read-only profile refuses it before connecting.
    for statement in [
        "MATCH (n:ZzClsOffline) WITH n AS call SET call.p = null RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call SET call = {id: 1} RETURN call",
        "MATCH (n:ZzClsOffline) WITH n AS call DELETE call",
    ] {
        let output = run(dir, &["exec", "--profile", "ro", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("READ_ONLY_VIOLATION"),
            "{statement} must be refused on a read-only profile: {message}"
        );
    }

    // A read that only uses `call` as a name is still allowed.
    for statement in [
        "MATCH (n:ZzClsOffline) RETURN n.call AS call",
        "MATCH (n:ZzClsOffline) WITH n AS call RETURN n.call AS x",
    ] {
        for profile in ["prot", "ro"] {
            let output = run(dir, &["exec", "--profile", profile, statement], &[]);
            let message = stderr(&output);
            assert!(
                message.contains("CONNECTION_FAILED"),
                "{statement} on {profile} must reach the connection step: {message}"
            );
        }
    }

    // A real read-only procedure call is still allowed on both profiles.
    for (profile, statement) in [("prot", "CALL db.labels()"), ("ro", "CALL db.labels()")] {
        let output = run(dir, &["exec", "--profile", profile, statement], &[]);
        let message = stderr(&output);
        assert!(
            message.contains("CONNECTION_FAILED"),
            "{statement} on {profile} must reach the connection step: {message}"
        );
    }
}

#[test]
fn protected_profile_refuses_dollar_suffixed_identifiers_named_like_clause_keywords() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    for statement in [
        "MATCH (call$:ZzLedLm1) SET call$ = {id: 1}",
        "MATCH (call$foo:ZzLedLm1) SET call$foo = {id: 1}",
        "MATCH (n:ZzLedLm1) SET call$.p = null",
        "MATCH (n:ZzLedLm1) SET call$ += {p: null}",
        "MATCH (n:ZzLedLm1) SET match$ = {id: 1}",
        "MATCH (n:ZzLedLm1) SET merge$ = {id: 1}",
        "MATCH (n:ZzLedLm1) SET delete$x = 1",
        "MATCH (n:ZzLedLm1) SET x$delete = 1",
        "CALL apoc.periodic.commit''('x')",
        "CALL apoc.periodic.commit.$('x')",
    ] {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement} must be blocked on a protected profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }

    for statement in [
        "MATCH (call$:ZzLedLm1) SET call$ = {id: 1}",
        "MATCH (n:ZzLedLm1) SET call$.p = null",
    ] {
        let output = run(dir, &["exec", "--profile", "ro", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("READ_ONLY_VIOLATION"),
            "{statement} must be refused on a read-only profile: {message}"
        );
    }

    // Legitimate `$` parameters stay reads and reach the connection step.
    for statement in ["MATCH (n:ZzLedLm1) WHERE n.x = $p RETURN n", "RETURN $p"] {
        for profile in ["prot", "ro"] {
            let output = run(dir, &["exec", "--profile", profile, statement], &[]);
            let message = stderr(&output);
            assert!(
                message.contains("CONNECTION_FAILED"),
                "{statement} on {profile} must reach the connection step: {message}"
            );
        }
    }
}

#[test]
fn protected_profile_refuses_set_merge_and_cte_erasure_for_exec_and_explain() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.pgprot]\nuri = \"age://127.0.0.1:1/voyager_graph\"\nusername = \"postgres\"\nprotected = true\n",
    );
    let cypher = [
        "MATCH (n:ZzFix576Offline) SET n += {p: null} RETURN n",
        "MATCH (n:ZzFix576Offline) SET n += {p: null + 0} RETURN n",
        "MATCH (n:ZzFix576Offline) SET n += $map RETURN n",
        "MATCH (n:ZzFix576Offline) SET n.p = null + 0 RETURN n",
        "MATCH (n:ZzFix576Offline) SET n.p = $val RETURN n",
    ];
    for statement in cypher {
        for args in [
            vec!["exec", "--profile", "prot", statement],
            vec!["explain", "--profile", "prot", "--analyze", statement],
        ] {
            let output = run(dir, &args, &[]);
            assert!(!output.status.success(), "{statement}: {}", stdout(&output));
            let message = stderr(&output);
            assert!(
                message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                "{statement} must be blocked: {message}"
            );
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "the guardrail must run before connecting: {statement}: {message}"
            );
        }
    }

    let sql = [
        "WITH u AS (UPDATE zz_fix576_t SET email = NULL WHERE id = 1 RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (DELETE FROM zz_fix576_t RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET email = NULL RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (MERGE INTO zz_fix576_t USING zz_fix576_s ON zz_fix576_t.id = zz_fix576_s.id WHEN MATCHED THEN UPDATE SET email = NULL RETURNING *) SELECT 1",
    ];
    for statement in sql {
        for args in [
            vec!["exec", "--profile", "pgprot", statement],
            vec!["explain", "--profile", "pgprot", "--analyze", statement],
        ] {
            let output = run(dir, &args, &[]);
            assert!(!output.status.success(), "{statement}: {}", stdout(&output));
            let message = stderr(&output);
            assert!(
                message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                "{statement} must be blocked: {message}"
            );
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "the guardrail must run before connecting: {statement}: {message}"
            );
        }
    }
}

#[test]
fn protected_profile_refuses_escaped_clause_keywords_for_exec_and_explain() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let statements = [
        r"MATCH (n:ZzUescOffline) \u0044ELETE n",
        r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
        r"MATCH (n:ZzUescOffline) \u0053ET n.p = null",
    ];
    for statement in statements {
        // A protected plain `explain` and `explain --analyze` refuse every raw
        // statement before classifying it, so only `exec` discriminates here.
        let args = vec!["exec", "--profile", "prot", statement];
        let output = run(dir, &args, &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement} must be blocked on a protected profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
        for args in [
            vec!["exec", "--profile", "ro", statement],
            vec!["explain", "--profile", "ro", "--analyze", statement],
        ] {
            let output = run(dir, &args, &[]);
            assert!(!output.status.success(), "{statement}: {}", stdout(&output));
            let message = stderr(&output);
            assert!(
                message.contains("READ_ONLY_VIOLATION"),
                "{statement} must be refused on a read-only profile: {message}"
            );
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "the guardrail must run before connecting: {statement}: {message}"
            );
        }
    }
}

#[test]
fn protected_profile_refuses_decoded_readings_with_odd_characters() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let statements = [
        r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u200bb \u0044ELETE n",
        r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u034fb \u0044ELETE n",
        "MATCH (n:ZzUescOffline) // $q$ note $q$\n\\u0044ELETE n",
        "MATCH (n:ZzUescOffline) WHERE n.`$q$ $q$` = 1 \\u0044ELETE n",
    ];
    for statement in statements {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement} must be blocked on a protected profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
        let output = run(dir, &["exec", "--profile", "ro", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("READ_ONLY_VIOLATION"),
            "{statement} must be refused on a read-only profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }
}

#[test]
fn protected_profile_refuses_comment_boundary_escapes() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let statements = [
        r"MATCH (n:ZzUescOffline) /* x \u002a\u002f DELETE n",
        r"MATCH (n:ZzUescOffline) /* x \u002a\u002f \u0044ELETE n",
        "MATCH (n:ZzUescOffline) /* /* */ DETACH DELETE n",
        "MATCH (n:ZzUescOffline) // note \\u000aDELETE n",
        "MATCH (n:ZzUescOffline) // note \\u000dDELETE n",
        "MATCH (n:ZzUescOffline) // note \\u000a\\u0044ELETE n",
        "MATCH (n:ZzUescOffline) // note \\u000d\\u0044ELETE n",
    ];
    for statement in statements {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement} must be blocked on a protected profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
        let output = run(dir, &["exec", "--profile", "ro", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("READ_ONLY_VIOLATION"),
            "{statement} must be refused on a read-only profile: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }
}

#[test]
fn memgraph_and_falkordb_profiles_refuse_comment_boundary_escapes_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.mg]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.fk]\nuri = \"falkordb://127.0.0.1:1/zz_uesc5_guard\"\nprotected = true\n",
    );
    for profile in ["mg", "fk"] {
        for statement in [
            "MATCH (n:ZzUescOffline) // note \\u000dDELETE n",
            r"MATCH (n:ZzUescOffline) /* x \u002a\u002f DELETE n",
        ] {
            let output = run(dir, &["exec", "--profile", profile, statement], &[]);
            assert!(
                !output.status.success(),
                "{profile}: {statement}: {}",
                stdout(&output)
            );
            let message = stderr(&output);
            if profile == "fk" && statement.contains("// note") {
                // FalkorDB treats a bare CR as part of the line comment, so the
                // decoded DELETE stays commented out and the read is allowed to
                // proceed to the connection attempt.
                assert!(
                    message.contains("CONNECTION_FAILED"),
                    "{profile}: {statement} must reach the connection attempt: {message}"
                );
                continue;
            }
            assert!(
                message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                "{profile}: {statement} must be blocked on a protected profile: {message}"
            );
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "{profile}: the guardrail must run before connecting: {statement}: {message}"
            );
        }
    }
}

#[test]
fn protected_profile_allows_r1_literal_escape_controls() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let statements = [
        r"SELECT '\u0027'",
        r"SELECT '\u005c'",
        r"RETURN '\u0027'",
        r"RETURN '\u005c'",
        r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
        r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u005c"}' RETURN n"#,
    ];
    for statement in statements {
        for profile in ["prot", "ro"] {
            let output = run(dir, &["exec", "--profile", profile, statement], &[]);
            assert!(!output.status.success(), "{statement}: {}", stdout(&output));
            let message = stderr(&output);
            assert!(
                !message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                "{statement} must keep its read verdict: {message}"
            );
            assert!(
                !message.contains("READ_ONLY_VIOLATION"),
                "{statement} must keep its read verdict: {message}"
            );
            assert!(
                message.contains("CONNECTION_FAILED"),
                "{statement} should reach the connection: {message}"
            );
        }
    }
}

#[test]
fn protected_profile_allows_raw_reads_to_reach_the_connection() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n",
    );
    let output = run(
        dir,
        &[
            "exec",
            "--profile",
            "prot",
            "MATCH (n:ZzFix540Offline) RETURN n",
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        !message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
        "a raw read must not be blocked by the protected guardrail: {message}"
    );
    assert!(
        message.contains("CONNECTION_FAILED"),
        "a raw read should reach the connection: {message}"
    );
}

#[test]
fn protected_profile_refuses_call_alias_before_set_erasure() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n\n[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let output = run(
        dir,
        &[
            "exec",
            "--profile",
            "prot",
            "MATCH (n:ZzRevlex21 {id: 1}) WITH n AS CALLé SET CALLé.p = null RETURN CALLé.p",
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
        "CALLé alias before destructive SET must be blocked on protected profile: {message}"
    );
    assert!(
        !message.contains("CONNECTION_FAILED"),
        "the guardrail must run before connecting: {message}"
    );

    let ro_output = run(
        dir,
        &["exec", "--profile", "ro", "MATCH (n:Setúbal) RETURN n"],
        &[],
    );
    assert!(!ro_output.status.success(), "{}", stdout(&ro_output));
    let ro_message = stderr(&ro_output);
    assert!(
        !ro_message.contains("READ_ONLY_VIOLATION"),
        "Setúbal label read must not trigger READ_ONLY_VIOLATION: {ro_message}"
    );
    assert!(
        ro_message.contains("CONNECTION_FAILED"),
        "Setúbal label read should reach the connection: {ro_message}"
    );
}

#[test]
fn protected_profile_refuses_unknown_statement_kinds_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n",
    );
    for statement in [
        "DO $$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $$",
        "DO $tag$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $tag$",
        "EXECUTE 'DROP TABLE zz_fix540_guard'",
        "COPY (SELECT 1) TO STDOUT",
        "PREPARE p AS SELECT 1",
        "SELECT 1; DO $$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $$",
    ] {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "an unclassifiable statement kind must be blocked: {statement}: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }
}

#[test]
fn protected_profile_allows_read_leading_statements_to_reach_the_connection() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n",
    );
    for statement in [
        "MATCH (n:ZzFix540Offline) RETURN n",
        "MATCH (a)--(b) RETURN count(a)",
        "SHOW TRANSACTIONS",
        "USE neo4j MATCH (n:ZzFix540Offline) RETURN n",
        "CALL db.labels()",
        "CALL db.labels() YIELD label RETURN label UNION CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType",
        "CALL { MATCH (n:ZzFix540Offline) RETURN n } RETURN n",
        "CALL (n) { MATCH (n:ZzFix540Offline) RETURN n } RETURN n",
        "CYPHER 5 MATCH (n:ZzFix540Offline) RETURN n",
        "CYPHER 25 MATCH (n:ZzFix540Offline) RETURN n",
        "LET x = 1 RETURN x",
        "FILTER true RETURN 1",
        "FOR x IN [1, 2] RETURN x",
        "PROFILE RETURN 1 AS x",
        "MATCH (n) SET n += {a: 1} RETURN n",
        "MATCH (n) SET n.a = 1 RETURN n",
        "CALL db.index.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
        "CALL db.index.fulltext.queryRelationships('idx', 'q') YIELD relationship RETURN relationship",
        "CALL db.index.vector.queryNodes('idx', 5, [0.1]) YIELD node RETURN node",
        "CALL db.index.vector.queryRelationships('idx', 5, [0.1]) YIELD relationship RETURN relationship",
        "CALL vector_search.search('idx', 1, [1.0]) YIELD node RETURN node",
        "CALL text_search.search('idx', 'q') YIELD node RETURN node",
        "CALL text_search.search_all('idx', 'q') YIELD node RETURN node",
        "CALL db.idx.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
        "CALL db.idx.vector.queryNodes('idx', 5, [0.1]) YIELD node RETURN node",
    ] {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            !message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "a known read must not be blocked: {statement}: {message}"
        );
        assert!(
            message.contains("CONNECTION_FAILED"),
            "a known read should reach the connection: {statement}: {message}"
        );
    }

    write_config(
        dir,
        "[profiles.pgprot]\nuri = \"age://127.0.0.1:1/voyager_graph\"\nusername = \"postgres\"\nprotected = true\n",
    );
    for statement in [
        "SELECT 1",
        "SELECT 'a\\' AS s",
        "WITH x AS (SELECT 1) SELECT * FROM x",
        "SELECT * FROM cypher('g', $$MATCH (n) RETURN n$$) AS (a agtype)",
    ] {
        let output = run(dir, &["exec", "--profile", "pgprot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            !message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "a known SQL/AGE read must not be blocked: {statement}: {message}"
        );
        assert!(
            message.contains("CONNECTION_FAILED"),
            "a known SQL/AGE read should reach the connection: {statement}: {message}"
        );
    }
}

#[test]
fn protected_profile_refuses_age_cypher_and_late_procedure_bypasses_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.pgprot]\nuri = \"age://127.0.0.1:1/voyager_graph\"\nusername = \"postgres\"\nprotected = true\n",
    );
    for statement in [
        "SELECT * FROM cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $tag$MATCH (n) DETACH DELETE n$tag$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$CREATE (n)$$) AS (a agtype)",
        "SELECT $$DROP TABLE zz_fix540_dollar$$",
        "WITH d AS (SELECT 'a\\' AS s) DELETE FROM zz_fix540_t",
        "WITH d AS (SELECT 1 AS \"a\\\") DELETE FROM zz_fix540_dq --\"",
        "WITH x$$ AS (DELETE FROM zz_fix540_cte RETURNING *) SELECT 1",
    ] {
        let output = run(dir, &["exec", "--profile", "pgprot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "a proven SQL/AGE bypass must be blocked: {statement}: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }

    write_config(
        dir,
        "[profiles.prot]\nuri = \"bolt://127.0.0.1:1\"\nprotected = true\n",
    );
    for statement in [
        "CALL dbms.killTransaction(\"x\")",
        "CALL dbms.killQuery(\"x\")",
        "RETURN 1 UNION CALL apoc.schema.assert({},{}) YIELD label RETURN label",
        "MATCH (n) CALL apoc.schema.assert({},{})",
        "MATCH (n) CALL dbms.killTransaction('x')",
        "MATCH (a)--(b) DETACH DELETE a",
        "MATCH (n) SET n.p = null",
        "MATCH (n) SET n = {}",
        "MATCH (n) SET n = $map",
        "CALL { WITH n SET n = {} } IN TRANSACTIONS",
        "CALL { MATCH (n) DETACH DELETE n } RETURN 1",
        "CYPHER 25 MATCH (n) DETACH DELETE n",
        "LET x = 1 MATCH (n) SET n.p = null",
        "FILTER true MATCH (n) DELETE n",
        "FOR x IN [1] MATCH (n) REMOVE n.p",
        "PROFILE MATCH (n) DETACH DELETE n",
        "CALL db.index.fulltext.queryNodes('idx', 'q') YIELD node DETACH DELETE node",
        "CALL vector_search.search('idx', 1, [1.0]) YIELD node SET node = {}",
        "CALL db.idx.fulltext.queryNodes('idx', 'q') YIELD node DELETE node",
    ] {
        let output = run(dir, &["exec", "--profile", "prot", statement], &[]);
        assert!(!output.status.success(), "{statement}: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "a proven Cypher bypass must be blocked: {statement}: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {statement}: {message}"
        );
    }
}

#[test]
fn config_show_and_doctor_never_leak_a_password_fragment_as_a_host() {
    let temp = TempDir::new();
    let dir = temp.path();
    let home = dir.join("home");
    fs::create_dir_all(&home).expect("create home");
    let home_text = home.to_str().expect("utf-8 home");
    let envs = [("HOME", home_text), ("XDG_CONFIG_HOME", home_text)];
    // An untracked `.voyager.local.toml` may embed credentials; outside a git
    // repository its tracking status is unknown and it counts as committed.
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .output()
            .expect("run git init")
            .status
            .success()
    );

    for (pw, fragments) in [
        ("S3cr3t pa@ss#w0rd", vec!["S3cr3t", "pa@ss", "ss#w0rd"]),
        ("123#abc", vec!["123#abc", "#abc"]),
        ("p@ss/word", vec!["p@ss", "/word", "ss/word"]),
        ("p@ss?word", vec!["p@ss", "?word", "ss?word"]),
        ("S3cr3t pass", vec!["S3cr3t"]),
        ("pässwörd", vec!["pässwörd"]),
        ("p%40ss%2Fw%3Frd%23x", vec!["p%40ss"]),
    ] {
        fs::write(
            dir.join(".voyager.local.toml"),
            format!("[profiles.dev]\nuri = \"bolt://neo4j:{pw}@127.0.0.1:7687\"\n"),
        )
        .expect("write local config");

        for fmt in ["text", "json"] {
            let output = run(
                dir,
                &["config", "show", "--profile", "dev", "-f", fmt],
                &envs,
            );
            let shown = stdout(&output);
            let message = stderr(&output);
            if output.status.success() {
                assert!(
                    shown.contains("bolt://neo4j:***@127.0.0.1:7687"),
                    "whole password must be masked for {pw} ({fmt}): {shown}"
                );
            } else {
                // An unencoded password in the URI is now rejected by the shared URI parser.
                assert_eq!(output.status.code(), Some(2), "{pw} {fmt}: {message}");
                assert!(message.contains("INVALID_URI"), "{pw} {fmt}: {message}");
            }
            for leaked in &fragments {
                assert!(
                    !shown.contains(leaked) && !message.contains(leaked),
                    "leaked {leaked} in config show ({fmt}) for {pw}: {shown}{message}"
                );
            }
        }
    }

    for bad_uri in [
        "bolt://neo4j:Hunter2 x@yz#Q@127.0.0.1:7687",
        "bolt://neo4j:123#abc@127.0.0.1:7687",
        "bolt://neo4j:p@ss/word@127.0.0.1:7687",
        "bolt://neo4j:p@ss?word@127.0.0.1:7687",
        "postgresql://postgres:p@ss/word@127.0.0.1:5456/voyager_graph",
        "age://postgres:123#abc@127.0.0.1:5455/voyager_graph",
        "falkordb://:p@ss?word@127.0.0.1:6379/g",
    ] {
        for args in [
            vec!["doctor", "--uri", bad_uri, "-f", "json"],
            vec!["doctor", "--uri", bad_uri],
            vec!["introspect", "--uri", bad_uri, "-f", "json"],
            vec!["migrate", "status", "--uri", bad_uri, "-f", "json"],
            vec!["exec", "--uri", bad_uri, "RETURN 1", "-f", "json"],
        ] {
            let output = run(dir, &args, &envs);
            assert!(!output.status.success(), "{args:?}: {}", stdout(&output));
            let message = stderr(&output);
            assert!(
                message.contains("INVALID_URI") && message.contains("percent-encode"),
                "expected coded INVALID_URI with percent-encode hint for {args:?}: {message}"
            );
            for leaked in [
                "Hunter2", "yz", "123#abc", "#abc", "p@ss", "/word", "?word", "ss:7687",
            ] {
                assert!(
                    !message.contains(leaked),
                    "leaked {leaked} in {args:?}: {message}"
                );
            }
        }
    }

    // Valid IPv6 URI with `@` in path is accepted (fails only at connection, not INVALID_URI).
    let ipv6 = run(
        dir,
        &[
            "doctor",
            "--uri",
            "bolt://[::1]:1/db/team@prod",
            "-f",
            "json",
        ],
        &envs,
    );
    assert!(!ipv6.status.success());
    let ipv6_err = stderr(&ipv6);
    assert!(
        !ipv6_err.contains("INVALID_URI"),
        "valid IPv6 path with @ must not be rejected as INVALID_URI: {ipv6_err}"
    );
}

#[cfg(unix)]
#[test]
fn exec_refuses_dangling_symlink_output_before_connecting() {
    let temp = TempDir::new();
    let dir = temp.path();
    let dangling = dir.join("dangling.json");
    std::os::unix::fs::symlink(dir.join("missing.json"), &dangling)
        .expect("create dangling symlink");
    let output = run(
        dir,
        &[
            "exec",
            "--uri",
            "bolt://127.0.0.1:1",
            "RETURN 1",
            "--output",
            dangling.to_str().expect("utf-8 path"),
        ],
        &[],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("dangling symlink"),
        "expected dangling symlink error before connecting: {message}"
    );
    assert!(
        !message.contains("CONNECTION_FAILED"),
        "output target must be checked before connecting: {message}"
    );
}

#[test]
fn migrate_no_read_only_requires_confirmation_for_a_profile_guardrail() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.ro]\nuri = \"bolt://127.0.0.1:1\"\nread_only = true\n",
    );
    let output = run(
        dir,
        &[
            "migrate",
            "unlock",
            "--profile",
            "ro",
            "--force",
            "--no-read-only",
            "--non-interactive",
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.contains("PROFILE_GUARDRAIL_OVERRIDDEN"),
        "expected a coded guardrail warning: {message}"
    );
    assert!(
        message.contains("NON_INTERACTIVE_PROMPT"),
        "expected a non-interactive prompt failure: {message}"
    );
    assert!(
        message.contains("read_only"),
        "the warning must name the guardrail: {message}"
    );
}

#[test]
fn migrate_no_read_only_is_a_noop_without_a_profile_guardrail() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(dir, "[profiles.rw]\nuri = \"bolt://127.0.0.1:1\"\n");
    let output = run(
        dir,
        &[
            "migrate",
            "unlock",
            "--profile",
            "rw",
            "--force",
            "--no-read-only",
            "--non-interactive",
            "--yes",
        ],
        &[],
    );
    let message = stderr(&output);
    assert!(
        !message.contains("NON_INTERACTIVE_PROMPT"),
        "no prompt is needed when the profile does not set read_only: {message}"
    );
    assert!(
        !message.contains("PROFILE_GUARDRAIL_OVERRIDDEN"),
        "no warning is needed when the profile does not set read_only: {message}"
    );
    assert!(
        message.contains("CONNECTION_FAILED"),
        "the command should continue to the connection: {message}"
    );
}

fn parse_live_required(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn live_required() -> bool {
    parse_live_required(std::env::var("VOYAGER_LIVE_REQUIRED").ok().as_deref())
}

fn require_or_skip_with(port: u16, name: &str, required: bool) -> bool {
    if is_reachable(port) {
        return true;
    }
    let msg = format!("{name} is not reachable on {}:{port}", host());
    if required {
        panic!("VOYAGER_LIVE_REQUIRED is set, refusing to skip: {msg}");
    }
    eprintln!("[SKIP] {msg}");
    false
}

fn require_or_skip(port: u16, name: &str) -> bool {
    require_or_skip_with(port, name, live_required())
}

#[test]
fn live_required_flag_parses_truthy_values_and_refuses_skip() {
    assert!(parse_live_required(Some("1")));
    assert!(parse_live_required(Some(" true ")));
    assert!(parse_live_required(Some("YES")));
    assert!(!parse_live_required(Some("0")));
    assert!(!parse_live_required(None));

    // Port 1 is closed; with required=false it skips cleanly, with required=true it panics.
    assert!(!require_or_skip_with(1, "Unreachable", false));
    let panic = std::panic::catch_unwind(|| require_or_skip_with(1, "Unreachable", true));
    assert!(
        panic.is_err(),
        "unreachable engine must panic when VOYAGER_LIVE_REQUIRED=1"
    );
}

fn run_json_error(output: &Output) -> serde_json::Value {
    serde_json::from_str(stderr(output).trim()).unwrap_or_else(|error| {
        panic!(
            "stderr is not JSON ({error}): {}\nstdout: {}",
            stderr(output),
            stdout(output)
        )
    })
}

fn live_protected_exec_guardrail(
    engine: &str,
    port: u16,
    raw_uri: &str,
    profile_uri: &str,
    username: Option<&str>,
) {
    if !require_or_skip(port, engine) {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let label = format!("ZzFix540Guard{suffix}");
    let mut profile = format!("[profiles.prot]\nuri = \"{profile_uri}\"\nprotected = true\n");
    if let Some(username) = username {
        profile.push_str(&format!(
            "username = \"{username}\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\n"
        ));
    }
    write_config(dir, &profile);
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create = format!("CREATE (n:{label} {{name: 'kept'}}) RETURN 1 AS x");
    let output = run(dir, &["exec", "--uri", raw_uri, &create], &envs);
    assert!(output.status.success(), "create: {}", stderr(&output));

    let delete = format!("MATCH (n:{label}) DETACH DELETE n RETURN count(*) AS c");
    let output = run(
        dir,
        &["exec", "--profile", "prot", &delete, "-f", "json"],
        &envs,
    );
    assert!(
        !output.status.success(),
        "raw destructive exec must fail: {}",
        stdout(&output)
    );
    let payload = run_json_error(&output);
    assert_eq!(
        payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
        "{payload}"
    );

    let count = format!("MATCH (n:{label}) RETURN count(*) AS c");
    let output = run(
        dir,
        &["exec", "--uri", raw_uri, &count, "-f", "json"],
        &envs,
    );
    assert!(output.status.success(), "count: {}", stderr(&output));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("count output is JSON");
    assert_eq!(payload["rows"][0]["c"], 1, "{payload}");

    let output = run(
        dir,
        &["exec", "--profile", "prot", &count, "-f", "json"],
        &envs,
    );
    assert!(
        output.status.success(),
        "a raw read must still work on a protected profile: {}",
        stderr(&output)
    );

    let cleanup = format!("MATCH (n:{label}) DETACH DELETE n");
    let output = run(dir, &["exec", "--uri", raw_uri, &cleanup], &envs);
    assert!(output.status.success(), "cleanup: {}", stderr(&output));
}

#[test]
fn live_neo4j_protected_exec_refuses_raw_detach_delete() {
    let profile_uri = format!("bolt://{}:7687", host());
    let raw_uri = format!("bolt://neo4j:voyagerpass123@{}", host());
    live_protected_exec_guardrail("Neo4j", 7687, &raw_uri, &profile_uri, Some("neo4j"));
}

#[test]
fn live_memgraph_protected_exec_refuses_raw_detach_delete() {
    let uri = format!("bolt://{}:7688", host());
    live_protected_exec_guardrail("Memgraph", 7688, &uri, &uri, None);
}

#[test]
fn live_postgresql19_protected_exec_refuses_do_block_and_keeps_table() {
    if !require_or_skip(5456, "PostgreSQL 19") {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let table = format!("zz_fix540_guard_{suffix}");
    let raw_uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    let profile_uri = format!("postgresql://{}:5456/voyager_graph", host());
    write_config(
        dir,
        &format!(
            "[profiles.prot]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n"
        ),
    );
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create = format!("CREATE TABLE {table} (id integer)");
    let output = run(dir, &["exec", "--uri", &raw_uri, &create], &envs);
    assert!(output.status.success(), "create: {}", stderr(&output));

    let do_block = format!("DO $$ BEGIN EXECUTE 'DROP TABLE {table}'; END $$");
    let output = run(
        dir,
        &["exec", "--profile", "prot", &do_block, "-f", "json"],
        &envs,
    );
    assert!(
        !output.status.success(),
        "a DO block on a protected profile must fail: {}",
        stdout(&output)
    );
    let payload = run_json_error(&output);
    assert_eq!(
        payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
        "{payload}"
    );

    let check =
        format!("SELECT count(*) AS c FROM information_schema.tables WHERE table_name = '{table}'");
    let output = run(
        dir,
        &["exec", "--uri", &raw_uri, &check, "-f", "json"],
        &envs,
    );
    assert!(output.status.success(), "check: {}", stderr(&output));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("check output is JSON");
    assert_eq!(
        payload["rows"][0]["c"], 1,
        "the protected table must survive: {payload}"
    );

    let drop = format!("DROP TABLE IF EXISTS {table}");
    let output = run(dir, &["exec", "--uri", &raw_uri, &drop], &envs);
    assert!(output.status.success(), "cleanup: {}", stderr(&output));
}

#[test]
fn live_apache_age_protected_exec_refuses_cypher_body_detach_delete() {
    if !require_or_skip(5455, "Apache AGE") {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let graph = format!("zz_fix540_g_{suffix}");
    let raw_uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    let profile_uri = format!("age://{}:5455/voyager_graph", host());
    write_config(
        dir,
        &format!(
            "[profiles.prot]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n"
        ),
    );
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create_graph = format!("SELECT ag_catalog.create_graph('{graph}')");
    let output = run(dir, &["exec", "--uri", &raw_uri, &create_graph], &envs);
    assert!(output.status.success(), "create graph: {}", stderr(&output));

    let create_node = format!(
        "SELECT * FROM ag_catalog.cypher('{graph}', $$CREATE (n:ZzX {{name: 'kept'}})$$) AS (v agtype)"
    );
    let output = run(dir, &["exec", "--uri", &raw_uri, &create_node], &envs);
    assert!(output.status.success(), "create node: {}", stderr(&output));

    let delete =
        format!("SELECT * FROM cypher('{graph}', $$MATCH (n) DETACH DELETE n$$) AS (v agtype)");
    let output = run(
        dir,
        &["exec", "--profile", "prot", &delete, "-f", "json"],
        &envs,
    );
    assert!(
        !output.status.success(),
        "an AGE cypher() DETACH DELETE on a protected profile must fail: {}",
        stdout(&output)
    );
    let payload = run_json_error(&output);
    assert_eq!(
        payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
        "{payload}"
    );

    let count = format!("SELECT count(*) AS c FROM {graph}.\"ZzX\"");
    let output = run(
        dir,
        &["exec", "--uri", &raw_uri, &count, "-f", "json"],
        &envs,
    );
    assert!(output.status.success(), "count: {}", stderr(&output));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("count output is JSON");
    assert_eq!(
        payload["rows"][0]["c"], 1,
        "the protected AGE node must survive: {payload}"
    );

    let drop = format!("SELECT * FROM ag_catalog.drop_graph('{graph}', true)");
    let output = run(dir, &["exec", "--uri", &raw_uri, &drop], &envs);
    assert!(output.status.success(), "cleanup: {}", stderr(&output));
}

#[test]
fn live_voyager_uri_userinfo_wins_over_default_profile_credentials() {
    if !require_or_skip(7687, "Neo4j") {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        &format!(
            "[project]\ndefault_profile = \"neo\"\n\
             [profiles.neo]\nuri = \"bolt://{}:7687\"\nusername = \"neo4j\"\n\
             password_env = \"VOYAGER_PROFILE_GUARDRAILS_WRONG_PASSWORD\"\n",
            host()
        ),
    );
    let wrong_env = [(
        "VOYAGER_PROFILE_GUARDRAILS_WRONG_PASSWORD",
        "wrong-profile-password",
    )];
    let good_uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let output = run(
        dir,
        &["exec", "RETURN 1 AS x", "-f", "json"],
        &[("VOYAGER_URI", good_uri.as_str()), wrong_env[0]],
    );
    assert!(
        output.status.success(),
        "VOYAGER_URI userinfo must be used instead of the profile password: {}",
        stderr(&output)
    );

    let bad_uri = format!("bolt://neo4j:still-wrong@{}:7687", host());
    let output = run(
        dir,
        &["exec", "RETURN 1 AS x", "-f", "json"],
        &[("VOYAGER_URI", bad_uri.as_str()), wrong_env[0]],
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    let payload = run_json_error(&output);
    assert_ne!(
        payload["code"], "CONNECTION_FAILED",
        "the URI userinfo must be used, not silently replaced: {payload}"
    );
}

fn live_sql_backslash_bypass_check(engine: &str, scheme: &str, port: u16) {
    if !require_or_skip(port, engine) {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let table = format!("zz_fix540_bs_{suffix}");
    let raw_uri = format!(
        "{scheme}://postgres:voyagerpass123@{}:{port}/voyager_graph",
        host()
    );
    let profile_uri = format!("{scheme}://{}:{port}/voyager_graph", host());
    write_config(
        dir,
        &format!(
            "[profiles.prot]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n"
        ),
    );
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create = format!("CREATE TABLE {table} (id integer)");
    let output = run(dir, &["exec", "--uri", &raw_uri, &create], &envs);
    assert!(output.status.success(), "create: {}", stderr(&output));
    let insert = format!("INSERT INTO {table} VALUES (1)");
    let output = run(dir, &["exec", "--uri", &raw_uri, &insert], &envs);
    assert!(output.status.success(), "insert: {}", stderr(&output));

    // Review reproductions: single-quoted backslash, double-quoted identifier backslash, and x$$.
    for bypass in [
        format!("WITH d AS (SELECT 'a\\' AS s) DELETE FROM {table}"),
        format!("WITH d AS (SELECT 1 AS \"a\\\") DELETE FROM {table} --\""),
        format!("WITH x$$ AS (DELETE FROM {table} RETURNING *) SELECT 1"),
    ] {
        let output = run(
            dir,
            &["exec", "--profile", "prot", &bypass, "-f", "json"],
            &envs,
        );
        assert!(
            !output.status.success(),
            "{engine} bypass must fail: {bypass}: {}",
            stdout(&output)
        );
        let payload = run_json_error(&output);
        assert_eq!(
            payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
            "{engine}: {bypass} -> {payload}"
        );
    }

    // Valid SQL read with standard_conforming_strings trailing backslash succeeds on protected.
    let valid_read = run(
        dir,
        &[
            "exec",
            "--profile",
            "prot",
            "SELECT 'a\\' AS s",
            "-f",
            "json",
        ],
        &envs,
    );
    assert!(
        valid_read.status.success(),
        "{engine} valid SQL read failed: {}",
        stderr(&valid_read)
    );

    // Prove the row survived every bypass attempt.
    let count = format!("SELECT count(*) AS c FROM {table}");
    let output = run(
        dir,
        &["exec", "--uri", &raw_uri, &count, "-f", "json"],
        &envs,
    );
    assert!(output.status.success(), "count: {}", stderr(&output));
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("count output is JSON");
    assert_eq!(
        payload["rows"][0]["c"], 1,
        "{engine}: protected table rows must survive: {payload}"
    );

    let drop = format!("DROP TABLE IF EXISTS {table}");
    let output = run(dir, &["exec", "--uri", &raw_uri, &drop], &envs);
    assert!(output.status.success(), "cleanup: {}", stderr(&output));
}

#[test]
fn live_postgresql19_protected_exec_blocks_backslash_and_identifier_bypasses() {
    live_sql_backslash_bypass_check("PostgreSQL 19", "postgresql", 5456);
}

#[test]
fn live_apache_age_protected_exec_blocks_backslash_and_identifier_bypasses() {
    live_sql_backslash_bypass_check("Apache AGE", "age", 5455);
}

fn live_sql_data_modifying_cte_check(engine: &str, scheme: &str, port: u16) {
    if !require_or_skip(port, engine) {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let table = format!("zz_fix576_cte_{suffix}");
    let raw_uri = format!(
        "{scheme}://postgres:voyagerpass123@{}:{port}/voyager_graph",
        host()
    );
    let profile_uri = format!("{scheme}://{}:{port}/voyager_graph", host());
    write_config(
        dir,
        &format!(
            "[profiles.prot]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n"
        ),
    );
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create = format!("CREATE TABLE {table} (id integer PRIMARY KEY, email text)");
    let output = run(dir, &["exec", "--uri", &raw_uri, &create], &envs);
    assert!(
        output.status.success(),
        "{engine} create: {}",
        stderr(&output)
    );

    let insert = format!("INSERT INTO {table} (id, email) VALUES (1, 'kept@example.com')");
    let output = run(
        dir,
        &["exec", "--profile", "prot", &insert, "-f", "json"],
        &envs,
    );
    assert!(
        output.status.success(),
        "{engine} plain INSERT must stay allowed on a protected profile: {}",
        stderr(&output)
    );

    for blocked in [
        format!(
            "WITH u AS (UPDATE {table} SET email = NULL WHERE id = 1 RETURNING *) SELECT count(*) AS n FROM u"
        ),
        format!("WITH u AS (DELETE FROM {table} RETURNING *) SELECT count(*) AS n FROM u"),
        format!("UPDATE {table} SET email = NULL WHERE id = 1 RETURNING id"),
    ] {
        let output = run(
            dir,
            &["exec", "--profile", "prot", &blocked, "-f", "json"],
            &envs,
        );
        assert!(
            !output.status.success(),
            "{engine} destructive statement must fail: {blocked}: {}",
            stdout(&output)
        );
        let payload = run_json_error(&output);
        assert_eq!(
            payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
            "{engine}: {blocked} -> {payload}"
        );
    }

    let verify = format!("SELECT email FROM {table} WHERE id = 1");
    let output = run(
        dir,
        &["exec", "--uri", &raw_uri, &verify, "-f", "json"],
        &envs,
    );
    assert!(
        output.status.success(),
        "{engine} verify: {}",
        stderr(&output)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("verify output is JSON");
    assert_eq!(payload["rows"][0]["email"], "kept@example.com", "{payload}");

    let drop = format!("DROP TABLE IF EXISTS {table}");
    let output = run(dir, &["exec", "--uri", &raw_uri, &drop], &envs);
    assert!(
        output.status.success(),
        "{engine} cleanup: {}",
        stderr(&output)
    );
}

#[test]
fn live_postgresql19_protected_exec_blocks_data_modifying_ctes() {
    live_sql_data_modifying_cte_check("PostgreSQL 19", "postgresql", 5456);
}

#[test]
fn live_apache_age_protected_exec_blocks_data_modifying_ctes() {
    live_sql_data_modifying_cte_check("Apache AGE", "age", 5455);
}

fn live_cypher_set_erasure_check(
    engine: &str,
    port: u16,
    raw_uri: &str,
    profile_uri: &str,
    username: Option<&str>,
    supports_call_in_tx: bool,
) {
    if !require_or_skip(port, engine) {
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let suffix = unique_suffix();
    let label = format!("ZzFix540Set{suffix}");
    let mut profile = format!("[profiles.prot]\nuri = \"{profile_uri}\"\nprotected = true\n");
    if let Some(username) = username {
        profile.push_str(&format!(
            "username = \"{username}\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\n"
        ));
    }
    write_config(dir, &profile);
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    let create = format!("CREATE (n:{label} {{a: 1, b: 2}}) RETURN n");
    let output = run(dir, &["exec", "--uri", raw_uri, &create], &envs);
    assert!(
        output.status.success(),
        "{engine} create: {}",
        stderr(&output)
    );

    let mut blocked = vec![
        format!("MATCH (n:{label}) SET n.a = null RETURN n"),
        format!("MATCH (n:{label}) SET n += {{p: null}} RETURN n"),
        format!("MATCH (n:{label}) SET n += {{p: null + 0}} RETURN n"),
        format!("MATCH (n:{label}) SET n += $map RETURN n"),
        format!("MATCH (n:{label}) SET n.p = null + 0 RETURN n"),
        format!("MATCH (n:{label}) SET n.p = $val RETURN n"),
        format!("MATCH (n:{label}) SET n = {{}} RETURN n"),
        format!("MATCH (n:{label}) SET n = $map RETURN n"),
        format!("MATCH (a:{label})--(b:{label}) DETACH DELETE a"),
    ];
    if supports_call_in_tx {
        blocked.push(format!(
            "MATCH (n:{label}) CALL {{ WITH n SET n = {{}} }} IN TRANSACTIONS RETURN 1 AS x"
        ));
    }
    for stmt in blocked {
        let output = run(
            dir,
            &["exec", "--profile", "prot", &stmt, "-f", "json"],
            &envs,
        );
        assert!(
            !output.status.success(),
            "{engine} destructive SET/pattern must fail: {stmt}: {}",
            stdout(&output)
        );
        let payload = run_json_error(&output);
        assert_eq!(
            payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
            "{engine}: {stmt} -> {payload}"
        );
    }

    // Allowed SET forms succeed: non-null property assignment and `+=` map merge.
    for allowed in [
        format!("MATCH (n:{label}) SET n.b = 3 RETURN n.a AS a, n.b AS b"),
        format!("MATCH (n:{label}) SET n += {{c: 4}} RETURN n.a AS a, n.b AS b, n.c AS c"),
        format!("MATCH (n:{label}) SET n += {{e: 'text'}} RETURN n.e AS e"),
    ] {
        let output = run(
            dir,
            &["exec", "--profile", "prot", &allowed, "-f", "json"],
            &envs,
        );
        assert!(
            output.status.success(),
            "{engine} allowed SET failed: {allowed}: {}",
            stderr(&output)
        );
    }

    let verify = format!("MATCH (n:{label}) RETURN n.a AS a, n.b AS b, n.c AS c");
    let output = run(
        dir,
        &["exec", "--uri", raw_uri, &verify, "-f", "json"],
        &envs,
    );
    assert!(
        output.status.success(),
        "{engine} verify: {}",
        stderr(&output)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("verify output is JSON");
    assert_eq!(payload["rows"][0]["a"], 1, "{engine}: {payload}");
    assert_eq!(payload["rows"][0]["b"], 3, "{engine}: {payload}");
    assert_eq!(payload["rows"][0]["c"], 4, "{engine}: {payload}");

    let cleanup = format!("MATCH (n:{label}) DETACH DELETE n");
    let output = run(dir, &["exec", "--uri", raw_uri, &cleanup], &envs);
    assert!(
        output.status.success(),
        "{engine} cleanup: {}",
        stderr(&output)
    );
}

#[test]
fn live_cypher_engines_protected_exec_blocks_set_erasure_and_undirected_delete() {
    let neo_profile = format!("bolt://{}:7687", host());
    let neo_raw = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    live_cypher_set_erasure_check("Neo4j", 7687, &neo_raw, &neo_profile, Some("neo4j"), true);

    let mg_uri = format!("bolt://{}:7688", host());
    live_cypher_set_erasure_check("Memgraph", 7688, &mg_uri, &mg_uri, None, false);

    let falkor_uri = format!("falkordb://{}:6379/zz_fix540_f", host());
    live_cypher_set_erasure_check("FalkorDB", 6379, &falkor_uri, &falkor_uri, None, false);
}

#[test]
fn live_cypher_engines_protected_exec_allows_reads_and_search_procedures() {
    let envs = [("VOYAGER_PROFILE_GUARDRAILS_PASSWORD", "voyagerpass123")];

    if require_or_skip(7687, "Neo4j 5.26") {
        let temp = TempDir::new();
        let dir = temp.path();
        write_config(
            dir,
            &format!(
                "[profiles.prot]\nuri = \"bolt://{}:7687\"\nusername = \"neo4j\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n",
                host()
            ),
        );
        for read in [
            "CALL { RETURN 1 AS x } RETURN x",
            "CYPHER 5 RETURN 1 AS x",
            "PROFILE RETURN 1 AS x",
        ] {
            let output = run(
                dir,
                &["exec", "--profile", "prot", read, "-f", "json"],
                &envs,
            );
            assert!(
                output.status.success(),
                "Neo4j 5.26 read failed: {read}: {}",
                stderr(&output)
            );
        }
        // Fulltext search procedure must pass governance and reach the engine.
        let search = run(
            dir,
            &[
                "exec",
                "--profile",
                "prot",
                "CALL db.index.fulltext.queryNodes('zz_fix540_missing_idx', 'q') YIELD node RETURN node",
                "-f",
                "json",
            ],
            &envs,
        );
        let msg = stderr(&search);
        assert!(
            !msg.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "fulltext queryNodes must not be blocked by protected: {msg}"
        );
    }

    if require_or_skip(7691, "Neo4j 2026.04") {
        let temp = TempDir::new();
        let dir = temp.path();
        write_config(
            dir,
            &format!(
                "[profiles.prot]\nuri = \"bolt://{}:7691\"\nusername = \"neo4j\"\npassword_env = \"VOYAGER_PROFILE_GUARDRAILS_PASSWORD\"\nprotected = true\n",
                host()
            ),
        );
        for read in [
            "CYPHER 25 RETURN 1 AS x",
            "LET x = 1 RETURN x AS x",
            "CALL { RETURN 1 AS x } RETURN x",
            "PROFILE RETURN 1 AS x",
        ] {
            let output = run(
                dir,
                &["exec", "--profile", "prot", read, "-f", "json"],
                &envs,
            );
            assert!(
                output.status.success(),
                "Neo4j 2026.04 read failed: {read}: {}",
                stderr(&output)
            );
        }
        for blocked in [
            "CYPHER 25 MATCH (n:ZzFix540Noop) DETACH DELETE n",
            "LET x = 1 MATCH (n:ZzFix540Noop) SET n = {}",
        ] {
            let output = run(
                dir,
                &["exec", "--profile", "prot", blocked, "-f", "json"],
                &envs,
            );
            assert!(!output.status.success());
            let payload = run_json_error(&output);
            assert_eq!(
                payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
                "{payload}"
            );
        }
    }

    if require_or_skip(7688, "Memgraph") {
        let temp = TempDir::new();
        let dir = temp.path();
        write_config(
            dir,
            &format!(
                "[profiles.prot]\nuri = \"bolt://{}:7688\"\nprotected = true\n",
                host()
            ),
        );
        let search = run(
            dir,
            &[
                "exec",
                "--profile",
                "prot",
                "CALL vector_search.search('zz_fix540_missing_idx', 1, [1.0]) YIELD node RETURN node",
                "-f",
                "json",
            ],
            &[],
        );
        let msg = stderr(&search);
        assert!(
            !msg.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "Memgraph vector_search.search must not be blocked by protected: {msg}"
        );
    }

    if require_or_skip(6379, "FalkorDB") {
        let temp = TempDir::new();
        let dir = temp.path();
        write_config(
            dir,
            &format!(
                "[profiles.prot]\nuri = \"falkordb://{}:6379/zz_fix540_f\"\nprotected = true\n",
                host()
            ),
        );
        let search = run(
            dir,
            &[
                "exec",
                "--profile",
                "prot",
                "CALL db.idx.fulltext.queryNodes('zz_fix540_missing_idx', 'q') YIELD node RETURN node",
                "-f",
                "json",
            ],
            &[],
        );
        assert!(
            search.status.success() || !stderr(&search).contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "FalkorDB db.idx.fulltext.queryNodes must not be blocked by protected: {}",
            stderr(&search)
        );
    }
}

#[test]
fn cypher_profiles_classify_known_read_call_writes() {
    let temp = TempDir::new();
    let dir = temp.path();
    let cypher_profiles = [
        ("neo_prot", "bolt://127.0.0.1:1", None, true, false),
        ("neo_ro", "bolt://127.0.0.1:1", None, false, true),
        (
            "mg_prot",
            "bolt://127.0.0.1:1",
            Some("memgraph"),
            true,
            false,
        ),
        ("mg_ro", "bolt://127.0.0.1:1", Some("memgraph"), false, true),
        (
            "fk_prot",
            "falkordb://127.0.0.1:1/zz_govpr2_guard",
            None,
            true,
            false,
        ),
        (
            "fk_ro",
            "falkordb://127.0.0.1:1/zz_govpr2_guard",
            None,
            false,
            true,
        ),
        (
            "iso_prot",
            "bolt://127.0.0.1:1",
            Some("iso_gql"),
            true,
            false,
        ),
        ("iso_ro", "bolt://127.0.0.1:1", Some("iso_gql"), false, true),
    ];
    let mut config = String::new();
    for (name, uri, dialect, protected, read_only) in cypher_profiles {
        config.push_str(&format!("[profiles.{name}]\nuri = \"{uri}\"\n"));
        if let Some(dialect) = dialect {
            config.push_str(&format!("dialect = \"{dialect}\"\n"));
        }
        if protected {
            config.push_str("protected = true\n");
        }
        if read_only {
            config.push_str("read_only = true\n");
        }
        config.push('\n');
    }
    write_config(dir, &config);
    for (name, _, _, _, _) in cypher_profiles {
        for statement in [
            "CALL db.labels()",
            "CALL db.propertyKeys()",
            "CALL db.info()",
            "CALL dbms.components()",
            "CALL vector_search.search('x', 1, [1.0])",
        ] {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            assert!(
                message.contains("CONNECTION_FAILED"),
                "{name}: {statement} must reach the connection: {message}"
            );
        }
    }
    let read_prefixed = [
        "CALL db.labels() YIELD label CREATE (n)",
        "CALL db.labels() YIELD label MERGE (n:Zz {id: 1})",
        "CALL db.labels() YIELD label SET n.x = 1",
        "CALL db.labels() YIELD label FOREACH (x IN [1] | CREATE (:Zz))",
        "CALL db.labels() YIELD label CALL { MATCH (n) CREATE (m) } RETURN label",
        "CALL db.labels() YIELD label CALL { CREATE (n) } IN TRANSACTIONS",
        "CALL { MATCH (n) CREATE (m) }",
    ];
    for statement in read_prefixed {
        for (name, _, _, _, read_only) in cypher_profiles {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            if read_only {
                assert!(
                    message.contains("READ_ONLY_VIOLATION"),
                    "{name}: {statement} must be refused as mutating: {message}"
                );
                assert!(
                    !message.contains("CONNECTION_FAILED"),
                    "{name}: {statement} must be refused before connecting: {message}"
                );
            } else {
                assert!(
                    message.contains("CONNECTION_FAILED"),
                    "{name}: {statement} must reach the connection: {message}"
                );
            }
        }
    }
    let destructive = [
        "CALL db.labels() YIELD label REMOVE label",
        "CALL db.labels() YIELD label DELETE label",
        "CALL db.labels() YIELD label DETACH DELETE label",
        "CALL db.labels() YIELD label SET n.x = null",
        "CALL db.labels() YIELD label RETURN label; CREATE (n)",
    ];
    for statement in destructive {
        for (name, _, _, _, read_only) in cypher_profiles {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "{name}: {statement} must be refused before connecting: {message}"
            );
            if read_only {
                assert!(
                    message.contains("READ_ONLY_VIOLATION"),
                    "{name}: {statement} must be refused on read-only: {message}"
                );
            } else {
                assert!(
                    message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                    "{name}: {statement} must be blocked on protected: {message}"
                );
            }
        }
    }
}

#[test]
fn sql_profiles_refuse_known_read_procedures_and_select_into_aliases() {
    let temp = TempDir::new();
    let dir = temp.path();
    write_config(
        dir,
        "[profiles.pg_prot]\nuri = \"postgresql://postgres@127.0.0.1:1/voyager_graph\"\nprotected = true\n\n[profiles.pg_ro]\nuri = \"postgresql://postgres@127.0.0.1:1/voyager_graph\"\nread_only = true\n\n[profiles.age_prot]\nuri = \"age://postgres@127.0.0.1:1/voyager_graph\"\nprotected = true\n\n[profiles.age_ro]\nuri = \"age://postgres@127.0.0.1:1/voyager_graph\"\nread_only = true\n\n[profiles.duck_prot]\nuri = \"duckdb://memory\"\nprotected = true\n\n[profiles.duck_ro]\nuri = \"duckdb://memory\"\nread_only = true\n",
    );
    let sql_profiles = [
        ("pg_prot", false),
        ("pg_ro", true),
        ("age_prot", false),
        ("age_ro", true),
        ("duck_prot", false),
        ("duck_ro", true),
    ];
    for statement in [
        "CALL db.labels()",
        "CALL db.propertyKeys()",
        "CALL db.info()",
        "CALL dbms.components()",
        "CALL vector_search.search('x', 1, [1.0])",
    ] {
        for (name, read_only) in sql_profiles {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            if !read_only {
                assert!(
                    !message.contains("CONNECTION_FAILED"),
                    "{name}: {statement} must be refused before connecting: {message}"
                );
                assert!(
                    message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
                    "{name}: {statement} must be blocked on protected: {message}"
                );
            } else if name == "duck_ro" {
                assert!(
                    !message.contains("CONNECTION_FAILED"),
                    "{name}: {statement} must be refused before connecting: {message}"
                );
                assert!(
                    message.contains("READ_ONLY_VIOLATION"),
                    "{name}: {statement} must be refused on read-only: {message}"
                );
            } else {
                // Server-enforced PostgreSQL/AGE read-only connections leave the
                // ordinary Procedure class to the server.
                assert!(
                    message.contains("CONNECTION_FAILED"),
                    "{name}: {statement} must reach the server-enforced read-only connection: {message}"
                );
            }
        }
    }
    for name in ["pg_prot", "pg_ro", "age_prot", "age_ro"] {
        for statement in [
            "SELECT 1 INTO zz_govpr2_t",
            "SELECT 1 IS DISTINCT FROM 2 INTO zz_govpr2_t",
            "SELECT 1 AS from INTO zz_govpr2_t",
            "SELECT s.from INTO zz_govpr2_t FROM (SELECT 1 AS from) s",
            "WITH x AS (SELECT 1 AS from) SELECT x.from INTO zz_govpr2_t FROM x",
            "SELECT * FROM zz_govpr2_t INTO zz_govpr2_x",
        ] {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "{name}: {statement} must be refused before connecting: {message}"
            );
            assert!(
                message.contains(if name.ends_with("_ro") {
                    "READ_ONLY_VIOLATION"
                } else {
                    "DESTRUCTIVE_OPERATION_BLOCKED"
                }),
                "{name}: {statement} refusal code: {message}"
            );
        }
        for statement in [
            "SELECT 1 AS into",
            "SELECT 1 AS into FROM (SELECT 1) zz_govpr2_t",
            "SELECT zz_govpr2_t.into FROM zz_govpr2_t",
            "SELECT 'INTO' FROM zz_govpr2_t",
        ] {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            assert!(
                message.contains("CONNECTION_FAILED"),
                "{name}: {statement} must stay a read: {message}"
            );
        }
    }
    for (name, read_only) in [("duck_prot", false), ("duck_ro", true)] {
        for statement in [
            "FROM (DELETE FROM zz_govpr2_t RETURNING *)",
            "FROM zz_govpr2_t CALL x.write()",
            "CALL duckdb_tables() DROP TABLE zz_govpr2_t",
            "PRAGMA version DROP TABLE zz_govpr2_t",
            "SET threads = 4 DROP TABLE zz_govpr2_t",
            "DESCRIBE (DROP TABLE zz_govpr2_t)",
            "DESCRIBE zz_govpr2_t `x`",
        ] {
            let output = run(dir, &["exec", "--profile", name, statement], &[]);
            let message = stderr(&output);
            assert!(
                !message.contains("CONNECTION_FAILED"),
                "{name}: {statement} must be refused before connecting: {message}"
            );
            assert!(
                message.contains(if read_only {
                    "READ_ONLY_VIOLATION"
                } else {
                    "DESTRUCTIVE_OPERATION_BLOCKED"
                }),
                "{name}: {statement} refusal code: {message}"
            );
        }
    }
}
