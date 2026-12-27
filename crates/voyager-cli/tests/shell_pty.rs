//! PTY tests for the interactive shell editor (multiline, paste, hints and cursor).

#![cfg(all(unix, feature = "shell"))]

use std::io::{Read as _, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use voyager_drivers::BoltStubServer;

const EXPECT_TIMEOUT: Duration = Duration::from_secs(15);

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

    fn run_count(&self) -> usize {
        self.stub.run_count()
    }

    fn rollback_count(&self) -> usize {
        self.stub.rollback_count()
    }
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("shell-pty-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create shell pty scratch dir");
    dir
}

struct SpawnSpec<'a> {
    uri: &'a str,
    name: &'a str,
    term: Option<&'a str>,
    extra_args: &'a [&'a str],
    extra_env: &'a [(&'a str, &'a str)],
    redirect_stderr: bool,
    cols: u16,
    cwd: Option<&'a Path>,
}

struct PtyShell {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    reader: Option<JoinHandle<Vec<u8>>>,
    seen: Vec<u8>,
    dsr_answered: usize,
    data_dir: PathBuf,
    scratch: PathBuf,
    stderr_path: Option<PathBuf>,
}

impl PtyShell {
    fn spawn(
        stub: &StubRuntime,
        name: &str,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        Self::spawn_with_term(stub, name, Some("xterm-256color"), extra_args, extra_env)
    }

    fn spawn_with_term(
        stub: &StubRuntime,
        name: &str,
        term: Option<&str>,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        Self::spawn_sized(stub, name, term, extra_args, extra_env, false, 120)
    }

    fn spawn_with_cols(
        stub: &StubRuntime,
        name: &str,
        cols: u16,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        Self::spawn_sized(
            stub,
            name,
            Some("xterm-256color"),
            extra_args,
            extra_env,
            false,
            cols,
        )
    }

    fn spawn_with_redirected_stderr(
        stub: &StubRuntime,
        name: &str,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        Self::spawn_sized(
            stub,
            name,
            Some("xterm-256color"),
            extra_args,
            extra_env,
            true,
            120,
        )
    }

    fn spawn_uri(uri: &str, name: &str, extra_args: &[&str], extra_env: &[(&str, &str)]) -> Self {
        Self::spawn_spec(SpawnSpec {
            uri,
            name,
            term: Some("xterm-256color"),
            extra_args,
            extra_env,
            redirect_stderr: false,
            cols: 120,
            cwd: None,
        })
    }

    fn spawn_in_dir(
        stub: &StubRuntime,
        name: &str,
        cwd: &Path,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        let uri = stub.uri();
        Self::spawn_spec(SpawnSpec {
            uri: &uri,
            name,
            term: Some("xterm-256color"),
            extra_args,
            extra_env,
            redirect_stderr: false,
            cols: 120,
            cwd: Some(cwd),
        })
    }

    fn spawn_sized(
        stub: &StubRuntime,
        name: &str,
        term: Option<&str>,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
        redirect_stderr: bool,
        cols: u16,
    ) -> Self {
        let uri = stub.uri();
        Self::spawn_spec(SpawnSpec {
            uri: &uri,
            name,
            term,
            extra_args,
            extra_env,
            redirect_stderr,
            cols,
            cwd: None,
        })
    }

    fn spawn_spec(spec: SpawnSpec<'_>) -> Self {
        let SpawnSpec {
            uri,
            name,
            term,
            extra_args,
            extra_env,
            redirect_stderr,
            cols,
            cwd,
        } = spec;
        let scratch = scratch_dir(name);
        let home = scratch.join("home");
        let data = scratch.join("data");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&data).expect("create data");

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");
        let stderr_path = redirect_stderr.then(|| scratch.join("stderr.txt"));
        let mut command = if let Some(path) = &stderr_path {
            let mut command = CommandBuilder::new("sh");
            command.arg("-c");
            command.arg(
                "bin=\"$0\"; uri=\"$1\"; err=\"$2\"; shift 2; exec \"$bin\" shell --uri \"$uri\" \"$@\" 2>\"$err\"",
            );
            command.arg(bin());
            command.arg(uri);
            command.arg(path);
            for arg in extra_args {
                command.arg(arg);
            }
            command
        } else {
            let mut command = CommandBuilder::new(bin());
            command.arg("shell");
            command.arg("--uri");
            command.arg(uri);
            for arg in extra_args {
                command.arg(arg);
            }
            command
        };
        if let Some(cwd) = cwd {
            command.cwd(cwd);
        }
        let home_text = home.to_string_lossy().to_string();
        let data_text = data.to_string_lossy().to_string();
        command.env("HOME", home_text.as_str());
        command.env("XDG_CONFIG_HOME", home_text.as_str());
        command.env("XDG_DATA_HOME", data_text.as_str());
        match term {
            Some(term) => {
                command.env("TERM", term);
            }
            None => {
                command.env_remove("TERM");
            }
        }
        command.env_remove("NO_COLOR");
        command.env_remove("CI");
        command.env_remove("DISPLAY");
        command.env_remove("WAYLAND_DISPLAY");
        for (key, value) in extra_env {
            command.env(key, value);
        }

        let child = pair.slave.spawn_command(command).expect("spawn shell");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let handle = thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        let chunk = buffer[..read].to_vec();
                        bytes.extend_from_slice(&chunk);
                        if tx.send(chunk).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            bytes
        });

        let mut shell = Self {
            child,
            writer,
            rx,
            reader: Some(handle),
            seen: Vec::new(),
            dsr_answered: 0,
            data_dir: data,
            scratch,
            stderr_path,
        };
        if shell.stderr_path.is_some() {
            assert!(
                shell.wait_for_stderr_file(&[b"voyager[", b"> "], EXPECT_TIMEOUT),
                "shell did not show a prompt on stderr: {}",
                shell.stderr_contents()
            );
        } else {
            assert!(
                shell.wait_for_text_sequence_since(0, &[b"voyager[", b"> "], EXPECT_TIMEOUT),
                "shell did not show a prompt: {}",
                shell.output()
            );
        }
        shell
    }

    fn wait_for_stderr_file(&mut self, needles: &[&[u8]], timeout: Duration) -> bool {
        let Some(path) = self.stderr_path.clone() else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        loop {
            let bytes = std::fs::read(&path).unwrap_or_default();
            let plain = strip_escape_sequences(&bytes);
            if needles
                .iter()
                .all(|needle| plain.windows(needle.len()).any(|window| window == *needle))
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let _ = self.pump(wait);
        }
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.seen).into_owned()
    }

    fn stderr_contents(&self) -> String {
        self.stderr_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    }

    fn pump(&mut self, timeout: Duration) -> bool {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => {
                self.seen.extend_from_slice(&chunk);
                let total_dsr = self
                    .seen
                    .windows(4)
                    .filter(|window| *window == b"\x1b[6n")
                    .count();
                while self.dsr_answered < total_dsr {
                    let _ = self.writer.write_all(b"\x1b[2;1R");
                    self.dsr_answered += 1;
                }
                let _ = self.writer.flush();
                true
            }
            Err(_) => false,
        }
    }

    fn write_input(&mut self, data: &[u8]) {
        self.writer.write_all(data).expect("write to shell pty");
        self.writer.flush().expect("flush shell pty");
    }

    fn wait_for_text_all_since(
        &mut self,
        mark: usize,
        needles: &[&[u8]],
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let plain = strip_escape_sequences(&self.seen[mark..]);
            if needles
                .iter()
                .all(|needle| plain.windows(needle.len()).any(|window| window == *needle))
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let _ = self.pump(wait);
        }
    }

    fn wait_for_text_sequence_since(
        &mut self,
        mark: usize,
        needles: &[&[u8]],
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let plain = strip_escape_sequences(&self.seen[mark..]);
            let mut rest = plain.as_slice();
            let mut matched = true;
            for needle in needles {
                if let Some(position) = rest
                    .windows(needle.len())
                    .position(|window| window == *needle)
                {
                    rest = &rest[position + needle.len()..];
                } else {
                    matched = false;
                    break;
                }
            }
            if matched {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let _ = self.pump(wait);
        }
    }

    fn send_expect_all(&mut self, data: &[u8], needles: &[&[u8]], timeout: Duration) -> Vec<u8> {
        let mark = self.seen.len();
        self.write_input(data);
        assert!(
            self.wait_for_text_all_since(mark, needles, timeout),
            "timed out waiting for {needles:?}; output: {}",
            self.output()
        );
        self.seen[mark..].to_vec()
    }

    fn send_expect(&mut self, data: &[u8], needle: &[u8], timeout: Duration) -> Vec<u8> {
        self.send_expect_all(data, &[needle], timeout)
    }

    fn send_expect_sequence(
        &mut self,
        data: &[u8],
        needles: &[&[u8]],
        timeout: Duration,
    ) -> Vec<u8> {
        let mark = self.seen.len();
        self.write_input(data);
        assert!(
            self.wait_for_text_sequence_since(mark, needles, timeout),
            "timed out waiting for {needles:?}; output: {}",
            self.output()
        );
        self.seen[mark..].to_vec()
    }

    fn submit(&mut self, data: &[u8], expected: &[u8]) -> Vec<u8> {
        let mark = self.seen.len();
        self.write_input(data);
        assert!(
            self.wait_for_text_sequence_since(mark, &[expected, b"voyager["], EXPECT_TIMEOUT),
            "timed out waiting for {:?} and the next prompt; output: {}",
            String::from_utf8_lossy(expected),
            self.output()
        );
        self.seen[mark..].to_vec()
    }

    fn finish(mut self, input: &[u8], timeout: Duration) -> (bool, String, String) {
        self.write_input(input);
        let deadline = Instant::now() + timeout;
        let mut exit = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                exit = Some(status);
                break;
            }
            let _ = self.pump(Duration::from_millis(50));
        }
        let exited_cleanly = exit.as_ref().is_some_and(|status| status.success());
        if exit.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        while let Ok(chunk) = self.rx.try_recv() {
            self.seen.extend_from_slice(&chunk);
        }
        let text = self.output();
        let history = history_text(&self.data_dir);
        let scratch = self.scratch.clone();
        drop(self);
        let _ = std::fs::remove_dir_all(&scratch);
        (exited_cleanly, text, history)
    }

    fn quit(self) -> (String, String) {
        let (clean, text, history) = self.finish(b":quit\r", EXPECT_TIMEOUT);
        assert!(clean, "shell did not quit cleanly: {text}");
        (text, history)
    }
}

fn strip_escape_sequences(bytes: &[u8]) -> Vec<u8> {
    let mut stripped = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            if index + 1 < bytes.len() && bytes[index + 1] == b'[' {
                let mut end = index + 2;
                while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                    end += 1;
                }
                index = (end + 1).min(bytes.len());
                continue;
            }
            if index + 1 < bytes.len() && bytes[index + 1] == b']' {
                let mut end = index + 2;
                while end < bytes.len() {
                    if bytes[end] == 0x07 {
                        end += 1;
                        break;
                    }
                    if bytes[end] == 0x1b && end + 1 < bytes.len() && bytes[end + 1] == b'\\' {
                        end += 2;
                        break;
                    }
                    end += 1;
                }
                index = end;
                continue;
            }
            index += 1;
            let mut end = index;
            while end < bytes.len() && (0x20..=0x2f).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() && (0x30..=0x7e).contains(&bytes[end]) {
                index = end + 1;
            }
            continue;
        }
        if bytes[index] != b'\r' {
            stripped.push(bytes[index]);
        }
        index += 1;
    }
    stripped
}

fn plain_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&strip_escape_sequences(bytes)).into_owned()
}

fn history_text(data_dir: &Path) -> String {
    let dir = data_dir.join("voyager");
    let mut files = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect::<Vec<_>>()
        .join("")
}

fn has_sgr_hint_dim(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|window| window == b"\x1b[2m")
}

fn send_expect_settled(shell: &mut PtyShell, data: &[u8], needle: &[u8]) -> Vec<u8> {
    let mark = shell.seen.len();
    shell.write_input(data);
    assert!(
        shell.wait_for_text_all_since(mark, &[needle], EXPECT_TIMEOUT),
        "timed out waiting for {:?}; output: {}",
        String::from_utf8_lossy(needle),
        shell.output()
    );
    while shell.pump(Duration::from_millis(100)) {}
    shell.seen[mark..].to_vec()
}

