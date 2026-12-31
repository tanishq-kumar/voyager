//! Comprehensive unit and regression tests for voyager-drivers URI parsing.

use voyager_drivers::config::{Auth, TlsMode};
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri};

#[test]
fn test_parse_bolt_standard_uri() {
    let uri = ParsedUri::parse("bolt://localhost:7687").expect("Failed to parse bolt URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri.host, "localhost");
    assert_eq!(uri.port, Some(7687));
    assert_eq!(uri.auth, Auth::None);
    assert_eq!(uri.tls, TlsMode::Disabled);
    assert_eq!(uri.database, None);
    assert_eq!(uri.socket_addr(), "localhost:7687");
}

#[test]
fn test_parse_bolt_with_auth_and_database() {
    let uri = ParsedUri::parse("neo4j://neo4j:secretPassword123@graph.prod.internal:7687/movies")
        .expect("Failed to parse neo4j URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri.host, "graph.prod.internal");
    assert_eq!(uri.port, Some(7687));
    assert_eq!(
        uri.auth,
        Auth::Basic {
            username: "neo4j".to_string(),
            password: "secretPassword123".to_string(),
            realm: None,
        }
    );
    assert_eq!(uri.database, Some("movies".to_string()));
    assert_eq!(uri.tls, TlsMode::Disabled);
}

#[test]
fn test_parse_bolt_tls_modes() {
    let uri_s = ParsedUri::parse("bolt+s://db.cloud.com").expect("Failed to parse bolt+s URI");
    assert_eq!(uri_s.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri_s.port, Some(7687)); // Default port fallback
    assert_eq!(uri_s.tls, TlsMode::Required);

    let uri_ssc =
        ParsedUri::parse("neo4j+ssc://localhost:7687").expect("Failed to parse neo4j+ssc URI");
    assert_eq!(uri_ssc.tls, TlsMode::SelfSigned);
}

#[test]
fn test_parse_memgraph_uri() {
    let uri = ParsedUri::parse("memgraph://localhost:7687").expect("Failed to parse memgraph URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri.host, "localhost");
    assert_eq!(uri.port, Some(7687));
    assert_eq!(uri.tls, TlsMode::Disabled);

    let uri_s =
        ParsedUri::parse("memgraph+s://mg.prod.com:7687").expect("Failed to parse memgraph+s URI");
    assert_eq!(uri_s.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri_s.tls, TlsMode::Required);
}

#[test]
fn test_parse_postgresql_uri() {
    let uri =
        ParsedUri::parse("postgresql://postgres:mysecret@127.0.0.1:5432/age_graph?sslmode=require")
            .expect("Failed to parse postgresql URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Postgres);
    assert_eq!(uri.host, "127.0.0.1");
    assert_eq!(uri.port, Some(5432));
    assert_eq!(
        uri.auth,
        Auth::Basic {
            username: "postgres".to_string(),
            password: "mysecret".to_string(),
            realm: None,
        }
    );
    assert_eq!(uri.database, Some("age_graph".to_string()));
    assert_eq!(uri.tls, TlsMode::Required);
}

#[test]
fn test_parse_age_uri() {
    let uri = ParsedUri::parse("age://postgres:mysecret@localhost:5455/demo_graph")
        .expect("Failed to parse age URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Postgres);
    assert_eq!(uri.host, "localhost");
    assert_eq!(uri.port, Some(5455));
    assert_eq!(uri.database, Some("demo_graph".to_string()));
}

#[test]
fn test_parse_redis_and_falkordb_uri() {
    let uri = ParsedUri::parse("falkordb://:redispass@localhost:6379?graph=social_network")
        .expect("Failed to parse falkordb URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Redis);
    assert_eq!(uri.host, "localhost");
    assert_eq!(uri.port, Some(6379));
    assert_eq!(
        uri.auth,
        Auth::Basic {
            username: "".to_string(),
            password: "redispass".to_string(),
            realm: None,
        }
    );
    assert_eq!(uri.database, Some("social_network".to_string()));
}

#[test]
fn test_parse_rediss_tls_uri() {
    let uri = ParsedUri::parse("rediss://redis.cloud.io:6380").expect("Failed to parse rediss URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Redis);
    assert_eq!(uri.tls, TlsMode::Required);
    assert_eq!(uri.port, Some(6380));
}

#[test]
fn test_parse_duckdb_uri() {
    let uri_mem = ParsedUri::parse("duckdb://").expect("Failed to parse duckdb memory URI");
    assert_eq!(uri_mem.protocol, DatabaseProtocol::DuckDb);
    assert_eq!(uri_mem.database, None);

    let uri_file =
        ParsedUri::parse("duckdb://analytics.duckdb").expect("Failed to parse duckdb file URI");
    assert_eq!(uri_file.protocol, DatabaseProtocol::DuckDb);
    assert_eq!(uri_file.database, Some("analytics.duckdb".to_string()));
}

#[test]
fn test_parse_optional_prefixes() {
    let uri_voyager = ParsedUri::parse("voyager:bolt://localhost:7687")
        .expect("Failed to parse voyager:bolt URI");
    assert_eq!(uri_voyager.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri_voyager.backend_hint, None);

    let uri_native = ParsedUri::parse("voyager+native:bolt://localhost:7687")
        .expect("Failed to parse voyager+native URI");
    assert_eq!(uri_native.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri_native.backend_hint, Some("native".to_string()));

    let uri_bridge =
        ParsedUri::parse("voyager+bridge:postgresql://postgres:pass@localhost:5432/db")
            .expect("Failed to parse voyager+bridge URI");
    assert_eq!(uri_bridge.protocol, DatabaseProtocol::Postgres);
    assert_eq!(uri_bridge.backend_hint, Some("bridge".to_string()));

    let uri_vn = ParsedUri::parse("vn:falkordb://localhost:6379").expect("Failed to parse vn: URI");
    assert_eq!(uri_vn.protocol, DatabaseProtocol::Redis);
    assert_eq!(uri_vn.backend_hint, Some("native".to_string()));

    let uri_voy = ParsedUri::parse("voy:bolt://localhost:7687").expect("Failed to parse voy: URI");
    assert_eq!(uri_voy.protocol, DatabaseProtocol::Bolt);
    assert_eq!(uri_voy.backend_hint, Some("native".to_string()));
    assert_eq!(uri_voy.port, Some(7687));
}

#[test]
fn test_targets_falkordb_covers_schemes_and_documented_prefixes() {
    let prefixes = [
        "",
        "voyager:",
        "voyager+native:",
        "voyager+bridge:",
        "voyager-drivers:",
        "vn:",
        "voy:",
    ];
    for prefix in prefixes {
        for scheme in ["falkordb", "falkordbs"] {
            let raw = format!("{prefix}{scheme}://localhost:6379/g");
            let uri = ParsedUri::parse(&raw).expect("parse FalkorDB URI");
            assert!(uri.targets_falkordb(), "{raw}");
        }
    }
    for raw in [
        "redis://localhost:6379/g",
        "rediss://localhost:6379/g",
        "valkey://localhost:6379/g",
        "valkeys://localhost:6379/g",
        "bolt://localhost:7687",
        "postgresql://postgres@localhost:5432/db",
    ] {
        let uri = ParsedUri::parse(raw).expect("parse URI");
        assert!(!uri.targets_falkordb(), "{raw}");
    }
}

#[test]
fn test_postgres_graph_params_do_not_override_database() {
    // Apache AGE selects a graph inside the connected catalog; ?graph= / ?graph_name=
    // must not become the PostgreSQL database in the startup message.
    let uri = ParsedUri::parse(
        "postgresql://postgres:secret@127.0.0.1:5455/voyager_graph?graph=age_graph&sslmode=disable",
    )
    .expect("Failed to parse postgresql URI with graph parameter");
    assert_eq!(uri.protocol, DatabaseProtocol::Postgres);
    assert_eq!(uri.database, Some("voyager_graph".to_string()));
    assert_eq!(uri.params.get("graph"), Some(&"age_graph".to_string()));

    let uri = ParsedUri::parse(
        "age://postgres:secret@127.0.0.1:5455/voyager_graph?graph_name=tenant_graph",
    )
    .expect("Failed to parse age URI with graph_name parameter");
    assert_eq!(uri.database, Some("voyager_graph".to_string()));
    assert_eq!(
        uri.params.get("graph_name"),
        Some(&"tenant_graph".to_string())
    );
}

#[test]
fn test_redis_graph_param_still_selects_graph_database() {
    let uri = ParsedUri::parse("falkordb://localhost:6379?graph=social_network")
        .expect("Failed to parse falkordb URI");
    assert_eq!(uri.protocol, DatabaseProtocol::Redis);
    assert_eq!(uri.database, Some("social_network".to_string()));
}

#[test]
fn test_parse_invalid_uris() {
    assert!(ParsedUri::parse("").is_err());
    assert!(ParsedUri::parse("http://localhost:8080").is_err());
    assert!(ParsedUri::parse("mysql://root@localhost").is_err());
}

#[cfg(feature = "postgres")]
#[test]
fn test_parsed_uri_uses_age_table() {
    let cases = [
        ("age://postgres@localhost:5455/voyager_graph", true),
        ("age+s://postgres@localhost:5455/voyager_graph", true),
        ("age+ssc://postgres@localhost:5455/voyager_graph", true),
        ("voyager:age://postgres@localhost:5455/voyager_graph", true),
        (
            "voyager+native:age+s://postgres@localhost:5455/voyager_graph",
            true,
        ),
        (
            "postgresql://postgres@localhost:5456/voyager_graph?age",
            true,
        ),
        (
            "postgresql://postgres@localhost:5456/voyager_graph?age=1",
            true,
        ),
        (
            "postgresql://postgres@localhost:5456/voyager_graph?dialect=age",
            true,
        ),
        (
            "postgresql://postgres@localhost:5456/voyager_graph?graph=g",
            false,
        ),
        (
            "postgresql://postgres@localhost:5456/voyager_graph?graph_name=g",
            false,
        ),
        ("postgresql://postgres@localhost:5456/voyager_graph", false),
    ];

    for (raw, expected) in cases {
        let parsed = ParsedUri::parse(raw).expect("parse URI");
        assert_eq!(parsed.uses_age(), expected, "{raw}");
    }
}

#[test]
fn test_bridge_schemes_and_helpers() {
    let falkor = ParsedUri::parse("falkor://127.0.0.1:6379?graph=g1").expect("parse falkor://");
    assert_eq!(falkor.protocol, DatabaseProtocol::Redis);
    assert_eq!(falkor.scheme(), "falkor");
    assert_eq!(falkor.database.as_deref(), Some("g1"));
    assert_eq!(falkor.graph_name(), Some("g1"));
    assert!(falkor.targets_falkordb());

    let duck = ParsedUri::parse("duckdb://:memory:?read_only=true").expect("parse duckdb");
    assert_eq!(duck.protocol, DatabaseProtocol::DuckDb);
    assert_eq!(duck.scheme(), "duckdb");
    assert_eq!(duck.database, None);
    assert_eq!(
        duck.params.get("read_only").map(String::as_str),
        Some("true")
    );

    let duck_file = ParsedUri::parse("duckdb:///tmp/test.duckdb").expect("parse duckdb file");
    assert_eq!(duck_file.database.as_deref(), Some("/tmp/test.duckdb"));

    let relate = ParsedUri::parse("relate://my_db?graph=social").expect("parse relate");
    assert_eq!(relate.protocol, DatabaseProtocol::Relate);
    assert_eq!(relate.scheme(), "relate");
    assert_eq!(relate.database.as_deref(), Some("my_db"));
    assert_eq!(relate.graph_name(), Some("social"));

    let relatedb = ParsedUri::parse("relatedb:///var/lib/relate/db").expect("parse relatedb");
    assert_eq!(relatedb.protocol, DatabaseProtocol::Relate);
    assert_eq!(relatedb.scheme(), "relatedb");
    assert_eq!(relatedb.database.as_deref(), Some("/var/lib/relate/db"));

    let mock = ParsedUri::parse("mock://").expect("parse bare mock");
    assert_eq!(mock.protocol, DatabaseProtocol::Mock);
    assert_eq!(mock.scheme(), "mock");
    assert_eq!(mock.host, "localhost");

    assert!(ParsedUri::parse("duckdb://:memory:?tls=true").is_err());
    assert!(ParsedUri::parse("duckdb://:memory:?tls_server_name=x").is_err());
    assert!(ParsedUri::parse("duckdb://:memory:?tls_ca_file=/a.pem").is_err());
    assert!(ParsedUri::parse("relate:///tmp/db?tls=true").is_err());
    assert!(ParsedUri::parse("relate://:memory:?tls_server_name=x").is_err());
    assert!(ParsedUri::parse("mock://?tls=true").is_err());
    assert!(ParsedUri::parse("mock://?tls_server_name=x").is_err());
    assert!(ParsedUri::parse("MOCK://").is_ok());
    assert!(ParsedUri::parse("duckdb").is_ok());
}

#[test]
fn test_redis_logical_database_and_pg_multi_host_and_embedded_rules() {
    // Redis logical database: ?db=N wins; else all-digit /N path; graph_name unchanged.
    let p1 = ParsedUri::parse("redis://127.0.0.1:6379/3?graph=g").unwrap();
    assert_eq!(p1.logical_database(), Some(3));
    assert_eq!(p1.graph_name(), Some("g"));

    let p2 = ParsedUri::parse("redis://127.0.0.1:6379/3").unwrap();
    assert_eq!(p2.logical_database(), Some(3));
    assert_eq!(p2.graph_name(), Some("3"));

    let p3 = ParsedUri::parse("redis://127.0.0.1:6379/3?db=5").unwrap();
    assert_eq!(p3.logical_database(), Some(5));
    assert_eq!(p3.graph_name(), Some("3"));

    let p4 = ParsedUri::parse("redis://127.0.0.1:6379/g1?db=2").unwrap();
    assert_eq!(p4.logical_database(), Some(2));
    assert_eq!(p4.graph_name(), Some("g1"));

    let p5 = ParsedUri::parse("redis://127.0.0.1:6379/g1").unwrap();
    assert_eq!(p5.logical_database(), None);
    assert_eq!(p5.graph_name(), Some("g1"));

    for bad_db in [
        "redis://127.0.0.1:6379?db=abc",
        "redis://127.0.0.1:6379?db=-1",
        "redis://127.0.0.1:6379?db=",
        "redis://127.0.0.1:6379?db=+2",
        "redis://127.0.0.1:6379?db=4294967296",
    ] {
        let err = ParsedUri::parse(bad_db).unwrap_err();
        assert_eq!(err.code(), voyager_ogm::ErrorCode::InvalidUri, "{bad_db}");
    }

    // PostgreSQL multi-host authorities are refused; empty-host Unix socket URIs stay valid.
    for multi in [
        "postgresql://h1:1,h2:2/db",
        "postgresql://h1,h2/db",
        "postgresql://u:pw@h1,h2/db",
        "age://h1,h2/db",
    ] {
        let err = ParsedUri::parse(multi).unwrap_err();
        assert_eq!(err.code(), voyager_ogm::ErrorCode::InvalidUri, "{multi}");
    }
    let pg_sock1 = ParsedUri::parse("postgresql:///db").unwrap();
    assert_eq!(pg_sock1.database.as_deref(), Some("db"));
    let pg_sock2 = ParsedUri::parse("postgresql://u@/db?host=/var/run/postgresql").unwrap();
    assert_eq!(pg_sock2.database.as_deref(), Some("db"));
    assert_eq!(
        pg_sock2.params.get("host").map(String::as_str),
        Some("/var/run/postgresql")
    );

    // Embedded paths: raw '#' refused with '%23' hint; 100%.db preserved; %FF refused.
    for frag in [
        "duckdb:///abs/a#b.duckdb",
        "relate:///abs/a#b",
        "relatedb:///abs/a#b",
    ] {
        let err = ParsedUri::parse(frag).unwrap_err();
        assert_eq!(err.code(), voyager_ogm::ErrorCode::InvalidUri, "{frag}");
        assert!(err.to_string().contains("%23"), "{frag}: {err}");
    }
    assert_eq!(
        ParsedUri::parse("duckdb:///abs/100%.db")
            .unwrap()
            .database
            .as_deref(),
        Some("/abs/100%.db")
    );
    assert_eq!(
        ParsedUri::parse("relate:///abs/100%.db")
            .unwrap()
            .database
            .as_deref(),
        Some("/abs/100%.db")
    );
    assert!(ParsedUri::parse("duckdb:///abs/%FF.db").is_err());
    assert!(ParsedUri::parse("relate:///abs/%FF.db").is_err());
}
