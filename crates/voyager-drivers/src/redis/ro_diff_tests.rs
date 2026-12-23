use super::*;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

mod legacy_5cd7a72 {
    use crate::error::{NetError, Result};

    pub(super) fn check_read_only_command(read_only: bool, args: &[&str]) -> Result<()> {
        if !read_only {
            return Ok(());
        }
        let command = args
            .first()
            .map(|command| command.to_ascii_uppercase())
            .unwrap_or_default();
        let allowed = matches!(
            command.as_str(),
            "GRAPH.RO_QUERY"
                | "GRAPH.EXPLAIN"
                | "PING"
                | "INFO"
                | "GRAPH.LIST"
                | "COMMAND"
                | "CLIENT"
        );
        if allowed {
            Ok(())
        } else {
            Err(NetError::ReadOnlyViolation(format!(
                "Redis command {command} is not allowed in read-only mode"
            )))
        }
    }

    pub(super) fn parse_falkordb_constraint_ok(query: &str) -> Result<bool> {
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            return Ok(false);
        };
        if !first.eq_ignore_ascii_case("GRAPH.CONSTRAINT") {
            return Ok(false);
        }
        let Some(action_tok) = tokens.get(1) else {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB GRAPH.CONSTRAINT command: {query}"
            )));
        };
        if !action_tok.eq_ignore_ascii_case("CREATE") && !action_tok.eq_ignore_ascii_case("DROP") {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB GRAPH.CONSTRAINT subcommand '{action_tok}': expected CREATE or DROP"
            )));
        }
        let (
            Some(&_graph),
            Some(&kind_tok),
            Some(&entity_tok),
            Some(&_label),
            Some(&props_kw),
            Some(&count_tok),
        ) = (
            tokens.get(2),
            tokens.get(3),
            tokens.get(4),
            tokens.get(5),
            tokens.get(6),
            tokens.get(7),
        )
        else {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB GRAPH.CONSTRAINT command syntax: {query}"
            )));
        };
        let kind = kind_tok.to_ascii_uppercase();
        if kind != "UNIQUE" && kind != "MANDATORY" {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB constraint kind '{kind_tok}': expected UNIQUE or MANDATORY"
            )));
        }
        let entity_type = entity_tok.to_ascii_uppercase();
        if entity_type != "NODE" && entity_type != "RELATIONSHIP" {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB constraint entity type '{entity_tok}': expected NODE or RELATIONSHIP"
            )));
        }
        if !props_kw.eq_ignore_ascii_case("PROPERTIES") {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB GRAPH.CONSTRAINT command (expected PROPERTIES): {query}"
            )));
        }
        let Ok(prop_count) = count_tok.parse::<usize>() else {
            return Err(NetError::SchemaError(format!(
                "Invalid FalkorDB constraint property count '{count_tok}': {query}"
            )));
        };
        let props = tokens.get(8..).unwrap_or_default();
        if prop_count == 0 || props.len() != prop_count {
            return Err(NetError::SchemaError(format!(
                "FalkorDB constraint expected {prop_count} properties, got {}: {query}",
                props.len()
            )));
        }
        Ok(true)
    }
}

#[derive(Deserialize)]
struct CorpusEntry {
    id: String,
    kind: String,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    name: Option<String>,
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

#[tokio::test]
async fn redis_ro_and_constraint_parser_matches_frozen_base_corpus() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let _server = listener.accept().await.unwrap().0;
    let std_client = client.into_std().unwrap();
    let probe = std_client.try_clone().unwrap();
    let stream = tokio::net::TcpStream::from_std(std_client).unwrap();
    let conn = RedisConnection {
        stream: NetStream::Plain(stream),
        socket_probe: Some(probe),
        buffer: BytesMut::new(),
        uri: ParsedUri::parse(&format!("falkordb://127.0.0.1:{}/zz_ro", addr.port())).unwrap(),
        is_valid: true,
        is_resp3: true,
        in_transaction: false,
        default_graph: "zz_ro".to_string(),
        server_info: HashMap::new(),
        query_timeout: None,
        graph_schemas: HashMap::new(),
        read_only: true,
    };

    for cmd in [
        "GRAPH.RO_QUERY",
        "GRAPH.QUERY",
        "GRAPH.EXPLAIN",
        "GRAPH.PROFILE",
        "GRAPH.CONSTRAINT",
        "PING",
    ] {
        let args = [cmd, "zz_ro", "RETURN 1"];
        assert_eq!(
            conn.check_read_only_command(&args).is_ok(),
            legacy_5cd7a72::check_read_only_command(true, &args).is_ok(),
            "RO command parity failed for {cmd}"
        );
    }

    let files = corpus_files();
    assert!(!files.is_empty());
    let mut checked = 0usize;
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: CorpusEntry = serde_json::from_str(trimmed).unwrap();
            if entry.kind == "ddl_identifier" && entry.op.as_deref() == Some("falkordb_constraint")
            {
                let cmd = entry.name.as_deref().unwrap_or("");
                let cur = parse_falkordb_constraint_command(cmd).map(|o| o.is_some());
                let base = legacy_5cd7a72::parse_falkordb_constraint_ok(cmd);
                assert_eq!(cur.is_ok(), base.is_ok(), "mismatch for {}", entry.id);
                if let (Ok(c), Ok(b)) = (cur, base) {
                    assert_eq!(c, b, "some/none mismatch for {}", entry.id);
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "must check at least one constraint case");
}
