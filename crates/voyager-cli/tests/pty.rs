//! PTY integration tests for TTY-only CLI rendering, color, and JSON discipline.

#![cfg(unix)]

use std::io::{Read as _, Write as _};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

fn run_in_pty(args: &[&str], set: &[(&str, &str)], remove: &[&str]) -> (i32, Vec<u8>) {
    run_in_pty_sized(args, set, remove, 160)
}

fn run_in_pty_sized(
    args: &[&str],
    set: &[(&str, &str)],
    remove: &[&str],
    cols: u16,
) -> (i32, Vec<u8>) {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_voyager"));
    for arg in args {
        command.arg(arg);
    }
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pty-home");
    std::fs::create_dir_all(&home).expect("create pty home");
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_CONFIG_HOME", home.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    command.env_remove("NO_COLOR");
    command.env_remove("CI");
    for (key, value) in set {
        command.env(key, value);
    }
    for key in remove {
        command.env_remove(key);
    }

    let mut child = pair.slave.spawn_command(command).expect("spawn in pty");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        bytes
    });
    let status = child.wait().expect("wait for pty child");
    let bytes = output.join().expect("join pty reader");
    (status.exit_code() as i32, bytes)
}

fn run_in_pty_with_input(
    args: &[&str],
    set: &[(&str, &str)],
    remove: &[&str],
    input: &[u8],
) -> (i32, Vec<u8>) {
    run_in_pty_with_input_at(args, None, set, remove, input)
}

