//! `voyager fmt` orders the root `call` key canonically without moving any of
//! the pre-existing keys.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn fmt_stdin(input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_voyager"))
        .arg("fmt")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn voyager fmt");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(input.as_bytes())
        .expect("write spec");
    child.wait_with_output().expect("wait for voyager fmt")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn fmt_puts_call_with_the_root_keys() {
    let call = fmt_stdin(
        r#"{"call":{"yield":["label"],"name":"db.labels"},"execution_mode":"explain","spec_version":1}"#,
    );
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    let text = stdout(&call);
    assert!(
        text.find("\"spec_version\": ").expect("version") < text.find("\"call\": ").expect("call"),
        "call key is not canonical:\n{text}"
    );

    // A document without a call keeps the pre-existing canonical order.
    let flat = fmt_stdin(
        r#"{"projections":[["expr",["lit",1],null]],"matches":[{"paths":[[["node","p",["Person"]]]]}],"spec_version":1}"#,
    );
    assert!(
        flat.status.success(),
        "{}",
        String::from_utf8_lossy(&flat.stderr)
    );
    let text = stdout(&flat);
    assert!(
        text.find("\"spec_version\": ").expect("version")
            < text.find("\"matches\": ").expect("matches")
            && text.find("\"matches\": ").expect("matches")
                < text.find("\"projections\": ").expect("projections"),
        "pre-existing keys moved:\n{text}"
    );

    // Formatting is idempotent: formatting its own output changes nothing.
    let once = fmt_stdin(&text);
    assert!(once.status.success());
    assert_eq!(stdout(&once), text);
}
