//! Golden byte-identity tests for non-interactive `voyager exec` output.

use std::path::PathBuf;
use std::process::Command;

use voyager_drivers::BoltStubServer;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

struct StubRuntime {
    stub: BoltStubServer,
    _runtime: tokio::runtime::Runtime,
}

impl StubRuntime {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build stub runtime");
        let stub = runtime
            .block_on(BoltStubServer::start())
            .expect("start Bolt stub server");
        Self {
            stub,
            _runtime: runtime,
        }
    }

    fn uri(&self) -> String {
        format!("bolt://neo4j:test@{}", self.stub.addr())
    }
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("golden-outputs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create golden scratch dir");
    dir
}

#[test]
fn golden_exec_table_json_csv_bytes() {
    let runtime = StubRuntime::start();
    let dir = scratch_dir("exec");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).expect("create home");
    let cases = [
        ("table", "name   age\nAlice  30\nBob    25\n"),
        (
            "json",
            "{\"engine\":\"neo4j\",\"protocol\":\"bolt\",\"columns\":[\"name\",\"age\"],\"rows\":[{\"name\":\"Alice\",\"age\":30},{\"name\":\"Bob\",\"age\":25}],\"row_count\":2,\"truncated\":false,\"warnings\":[],\"column_types\":[\"str\",\"int\"]}\n",
        ),
        (
            "jsonl",
            "{\"name\":\"Alice\",\"age\":30}\n{\"name\":\"Bob\",\"age\":25}\n",
        ),
        ("csv", "name,age\nAlice,30\nBob,25\n"),
    ];
    for (format, expected) in cases {
        let output = Command::new(bin())
            .args([
                "exec",
                "--uri",
                &runtime.uri(),
                "RETURN 1 AS n",
                "--format",
                format,
            ])
            .current_dir(&dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("COLUMNS", "12")
            .env_remove("VOYAGER_URI")
            .env_remove("VOYAGER_PROFILE")
            .env_remove("VOYAGER_DIALECT")
            .env_remove("NO_COLOR")
            .output()
            .expect("run voyager exec");
        assert!(
            output.status.success(),
            "{format} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = String::from_utf8(output.stdout).expect("utf8 stdout");
        assert_eq!(actual, expected, "{format} exec bytes");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