fn run_in_pty_with_input_at(
    args: &[&str],
    cwd: Option<&std::path::Path>,
    set: &[(&str, &str)],
    remove: &[&str],
    input: &[u8],
) -> (i32, Vec<u8>) {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 160,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_voyager"));
    for arg in args {
        command.arg(arg);
    }
    if let Some(cwd) = cwd {
        command.cwd(cwd);
    }
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pty-home");
    std::fs::create_dir_all(&home).expect("create pty home");
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_CONFIG_HOME", home.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    command.env_remove("NO_COLOR");
    command.env_remove("CI");
    for (key, value) in set {
        command.env(key, value);
    }
    for key in remove {
        command.env_remove(key);
    }

    let mut child = pair.slave.spawn_command(command).expect("spawn in pty");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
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

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut observed = Vec::new();
    while std::time::Instant::now() < deadline {
        match receiver.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(chunk) => {
                observed.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&observed).contains("[y/N]") {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    writer.write_all(input).expect("write prompt answer");
    writer.flush().expect("flush prompt answer");

    let status = child.wait().expect("wait for pty child");
    let bytes = output.join().expect("join pty reader");
    (status.exit_code() as i32, bytes)
}

fn contains_escape(bytes: &[u8]) -> bool {
    bytes.contains(&0x1b)
}

fn contains_carriage_return(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'))
}

fn contains_spinner(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
        .iter()
        .any(|frame| text.contains(frame))
}

fn run_in_pty_sigint_on_spinner(args: &[&str]) -> (i32, Vec<u8>) {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 160,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_voyager"));
    for arg in args {
        command.arg(arg);
    }
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pty-home");
    std::fs::create_dir_all(&home).expect("create pty home");
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_CONFIG_HOME", home.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    command.env_remove("NO_COLOR");
    command.env_remove("CI");

    let mut child = pair.slave.spawn_command(command).expect("spawn in pty");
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

    // Wait until a spinner frame is on the wire, then interrupt the process.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut observed = Vec::new();
    while std::time::Instant::now() < deadline {
        match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(chunk) => {
                observed.extend_from_slice(&chunk);
                if contains_spinner(&observed) {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let pid = child.process_id().expect("pty child pid");
    let signaled = std::process::Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status();
    assert!(signaled.is_ok_and(|status| status.success()), "send SIGINT");
    let status = child.wait().expect("wait for pty child");
    let bytes = output.join().expect("join pty reader");
    (status.exit_code() as i32, bytes)
}

#[test]
fn shell_bad_timeout_fails_before_connecting() {
    let (code, bytes) = run_in_pty(
        &[
            "shell",
            "--uri",
            "bolt://127.0.0.1:1",
            "--timeout",
            "nope",
            "-f",
            "json",
        ],
        &[],
        &[],
    );
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(code, 2, "bad timeout must be a usage error: {text}");
    let payload: serde_json::Value = text
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .and_then(|line| serde_json::from_str(line.trim()).ok())
        .unwrap_or_else(|| panic!("expected a JSON error object, got: {text}"));
    assert_eq!(payload["code"], "INVALID_INPUT", "{text}");
    assert_eq!(payload["context"]["command"], "shell", "{text}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|message| message.contains("--timeout")),
        "{text}"
    );
    assert!(!text.contains("Failed to connect"), "{text}");
}

#[test]
fn json_mode_on_a_tty_emits_no_esc_cr_or_spinner_bytes() {
    // Port 1 refuses quickly, so this reaches the spinner path without a live server.
    let (code, bytes) = run_in_pty(
        &["doctor", "--uri", "bolt://127.0.0.1:1", "--format", "json"],
        &[],
        &[],
    );
    assert_eq!(code, 3, "{}", String::from_utf8_lossy(&bytes));
    assert!(
        !contains_escape(&bytes),
        "JSON mode emitted ESC on a TTY: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !contains_carriage_return(&bytes),
        "JSON mode emitted CR on a TTY: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !contains_spinner(&bytes),
        "JSON mode emitted spinner frames on a TTY: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    let text = String::from_utf8_lossy(&bytes);
    let json_line = text
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .expect("JSON error object on stderr");
    let _: serde_json::Value = serde_json::from_str(json_line).expect("parse JSON error object");
}

#[test]
fn text_mode_on_a_tty_renders_unicode_tables() {
    let (code, bytes) = run_in_pty(&["doctor"], &[], &[]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains('┌'), "{text}");
    assert!(text.contains('│'), "{text}");
    assert!(text.contains("voyager-ogm"), "{text}");
}

#[test]
fn no_color_and_color_never_strip_color_on_a_tty() {
    let (default_code, default_bytes) = run_in_pty(&["doctor"], &[], &[]);
    assert_eq!(default_code, 0);
    assert!(
        contains_escape(&default_bytes),
        "expected color on a TTY by default: {:?}",
        String::from_utf8_lossy(&default_bytes)
    );

    let (no_color_code, no_color_bytes) = run_in_pty(&["doctor"], &[("NO_COLOR", "1")], &[]);
    assert_eq!(no_color_code, 0);
    assert!(
        !contains_escape(&no_color_bytes),
        "NO_COLOR must strip ANSI: {:?}",
        String::from_utf8_lossy(&no_color_bytes)
    );

    let (never_code, never_bytes) = run_in_pty(&["doctor", "--color", "never"], &[], &[]);
    assert_eq!(never_code, 0);
    assert!(
        !contains_escape(&never_bytes),
        "--color never must strip ANSI: {:?}",
        String::from_utf8_lossy(&never_bytes)
    );
}

#[test]
fn sigint_during_a_spinner_exits_130_and_clears_the_line() {
    // A black-holed address keeps the connection check pending while the spinner runs.
    let (code, bytes) =
        run_in_pty_sigint_on_spinner(&["doctor", "--uri", "bolt://10.255.255.1:7687"]);
    assert_eq!(
        code,
        130,
        "Ctrl-C must exit 130: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        contains_spinner(&bytes),
        "expected an active spinner before SIGINT: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    let text = String::from_utf8_lossy(&bytes);
    let error_at = text
        .find("cancelled by user (CANCELLED)")
        .unwrap_or_else(|| panic!("missing cancellation error: {text:?}"));
    let last_clear = text
        .rfind("\r\u{1b}[2K")
        .unwrap_or_else(|| panic!("spinner line was not cleared: {text:?}"));
    assert!(
        last_clear < error_at,
        "spinner must be cleared before the error line: {text:?}"
    );
}

#[test]
fn declining_init_overwrite_is_a_clean_cancel() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("pty-init-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create init target");
    let config = dir.join("voyager.toml");
    std::fs::write(&config, "original\n").expect("write original config");

    let (code, bytes) = run_in_pty_with_input(
        &["init", "--dir", dir.to_str().expect("dir path")],
        &[],
        &[],
        b"n\n",
    );
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(code, 0, "declining a prompt must exit 0: {text}");
    assert!(text.contains("Cancelled"), "missing cancel message: {text}");
    assert_eq!(
        std::fs::read_to_string(&config).expect("read original config"),
        "original\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn pty_scratch(name: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("pty-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create pty scratch dir");
    dir
}

/// Runs a prompting command on a real terminal, answers no, and asserts the clean cancel.
fn decline_prompt_in_cwd(name: &str, args: &[&str]) -> (String, std::path::PathBuf) {
    let root = pty_scratch(name);
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("create pty home");
    let home_str = home.to_str().expect("home path").to_string();
    let (code, bytes) = run_in_pty_with_input_at(
        args,
        Some(&root),
        &[
            ("HOME", home_str.as_str()),
            ("XDG_CONFIG_HOME", home_str.as_str()),
        ],
        &[],
        b"n\n",
    );
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(code, 0, "declining a prompt must exit 0: {text}");
    assert!(text.contains("Cancelled"), "missing cancel message: {text}");
    (text, home)
}

#[test]
fn declining_trust_is_a_clean_cancel() {
    let root = pty_scratch("trust-decline");
    std::fs::write(
        root.join("voyager.toml"),
        "[project]\nschema_command = \"echo ok\"\n",
    )
    .expect("write voyager.toml");
    let (_, home) = decline_prompt_in_cwd("trust-decline", &["trust"]);
    assert!(
        !home.join("voyager/trusted.toml").exists()
            && !home.join(".config/voyager/trusted.toml").exists(),
        "a declined prompt must not write the trust store"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn declining_downgrade_is_a_clean_cancel() {
    let root = pty_scratch("downgrade-decline");
    let migrations = root.join("migrations");
    std::fs::create_dir_all(&migrations).expect("create migrations dir");
    let migrations = migrations.to_str().expect("migrations path").to_string();
    decline_prompt_in_cwd(
        "downgrade-decline",
        &[
            "migrate",
            "downgrade",
            "--uri",
            "bolt://127.0.0.1:1",
            "--dir",
            &migrations,
            "--to",
            "base",
        ],
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn declining_unlock_force_is_a_clean_cancel() {
    let root = pty_scratch("unlock-decline");
    decline_prompt_in_cwd(
        "unlock-decline",
        &[
            "migrate",
            "unlock",
            "--uri",
            "bolt://127.0.0.1:1",
            "--force",
        ],
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn declining_progress_clear_is_a_clean_cancel() {
    let root = pty_scratch("progress-decline");
    decline_prompt_in_cwd(
        "progress-decline",
        &[
            "migrate",
            "progress",
            "clear",
            "--uri",
            "bolt://127.0.0.1:1",
        ],
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn errors_multiline_example_stays_inside_the_table() {
    let (code, bytes) = run_in_pty(&["errors", "FMT_CHECK_FAILED"], &[], &[]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains('┌'), "{text}");
    for line in text.lines().filter(|line| !line.is_empty()) {
        assert!(
            line.starts_with('┌')
                || line.starts_with('├')
                || line.starts_with('└')
                || line.starts_with('│'),
            "line escaped the table: {line:?}"
        );
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[test]
fn exec_table_fits_narrow_tty_and_keeps_noninteractive_and_no_color_bytes() {
    use std::process::Command;
    use unicode_width::UnicodeWidthStr as _;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build stub runtime");
    let stub = runtime
        .block_on(voyager_drivers::BoltStubServer::start())
        .expect("start Bolt stub");
    let uri = format!("bolt://neo4j:test@{}", stub.addr());
    let args = ["exec", "--uri", &uri, "RETURN 1 AS n", "--format", "table"];

    let (code, bytes) = run_in_pty_sized(&args, &[], &[], 12);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let plain = strip_ansi(&String::from_utf8_lossy(&bytes));
    assert!(
        plain.contains('…'),
        "narrow exec table was not clipped: {plain}"
    );
    assert!(plain.contains("cells trunc"), "missing hint: {plain}");
    for line in plain.lines().filter(|line| !line.is_empty()) {
        assert!(
            line.width() <= 12,
            "narrow exec line overflowed ({} > 12): {line:?}",
            line.width()
        );
    }

    for (label, extra_args, env) in [
        ("non-interactive", vec!["--non-interactive"], Vec::new()),
        ("NO_COLOR", Vec::new(), vec![("NO_COLOR", "1")]),
    ] {
        let mut run_args = args.to_vec();
        run_args.extend(extra_args);
        let (code, bytes) = run_in_pty_sized(&run_args, &env, &[], 12);
        assert_eq!(code, 0, "{label}: {}", String::from_utf8_lossy(&bytes));
        let plain = strip_ansi(&String::from_utf8_lossy(&bytes));
        assert!(plain.contains("Alice"), "{label} lost full cell: {plain}");
        assert!(!plain.contains('…'), "{label} was clipped: {plain}");
        assert!(!plain.contains("cells truncated"), "{label} hint: {plain}");
    }

    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pty-home");
    std::fs::create_dir_all(&home).expect("create pty home");
    let output = Command::new(env!("CARGO_BIN_EXE_voyager"))
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("COLUMNS", "12")
        .env_remove("NO_COLOR")
        .env_remove("CI")
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .expect("run piped exec");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "name   age\nAlice  30\nBob    25\n",
        "piped exec output changed"
    );
}

#[test]
fn errors_tables_fit_narrow_tty() {
    use unicode_width::UnicodeWidthStr as _;

    let (code, bytes) = run_in_pty_sized(&["errors"], &[], &[], 40);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let plain = strip_ansi(&String::from_utf8_lossy(&bytes));
    assert!(
        plain.contains('…'),
        "narrow errors table was not clipped: {plain}"
    );
    assert!(plain.contains("cells truncated"), "missing hint: {plain}");
    for line in plain.lines().filter(|line| !line.is_empty()) {
        assert!(
            line.width() <= 40,
            "narrow errors line overflowed ({} > 40): {line:?}",
            line.width()
        );
    }

    let (code, bytes) = run_in_pty_sized(&["errors", "FMT_CHECK_FAILED"], &[], &[], 40);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&bytes));
    let plain = strip_ansi(&String::from_utf8_lossy(&bytes));
    assert!(
        plain.contains('…'),
        "narrow errors detail was not clipped: {plain}"
    );
    assert!(
        plain.contains("cells truncated"),
        "missing detail hint: {plain}"
    );
    for line in plain.lines().filter(|line| !line.is_empty()) {
        assert!(
            line.width() <= 40,
            "narrow errors detail overflowed ({} > 40): {line:?}",
            line.width()
        );
    }
}
