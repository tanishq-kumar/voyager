//! Process-level golden byte tests for piped `voyager errors` output.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("golden-errors-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create golden errors scratch dir");
    dir
}

fn run_piped(dir: &PathBuf, home: &PathBuf, args: &[&str], columns: &str) -> Vec<u8> {
    let output = Command::new(bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("COLUMNS", columns)
        .env_remove("NO_COLOR")
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .expect("run voyager errors");
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{args:?} stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn golden_piped_errors_list_and_detail_bytes() {
    let dir = scratch_dir("piped");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).expect("create home");
    let list = include_str!("golden/errors_list.txt").as_bytes();
    let detail = include_str!("golden/errors_fmt_check_failed.txt").as_bytes();
    for columns in ["12", "200"] {
        assert_eq!(
            run_piped(&dir, &home, &["errors"], columns),
            list,
            "errors list bytes at COLUMNS={columns}"
        );
        assert_eq!(
            run_piped(&dir, &home, &["errors", "FMT_CHECK_FAILED"], columns),
            detail,
            "errors detail bytes at COLUMNS={columns}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