fn has_sgr_bright_white(bytes: &[u8]) -> bool {
    bytes.windows(5).any(|window| window == b"\x1b[97m")
}

fn has_non_reset_sgr(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == 0x1b && bytes[index + 1] == b'[' {
            let mut end = index + 2;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit() || matches!(bytes[end], b';' | b':' | b'?'))
            {
                end += 1;
            }
            if end < bytes.len() && bytes[end] == b'm' {
                let params = &bytes[index + 2..end];
                if params.iter().any(|byte| !matches!(*byte, b'0' | b';')) {
                    return true;
                }
                index = end + 1;
                continue;
            }
            index = end;
            continue;
        }
        index += 1;
    }
    false
}

#[test]
fn pty_inline_left_edits_ascii_and_multibyte() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "inline", &[], &[]);

    shell.send_expect(b"RETURN 10;", b"RETURN 10;", EXPECT_TIMEOUT);
    shell.send_expect(b"\x1b[D\x1b[D2", b"RETURN 120;", EXPECT_TIMEOUT);
    shell.submit(b"\r", b"Alice");

    shell.send_expect(
        "RETURN 'café';".as_bytes(),
        "RETURN 'café';".as_bytes(),
        EXPECT_TIMEOUT,
    );
    shell.send_expect(
        b"\x1b[D\x1b[D\x1b[D2",
        "RETURN 'caf2é';".as_bytes(),
        EXPECT_TIMEOUT,
    );
    shell.submit(b"\r", b"Alice");

    let history = shell.quit().1;
    assert!(
        history.contains("RETURN 120;\n"),
        "ASCII edit was not saved: {history:?}"
    );
    assert!(
        history.contains("RETURN 'caf2é';\n"),
        "multibyte edit was not saved: {history:?}"
    );
}

#[test]
fn pty_multiline_continuation_and_up_edit_line_one() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "multiline", &[], &[]);
    let runs_before = stub.run_count();

    shell.send_expect(b"RETURN 2 +", b"RETURN 2 +", EXPECT_TIMEOUT);
    let continuation = shell.send_expect(b"\r", b"                     ... ", EXPECT_TIMEOUT);
    let text = String::from_utf8_lossy(&continuation);
    assert!(
        text.contains("                     ... "),
        "continuation indicator was not aligned under the primary prompt: {}",
        shell.output()
    );
    assert_eq!(
        text.matches("voyager[").count(),
        1,
        "primary prompt was repeated: {}",
        shell.output()
    );
    assert_eq!(
        stub.run_count(),
        runs_before,
        "Enter on an incomplete statement executed it"
    );

    shell.send_expect(b"1", b"... 1", EXPECT_TIMEOUT);
    shell.send_expect_all(
        b"\x1b[A\x05 3\x1b[B\x05;",
        &[b"RETURN 2 + 3", b"1;"],
        EXPECT_TIMEOUT,
    );
    assert_eq!(
        stub.run_count(),
        runs_before,
        "typing the terminator executed the statement before Enter"
    );
    shell.submit(b"\r", b"Alice");
    assert_eq!(stub.run_count(), runs_before + 1);

    let history = shell.quit().1;
    assert!(
        history.contains("RETURN 2 + 3<\\n>1;"),
        "multiline history entry is missing the line-1 edit: {history:?}"
    );
    assert_eq!(
        history.matches("<\\n>").count(),
        1,
        "multiline statement was split into several entries: {history:?}"
    );
}

#[test]
fn pty_bracketed_multiline_paste_runs_only_on_submit_and_keeps_all_lines() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "paste", &[], &[]);
    assert!(
        shell.seen.windows(8).any(|window| window == b"\x1b[?2004h"),
        "bracketed paste was not enabled at startup: {}",
        shell.output()
    );
    assert!(
        shell.seen.windows(6).any(|window| window == b"\x1b]133;"),
        "OSC 133 click markers were not enabled at startup: {}",
        shell.output()
    );
    let runs_before = stub.run_count();

    let pasted = shell.send_expect_all(
        b"\x1b[200~RETURN\n42;\x1b[201~",
        &[b"RETURN", b"42;", b"                     ... "],
        EXPECT_TIMEOUT,
    );
    assert_eq!(
        stub.run_count(),
        runs_before,
        "paste executed before submit"
    );
    let pasted_text = plain_text(&pasted);
    assert!(
        pasted_text.contains("RETURN") && pasted_text.contains("42;"),
        "pasted lines were lost: {}",
        shell.output()
    );
    assert!(
        pasted_text.contains("                     ... "),
        "pasted multiline text did not show a continuation prompt: {}",
        shell.output()
    );

    shell.submit(b"\r", b"Alice");
    assert_eq!(stub.run_count(), runs_before + 1);
    let history = shell.quit().1;
    assert!(
        history.contains("RETURN<\\n>42;"),
        "pasted multiline statement lost a line: {history:?}"
    );
}

#[test]
fn pty_datatype_row_shows_on_result_and_datatypes_off_removes_it() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "datatypes", &[], &[]);

    let shown = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let plain = plain_text(&shown);
    assert!(plain.contains("│ name "), "{plain}");
    assert!(plain.contains("│ str "), "{plain}");
    assert!(plain.contains("│ int "), "{plain}");
    assert!(plain.contains("│  30 │"), "{plain}");
    assert!(
        shown
            .windows(b"\x1b[2mstr".len())
            .any(|window| window == b"\x1b[2mstr"),
        "datatype row was not dimmed: {plain}"
    );

    let off = shell.submit(b":datatypes off\r", b"datatypes: off");
    assert!(plain_text(&off).contains("datatypes: off"));
    let hidden = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let hidden_plain = plain_text(&hidden);
    assert!(!hidden_plain.contains("│ str"), "{hidden_plain}");
    assert!(!hidden_plain.contains("│ int"), "{hidden_plain}");
    assert!(hidden_plain.contains('├'), "{hidden_plain}");
    shell.quit();
}

#[test]
fn pty_expanded_record_view_and_history_search() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "expanded-history", &[], &[]);

    let table = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    assert!(plain_text(&table).contains('┌'));
    let on = shell.submit(b":expanded on\r", b"expanded: on");
    assert!(plain_text(&on).contains("expanded: on"));
    let records = shell.submit(b"RETURN 1 AS n;\r", b"RECORD 1");
    let records_text = plain_text(&records);
    assert!(records_text.contains("RECORD 1"), "{records_text}");
    assert!(!records_text.contains('┌'), "{records_text}");
    let off = shell.submit(b":expanded off\r", b"expanded: off");
    assert!(plain_text(&off).contains("expanded: off"));

    let all = shell.submit(b":history\r", b"2: :expanded on");
    let history_text = plain_text(&all);
    assert!(history_text.contains("2: :expanded on"), "{history_text}");
    assert!(history_text.contains("3: RETURN 1 AS n;"), "{history_text}");
    assert!(history_text.contains("4: :expanded off"), "{history_text}");
    assert!(
        !history_text.contains("1: RETURN 1 AS n;"),
        "duplicate history entry was listed twice: {history_text}"
    );
    let filtered = shell.submit(b":history RETURN 1\r", b"3: RETURN 1 AS n;");
    let filtered_text = plain_text(&filtered);
    assert!(
        filtered_text.contains("3: RETURN 1 AS n;"),
        "{filtered_text}"
    );
    assert!(
        !filtered_text.contains("1: RETURN 1 AS n;"),
        "{filtered_text}"
    );
    assert!(!filtered_text.contains(":expanded on"), "{filtered_text}");

    let (_, history) = shell.quit();
    assert!(history.contains("RETURN 1 AS n;"), "{history:?}");
    assert!(!history.contains(":history"), "{history:?}");
}

#[test]
fn pty_history_dedupes_and_rerun_loads_statement_for_editing() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "rerun-history", &[], &[]);
    let runs = stub.run_count();

    let _ = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let _ = shell.submit(b":timing\r", b"timing: off");
    let _ = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    assert_eq!(stub.run_count(), runs + 2);

    let history = shell.submit(b":history\r", b"3: RETURN 1 AS n;");
    let history_text = plain_text(&history);
    assert!(history_text.contains("2: :timing"), "{history_text}");
    assert!(history_text.contains("3: RETURN 1 AS n;"), "{history_text}");
    assert!(
        !history_text.contains("1: RETURN 1 AS n;"),
        "{history_text}"
    );

    let loaded = shell.send_expect(b":rerun 3\r", b"RETURN 1 AS n;", EXPECT_TIMEOUT);
    let loaded_text = plain_text(&loaded);
    assert!(
        loaded_text.contains("RETURN 1 AS n;"),
        "rerun did not load the entry into the prompt: {loaded_text}"
    );
    assert_eq!(
        stub.run_count(),
        runs + 2,
        ":rerun executed the statement immediately"
    );

    let ran = shell.submit(b"\r", b"Alice");
    assert_eq!(
        stub.run_count(),
        runs + 3,
        "Enter on the rerun buffer did not execute the statement"
    );
    assert!(plain_text(&ran).contains("Alice"), "{}", shell.output());

    let (_, history) = shell.quit();
    assert!(history.contains("RETURN 1 AS n;"), "{history:?}");
    assert!(!history.contains(":rerun"), "{history:?}");
    assert!(!history.contains(":history"), "{history:?}");
}

#[test]
fn pty_history_hint_is_dim_and_not_bright_white() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "hint", &[], &[]);
    shell.submit(b"RETURN 'hint value';\r", b"Alice");

    let hinted = shell.send_expect(b"RETURN 'h", b"int value';", EXPECT_TIMEOUT);
    assert!(
        has_sgr_hint_dim(&hinted),
        "history hint is not dimmed: {}",
        shell.output()
    );
    assert!(
        !has_sgr_bright_white(&hinted),
        "history hint used bright white: {}",
        shell.output()
    );
    let hinted_text = plain_text(&hinted);
    assert!(
        hinted_text.contains("int value';"),
        "history hint did not appear: {}",
        shell.output()
    );

    let cleared =
        shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    assert!(
        String::from_utf8_lossy(&cleared).contains("input cleared"),
        "Ctrl-C did not clear the input: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_backspace_does_not_redraw_deleted_text_as_hint() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "backspace-hint", &[], &[]);
    shell.submit(b"RETURN 12345;\r", b"12345");

    let hinted = shell.send_expect(b"RETURN 12345", b"5;", EXPECT_TIMEOUT);
    assert!(
        has_sgr_hint_dim(&hinted),
        "forward typing lost the dim history hint: {}",
        shell.output()
    );

    let after = send_expect_settled(&mut shell, b"\x7f", b"RETURN 1234");
    assert!(
        !after
            .windows(b"\x1b[2m5;".len())
            .any(|window| window == b"\x1b[2m5;"),
        "Backspace redrew deleted text as a history hint: {}",
        shell.output()
    );
    assert!(
        !plain_text(&after).contains("5;"),
        "Backspace redrew deleted text as a history hint: {}",
        shell.output()
    );

    let retyped = shell.send_expect(b"5", b"5;", EXPECT_TIMEOUT);
    assert!(
        has_sgr_hint_dim(&retyped),
        "typing after a deletion lost the dim history hint: {}",
        shell.output()
    );

    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_delete_after_left_does_not_redraw_deleted_text_as_hint() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "delete-hint", &[], &[]);
    shell.submit(b"RETURN 12345;\r", b"12345");

    let hinted = shell.send_expect(b"RETURN 12345", b"5;", EXPECT_TIMEOUT);
    assert!(
        has_sgr_hint_dim(&hinted),
        "forward typing lost the dim history hint: {}",
        shell.output()
    );

    let _ = send_expect_settled(&mut shell, b"\x1b[D", b"RETURN 12345");
    let after = send_expect_settled(&mut shell, b"\x1b[3~", b"RETURN 1234");
    assert!(
        !after
            .windows(b"\x1b[2m5;".len())
            .any(|window| window == b"\x1b[2m5;"),
        "Delete redrew deleted text as a history hint: {}",
        shell.output()
    );
    assert!(
        !plain_text(&after).contains("5;"),
        "Delete redrew deleted text as a history hint: {}",
        shell.output()
    );

    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_ctrl_c_clears_the_whole_multiline_buffer() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "ctrlc", &[], &[]);
    let runs_before = stub.run_count();

    shell.send_expect(b"RETURN", b"RETURN", EXPECT_TIMEOUT);
    shell.send_expect(b"\r", b"                     ... ", EXPECT_TIMEOUT);
    shell.send_expect(b"1 +", b"... 1 +", EXPECT_TIMEOUT);
    let cleared =
        shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    assert!(
        String::from_utf8_lossy(&cleared).contains("input cleared"),
        "Ctrl-C did not clear the multiline input: {}",
        shell.output()
    );
    assert_eq!(
        stub.run_count(),
        runs_before,
        "Ctrl-C executed the cleared multiline statement"
    );

    shell.submit(b"RETURN 5;\r", b"Alice");
    assert_eq!(stub.run_count(), runs_before + 1);
    let history = shell.quit().1;
    assert_eq!(
        history, "RETURN 5;\n",
        "Ctrl-C left buffered multiline input behind: {history:?}"
    );
}

