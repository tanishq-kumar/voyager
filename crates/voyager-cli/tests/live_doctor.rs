//! Live `doctor --uri` tests.
//!
//! Each test probes its TCP port first and returns without failing when the
//! database is not running, matching the `live_*` tests in `voyager-drivers`.
//! Start the containers with
//! `podman compose -f containers/compose.yaml up -d neo4j apache-age falkordb`,
//! or point the tests at another machine with `VOYAGER_TEST_HOST` (default
//! `127.0.0.1`).

use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Output};
use std::time::Duration;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

/// Host that runs the live databases: `VOYAGER_TEST_HOST`, or `127.0.0.1`.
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn live_doctor_checks_neo4j() {
    if !is_reachable(7687) {
        eprintln!("[SKIP] Live Neo4j is not reachable on {}:7687", host());
        return;
    }

    let output = Command::new(bin())
        .args([
            "doctor",
            "--uri",
            &format!("bolt://{}:7687", host()),
            "--username",
            "neo4j",
            "--password-env",
            "VOYAGER_NEO4J_PASSWORD",
        ])
        .env("VOYAGER_NEO4J_PASSWORD", "voyagerpass123")
        .output()
        .expect("run voyager doctor");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    assert!(text.contains("protocol: bolt (Bolt v"), "{text}");
    assert!(text.contains("server version: Neo4j"), "{text}");
    assert!(text.contains("dialect: cypher"), "{text}");
    assert!(
        text.contains("latency:") && text.contains("ping round trip"),
        "{text}"
    );
    assert!(text.contains("status: ok"), "{text}");
}

#[test]
fn live_doctor_checks_memgraph_without_credentials() {
    if !is_reachable(7688) {
        eprintln!("[SKIP] Live Memgraph is not reachable on {}:7688", host());
        return;
    }

    let output = Command::new(bin())
        .args(["doctor", "--uri", &format!("bolt://{}:7688", host())])
        .output()
        .expect("run voyager doctor");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    assert!(text.contains("protocol: bolt (Bolt v"), "{text}");
    assert!(text.contains("server version:"), "{text}");
    assert!(text.to_lowercase().contains("memgraph"), "{text}");
    assert!(text.contains("dialect: cypher"), "{text}");
    assert!(
        text.contains("latency:") && text.contains("ping round trip"),
        "{text}"
    );
    assert!(text.contains("status: ok"), "{text}");
}

#[test]
fn live_doctor_checks_falkordb_without_credentials() {
    if !is_reachable(6379) {
        eprintln!("[SKIP] Live FalkorDB is not reachable on {}:6379", host());
        return;
    }

    let output = Command::new(bin())
        .args(["doctor", "--uri", &format!("redis://{}:6379", host())])
        .output()
        .expect("run voyager doctor");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    assert!(text.contains("protocol: redis (Redis/RESP"), "{text}");
    assert!(text.contains("server version:"), "{text}");
    assert!(text.contains("dialect: falkordb"), "{text}");
    assert!(
        text.contains("latency:") && text.contains("ping round trip"),
        "{text}"
    );
    assert!(text.contains("status: ok"), "{text}");
}

#[test]
fn live_doctor_checks_apache_age() {
    if !is_reachable(5455) {
        eprintln!("[SKIP] Live Apache AGE is not reachable on {}:5455", host());
        return;
    }

    let output = Command::new(bin())
        .args([
            "doctor",
            "--uri",
            &format!(
                "age://postgres:voyagerpass123@{}:5455/voyager_graph",
                host()
            ),
        ])
        .output()
        .expect("run voyager doctor");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    assert!(
        text.contains("protocol: postgres (PostgreSQL wire"),
        "{text}"
    );
    assert!(text.contains("server version: 18"), "{text}");
    assert!(text.contains("database: voyager_graph"), "{text}");
    assert!(text.contains("dialect: age"), "{text}");
    assert!(
        text.contains("latency:") && text.contains("ping round trip"),
        "{text}"
    );
    assert!(text.contains("status: ok"), "{text}");
}

#[test]
fn live_doctor_checks_postgresql_19() {
    if !is_reachable(5456) {
        eprintln!(
            "[SKIP] Live PostgreSQL 19 is not reachable on {}:5456",
            host()
        );
        return;
    }

    let output = Command::new(bin())
        .args([
            "doctor",
            "--uri",
            &format!(
                "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
                host()
            ),
        ])
        .output()
        .expect("run voyager doctor");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    assert!(
        text.contains("protocol: postgres (PostgreSQL wire"),
        "{text}"
    );
    assert!(text.contains("server version: 19"), "{text}");
    assert!(text.contains("database: voyager_graph"), "{text}");
    assert!(text.contains("dialect: sql_pgq"), "{text}");
    assert!(
        text.contains("latency:") && text.contains("ping round trip"),
        "{text}"
    );
    assert!(text.contains("status: ok"), "{text}");
}

