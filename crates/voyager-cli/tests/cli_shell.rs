//! Non-interactive `voyager shell` invocation tests.

use std::process::{Command, Output, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn run_with_stdin(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run voyager")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn shell_env_file_failure_drops_the_shell_prefix_and_keeps_json_command() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("shell-env-file");
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    let missing = dir.join("missing.env");
    let missing = missing.to_string_lossy().to_string();

    let output = run_with_stdin(&[
        "shell",
        "--uri",
        "bolt://127.0.0.1:1",
        "--env-file",
        &missing,
    ]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let error = stderr(&output);
    assert!(error.contains("INVALID_PATH"), "{error}");
    assert!(error.contains("cannot read env file"), "{error}");
    assert!(
        !error.contains("error: shell:"),
        "shell env-file failure kept the shell: prefix: {error}"
    );
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let output = run_with_stdin(&[
        "shell",
        "-f",
        "json",
        "--uri",
        "bolt://127.0.0.1:1",
        "--env-file",
        &missing,
    ]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let error = stderr(&output);
    let payload: serde_json::Value = serde_json::from_str(error.trim()).expect("json stderr");
    assert_eq!(payload["code"], "INVALID_PATH", "{error}");
    assert_eq!(payload["context"]["command"], "shell", "{error}");
}

#[test]
fn shell_fails_fast_without_a_tty_and_points_at_exec() {
    let output = run_with_stdin(&["shell", "--uri", "bolt://127.0.0.1:1"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let error = stderr(&output);
    assert!(error.contains("interactive terminal"), "{error}");
    assert!(error.contains("voyager exec"), "{error}");
    assert!(error.contains("INVALID_INPUT"), "{error}");
    assert!(
        !error.contains("error: shell:"),
        "shell startup failure kept the shell: prefix: {error}"
    );
    assert!(
        output.stdout.is_empty(),
        "shell wrote to stdout before failing"
    );
}

#[cfg(unix)]
#[test]
fn shell_connect_failure_drops_the_shell_prefix() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::io::Read as _;

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 20,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("shell-connect-fail");
    std::fs::create_dir_all(&home).expect("create home");
    let mut command = CommandBuilder::new(bin());
    command.arg("shell");
    command.arg("--uri");
    command.arg("bolt://127.0.0.1:1");
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_DATA_HOME", home.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(command).expect("spawn shell");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    let status = child.wait().expect("wait for shell");
    let text = String::from_utf8_lossy(&bytes);
    assert!(!status.success(), "connect failure should fail: {text}");
    assert!(text.contains("Failed to connect"), "missing error: {text}");
    assert!(
        !text.contains("shell:"),
        "connect failure kept the shell: prefix: {text}"
    );
}

#[cfg(unix)]
#[test]
fn tab_completes_a_meta_command_in_the_shell() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::io::{Read as _, Write as _};
    use std::net::{TcpStream, ToSocketAddrs as _};

    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let reachable = (host.as_str(), 7687u16)
        .to_socket_addrs()
        .map(|addresses| {
            addresses.into_iter().any(|address| {
                TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500)).is_ok()
            })
        })
        .unwrap_or(false);
    if !reachable {
        eprintln!("[SKIP] Neo4j is not reachable on {host}:7687");
        return;
    }

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 160,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let mut command = CommandBuilder::new(bin());
    command.arg("shell");
    command.arg("--uri");
    command.arg(format!("bolt://neo4j:voyagerpass123@{host}:7687"));
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("shell-pty-home");
    std::fs::create_dir_all(&home).expect("create shell pty home");
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_DATA_HOME", home.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    command.env_remove("NO_COLOR");
    command.env_remove("CI");

    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("spawn shell in pty");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let chunk = buffer[..read].to_vec();
                    bytes.extend_from_slice(&chunk);
                    let _ = sender.send(chunk);
                }
                Err(_) => break,
            }
        }
        bytes
    });
    let mut writer = pair.master.take_writer().expect("pty writer");
    let start = std::time::Instant::now();
    let mut bytes = Vec::new();
    let mut prefix_at = None;
    let mut escape_at = None;
    let mut enter_at = None;
    let mut quit_at = None;
    let mut sent_quit = false;
    let mut timed_out = true;
    while start.elapsed() < std::time::Duration::from_secs(20) {
        match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(chunk) => {
                bytes.extend_from_slice(&chunk);
                if chunk.windows(4).any(|window| window == b"\x1b[6n") {
                    let _ = writer.write_all(b"\x1b[1;1R");
                    let _ = writer.flush();
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                timed_out = false;
                break;
            }
        }
        let saw_cursor_query = bytes.windows(4).any(|window| window == b"\x1b[6n");
        if prefix_at.is_none() && (saw_cursor_query || start.elapsed().as_secs() >= 2) {
            writer.write_all(b":he\t").expect("write completion prefix");
            writer.flush().expect("flush completion prefix");
            prefix_at = Some(std::time::Instant::now());
        }
        if prefix_at.is_some_and(|at| at.elapsed().as_millis() >= 600) && escape_at.is_none() {
            // Tab completes :he to :help and opens its argument menu; close the
            // menu so Enter submits the :help overview instead of accepting it.
            writer.write_all(b"\x1b").expect("close argument menu");
            writer.flush().expect("flush menu close");
            escape_at = Some(std::time::Instant::now());
        }
        if escape_at.is_some_and(|at| at.elapsed().as_millis() >= 250) && enter_at.is_none() {
            writer.write_all(b"\r").expect("submit completion");
            writer.flush().expect("flush completion");
            enter_at = Some(std::time::Instant::now());
        }
        if enter_at.is_some_and(|at| at.elapsed().as_millis() >= 700) && !sent_quit {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains("Meta-commands:")
                || enter_at.is_some_and(|at| at.elapsed().as_secs() >= 3)
            {
                writer.write_all(b":quit\r").expect("quit shell");
                writer.flush().expect("flush quit");
                sent_quit = true;
                quit_at = Some(std::time::Instant::now());
            }
        }
        if quit_at.is_some_and(|at| at.elapsed().as_millis() >= 1500) {
            timed_out = false;
            break;
        }
    }
    if timed_out && !sent_quit {
        let _ = child.kill();
    }
    let status = child.wait().expect("wait for shell");
    let bytes = output.join().expect("join pty reader");
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status.exit_code(), 0, "{text}");
    assert!(
        text.contains("Meta-commands:"),
        "Tab did not complete :help: {text}"
    );
    assert!(
        !text.contains("unknown meta-command `:he`"),
        "Tab submitted :he instead of completing it: {text}"
    );
}