#[test]
fn pty_completion_menu_left_right_close_and_move_cursor() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "menu", &[], &[]);

    shell.send_expect(b":p", b":p", EXPECT_TIMEOUT);
    let menu = shell.send_expect_all(b"\t", &[b"rofile", b"arams"], EXPECT_TIMEOUT);
    let menu_text = plain_text(&menu);
    assert!(
        menu_text.contains("rofile") && menu_text.contains("arams"),
        "completion menu did not open: {}",
        shell.output()
    );
    shell.send_expect(b"\x1b[Cx", b":px", EXPECT_TIMEOUT);
    let output = shell.submit(b"\r", b"unknown meta-command `:px`");
    assert!(
        plain_text(&output).contains("unknown meta-command `:px`"),
        "Right did not close the menu and stay in the buffer: {}",
        shell.output()
    );

    shell.send_expect(b":p", b":p", EXPECT_TIMEOUT);
    shell.send_expect_all(b"\t", &[b"rofile", b"arams"], EXPECT_TIMEOUT);
    shell.send_expect(b"\x1b[Dx", b":xp", EXPECT_TIMEOUT);
    let output = shell.submit(b"\r", b"unknown meta-command `:xp`");
    assert!(
        plain_text(&output).contains("unknown meta-command `:xp`"),
        "Left did not close the menu and move the cursor in the buffer: {}",
        shell.output()
    );
    shell.quit();
}

fn assert_color_disabled(name: &str, args: &[&str], env: &[(&str, &str)]) {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, name, args, env);
    shell.submit(b"RETURN 'hint value';\r", b"Alice");
    let hinted = shell.send_expect(b"RETURN 'h", b"int value';", EXPECT_TIMEOUT);
    assert!(
        !has_sgr_hint_dim(&hinted) && !has_sgr_bright_white(&hinted),
        "hint emitted colour with colour disabled: {}",
        shell.output()
    );
    assert!(
        !has_non_reset_sgr(&shell.seen),
        "SGR colour was emitted with colour disabled: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.submit(b":help\r", b"Meta-commands:");
    assert!(
        !has_non_reset_sgr(&shell.seen),
        "help emitted SGR colour with colour disabled: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_color_never_and_no_color_each_emit_no_color_sgr() {
    assert_color_disabled("color-never", &["--color", "never"], &[]);
    assert_color_disabled("no-color", &[], &[("NO_COLOR", "1")]);
}

#[test]
fn pty_help_fits_a_narrow_terminal() {
    use unicode_width::UnicodeWidthStr as _;
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn_with_cols(&stub, "help-narrow", 50, &[], &[("COLUMNS", "50")]);
    let output = shell.submit(b":help\r", b"Meta-commands:");
    let text = plain_text(&output);
    let start = text.find("Meta-commands:").expect("help heading");
    let rest = &text[start..];
    let end = rest.find("voyager[").unwrap_or(rest.len());
    let help = &rest[..end];
    assert!(help.contains("Schema"), "{help}");
    assert!(help.contains("Editing"), "{help}");
    let mut checked = 0usize;
    for line in help.lines() {
        let line = line.trim_end();
        assert!(
            line.width() <= 50,
            "narrow help line exceeds 50 columns ({}): {line:?}",
            line.width()
        );
        checked += 1;
    }
    assert!(checked > 10, "narrow help output was too short: {help:?}");
    shell.quit();
}

#[test]
fn pty_help_for_one_command_and_unknown_name() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "help-one-command", &[], &[]);
    let format = shell.submit(b":help format\r", b"Arguments");
    let format_text = plain_text(&format);
    assert!(
        format_text.contains(":format [table|json|jsonl|csv]"),
        "{format_text}"
    );
    assert!(
        format_text.contains("Show or set the result format"),
        "{format_text}"
    );
    assert!(format_text.contains("Arguments"), "{format_text}");
    let colon = shell.submit(b":help :format\r", b"Arguments");
    let colon_text = plain_text(&colon);
    assert!(
        colon_text.contains(":format [table|json|jsonl|csv]"),
        "{colon_text}"
    );
    assert!(
        colon_text.contains("Show or set the result format"),
        "{colon_text}"
    );
    let unknown = shell.submit(b":help bogus\r", b"unknown meta-command `:bogus`");
    let unknown_text = plain_text(&unknown);
    assert!(
        unknown_text.contains("unknown meta-command `:bogus`"),
        "{unknown_text}"
    );
    assert!(!unknown_text.contains("Schema"), "{unknown_text}");
    assert!(!unknown_text.contains("Meta-commands:"), "{unknown_text}");
    shell.quit();
}

fn assert_dumb_term(name: &str, term: Option<&str>) {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn_with_term(&stub, name, term, &[], &[]);
    assert!(
        !shell.seen.windows(8).any(|window| window == b"\x1b[?2004h"),
        "bracketed paste was enabled for TERM {term:?}: {}",
        shell.output()
    );
    assert!(
        !shell.seen.windows(6).any(|window| window == b"\x1b]133;"),
        "OSC 133 click markers were enabled for TERM {term:?}: {}",
        shell.output()
    );
    shell.submit(b"RETURN 7;\r", b"Alice");
    assert!(
        !shell.seen.windows(8).any(|window| window == b"\x1b[?2004h"),
        "bracketed paste was enabled for TERM {term:?}: {}",
        shell.output()
    );
    assert!(
        !shell.seen.windows(6).any(|window| window == b"\x1b]133;"),
        "OSC 133 click markers were enabled for TERM {term:?}: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_dumb_and_unset_term_omit_bracketed_paste_and_osc133() {
    assert_dumb_term("term-dumb", Some("dumb"));
    assert_dumb_term("term-unset", None);
}

#[test]
fn pty_ctrl_d_on_empty_prompt_exits_and_rolls_back_transaction() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "ctrld-exit", &[], &[]);
    let runs_before = stub.run_count();
    shell.submit(b":begin\r", b"transaction: open");
    assert_eq!(stub.stub.begin_count(), 1, "BEGIN frame was not sent");

    let (clean, text, _history) = shell.finish(b"\x04", EXPECT_TIMEOUT);
    assert!(
        clean,
        "Ctrl-D on an empty prompt did not exit cleanly: {text}"
    );
    assert!(
        text.ends_with('\n'),
        "Ctrl-D exit did not terminate the prompt line with a newline: {text:?}"
    );
    let plain = plain_text(text.as_bytes());
    assert!(
        plain
            .lines()
            .any(|line| line == "warning: rolling back the open transaction"),
        "Ctrl-D did not print the rollback warning on its own line: {plain:?}"
    );
    assert_eq!(stub.run_count(), runs_before, "Ctrl-D executed a statement");
    assert_eq!(
        stub.rollback_count(),
        1,
        "Ctrl-D exit did not send a Bolt ROLLBACK frame"
    );
}

#[test]
fn pty_ctrl_d_keeps_unfinished_buffer_then_ctrl_c_and_ctrl_d_exit() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "ctrld-buffer", &[], &[]);
    let runs_before = stub.run_count();

    shell.send_expect(b"RETURN", b"RETURN", EXPECT_TIMEOUT);
    shell.send_expect(b"\r", b"                     ... ", EXPECT_TIMEOUT);

    let after_ctrl_d = shell.send_expect(b"\x041", b"... 1", EXPECT_TIMEOUT);
    assert!(
        plain_text(&after_ctrl_d).contains("... 1"),
        "Ctrl-D did not leave the unfinished buffer intact: {}",
        shell.output()
    );
    assert_eq!(
        stub.run_count(),
        runs_before,
        "Ctrl-D executed the unfinished statement"
    );

    let cleared =
        shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    assert!(
        String::from_utf8_lossy(&cleared).contains("input cleared"),
        "Ctrl-C did not clear the unfinished buffer: {}",
        shell.output()
    );
    let (clean, text, _history) = shell.finish(b"\x04", EXPECT_TIMEOUT);
    assert!(clean, "Ctrl-D after Ctrl-C did not exit cleanly: {text}");
    assert_eq!(
        stub.run_count(),
        runs_before,
        "clearing the buffer executed a statement"
    );
}

#[test]
fn pty_ctrl_d_deletes_mid_line_char() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "ctrld-edit", &[], &[]);

    shell.send_expect(b"RETURN 1a;", b"RETURN 1a;", EXPECT_TIMEOUT);
    let after_delete = shell.send_expect(b"\x1b[D\x1b[D\x04", b"RETURN 1;", EXPECT_TIMEOUT);
    assert!(
        plain_text(&after_delete).contains("RETURN 1;"),
        "Ctrl-D before the end of the line did not delete the character under the cursor: {}",
        shell.output()
    );
    shell.send_expect(b"2", b"RETURN 12;", EXPECT_TIMEOUT);
    shell.submit(b"\r", b"Alice");

    let history = shell.quit().1;
    assert_eq!(
        history, "RETURN 12;\n",
        "edited statement was not saved exactly: {history:?}"
    );
}

#[test]
fn pty_meta_suggestions_open_on_colon_without_tab() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "colon-menu", &[], &[]);

    let shown = shell.send_expect(b":", b":schema", EXPECT_TIMEOUT);
    let shown_text = plain_text(&shown);
    assert!(
        shown_text.contains("Print the cached live schema"),
        "the meta-command menu did not show descriptions on `:`: {}",
        shell.output()
    );

    let filtered = shell.send_expect(
        b"p",
        b"Show the active connection and settings",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&filtered).contains(":profile"),
        "typing did not filter the meta-command menu: {}",
        shell.output()
    );

    let mark = shell.seen.len();
    shell.write_input(b"zz");
    while shell.pump(Duration::from_millis(100)) {}
    let after_empty = plain_text(&shell.seen[mark..]);
    assert!(
        !after_empty.contains("NO RECORDS FOUND"),
        "the menu stayed visible with no matches: {}",
        shell.output()
    );

    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_right_accepts_meta_inline_hint() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-hint-right", &[], &[]);

    let hinted = shell.send_expect(
        b":he",
        b"Show this help or details for one command",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&hinted).contains(":help"),
        "the single meta match row was not shown: {}",
        shell.output()
    );
    let accepted = shell.send_expect(
        b"\x1b[C",
        b"Show this help or details for one command",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&accepted).contains(":help"),
        "Right did not accept the inline hint while keeping the menu row: {}",
        shell.output()
    );
    shell.submit(b"\r", b"Meta-commands:");
    shell.quit();
}