/// The TLS test CA: `VOYAGER_TEST_TLS_CA`, or `containers/tls/certs/ca.crt`.
fn tls_ca() -> Option<String> {
    let path = std::env::var_os("VOYAGER_TEST_TLS_CA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../containers/tls/certs/ca.crt")
        });
    path.is_file().then(|| path.display().to_string())
}

#[test]
fn live_doctor_checks_tls_endpoints() {
    if !cfg!(feature = "tls") {
        eprintln!("[SKIP] voyager-cli was built without the `tls` feature");
        return;
    }
    let Some(ca) = tls_ca() else {
        eprintln!("[SKIP] TLS test CA not found (containers/tls/gen-certs.sh)");
        return;
    };
    let h = host();
    let checks = [
        (
            7687,
            format!("bolt+s://neo4j:voyagerpass123@{h}:7687?tls_ca_file={ca}"),
            "protocol: bolt (Bolt v",
        ),
        (
            6380,
            format!("rediss://{h}:6380?tls_ca_file={ca}"),
            "protocol: redis (Redis/RESP",
        ),
        (
            5456,
            format!(
                "postgresql://postgres:voyagerpass123@{h}:5456/voyager_graph?sslmode=verify-full&sslrootcert={ca}"
            ),
            "protocol: postgres (PostgreSQL wire",
        ),
    ];
    for (port, uri, protocol) in checks {
        if !is_reachable(port) {
            eprintln!("[SKIP] {h}:{port} is not reachable");
            continue;
        }
        let output = Command::new(bin())
            .args(["doctor", "--uri", &uri])
            .output()
            .expect("run voyager doctor");
        assert!(output.status.success(), "{uri}: {}", stderr(&output));
        let text = stdout(&output);
        assert!(text.contains(protocol), "{text}");
        assert!(text.contains(" over TLS"), "{text}");
        assert!(text.contains("status: ok"), "{text}");
    }
}

#[test]
fn live_doctor_postgres_pgq_capability_on_5455_and_5456() {
    let h = host();

    // Port 5455 (AGE PostgreSQL without SQL/PGQ) -> warning POSTGRES_PGQ_UNSUPPORTED in text and JSON.
    if !is_reachable(5455) {
        eprintln!("[SKIP] {h}:5455 is not reachable");
    } else {
        let uri_5455 = format!("postgresql://postgres:voyagerpass123@{h}:5455/voyager_graph");
        let text_out = Command::new(bin())
            .args(["doctor", "--uri", &uri_5455])
            .output()
            .expect("run doctor on 5455 text");
        assert!(text_out.status.success(), "{}", stderr(&text_out));
        assert!(stdout(&text_out).contains("status: ok"));
        let err = stderr(&text_out);
        assert!(err.contains("POSTGRES_PGQ_UNSUPPORTED"), "{err}");
        assert!(err.contains("DuckPGQ"), "{err}");

        let json_out = Command::new(bin())
            .args(["doctor", "--uri", &uri_5455, "--format", "json"])
            .output()
            .expect("run doctor on 5455 json");
        assert!(json_out.status.success(), "{}", stderr(&json_out));
        let payload: serde_json::Value =
            serde_json::from_slice(&json_out.stdout).expect("doctor 5455 json");
        assert_eq!(payload["pgq_supported"], serde_json::Value::Bool(false));
        assert!(payload["server_version"].is_string(), "{payload}");
        let warnings = payload["warnings"].as_array().expect("warnings array");
        assert!(
            warnings
                .iter()
                .any(|w| w["code"] == "POSTGRES_PGQ_UNSUPPORTED" && w["severity"] == "warning"),
            "{payload}"
        );
    }

    // Port 5456 (PostgreSQL 19 beta3 with SQL/PGQ) -> no PGQ warning, pgq_supported == true.
    if !is_reachable(5456) {
        eprintln!("[SKIP] {h}:5456 is not reachable");
    } else {
        let uri_5456 = format!("postgresql://postgres:voyagerpass123@{h}:5456/voyager_graph");
        let text_out = Command::new(bin())
            .args(["doctor", "--uri", &uri_5456])
            .output()
            .expect("run doctor on 5456 text");
        assert!(text_out.status.success(), "{}", stderr(&text_out));
        assert!(stdout(&text_out).contains("status: ok"));
        assert!(
            !stderr(&text_out).contains("POSTGRES_PGQ_UNSUPPORTED"),
            "unexpected PGQ warning: {}",
            stderr(&text_out)
        );

        let json_out = Command::new(bin())
            .args(["doctor", "--uri", &uri_5456, "--format", "json"])
            .output()
            .expect("run doctor on 5456 json");
        assert!(json_out.status.success(), "{}", stderr(&json_out));
        let payload: serde_json::Value =
            serde_json::from_slice(&json_out.stdout).expect("doctor 5456 json");
        assert_eq!(payload["pgq_supported"], serde_json::Value::Bool(true));
        assert!(payload["server_version"].is_string(), "{payload}");
        assert_eq!(payload["warnings"].as_array().expect("warnings").len(), 0);
    }
}
