//! Offline Bolt handshake retry contract for post-connect governance.
//!
//! A local fake Bolt server stalls the first handshake and answers the second,
//! so `voyager exec` must retry the preflight connection and then apply the
//! handshake-reported FalkorDB target before any statement is sent.

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("voyager-contract-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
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

fn run_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .env("XDG_DATA_HOME", dir.join("home/.local/share"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .expect("run voyager")
}

fn push_pack_string(buf: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    if bytes.len() <= 15 {
        buf.push(0x80 | bytes.len() as u8);
    } else if bytes.len() <= 255 {
        buf.push(0xD0);
        buf.push(bytes.len() as u8);
    } else {
        buf.push(0xD1);
        buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    buf.extend_from_slice(bytes);
}

fn push_success(buf: &mut Vec<u8>, metadata: &[(&str, &str)]) {
    buf.push(0xB1);
    buf.push(0x70);
    if metadata.is_empty() {
        buf.push(0xA0);
    } else {
        buf.push(0xA0 | metadata.len() as u8);
        for (key, value) in metadata {
            push_pack_string(buf, key);
            push_pack_string(buf, value);
        }
    }
}

fn push_failure(buf: &mut Vec<u8>, code: &str, message: &str) {
    buf.push(0xB1);
    buf.push(0x7F);
    buf.push(0xA2);
    push_pack_string(buf, "code");
    push_pack_string(buf, code);
    push_pack_string(buf, "message");
    push_pack_string(buf, message);
}

fn write_message(stream: &mut TcpStream, payload: &[u8]) {
    let len = u16::try_from(payload.len()).expect("payload fits a Bolt chunk");
    stream.write_all(&len.to_be_bytes()).expect("write length");
    stream.write_all(payload).expect("write payload");
    stream.write_all(&[0, 0]).expect("write end chunk");
    stream.flush().expect("flush");
}

fn read_message(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut payload = Vec::new();
    loop {
        let mut len = [0u8; 2];
        stream.read_exact(&mut len)?;
        let len = u16::from_be_bytes(len) as usize;
        if len == 0 {
            break;
        }
        let mut chunk = vec![0u8; len];
        stream.read_exact(&mut chunk)?;
        payload.extend_from_slice(&chunk);
    }
    Ok(payload)
}

fn serve_bolt(mut stream: TcpStream, runs: Arc<AtomicUsize>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut handshake = [0u8; 20];
    if stream.read_exact(&mut handshake).is_err() {
        return;
    }
    if stream.write_all(&[0x00, 0x00, 0x04, 0x05]).is_err() {
        return;
    }
    let _ = stream.flush();
    let Ok(hello) = read_message(&mut stream) else {
        return;
    };
    if hello.len() < 2 || hello[0] != 0xB1 || hello[1] != 0x01 {
        return;
    }
    let mut response = Vec::new();
    push_success(&mut response, &[("server", "FalkorDB/4.14.0")]);
    write_message(&mut stream, &response);
    let Ok(logon) = read_message(&mut stream) else {
        return;
    };
    if logon.len() < 2 || logon[0] != 0xB1 || logon[1] != 0x6A {
        return;
    }
    response.clear();
    push_success(&mut response, &[]);
    write_message(&mut stream, &response);
    loop {
        let Ok(message) = read_message(&mut stream) else {
            return;
        };
        if message.len() < 2 {
            return;
        }
        match message[1] {
            0x10 => {
                runs.fetch_add(1, Ordering::SeqCst);
                response.clear();
                push_failure(
                    &mut response,
                    "Neo.ClientError.Statement.SyntaxError",
                    "unexpected RUN",
                );
                write_message(&mut stream, &response);
            }
            0x02 => return,
            _ => {}
        }
    }
}

#[test]
fn bolt_handshake_stall_is_retried_before_post_connect_governance() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("addr");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let connections = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let connections_server = connections.clone();
    let runs_server = runs.clone();
    let stop_server = stop.clone();
    let server = thread::spawn(move || {
        let mut accepted = 0usize;
        let mut workers = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while accepted < 2 && !stop_server.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking stream");
                    let index = connections_server.fetch_add(1, Ordering::SeqCst);
                    accepted += 1;
                    if index == 0 {
                        let stop_worker = stop_server.clone();
                        workers.push(thread::spawn(move || {
                            let mut stream = stream;
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut handshake = [0u8; 20];
                            let _ = stream.read_exact(&mut handshake);
                            let stall = Instant::now() + Duration::from_millis(1600);
                            while Instant::now() < stall && !stop_worker.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(10));
                            }
                            let _ = stream.shutdown(Shutdown::Both);
                        }));
                    } else {
                        let runs_conn = runs_server.clone();
                        workers.push(thread::spawn(move || serve_bolt(stream, runs_conn)));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept: {error}"),
            }
        }
        for worker in workers {
            let _ = worker.join();
        }
        accepted
    });

    let dir = TempDir::new("bolt-handshake-retry");
    let uri = format!("bolt://{addr}?connect_timeout=1");
    let started = Instant::now();
    let output = run_in(
        dir.path(),
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "memgraph",
            "--read-only",
            "-f",
            "json",
            "CALL custom.readOtherProc() YIELD v RETURN v",
        ],
    );
    let elapsed = started.elapsed();
    stop.store(true, Ordering::SeqCst);
    let accepted = server.join().expect("server thread");

    assert_eq!(accepted, 2, "must accept the retry connection");
    assert_eq!(connections.load(Ordering::SeqCst), 2, "must retry once");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "statement must not be sent");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let payload: Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|error| panic!("stderr is not JSON ({error}): {stderr}"));
    assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
    assert!(
        elapsed >= Duration::from_millis(900),
        "first handshake should stall for the configured connect timeout: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "retry should recover promptly: {elapsed:?}"
    );
}