#[test]
fn pty_middle_delete_suppresses_meta_hint_until_growth() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-hint-middle-delete", &[], &[]);

    shell.send_expect(b":he", b":help", EXPECT_TIMEOUT);
    let _ = send_expect_settled(&mut shell, b"\x1b[D", b":he");
    let after = send_expect_settled(&mut shell, b"\x1b[3~", b":h");
    assert!(
        plain_text(&after).contains("Show this help or details for one command"),
        "the single meta match row was not kept after the delete: {}",
        shell.output()
    );
    // The inline hint is suppressed after the deletion, so Right must not
    // complete `:h`; typing `x` proves the buffer is still `:h`.
    let _ = send_expect_settled(&mut shell, b"\x1b[C", b":h");
    shell.send_expect(b"x", b":hx", EXPECT_TIMEOUT);
    let unknown = shell.submit(b"\r", b"unknown meta-command `:hx`");
    assert!(
        plain_text(&unknown).contains("unknown meta-command `:hx`"),
        "Right completed a suppressed meta hint after a deletion: {}",
        shell.output()
    );

    shell.send_expect(b":he", b"help", EXPECT_TIMEOUT);
    let _ = send_expect_settled(&mut shell, b"\x1b[D", b":he");
    let _ = send_expect_settled(&mut shell, b"\x1b[3~", b":h");
    let regrown = shell.send_expect(b"e", b":he", EXPECT_TIMEOUT);
    assert!(
        plain_text(&regrown).contains("Show this help or details for one command"),
        "typing after a middle-line deletion hid the single match row: {}",
        shell.output()
    );
    shell.submit(b"\x1b[C\r", b"Meta-commands:");
    shell.quit();
}

#[test]
fn pty_banner_is_written_to_stderr_and_keeps_json_stdout_clean() {
    let stub = StubRuntime::start();
    let mut shell =
        PtyShell::spawn_with_redirected_stderr(&stub, "banner-stderr", &["-f", "json"], &[]);

    let stdout_before = plain_text(&shell.seen);
    assert!(
        !stdout_before.contains("type :help for commands"),
        "banner was written to stdout: {stdout_before}"
    );
    assert!(
        !stdout_before.contains("| server "),
        "banner server line was written to stdout: {stdout_before}"
    );
    let stderr = shell.stderr_contents();
    assert!(
        stderr.contains("| neo4j | server ") && stderr.contains("type :help for commands"),
        "banner was not written to stderr: {stderr:?}"
    );

    let result = shell.send_expect(b"RETURN 1 AS n;\r", b"\"columns\"", EXPECT_TIMEOUT);
    let result_text = plain_text(&result);
    assert!(
        result_text.contains("{\"columns\":"),
        "JSON result missing from stdout: {result_text}"
    );
    shell.quit();
}

#[test]
fn pty_timeout_parse_failure_json_keeps_shell_command_context() {
    let stub = StubRuntime::start();
    let scratch = scratch_dir("timeout-json");
    let home = scratch.join("home");
    let data = scratch.join("data");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&data).expect("create data");
    let stderr_path = scratch.join("stderr.json");
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 20,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let mut command = CommandBuilder::new("sh");
    command.arg("-c");
    command.arg("exec \"$0\" shell --uri \"$1\" --timeout nope -f json 2>\"$2\"");
    command.arg(bin());
    command.arg(stub.uri());
    command.arg(stderr_path.to_string_lossy().to_string());
    command.env("HOME", home.to_string_lossy().to_string());
    command.env("XDG_DATA_HOME", data.to_string_lossy().to_string());
    command.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(command).expect("spawn shell");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    let status = child.wait().expect("wait for shell");
    let stderr = std::fs::read_to_string(&stderr_path).expect("read stderr");
    assert_eq!(status.exit_code(), 2, "stderr: {stderr}");
    let payload: serde_json::Value =
        serde_json::from_str(stderr.trim()).expect("stderr is one JSON object");
    assert_eq!(payload["code"], "INVALID_INPUT", "{stderr}");
    assert_eq!(payload["context"]["command"], "shell", "{stderr}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|message| message.contains("--timeout")),
        "{stderr}"
    );
}

fn type_meta_prefix(shell: &mut PtyShell, prefix: &str) {
    let mut typed = String::new();
    for ch in prefix.chars() {
        typed.push(ch);
        shell.send_expect(ch.to_string().as_bytes(), typed.as_bytes(), EXPECT_TIMEOUT);
    }
}

fn slow_char(shell: &mut PtyShell, data: &[u8], needle: &[u8], context: &str) -> Vec<u8> {
    thread::sleep(Duration::from_millis(40));
    let mark = shell.seen.len();
    shell.write_input(data);
    assert!(
        shell.wait_for_text_all_since(mark, &[needle], EXPECT_TIMEOUT),
        "menu row missing after {context}; output: {}",
        shell.output()
    );
    shell.seen[mark..].to_vec()
}

fn slow_expect_all(shell: &mut PtyShell, data: &[u8], needles: &[&[u8]], context: &str) -> Vec<u8> {
    thread::sleep(Duration::from_millis(40));
    let mark = shell.seen.len();
    shell.write_input(data);
    assert!(
        shell.wait_for_text_all_since(mark, needles, EXPECT_TIMEOUT),
        "expected output missing after {context}; output: {}",
        shell.output()
    );
    shell.seen[mark..].to_vec()
}

fn slow_type_prefix(shell: &mut PtyShell, prefix: &str, description: &str) {
    for ch in prefix.chars() {
        slow_char(
            shell,
            ch.to_string().as_bytes(),
            description.as_bytes(),
            &format!("typing {ch} of {prefix}"),
        );
    }
}

fn slow_settled(shell: &mut PtyShell, data: &[u8]) -> Vec<u8> {
    thread::sleep(Duration::from_millis(40));
    let mark = shell.seen.len();
    shell.write_input(data);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if shell.pump(Duration::from_millis(50)) {
            break;
        }
    }
    while shell.pump(Duration::from_millis(80)) {}
    shell.seen[mark..].to_vec()
}

fn slow_type_text(shell: &mut PtyShell, text: &str) {
    for ch in text.chars() {
        thread::sleep(Duration::from_millis(35));
        shell.write_input(ch.to_string().as_bytes());
        shell.pump(Duration::from_millis(10));
    }
    pump_until_quiet(shell);
}

fn type_slow_40ms(shell: &mut PtyShell, text: &str) {
    for ch in text.chars() {
        thread::sleep(Duration::from_millis(40));
        let mark = shell.seen.len();
        let expected = ch.to_string();
        shell.write_input(expected.as_bytes());
        assert!(
            shell.wait_for_text_all_since(mark, &[expected.as_bytes()], EXPECT_TIMEOUT),
            "typing {ch:?} did not appear; output: {}",
            shell.output()
        );
    }
    pump_until_quiet(shell);
}

fn pump_until_quiet(shell: &mut PtyShell) {
    while shell.pump(Duration::from_millis(80)) {}
}

fn last_prompt_buffer<'a>(plain: &'a str, prompt: &str) -> &'a str {
    plain.rsplit(prompt).next().unwrap_or("")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn resp_command(stream: &mut TcpStream, args: &[&str]) -> std::io::Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = format!("*{}\r\n", args.len());
    for arg in args {
        request.push_str(&format!("${}\r\n{arg}\r\n", arg.len()));
    }
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    let mut buffer = [0u8; 4096];
    let n = stream.read(&mut buffer)?;
    Ok(String::from_utf8_lossy(&buffer[..n]).into_owned())
}

struct FalkorGraph {
    name: String,
}

impl FalkorGraph {
    fn create(label: &str) -> Option<Self> {
        Self::create_with_labels(&[label])
    }

    fn create_with_labels(labels: &[&str]) -> Option<Self> {
        let address: SocketAddr = "127.0.0.1:6379".parse().expect("falkor address");
        TcpStream::connect_timeout(&address, Duration::from_millis(400)).ok()?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let name = format!("zz_shell668_shellpty_{}_{nanos}", std::process::id());
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
            .expect("connect falkordb fixture");
        let _ = resp_command(&mut stream, &["GRAPH.DELETE", &name]);
        let nodes = labels
            .iter()
            .enumerate()
            .map(|(index, label)| format!("(n{index}:{label} {{name: 'Ada'}})"))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!("CREATE {nodes}");
        let reply = resp_command(&mut stream, &["GRAPH.QUERY", &name, &query])
            .expect("create falkordb fixture");
        assert!(
            reply.contains("Labels added") || reply.contains("Nodes created"),
            "create graph fixture: {reply}"
        );
        Some(Self { name })
    }
}

impl Drop for FalkorGraph {
    fn drop(&mut self) {
        let address: SocketAddr = "127.0.0.1:6379".parse().expect("falkor address");
        if let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
            let _ = resp_command(&mut stream, &["GRAPH.DELETE", &self.name]);
        }
    }
}

#[test]
fn pty_slow_typing_keeps_meta_menu_visible_for_every_keystroke() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "slow-meta-typing", &[], &[]);
    let refresh = "Show or toggle automatic schema refresh";
    let profile = "Show the active connection and settings";
    let format = "Show or set the result format";
    let help = "Show this help or details for one command";

    for ch in [
        ":", "a", "u", "t", "o", "-", "r", "e", "f", "r", "e", "s", "h",
    ] {
        slow_char(
            &mut shell,
            ch.as_bytes(),
            refresh.as_bytes(),
            &format!("typing {ch} of :auto-refresh"),
        );
    }
    slow_char(&mut shell, b" ", b"off", "space after :auto-refresh");
    slow_char(&mut shell, b"o", b"off", "argument o after :auto-refresh ");
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    for ch in [":", "p", "r"] {
        slow_char(
            &mut shell,
            ch.as_bytes(),
            profile.as_bytes(),
            &format!("typing {ch} of :pr"),
        );
    }
    for step in 0..2 {
        slow_char(
            &mut shell,
            b"\x7f",
            profile.as_bytes(),
            &format!("Backspace {step} from :pr"),
        );
    }
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    for ch in [":", "f", "o", "r", "m", "a", "t"] {
        slow_char(
            &mut shell,
            ch.as_bytes(),
            format.as_bytes(),
            &format!("typing {ch} of :format"),
        );
    }
    let opened = slow_char(&mut shell, b" ", b"table", "space after :format");
    assert!(
        plain_text(&opened).contains("json") && plain_text(&opened).contains("csv"),
        "space after :format did not list all formats: {}",
        shell.output()
    );
    let filtered = slow_char(&mut shell, b"j", b"jsonl", "filter j after :format ");
    assert!(
        !plain_text(&filtered).contains("table"),
        "typing j did not filter out table: {}",
        shell.output()
    );
    let back = slow_char(&mut shell, b"\x7f", b"table", "Backspace from :format j");
    assert!(
        plain_text(&back).contains("json") && plain_text(&back).contains("csv"),
        "Backspace did not re-filter all formats: {}",
        shell.output()
    );
    slow_char(&mut shell, b"j", b"jsonl", "typing j before Left/Delete");
    let _ = send_expect_settled(&mut shell, b"\x1b[D", b":format j");
    let deleted = slow_char(
        &mut shell,
        b"\x1b[3~",
        b"table",
        "Delete before the argument",
    );
    assert!(
        plain_text(&deleted).contains("json") && plain_text(&deleted).contains("csv"),
        "Delete did not re-filter all formats: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    for ch in [":", "h", "e", "l", "p"] {
        slow_char(
            &mut shell,
            ch.as_bytes(),
            help.as_bytes(),
            &format!("typing {ch} of :help"),
        );
    }
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_slow_typing_non_match_esc_and_right_keep_menu_consistent() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "slow-meta-menu-state", &[], &[]);
    let refresh = "Show or toggle automatic schema refresh";
    let help = "Show this help or details for one command";

    slow_char(&mut shell, b":", refresh.as_bytes(), "typing colon");
    let first_z = slow_settled(&mut shell, b"z");
    assert!(
        !plain_text(&first_z).contains(refresh),
        "non-matching :z kept the menu visible: {}",
        shell.output()
    );
    let second_z = slow_settled(&mut shell, b"z");
    assert!(
        !plain_text(&second_z).contains(refresh),
        "non-matching :zz kept the menu visible: {}",
        shell.output()
    );
    let back_to_z = slow_settled(&mut shell, b"\x7f");
    assert!(
        !plain_text(&back_to_z).contains(refresh),
        ":z without any match kept the menu visible: {}",
        shell.output()
    );
    slow_char(
        &mut shell,
        b"\x7f",
        refresh.as_bytes(),
        "Backspace to : from :z",
    );

    let closed = slow_settled(&mut shell, b"\x1b");
    assert!(
        !plain_text(&closed).contains(refresh),
        "Esc did not close the menu: {}",
        shell.output()
    );
    slow_char(
        &mut shell,
        b"h",
        help.as_bytes(),
        "edit after Esc reopens the menu",
    );
    slow_char(&mut shell, b"e", help.as_bytes(), "typing :he after Esc");
    let accepted = shell.send_expect(
        b"\x1b[C",
        b"Show this help or details for one command",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&accepted).contains(":help"),
        "Right did not keep the meta menu consistent after accepting the hint: {}",
        shell.output()
    );
    shell.submit(b"\r", b"Meta-commands:");
    shell.quit();
}

#[test]
fn pty_end_accepts_meta_inline_hint_and_keeps_menu() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-hint-end", &[], &[]);

    shell.send_expect(
        b":auto-",
        b"Show or toggle automatic schema refresh",
        EXPECT_TIMEOUT,
    );
    let accepted = shell.send_expect(b"\x1b[F", b":auto-refresh", EXPECT_TIMEOUT);
    assert!(
        !plain_text(&accepted).contains(":auto-refresh-")
            && !plain_text(&accepted).contains(":auto-auto"),
        "End duplicated the hyphenated command text: {}",
        shell.output()
    );
    let opened = shell.send_expect_all(b" ", &[b"on", b"off"], EXPECT_TIMEOUT);
    assert!(
        plain_text(&opened).contains("off"),
        "space after End-accepted :auto-refresh did not offer on/off: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_backspace_on_query_line_does_not_open_the_menu() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "query-backspace-no-menu", &[], &[]);

    shell.send_expect(b"RETURN 1", b"RETURN 1", EXPECT_TIMEOUT);
    let after = send_expect_settled(&mut shell, b"\x7f", b"RETURN ");
    let plain = plain_text(&after);
    assert!(
        !plain.contains("MATCH") && !plain.contains("NO RECORDS FOUND"),
        "Backspace on a query line opened the completion menu: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_enter_submits_complete_meta_commands_and_quit_alias() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-enter-submits", &[], &[]);

    slow_char(
        &mut shell,
        b":auto-refresh",
        b"Show or toggle automatic schema refresh",
        "typing complete :auto-refresh",
    );
    let submitted = shell.submit(b"\r", b"auto-refresh: off");
    assert!(
        plain_text(&submitted).contains("auto-refresh: off"),
        "Enter on a complete meta-command did not submit it: {}",
        shell.output()
    );
    let (clean, text, _) = shell.finish(b":q\r", EXPECT_TIMEOUT);
    assert!(
        clean,
        "Enter on the complete :q alias did not submit :quit: {text}"
    );
}

#[test]
fn pty_backspace_keeps_meta_menu_open_and_refilters() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-backspace-menu", &[], &[]);

    shell.send_expect(b":", b":schema", EXPECT_TIMEOUT);
    let filtered = shell.send_expect(b"p", b":params", EXPECT_TIMEOUT);
    let filtered_text = plain_text(&filtered);
    assert!(
        filtered_text.contains(":profile") && filtered_text.contains(":params"),
        "typing did not filter the meta menu: {}",
        shell.output()
    );

    let back = shell.send_expect(b"\x7f", b":quit", EXPECT_TIMEOUT);
    let back_text = plain_text(&back);
    assert!(
        back_text.contains(":schema")
            && back_text.contains(":auto-refresh")
            && back_text.contains(":quit"),
        "Backspace closed the meta menu instead of re-filtering: {}",
        shell.output()
    );

    let empty = send_expect_settled(&mut shell, b"\x7f", b"voyager[default:neo4j]> ");
    assert!(
        !plain_text(&empty).contains(":schema"),
        "deleting the colon did not close the meta menu: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_single_meta_match_after_backspace_keeps_menu_list() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-single-delete-menu", &[], &[]);

    let hinted = shell.send_expect(
        b":au",
        b"Show or toggle automatic schema refresh",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&hinted).contains(":auto-refresh"),
        "single-match meta row was not shown: {}",
        shell.output()
    );
    let after = shell.send_expect(
        b"\x7f",
        b"Show or toggle automatic schema refresh",
        EXPECT_TIMEOUT,
    );
    let after_text = plain_text(&after);
    assert!(
        after_text.contains(":auto-refresh")
            && after_text.contains("Show or toggle automatic schema refresh"),
        "Backspace hid the single-match menu list: {}",
        shell.output()
    );

    let regrown = shell.send_expect(
        b"u",
        b"Show or toggle automatic schema refresh",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&regrown).contains(":auto-refresh"),
        "typing after deletion hid the single-match menu row: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_format_argument_menu_survives_slow_typing_and_backspace() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "format-args-menu", &[], &[]);

    shell.send_expect(b":", b":schema", EXPECT_TIMEOUT);
    type_meta_prefix(&mut shell, "format");
    let opened =
        shell.send_expect_all(b" ", &[b"table", b"json", b"jsonl", b"csv"], EXPECT_TIMEOUT);
    assert!(
        plain_text(&opened).contains("table"),
        "typing a space after :format did not open argument suggestions: {}",
        shell.output()
    );

    let filtered = shell.send_expect(b"j", b"jsonl", EXPECT_TIMEOUT);
    let filtered_text = plain_text(&filtered);
    assert!(
        filtered_text.contains("json") && !filtered_text.contains("table"),
        "typing j did not filter the argument menu: {}",
        shell.output()
    );

    let back = shell.send_expect(b"\x7f", b"table", EXPECT_TIMEOUT);
    let back_text = plain_text(&back);
    assert!(
        back_text.contains("table")
            && back_text.contains("json")
            && back_text.contains("jsonl")
            && back_text.contains("csv"),
        "Backspace did not re-filter the argument menu: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_auto_refresh_empty_argument_enter_shows_state() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "auto-refresh-args-menu", &[], &[]);

    slow_type_prefix(
        &mut shell,
        ":auto-refresh",
        "Show or toggle automatic schema refresh",
    );
    let opened = shell.send_expect_all(b" ", &[b"on", b"off"], EXPECT_TIMEOUT);
    let opened_text = plain_text(&opened);
    assert!(
        opened_text.contains("on") && opened_text.contains("off"),
        "typing a space after :auto-refresh did not open on/off suggestions: {}",
        shell.output()
    );

    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"auto-refresh: off"],
        "Enter running :auto-refresh with an empty argument",
    );
    let submitted_text = plain_text(&submitted);
    assert!(
        !submitted_text.contains(":auto-refresh on"),
        "Enter accepted an argument instead of showing the state: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_auto_refresh_hyphen_hint_right_accept_opens_arguments() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "auto-refresh-hyphen-hint", &[], &[]);

    let hinted = shell.send_expect(
        b":auto-",
        b"Show or toggle automatic schema refresh",
        EXPECT_TIMEOUT,
    );
    assert!(
        plain_text(&hinted).contains(":auto-refresh"),
        "the :auto- single meta match row was not shown: {}",
        shell.output()
    );
    let accepted = shell.send_expect(b"\x1b[C", b":auto-refresh", EXPECT_TIMEOUT);
    assert!(
        !plain_text(&accepted).contains(":auto-refresh-")
            && !plain_text(&accepted).contains(":auto-auto"),
        "Right duplicated the hyphenated command text: {}",
        shell.output()
    );
    let opened = shell.send_expect_all(b" ", &[b"on", b"off"], EXPECT_TIMEOUT);
    assert!(
        plain_text(&opened).contains("off"),
        "space after an accepted :auto-refresh hint did not offer on/off: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_auto_refresh_selected_from_full_menu_inserts_command_once() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "auto-refresh-menu-select", &[], &[]);

    shell.send_expect(b":", b":schema", EXPECT_TIMEOUT);
    for _ in 0..15 {
        send_expect_settled(&mut shell, b"\t", b":schema");
    }
    let selected = shell.send_expect(b"\r", b":auto-refresh ", EXPECT_TIMEOUT);
    let selected_text = plain_text(&selected);
    assert!(
        selected_text.contains(":auto-refresh ") && !selected_text.contains(":auto-refresh-auto"),
        "selecting :auto-refresh from the menu inserted wrong text: {}",
        shell.output()
    );
    let filtered = shell.send_expect(b"o", b"off", EXPECT_TIMEOUT);
    assert!(
        plain_text(&filtered).contains("on"),
        "editing after selecting :auto-refresh did not show its arguments: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_slow_typing_colon_sole_label_does_not_duplicate() {
    let Some(fixture) = FalkorGraph::create("zz_shell668_Person") else {
        eprintln!("[SKIP] FalkorDB is not reachable on 127.0.0.1:6379");
        return;
    };
    let mut shell = PtyShell::spawn_uri(
        "redis://127.0.0.1:6379",
        "colon-sole-label",
        &["--graph-name", &fixture.name],
        &[],
    );
    let query = "MATCH (p:zz_shell668_Person) RETURN p.name;";
    slow_type_text(&mut shell, "MATCH (p");
    let menu = slow_char(
        &mut shell,
        b":",
        b"zz_shell668_Person",
        "colon opening a sole-label menu",
    );
    assert!(
        plain_text(&menu).contains("zz_shell668_Person"),
        "sole label menu was not offered: {}",
        shell.output()
    );
    slow_type_text(&mut shell, "zz_shell668_Person) RETURN p.name;");
    let typed = plain_text(&shell.seen);
    let buffer = last_prompt_buffer(&typed, "voyager[default:falkordb]> ");
    assert!(
        buffer.contains(query) && !buffer.contains("zz_shell668_Personzz_shell668_Person"),
        "sole label was auto-inserted while typing: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"Ada");
    assert!(
        plain_text(&submitted).contains("Ada"),
        "query with the sole label did not submit: {}",
        shell.output()
    );
    let history = shell.quit().1;
    assert_eq!(
        history,
        format!("{query}\n"),
        "sole label was duplicated in the submitted statement"
    );
    drop(fixture);
}

#[test]
fn pty_slow_typing_sole_param_does_not_duplicate() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "sole-param-slow", &[], &[]);

    shell.send_expect(b":params {\"min_age\": 50}", b"min_age", EXPECT_TIMEOUT);
    shell.submit(b"\r", b"params:");
    slow_type_text(&mut shell, "RETURN $");
    assert!(
        plain_text(&shell.seen).contains("$min_age"),
        "sole parameter was not offered: {}",
        shell.output()
    );
    slow_type_text(&mut shell, "min_age;");
    let typed = plain_text(&shell.seen);
    let buffer = last_prompt_buffer(&typed, "voyager[default:neo4j]> ");
    assert!(
        buffer.contains("RETURN $min_age;") && !buffer.contains("min_agemin_age"),
        "sole parameter was auto-inserted while typing: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"Alice");
    assert!(
        plain_text(&submitted).contains("Alice"),
        "query with the sole parameter did not submit: {}",
        shell.output()
    );
    let history = shell.quit().1;
    assert_eq!(
        history.lines().last(),
        Some("RETURN $min_age;"),
        "sole parameter was duplicated in the submitted statement: {history:?}"
    );
}

#[test]
fn pty_slow_typing_meta_sole_match_is_offered_not_auto_inserted() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-sole-slow", &[], &[]);

    shell.send_expect(b":format ", b"table", EXPECT_TIMEOUT);
    slow_type_text(&mut shell, "c");
    let typed = plain_text(&shell.seen);
    assert!(
        typed.contains("csv"),
        "csv was not offered: {}",
        shell.output()
    );
    assert!(
        !typed.contains(":format csv"),
        "sole meta argument was auto-inserted: {}",
        shell.output()
    );
    let accepted = shell.send_expect(b"\t", b":format csv", EXPECT_TIMEOUT);
    assert!(
        plain_text(&accepted).contains(":format csv"),
        "Tab did not accept the sole meta argument: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"format: csv");
    assert!(
        plain_text(&submitted).contains("format: csv"),
        "accepted meta argument did not submit: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_slow_typing_query_menu_closes_on_delimiters_and_enter_submits() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "query-delimiters", &[], &[]);

    slow_type_text(&mut shell, "RETURN {x");
    let menu = slow_char(&mut shell, b":", b"OPTIONAL", "colon opening query menu");
    assert!(
        plain_text(&menu).contains("MATCH"),
        "query keyword menu did not open: {}",
        shell.output()
    );
    pump_until_quiet(&mut shell);
    let after_space = slow_settled(&mut shell, b" ");
    assert!(
        !plain_text(&after_space).contains("OPTIONAL"),
        "space did not close the query menu: {}",
        shell.output()
    );
    slow_type_text(&mut shell, "1};");
    let submitted = shell.submit(b"\r", b"Alice");
    let text = plain_text(&submitted);
    assert!(
        text.contains("Alice"),
        "query did not submit: {}",
        shell.output()
    );
    assert!(
        !text.contains(";MATCH") && !text.contains("};MATCH"),
        "Enter accepted a menu item instead of submitting: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_query_menu_closes_on_punctuation_delimiters() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "query-punctuation", &[], &[]);

    for delimiter in [")", "}", ",", ";"] {
        slow_type_text(&mut shell, "MATCH (p");
        let menu = slow_char(&mut shell, b":", b"Alice", "colon opening label menu");
        assert!(
            plain_text(&menu).contains("Alice"),
            "label menu did not open before {delimiter:?}: {}",
            shell.output()
        );
        pump_until_quiet(&mut shell);
        let closed = slow_settled(&mut shell, delimiter.as_bytes());
        let closed_text = plain_text(&closed);
        assert!(
            !closed_text.contains("OPTIONAL") && !closed_text.contains("Alice"),
            "delimiter {delimiter:?} did not close the query menu: {}",
            shell.output()
        );
        shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    }
    shell.quit();
}

#[test]
fn pty_query_tab_menu_enter_accepts_keyword_without_submitting() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "query-tab-accept", &[], &[]);

    slow_type_text(&mut shell, "RETURN 1;");
    let menu = shell.send_expect(b"\t", b"OPTIONAL", EXPECT_TIMEOUT);
    assert!(
        plain_text(&menu).contains("MATCH"),
        "query keyword menu did not open: {}",
        shell.output()
    );
    thread::sleep(Duration::from_millis(40));
    let accepted = shell.send_expect(b"\r", b"RETURN 1;MATCH", EXPECT_TIMEOUT);
    let text = plain_text(&accepted);
    assert!(
        text.contains("RETURN 1;MATCH"),
        "Enter did not accept the highlighted keyword: {}",
        shell.output()
    );
    assert!(
        !text.contains("Alice") && !text.contains("columns"),
        "Enter submitted the statement instead of accepting the keyword: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_query_offer_menu_enter_closes_and_continues_statement() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "query-offer-enter-continues", &[], &[]);

    slow_type_text(&mut shell, "RETURN 1");
    let menu = slow_char(
        &mut shell,
        b":",
        b"OPTIONAL",
        "colon opening query offer menu",
    );
    assert!(
        plain_text(&menu).contains("MATCH"),
        "query keyword offer menu did not open: {}",
        shell.output()
    );
    pump_until_quiet(&mut shell);
    thread::sleep(Duration::from_millis(40));
    let continued = shell.send_expect(b"\r", b"... ", EXPECT_TIMEOUT);
    let text = plain_text(&continued);
    assert!(
        !text.contains("RETURN 1:MATCH") && !text.contains("RETURN 1MATCH"),
        "Enter accepted an offer menu item instead of continuing the statement: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_query_tab_menu_enter_accepts_selected_label_without_submitting() {
    let Some(fixture) =
        FalkorGraph::create_with_labels(&["zz_shell668_Company", "zz_shell668_Person"])
    else {
        eprintln!("[SKIP] FalkorDB is not reachable on 127.0.0.1:6379");
        return;
    };
    let mut shell = PtyShell::spawn_uri(
        "redis://127.0.0.1:6379",
        "query-tab-label-accept",
        &["--graph-name", &fixture.name],
        &[],
    );

    slow_type_text(&mut shell, "MATCH (n");
    let offered = slow_char(
        &mut shell,
        b":",
        b"zz_shell668_Company",
        "colon opening label offer menu",
    );
    let offered_text = plain_text(&offered);
    assert!(
        offered_text.contains("zz_shell668_Company") && offered_text.contains("zz_shell668_Person"),
        "label offer menu was not shown: {}",
        shell.output()
    );
    pump_until_quiet(&mut shell);
    slow_char(
        &mut shell,
        b"\t",
        b"zz_shell668_Company",
        "Tab opening the explicit completion menu",
    );
    pump_until_quiet(&mut shell);
    slow_char(
        &mut shell,
        b"\t",
        b"zz_shell668_Person",
        "Tab moving the completion menu selection",
    );
    pump_until_quiet(&mut shell);
    thread::sleep(Duration::from_millis(40));
    let accepted = shell.send_expect(b"\r", b"MATCH (n:zz_shell668_Person", EXPECT_TIMEOUT);
    let accepted_text = plain_text(&accepted);
    assert!(
        accepted_text.contains("MATCH (n:zz_shell668_Person"),
        "Enter did not insert the selected label: {}",
        shell.output()
    );
    assert!(
        !accepted_text.contains("zz_shell668_Company")
            && !accepted_text.contains("zz_shell668_Personzz_shell668_Person"),
        "Enter inserted the wrong or duplicated label: {}",
        shell.output()
    );
    assert!(
        !accepted_text.contains("... ") && !accepted_text.contains("Ada"),
        "Enter submitted the statement instead of accepting the label: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    let (_, history) = shell.quit();
    assert!(
        history.trim().is_empty(),
        "accepted label was submitted unexpectedly: {history:?}"
    );
    drop(fixture);
}

#[test]
fn pty_meta_tab_menu_enter_accepts_selected_argument() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-tab-accept", &[], &[]);

    shell.send_expect(b":format ", b"table", EXPECT_TIMEOUT);
    pump_until_quiet(&mut shell);
    thread::sleep(Duration::from_millis(40));
    shell.write_input(b"\x1b");
    pump_until_quiet(&mut shell);
    slow_char(
        &mut shell,
        b"\t",
        b"table",
        "Tab opening the meta completion menu",
    );
    pump_until_quiet(&mut shell);
    slow_char(
        &mut shell,
        b"\t",
        b"json",
        "Tab moving the meta completion menu selection",
    );
    pump_until_quiet(&mut shell);
    thread::sleep(Duration::from_millis(40));
    let selected = shell.send_expect(b"\r", b":format json", EXPECT_TIMEOUT);
    let selected_text = plain_text(&selected);
    assert!(
        selected_text.contains(":format json") && !selected_text.contains("format: json"),
        "Enter did not accept the meta menu argument without submitting: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"format: json");
    assert!(
        plain_text(&submitted).contains("format: json"),
        "accepted meta argument did not submit: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_slow_typing_format_json_enter_submits() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "format-json-slow", &[], &[]);

    shell.send_expect(b":format ", b"table", EXPECT_TIMEOUT);
    slow_type_text(&mut shell, "json");
    let submitted = shell.submit(b"\r", b"format: json");
    assert!(
        plain_text(&submitted).contains("format: json"),
        "Enter on :format json did not submit: {}",
        shell.output()
    );
    let history = shell.quit().1;
    assert_eq!(history, ":format json\n", "unexpected history");
}

#[test]
fn pty_meta_help_tab_enter_submits_help_overview() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-help-tab-enter", &[], &[]);

    slow_type_prefix(
        &mut shell,
        ":he",
        "Show this help or details for one command",
    );
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":help ", b":schema"],
        "Tab accepting :he",
    );
    assert!(
        plain_text(&opened).contains(":help "),
        "Tab on :he did not open the argument menu: {}",
        shell.output()
    );
    assert!(
        !opened
            .windows(b"\x1b[1;7;32m".len())
            .any(|window| window == b"\x1b[1;7;32m"),
        "optional meta-command menu drew a selected item before navigation: {}",
        shell.output()
    );
    assert!(
        opened
            .windows(b"\x1b[0m\x1b[90m:schema".len())
            .any(|window| window == b"\x1b[0m\x1b[90m:schema")
            && opened
                .windows(b"\x1b[0m\x1b[90m:labels".len())
                .any(|window| window == b"\x1b[0m\x1b[90m:labels"),
        "first optional item did not use the unselected style: {}",
        shell.output()
    );

    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"Meta-commands:", b"Editing"],
        "Enter running :help after Tab",
    );
    let submitted_text = plain_text(&submitted);
    assert!(
        submitted_text.contains("Meta-commands:"),
        "Enter on :help did not run the help overview: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_describe_tab_enter_accepts_first_label_then_runs() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "describe-tab-enter", &[], &[]);

    slow_type_prefix(
        &mut shell,
        ":describe",
        "Describe one label or relationship type from the cached schema",
    );
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":describe ", b"Alice"],
        "Tab on :describe opening labels",
    );
    assert!(
        opened
            .windows(b"\x1b[1;7;32m".len())
            .any(|window| window == b"\x1b[1;7;32m"),
        "required :describe menu did not highlight the first label: {}",
        shell.output()
    );
    let accepted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b":describe Alice"],
        "Enter accepting the first :describe label",
    );
    let accepted_text = plain_text(&accepted);
    assert!(
        accepted_text.contains(":describe Alice") && !accepted_text.contains("label Alice ("),
        "Enter did not accept :describe Alice without submitting: {}",
        shell.output()
    );
    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"label Alice ("],
        "second Enter running :describe Alice",
    );
    assert!(
        plain_text(&submitted).contains("label Alice ("),
        "second Enter did not run :describe Alice: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_timing_tab_enter_shows_timing_state() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-timing-tab-enter", &[], &[]);

    slow_type_prefix(&mut shell, ":ti", "Show or toggle per-query timing");
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":timing ", b"on", b"off"],
        "Tab accepting :ti",
    );
    assert!(
        plain_text(&opened).contains(":timing "),
        "Tab on :ti did not open on/off: {}",
        shell.output()
    );

    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"timing: off"],
        "Enter running :timing with an empty argument",
    );
    assert!(
        !plain_text(&submitted).contains(":timing on"),
        "Enter on :timing accepted an argument instead of showing the state: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_timing_tab_tab_enter_applies_selected_argument() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-timing-tab-tab-enter", &[], &[]);

    slow_type_prefix(&mut shell, ":ti", "Show or toggle per-query timing");
    let _ = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":timing ", b"on", b"off"],
        "Tab accepting :ti",
    );
    let moved = slow_expect_all(
        &mut shell,
        b"\t",
        &[b"off"],
        "Tab moving the timing selection to off",
    );
    assert!(
        plain_text(&moved).contains("off"),
        "Tab did not move the timing selection: {}",
        shell.output()
    );

    let accepted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b":timing off"],
        "Enter accepting the selected off argument",
    );
    assert!(
        !plain_text(&accepted).contains("timing: off"),
        "Enter submitted instead of accepting the selected argument: {}",
        shell.output()
    );
    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"timing: off"],
        "Enter running the accepted :timing off",
    );
    assert!(
        plain_text(&submitted).contains("timing: off"),
        "accepted :timing off did not run: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_timing_down_enter_applies_selected_argument() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-timing-down-enter", &[], &[]);

    slow_type_prefix(&mut shell, ":ti", "Show or toggle per-query timing");
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":timing ", b"on", b"off"],
        "Tab accepting :ti",
    );
    assert!(
        !opened
            .windows(b"\x1b[1;7;32m".len())
            .any(|window| window == b"\x1b[1;7;32m"),
        "optional :timing menu drew a selected item before navigation: {}",
        shell.output()
    );
    let down = slow_settled(&mut shell, b"\x1b[B");
    assert!(
        down.windows(b"\x1b[1;7;32mon".len())
            .any(|window| window == b"\x1b[1;7;32mon"),
        "selected :timing item was not highlighted after Down: {}",
        shell.output()
    );

    let accepted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b":timing on"],
        "Down then Enter accepting the highlighted on argument",
    );
    assert!(
        !plain_text(&accepted).contains("timing: on"),
        "Enter submitted instead of accepting after Down: {}",
        shell.output()
    );
    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"timing: on"],
        "Enter running the accepted :timing on",
    );
    assert!(
        plain_text(&submitted).contains("timing: on"),
        "accepted :timing on did not run: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_format_tab_enter_shows_current_format() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-format-tab-enter", &[], &[]);

    slow_type_prefix(&mut shell, ":fo", "Show or set the result format");
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":format ", b"table", b"json", b"jsonl", b"csv"],
        "Tab accepting :fo",
    );
    assert!(
        plain_text(&opened).contains(":format "),
        "Tab on :fo did not open the formats: {}",
        shell.output()
    );

    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"format: table"],
        "Enter running :format with an empty argument",
    );
    assert!(
        !plain_text(&submitted).contains(":format table"),
        "Enter on :format accepted an argument instead of showing the format: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_format_partial_argument_enter_accepts_json_then_runs() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-format-partial-enter", &[], &[]);

    shell.send_expect(b":format ", b"table", EXPECT_TIMEOUT);
    let filtered = slow_char(&mut shell, b"j", b"jsonl", "typing j after :format ");
    let filtered_text = plain_text(&filtered);
    assert!(
        filtered_text.contains("json") && filtered_text.contains("jsonl"),
        "typing j did not show the json formats: {}",
        shell.output()
    );

    let accepted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b":format json"],
        "Enter accepting the highlighted json argument",
    );
    let accepted_text = plain_text(&accepted);
    assert!(
        accepted_text.contains(":format json") && !accepted_text.contains("format: json"),
        "Enter on a partial argument did not accept json without submitting: {}",
        shell.output()
    );
    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"format: json"],
        "Enter running the accepted :format json",
    );
    assert!(
        plain_text(&submitted).contains("format: json"),
        "accepted :format json did not run: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_tab_accept_opens_timing_arguments_and_submits_selected() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-tab-timing-args", &[], &[]);

    slow_type_prefix(&mut shell, ":ti", "Show or toggle per-query timing");
    let opened = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":timing ", b"on", b"off"],
        "Tab accepting :ti",
    );
    let opened_text = plain_text(&opened);
    assert!(
        opened_text.contains(":timing ") && opened_text.contains("on"),
        "Tab on :ti did not show the timing arguments: {}",
        shell.output()
    );

    let _ = slow_expect_all(&mut shell, b"\t", &[b"off"], "Tab moving timing selection");
    let _ = slow_expect_all(&mut shell, b"\t", &[b"on"], "Tab moving back to on");
    let accepted = slow_expect_all(&mut shell, b"\r", &[b":timing on"], "Enter accepting on");
    assert!(
        !plain_text(&accepted).contains("timing: on"),
        "Enter submitted instead of accepting the on argument: {}",
        shell.output()
    );
    let submitted = slow_expect_all(
        &mut shell,
        b"\r",
        &[b"timing: on"],
        "Enter running :timing on",
    );
    assert!(
        plain_text(&submitted).contains("timing: on"),
        "Enter did not run :timing on: {}",
        shell.output()
    );
    shell.quit();
}

#[test]
fn pty_meta_tab_accept_opens_arguments_for_format_auto_refresh_help_and_none_for_labels() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-tab-accept-args", &[], &[]);

    slow_type_prefix(&mut shell, ":fo", "Show or set the result format");
    let formats = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":format ", b"table", b"json", b"jsonl", b"csv"],
        "Tab accepting :fo",
    );
    let formats_text = plain_text(&formats);
    assert!(
        formats_text.contains(":format ")
            && formats_text.contains("table")
            && formats_text.contains("json")
            && formats_text.contains("jsonl")
            && formats_text.contains("csv"),
        "Tab on :fo did not show all formats: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    slow_type_prefix(
        &mut shell,
        ":auto-r",
        "Show or toggle automatic schema refresh",
    );
    let refresh = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":auto-refresh ", b"on", b"off"],
        "Tab accepting :auto-r",
    );
    assert!(
        plain_text(&refresh).contains(":auto-refresh "),
        "Tab on :auto-r did not show on/off: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    slow_type_prefix(
        &mut shell,
        ":he",
        "Show this help or details for one command",
    );
    let help = slow_expect_all(
        &mut shell,
        b"\t",
        &[b":help ", b":schema", b":format", b":timing"],
        "Tab accepting :he",
    );
    let help_text = plain_text(&help);
    assert!(
        help_text.contains(":help ")
            && help_text.contains(":schema")
            && help_text.contains(":format")
            && help_text.contains(":timing"),
        "Tab on :he did not show meta-command names: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    slow_type_prefix(&mut shell, ":la", "List node labels");
    let labels = slow_expect_all(&mut shell, b"\t", &[b":labels "], "Tab accepting :la");
    let labels_text = plain_text(&labels);
    assert!(
        labels_text.contains(":labels ")
            && !labels_text.contains("on")
            && !labels_text.contains("off")
            && !labels_text.contains("table"),
        "Tab on :la showed an argument menu: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_meta_menu_enter_accept_opens_timing_arguments() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-enter-timing-args", &[], &[]);

    shell.send_expect(b":", b":schema", EXPECT_TIMEOUT);
    for _ in 0..12 {
        let _ = slow_expect_all(
            &mut shell,
            b"\t",
            &[b":schema"],
            "Tab moving through the meta menu",
        );
    }
    let opened = slow_expect_all(
        &mut shell,
        b"\r",
        &[b":timing ", b"on", b"off"],
        "Enter accepting :timing from the meta menu",
    );
    let opened_text = plain_text(&opened);
    assert!(
        opened_text.contains(":timing ") && !opened_text.contains("timing: "),
        "Enter accepted :timing without opening its arguments: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_meta_right_and_end_hint_acceptance_open_arguments_after_space() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "meta-hint-space-args", &[], &[]);

    slow_type_prefix(&mut shell, ":ti", "Show or toggle per-query timing");
    let accepted = slow_expect_all(
        &mut shell,
        b"\x1b[C",
        &[b":timing"],
        "Right accepting the :ti hint",
    );
    assert!(
        !plain_text(&accepted).contains(":timing-"),
        "Right duplicated the :timing hint: {}",
        shell.output()
    );
    let opened = slow_expect_all(
        &mut shell,
        b" ",
        &[b"on", b"off"],
        "space after the Right-accepted :timing hint",
    );
    assert!(
        plain_text(&opened).contains("off"),
        "space after Right-accepted :timing did not show on/off: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);

    slow_type_prefix(&mut shell, ":fo", "Show or set the result format");
    let accepted = slow_expect_all(
        &mut shell,
        b"\x1b[F",
        &[b":format"],
        "End accepting the :fo hint",
    );
    let accepted_text = plain_text(&accepted);
    assert!(
        !accepted_text.contains(":format-") && !accepted_text.contains(":formatformat"),
        "End duplicated the :format hint: {}",
        shell.output()
    );
    let opened = slow_expect_all(
        &mut shell,
        b" ",
        &[b"table", b"json", b"jsonl", b"csv"],
        "space after the End-accepted :format hint",
    );
    assert!(
        plain_text(&opened).contains("csv"),
        "space after End-accepted :format did not show all formats: {}",
        shell.output()
    );
    shell.send_expect_sequence(b"\x03", &[b"input cleared", b"voyager["], EXPECT_TIMEOUT);
    shell.quit();
}

#[test]
fn pty_ctrl_c_clears_open_menu_before_input_cleared() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "ctrlc-open-menu", &[], &[]);

    slow_type_text(&mut shell, "MATCH (p");
    let menu = slow_char(&mut shell, b":", b"Alice", "colon opening label menu");
    assert!(
        plain_text(&menu).contains("Alice"),
        "label menu did not open: {}",
        shell.output()
    );
    pump_until_quiet(&mut shell);
    let mark = shell.seen.len();
    shell.write_input(b"\x03");
    assert!(
        shell.wait_for_text_sequence_since(mark, &[b"input cleared", b"voyager["], EXPECT_TIMEOUT),
        "Ctrl-C did not clear the input and return to the prompt: {}",
        shell.output()
    );
    let delta = &shell.seen[mark..];
    let cleared_at = find_subslice(delta, b"input cleared").expect("input cleared in delta");
    let clear_at = find_subslice(delta, b"\x1b[J");
    assert!(
        clear_at.is_some_and(|position| position < cleared_at),
        "the open menu was not cleared before input cleared: {}",
        String::from_utf8_lossy(&delta[..cleared_at])
    );
    shell.quit();
}

fn live_required() -> bool {
    matches!(
        std::env::var("VOYAGER_LIVE_REQUIRED")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn require_live_neo4j() -> bool {
    let address: SocketAddr = "127.0.0.1:7687".parse().expect("neo4j address");
    if TcpStream::connect_timeout(&address, Duration::from_millis(400)).is_ok() {
        return true;
    }
    let message = format!("Neo4j is not reachable on {address}");
    assert!(
        !live_required(),
        "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
    );
    eprintln!("[SKIP] {message}");
    false
}

fn neo4j_run(uri: &str, statements: &[&str]) -> Result<(), String> {
    use std::collections::HashMap;
    use voyager_drivers::{AsyncConnection as _, BoltConnection, ConnectionConfig};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("build runtime: {error}"))?;
    runtime.block_on(async {
        let config =
            ConnectionConfig::try_from_uri(uri).map_err(|error| format!("parse {uri}: {error}"))?;
        let mut connection = BoltConnection::connect(&config)
            .await
            .map_err(|error| format!("connect {uri}: {error}"))?;
        for statement in statements {
            connection
                .execute(statement, &HashMap::new())
                .await
                .map_err(|error| format!("{statement}: {error}"))?;
        }
        Ok(())
    })
}

const NEO4J_DESCRIBE_URI: &str = "bolt://neo4j:voyagerpass123@127.0.0.1:7687";
const NEO4J_DESCRIBE_CLEANUP: &str =
    "MATCH (n) WHERE n:zz_fix704_P OR n:zz_fix704_PQ DETACH DELETE n";

struct Neo4jDescribeFixture;

impl Neo4jDescribeFixture {
    fn create() -> Self {
        neo4j_run(
            NEO4J_DESCRIBE_URI,
            &[
                NEO4J_DESCRIBE_CLEANUP,
                "CREATE (:zz_fix704_P)-[:ZZ_FIX704_REL]->(:zz_fix704_PQ)",
                "CREATE (:zz_fix704_P)-[:ZZ_FIX704_REL2]->(:zz_fix704_PQ)",
            ],
        )
        .expect("create Neo4j describe fixture");
        Self
    }
}

impl Drop for Neo4jDescribeFixture {
    fn drop(&mut self) {
        if let Err(error) = neo4j_run(NEO4J_DESCRIBE_URI, &[NEO4J_DESCRIBE_CLEANUP]) {
            eprintln!("failed to clean up Neo4j describe fixture: {error}");
        }
    }
}

const NEO4J_FEAT704_CLEANUP: &str =
    "MATCH (n) WHERE n:zz_feat704_P OR n:zz_feat704_PQ DETACH DELETE n";

struct Neo4jFeat704Fixture;

impl Neo4jFeat704Fixture {
    fn create() -> Self {
        neo4j_run(
            NEO4J_DESCRIBE_URI,
            &[
                NEO4J_FEAT704_CLEANUP,
                "CREATE (:zz_feat704_P)-[:ZZ_FEAT704_REL]->(:zz_feat704_PQ)",
            ],
        )
        .expect("create Neo4j feat704 describe fixture");
        Self
    }
}

impl Drop for Neo4jFeat704Fixture {
    fn drop(&mut self) {
        if let Err(error) = neo4j_run(NEO4J_DESCRIBE_URI, &[NEO4J_FEAT704_CLEANUP]) {
            eprintln!("failed to clean up Neo4j feat704 describe fixture: {error}");
        }
    }
}

#[test]
fn pty_describe_exact_prefix_matches_submit_live_neo4j() {
    if !require_live_neo4j() {
        return;
    }
    let started = Instant::now();
    let fixture = Neo4jDescribeFixture::create();
    let mut shell = PtyShell::spawn_uri(NEO4J_DESCRIBE_URI, "describe-exact-prefix", &[], &[]);

    type_slow_40ms(&mut shell, ":describe zz_fix704_P");
    let typed = plain_text(&shell.seen);
    assert!(
        typed.contains("zz_fix704_PQ"),
        "menu did not offer the longer prefix-sharing label: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"label zz_fix704_P (");
    let submitted_text = plain_text(&submitted);
    assert!(
        submitted_text.contains("label zz_fix704_P ("),
        "Enter on an exact label did not submit :describe zz_fix704_P: {}",
        shell.output()
    );
    assert!(
        !submitted_text.contains("label zz_fix704_PQ ("),
        "Enter replaced the exact label with the longer prefix match: {}",
        shell.output()
    );

    type_slow_40ms(&mut shell, ":describe :ZZ_FIX704_REL");
    let typed = plain_text(&shell.seen);
    assert!(
        typed.contains("ZZ_FIX704_REL2"),
        "menu did not offer the longer prefix-sharing relationship type: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"relationship type ZZ_FIX704_REL (");
    let submitted_text = plain_text(&submitted);
    assert!(
        submitted_text.contains("relationship type ZZ_FIX704_REL ("),
        "Enter on an exact relationship type did not submit :describe :ZZ_FIX704_REL: {}",
        shell.output()
    );
    assert!(
        !submitted_text.contains("relationship type ZZ_FIX704_REL2 ("),
        "Enter replaced the exact relationship type with the longer prefix match: {}",
        shell.output()
    );

    let history = shell.quit().1;
    assert!(
        history.contains(":describe zz_fix704_P\n"),
        "exact label describe was not submitted as typed: {history:?}"
    );
    assert!(
        history.contains(":describe :ZZ_FIX704_REL\n"),
        "exact relationship describe was not submitted as typed: {history:?}"
    );
    drop(fixture);
    let elapsed = started.elapsed();
    eprintln!(
        "live PTY describe exact-prefix completion in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "live PTY describe test returned suspiciously fast: {elapsed:?}"
    );
}

#[test]
fn pty_describe_exact_prefix_match_submits_live_neo4j_feat704() {
    if !require_live_neo4j() {
        return;
    }
    let started = Instant::now();
    let fixture = Neo4jFeat704Fixture::create();
    let mut shell = PtyShell::spawn_uri(
        NEO4J_DESCRIBE_URI,
        "describe-exact-prefix-feat704",
        &[],
        &[],
    );

    type_slow_40ms(&mut shell, ":describe zz_feat704_P");
    let typed = plain_text(&shell.seen);
    assert!(
        typed.contains("zz_feat704_PQ"),
        "menu did not offer the longer prefix-sharing label: {}",
        shell.output()
    );
    let submitted = shell.submit(b"\r", b"label zz_feat704_P (");
    let submitted_text = plain_text(&submitted);
    assert!(
        submitted_text.contains("label zz_feat704_P ("),
        "Enter on an exact label did not submit :describe zz_feat704_P: {}",
        shell.output()
    );
    assert!(
        !submitted_text.contains("label zz_feat704_PQ ("),
        "Enter replaced the exact label with the longer prefix match: {}",
        shell.output()
    );
    let history = shell.quit().1;
    assert!(
        history.contains(":describe zz_feat704_P\n"),
        "exact label describe was not submitted as typed: {history:?}"
    );
    drop(fixture);
    let elapsed = started.elapsed();
    eprintln!(
        "live PTY feat704 describe exact-prefix completion in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "live PTY feat704 describe test returned suspiciously fast: {elapsed:?}"
    );
}

#[test]
fn pty_describe_without_argument_enter_prints_usage_error() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "describe-usage", &[], &[]);

    type_slow_40ms(&mut shell, ":describe");
    let bare = shell.submit(b"\r", b":describe expects a label or :REL_TYPE");
    let bare_text = plain_text(&bare);
    assert!(
        bare_text.contains(":describe expects a label or :REL_TYPE"),
        "bare :describe + Enter did not print its usage error: {}",
        shell.output()
    );
    assert!(
        bare_text.contains("INVALID_INPUT"),
        "bare :describe + Enter did not use the coded usage error: {}",
        shell.output()
    );

    type_slow_40ms(&mut shell, ":describe ");
    let opened = plain_text(&shell.seen);
    assert!(
        opened.contains("Alice"),
        ":describe argument menu was not open before Enter: {}",
        shell.output()
    );
    shell.write_input(b"\x1b");
    pump_until_quiet(&mut shell);
    let trailing = shell.submit(b"\r", b":describe expects a label or :REL_TYPE");
    let trailing_text = plain_text(&trailing);
    assert!(
        trailing_text.contains(":describe expects a label or :REL_TYPE"),
        ":describe with only a space + Enter did not print its usage error: {}",
        shell.output()
    );
    assert!(
        trailing_text.contains("INVALID_INPUT"),
        ":describe with only a space + Enter did not use the coded usage error: {}",
        shell.output()
    );
    let history = shell.quit().1;
    assert!(
        history.lines().any(|line| line == ":describe"),
        "bare :describe was not submitted: {history:?}"
    );
    assert!(
        history.lines().any(|line| line == ":describe "),
        ":describe with trailing space was not submitted: {history:?}"
    );
}

#[test]
fn pty_ui_format_json_keeps_shell_table_rendering_and_warnings() {
    let stub = StubRuntime::start();
    let config_dir = scratch_dir("config-ui-format");
    std::fs::write(
        config_dir.join("voyager.toml"),
        "[defaults]\nlimit = 1\n\n[ui]\nformat = \"json\"\n",
    )
    .expect("write project config");
    let mut shell = PtyShell::spawn_in_dir(&stub, "config-ui-format-shell", &config_dir, &[], &[]);

    let reply = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let text = plain_text(&reply);
    assert!(
        text.contains("│ str"),
        "interactive datatype row was lost under [ui] format = json: {text}"
    );
    assert!(
        text.contains("ROW_LIMIT_REACHED"),
        "row-limit warning was lost under [ui] format = json: {text}"
    );
    shell.quit();
    let _ = std::fs::remove_dir_all(&config_dir);
}

#[test]
fn pty_shell_format_switches_from_json_to_table_and_csv() {
    let stub = StubRuntime::start();
    let config_dir = scratch_dir("switch-json-table-csv");
    std::fs::write(
        config_dir.join("voyager.toml"),
        "[defaults]\nlimit = 1\n\n[ui]\nformat = \"json\"\n",
    )
    .expect("write project config");
    let mut shell = PtyShell::spawn_in_dir(
        &stub,
        "switch-json-table-csv-shell",
        &config_dir,
        &["-f", "json"],
        &[],
    );

    let json = plain_text(&shell.submit(b"RETURN 1 AS n;\r", b"\"columns\""));
    assert!(json.contains("\"truncated\":true"), "{json}");
    assert!(
        !json.contains("│ str"),
        "JSON result rendered a table datatype row: {json}"
    );

    let format_table = plain_text(&shell.submit(b":format table\r", b"format: table"));
    assert!(format_table.contains("format: table"), "{format_table}");
    let table = plain_text(&shell.submit(b"RETURN 1 AS n;\r", b"Alice"));
    assert!(
        table.contains("│ str"),
        ":format table after -f json lost the interactive datatype row: {table}"
    );
    assert!(
        table.contains("ROW_LIMIT_REACHED"),
        ":format table after -f json lost the row-limit warning: {table}"
    );
    assert!(
        table.lines().any(|line| line.trim() == "1 row"),
        ":format table after -f json lost the footer: {table}"
    );

    let format_csv = plain_text(&shell.submit(b":format csv\r", b"format: csv"));
    assert!(format_csv.contains("format: csv"), "{format_csv}");
    let csv = plain_text(&shell.submit(b"RETURN 1 AS n;\r", b"name,age"));
    assert!(
        csv.contains("Alice,30"),
        ":format csv did not render CSV rows: {csv}"
    );
    assert!(
        csv.contains("ROW_LIMIT_REACHED"),
        ":format csv lost the row-limit warning: {csv}"
    );
    assert!(
        !csv.contains("│ str") && !csv.lines().any(|line| line.trim() == "1 row"),
        ":format csv kept table rendering or footer: {csv}"
    );
    shell.quit();
    let _ = std::fs::remove_dir_all(&config_dir);
}

#[test]
fn pty_shell_format_switches_from_table_to_json() {
    let stub = StubRuntime::start();
    let config_dir = scratch_dir("switch-table-json");
    std::fs::write(
        config_dir.join("voyager.toml"),
        "[defaults]\nlimit = 1\n\n[ui]\nformat = \"text\"\n",
    )
    .expect("write project config");
    let mut shell = PtyShell::spawn_in_dir(
        &stub,
        "switch-table-json-shell",
        &config_dir,
        &["-f", "table"],
        &[],
    );

    let table = plain_text(&shell.submit(b"RETURN 1 AS n;\r", b"Alice"));
    assert!(
        table.contains("│ str"),
        "table session lost the interactive datatype row: {table}"
    );
    assert!(
        table.contains("ROW_LIMIT_REACHED"),
        "table session lost the row-limit warning: {table}"
    );
    assert!(
        table.lines().any(|line| line.trim() == "1 row"),
        "table session lost the footer: {table}"
    );

    let format_json = plain_text(&shell.submit(b":format json\r", b"format: json"));
    assert!(format_json.contains("format: json"), "{format_json}");
    let json = plain_text(&shell.submit(b"RETURN 1 AS n;\r", b"\"columns\""));
    assert!(
        json.contains("\"truncated\":true"),
        ":format json did not render JSON output: {json}"
    );
    assert!(
        !json.contains("│ str")
            && !json.lines().any(|line| line.trim() == "1 row")
            && !json.contains("ROW_LIMIT_REACHED"),
        ":format json kept table rendering or stderr warnings: {json}"
    );
    shell.quit();
    let _ = std::fs::remove_dir_all(&config_dir);
}

#[test]
fn pty_default_limit_zero_keeps_every_row() {
    let stub = StubRuntime::start();
    let config_dir = scratch_dir("config-limit-zero");
    std::fs::write(config_dir.join("voyager.toml"), "[defaults]\nlimit = 0\n")
        .expect("write project config");
    let mut shell = PtyShell::spawn_in_dir(&stub, "config-limit-zero-shell", &config_dir, &[], &[]);

    let reply = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let text = plain_text(&reply);
    assert!(text.contains("Alice"), "{text}");
    assert!(text.contains("Bob"), "{text}");
    assert!(!text.contains("ROW_LIMIT_REACHED"), "{text}");
    shell.quit();
    let _ = std::fs::remove_dir_all(&config_dir);
}

#[test]
fn pty_json_shell_startup_warning_reaches_the_result() {
    let stub = StubRuntime::start();
    let blocker_dir = scratch_dir("history-warning");
    let blocker = blocker_dir.join("not-a-directory");
    std::fs::write(&blocker, "x").expect("create blocker file");
    let blocker_text = blocker.to_string_lossy().to_string();
    let mut shell = PtyShell::spawn(
        &stub,
        "history-warning-shell",
        &["-f", "json"],
        &[("XDG_DATA_HOME", blocker_text.as_str())],
    );

    let reply = shell.submit(b"RETURN 1 AS n;\r", b"cannot open shell history");
    let text = plain_text(&reply);
    assert!(
        text.contains("cannot open shell history"),
        "startup history warning was dropped in -f json mode: {text}"
    );
    shell.quit();
    let _ = std::fs::remove_dir_all(&blocker_dir);
}

#[test]
fn pty_quiet_table_timing_prints_nothing() {
    let stub = StubRuntime::start();
    let mut shell = PtyShell::spawn(&stub, "quiet-timing", &["-q"], &[]);
    let _ = shell.submit(b":timing on\r", b"timing: on");
    let reply = shell.submit(b"RETURN 1 AS n;\r", b"Alice");
    let text = plain_text(&reply);
    assert!(
        !text.contains("time:"),
        "shell -q table timing still printed a time line: {text}"
    );
    shell.quit();
}

#[test]
fn pty_exit_alias_leaves_the_shell_cleanly() {
    let stub = StubRuntime::start();
    let shell = PtyShell::spawn(&stub, "exit-alias", &[], &[]);
    let (clean, text, _) = shell.finish(b":exit\r", Duration::from_secs(5));
    assert!(clean, ":exit did not leave the shell cleanly: {text}");
    assert!(
        !text.contains("unknown meta-command"),
        ":exit was rejected as an unknown meta-command: {text}"
    );
}
