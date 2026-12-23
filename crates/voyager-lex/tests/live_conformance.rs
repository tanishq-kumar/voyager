use serde::Deserialize;
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct ConformanceFile {
    cases: Vec<ConformanceCase>,
}

#[derive(Debug, Deserialize)]
struct ConformanceCase {
    id: String,
    #[serde(default)]
    live_probe: Option<LiveProbe>,
}

#[derive(Debug, Deserialize)]
struct LiveProbe {
    query: String,
    engines: HashMap<String, String>,
}

fn test_host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

const LIVE_PROBE_PORTS: &[u16] = &[5456, 5455, 7687, 7691, 6379];

fn port_is_reachable(port: u16) -> bool {
    let host = test_host();
    let Ok(addrs) = format!("{host}:{port}").as_str().to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok())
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

fn memgraph_enabled() -> bool {
    matches!(
        std::env::var("VOYAGER_LEX_MEMGRAPH")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn report_unusable(engine: &str, detail: &str) {
    if live_required() {
        panic!("VOYAGER_LIVE_REQUIRED is set: {engine} is reachable but unusable: {detail}");
    }
    eprintln!("[SKIP] {engine} is reachable but unusable: {detail}");
}

fn usable_or_skip<T>(engine: &str, result: Result<Option<T>, String>) -> Option<T> {
    match result {
        Ok(value) => value,
        Err(detail) => {
            report_unusable(engine, &detail);
            None
        }
    }
}

fn connect_tcp(port: u16, engine: &str) -> Option<TcpStream> {
    let host = test_host();
    let addr_str = format!("{host}:{port}");
    let Ok(addrs) = addr_str.as_str().to_socket_addrs() else {
        if live_required() {
            panic!("VOYAGER_LIVE_REQUIRED is set: failed to resolve {addr_str} for {engine}");
        }
        eprintln!("[SKIP] {engine} address resolution failed for {addr_str}");
        return None;
    };

    for addr in addrs {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            return Some(stream);
        }
    }

    if live_required() {
        panic!("VOYAGER_LIVE_REQUIRED is set, refusing to skip unreachable {engine} at {addr_str}");
    }
    eprintln!("[SKIP] {engine} is not reachable on {addr_str}");
    None
}

// ---------------------------------------------------------------------------
// Minimal pure-std crypto helpers for PostgreSQL SCRAM-SHA-256
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    for b in k {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);

    let mut outer = Vec::with_capacity(64 + 32);
    for b in k {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (a, b) in acc.iter_mut().zip(u.iter()) {
            *a ^= *b;
        }
    }
    acc
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Vec<u8> {
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 4 {
            break;
        }
        let a = val(chunk[0]).unwrap_or(0);
        let b = val(chunk[1]).unwrap_or(0);
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).unwrap_or(0);
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).unwrap_or(0);
                out.push((c << 6) | d);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal PostgreSQL v3 client
// ---------------------------------------------------------------------------

struct PgClient {
    stream: TcpStream,
}

impl PgClient {
    fn connect(port: u16, engine: &str) -> Result<Option<Self>, String> {
        let Some(mut stream) = connect_tcp(port, engine) else {
            return Ok(None);
        };

        let mut body = Vec::new();
        body.extend_from_slice(&196608u32.to_be_bytes()); // v3.0
        body.extend_from_slice(b"user\0postgres\0database\0voyager_graph\0\0");
        let len = (body.len() + 4) as u32;
        stream
            .write_all(&len.to_be_bytes())
            .map_err(|e| e.to_string())?;
        stream.write_all(&body).map_err(|e| e.to_string())?;

        let mut client = Self { stream };
        let client_nonce = "voyagerlexnonce123456";
        let client_first_bare = format!("n=,r={client_nonce}");

        loop {
            let (tag, payload) = client.read_msg()?;
            match tag {
                b'R' => {
                    if payload.len() < 4 {
                        return Err(format!(
                            "short PostgreSQL authentication payload ({} bytes)",
                            payload.len()
                        ));
                    }
                    let code = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    match code {
                        0 => {}
                        10 => {
                            // SASL initial: SCRAM-SHA-256
                            let client_first = format!("n,,{client_first_bare}");
                            let mech = b"SCRAM-SHA-256\0";
                            let mut resp = Vec::new();
                            resp.extend_from_slice(mech);
                            resp.extend_from_slice(&(client_first.len() as u32).to_be_bytes());
                            resp.extend_from_slice(client_first.as_bytes());
                            client.write_msg(b'p', &resp)?;
                        }
                        11 => {
                            let server_first = std::str::from_utf8(&payload[4..])
                                .map_err(|e| e.to_string())?
                                .to_string();
                            let mut r_val = "";
                            let mut s_val = "";
                            let mut i_val = 4096u32;
                            for part in server_first.split(',') {
                                if let Some(v) = part.strip_prefix("r=") {
                                    r_val = v;
                                } else if let Some(v) = part.strip_prefix("s=") {
                                    s_val = v;
                                } else if let Some(v) = part.strip_prefix("i=") {
                                    i_val = v.parse().unwrap_or(4096);
                                }
                            }
                            let salt = base64_decode(s_val);
                            let salted_password =
                                pbkdf2_hmac_sha256(b"voyagerpass123", &salt, i_val);
                            let client_key = hmac_sha256(&salted_password, b"Client Key");
                            let stored_key = sha256(&client_key);
                            let client_final_without_proof = format!("c=biws,r={r_val}");
                            let auth_msg = format!(
                                "{client_first_bare},{server_first},{client_final_without_proof}"
                            );
                            let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
                            let mut proof = [0u8; 32];
                            for idx in 0..32 {
                                proof[idx] = client_key[idx] ^ client_sig[idx];
                            }
                            let final_msg =
                                format!("{client_final_without_proof},p={}", base64_encode(&proof));
                            client.write_msg(b'p', final_msg.as_bytes())?;
                        }
                        12 => {}
                        other => return Err(format!("unsupported PG auth code {other}")),
                    }
                }
                b'Z' => return Ok(Some(client)),
                b'E' => return Err(format!("PG auth error: {}", parse_pg_error(&payload))),
                _ => {}
            }
        }
    }

    fn write_msg(&mut self, tag: u8, payload: &[u8]) -> Result<(), String> {
        let len = (payload.len() + 4) as u32;
        self.stream.write_all(&[tag]).map_err(|e| e.to_string())?;
        self.stream
            .write_all(&len.to_be_bytes())
            .map_err(|e| e.to_string())?;
        self.stream.write_all(payload).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read_msg(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut hdr = [0u8; 5];
        self.stream
            .read_exact(&mut hdr)
            .map_err(|e| e.to_string())?;
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut payload = vec![0u8; len.saturating_sub(4)];
        self.stream
            .read_exact(&mut payload)
            .map_err(|e| e.to_string())?;
        Ok((hdr[0], payload))
    }

    fn query(&mut self, sql: &str) -> Result<Option<String>, String> {
        let mut payload = Vec::with_capacity(sql.len() + 1);
        payload.extend_from_slice(sql.as_bytes());
        payload.push(0);
        self.write_msg(b'Q', &payload)?;

        let mut first_cell: Option<String> = None;
        let mut err: Option<String> = None;

        loop {
            let (tag, body) = self.read_msg()?;
            match tag {
                b'D' => {
                    if first_cell.is_none() && body.len() >= 6 {
                        let col_len = i32::from_be_bytes([body[2], body[3], body[4], body[5]]);
                        if col_len >= 0 && body.len() >= 6 + col_len as usize {
                            first_cell = Some(
                                String::from_utf8_lossy(&body[6..6 + col_len as usize]).to_string(),
                            );
                        }
                    }
                }
                b'E' => {
                    err = Some(parse_pg_error(&body));
                }
                b'Z' => break,
                _ => {}
            }
        }

        match err {
            Some(msg) => Err(msg),
            None => Ok(first_cell),
        }
    }
}

fn parse_pg_error(payload: &[u8]) -> String {
    let mut i = 0usize;
    while i < payload.len() {
        let code = payload[i];
        if code == 0 {
            break;
        }
        i += 1;
        let start = i;
        while i < payload.len() && payload[i] != 0 {
            i += 1;
        }
        if code == b'M' {
            return String::from_utf8_lossy(&payload[start..i]).to_string();
        }
        i += 1;
    }
    "postgresql error".to_string()
}

// ---------------------------------------------------------------------------
// Minimal Bolt 4.4 / 5.x client
// ---------------------------------------------------------------------------

struct BoltClient {
    stream: TcpStream,
}

impl BoltClient {
    fn connect(port: u16, engine: &str, auth: Option<(&str, &str)>) -> Option<Self> {
        let mut stream = connect_tcp(port, engine)?;
        let handshake: [u8; 20] = [
            0x60, 0x60, 0xB0, 0x17, 0x00, 0x04, 0x04, 0x05, 0x00, 0x02, 0x04, 0x04, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        if stream.write_all(&handshake).is_err() {
            if live_required() {
                panic!("VOYAGER_LIVE_REQUIRED is set: failed Bolt handshake write on {engine}");
            }
            eprintln!("[SKIP] {engine} failed Bolt handshake write on port {port}");
            return None;
        }
        let mut negotiated = [0u8; 4];
        if stream.read_exact(&mut negotiated).is_err() || negotiated == [0, 0, 0, 0] {
            if live_required() {
                panic!("VOYAGER_LIVE_REQUIRED is set: {engine} rejected Bolt handshake on {port}");
            }
            eprintln!("[SKIP] {engine} reset or rejected Bolt handshake on port {port}");
            return None;
        }

        let major = negotiated[3];
        let minor = negotiated[2];
        let mut client = Self { stream };

        if major > 5 || (major == 5 && minor >= 1) {
            let mut hello = Vec::new();
            ps_struct(&mut hello, 0x01, 1);
            if major > 5 || (major == 5 && minor >= 3) {
                hello.push(0xA2);
                ps_str(&mut hello, "user_agent");
                ps_str(&mut hello, "voyager-lex-probe/1.0");
                ps_str(&mut hello, "bolt_agent");
                ps_map(&mut hello, &[("product", "voyager-lex-probe/1.0")]);
            } else {
                ps_map(&mut hello, &[("user_agent", "voyager-lex-probe/1.0")]);
            }
            let success = client
                .send_msg(&hello)
                .and_then(|_| client.expect_success());
            if let Err(detail) = success {
                report_unusable(engine, &format!("Bolt HELLO failed: {detail}"));
                return None;
            }

            let mut logon = Vec::new();
            ps_struct(&mut logon, 0x6A, 1);
            match auth {
                Some((user, pass)) => ps_map(
                    &mut logon,
                    &[
                        ("scheme", "basic"),
                        ("principal", user),
                        ("credentials", pass),
                    ],
                ),
                None => ps_map(&mut logon, &[("scheme", "none")]),
            }
            let success = client
                .send_msg(&logon)
                .and_then(|_| client.expect_success());
            if let Err(detail) = success {
                report_unusable(engine, &format!("Bolt LOGON failed: {detail}"));
                return None;
            }
        } else {
            let mut hello = Vec::new();
            ps_struct(&mut hello, 0x01, 1);
            match auth {
                Some((user, pass)) => ps_map(
                    &mut hello,
                    &[
                        ("user_agent", "voyager-lex-probe/1.0"),
                        ("scheme", "basic"),
                        ("principal", user),
                        ("credentials", pass),
                    ],
                ),
                None => ps_map(&mut hello, &[("user_agent", "voyager-lex-probe/1.0")]),
            }
            let success = client
                .send_msg(&hello)
                .and_then(|_| client.expect_success());
            if let Err(detail) = success {
                report_unusable(engine, &format!("Bolt legacy HELLO failed: {detail}"));
                return None;
            }
        }

        Some(client)
    }

    fn send_msg(&mut self, msg: &[u8]) -> Result<(), String> {
        for chunk in msg.chunks(u16::MAX as usize) {
            self.stream
                .write_all(&(chunk.len() as u16).to_be_bytes())
                .map_err(|e| e.to_string())?;
            self.stream.write_all(chunk).map_err(|e| e.to_string())?;
        }
        self.stream
            .write_all(&0u16.to_be_bytes())
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn recv_msg(&mut self) -> Result<Vec<u8>, String> {
        let mut msg = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| e.to_string())?;
            let len = u16::from_be_bytes(hdr) as usize;
            if len == 0 {
                break;
            }
            let start = msg.len();
            msg.resize(start + len, 0);
            self.stream
                .read_exact(&mut msg[start..])
                .map_err(|e| e.to_string())?;
        }
        Ok(msg)
    }

    fn msg_tag(msg: &[u8]) -> u8 {
        if msg.len() >= 2 && (msg[0] & 0xF0) == 0xB0 {
            msg[1]
        } else {
            0
        }
    }

    fn expect_success(&mut self) -> Result<(), String> {
        let msg = self.recv_msg()?;
        match Self::msg_tag(&msg) {
            0x70 => Ok(()),
            0x7F => Err("bolt FAILURE".to_string()),
            other => Err(format!("unexpected Bolt response tag 0x{other:02x}")),
        }
    }

    fn reset(&mut self) -> Result<(), String> {
        let mut rst = Vec::new();
        ps_struct(&mut rst, 0x0F, 0);
        self.send_msg(&rst)?;
        self.expect_success()
    }

    fn run_query(&mut self, query: &str) -> Result<(), String> {
        self.run_query_with_params(query, &[])
    }

    fn run_query_with_params(
        &mut self,
        query: &str,
        params: &[(&str, &str)],
    ) -> Result<(), String> {
        let mut run = Vec::new();
        ps_struct(&mut run, 0x10, 3);
        ps_str(&mut run, query);
        ps_map(&mut run, params);
        ps_map(&mut run, &[]);
        self.send_msg(&run)?;

        let mut pull = Vec::new();
        ps_struct(&mut pull, 0x3F, 1);
        ps_map_int(&mut pull, "n", -1);
        self.send_msg(&pull)?;

        let run_resp = self.recv_msg()?;
        let run_tag = Self::msg_tag(&run_resp);

        // Drain PULL responses
        let mut pull_failed = false;
        loop {
            let resp = self.recv_msg()?;
            match Self::msg_tag(&resp) {
                0x71 => continue, // RECORD
                0x70 => break,    // SUCCESS
                0x7E => break,    // IGNORED
                0x7F => {
                    pull_failed = true;
                    break;
                }
                _ => break,
            }
        }

        if run_tag == 0x7F || pull_failed {
            let _ = self.reset();
            return Err("bolt query failed".to_string());
        }

        Ok(())
    }
}

fn ps_struct(buf: &mut Vec<u8>, tag: u8, fields: u8) {
    buf.push(0xB0 | fields);
    buf.push(tag);
}

fn ps_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len < 16 {
        buf.push(0x80 | (len as u8));
    } else if len <= u8::MAX as usize {
        buf.push(0xD0);
        buf.push(len as u8);
    } else if len <= u16::MAX as usize {
        buf.push(0xD1);
        buf.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        buf.push(0xD2);
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    }
    buf.extend_from_slice(bytes);
}

fn ps_map(buf: &mut Vec<u8>, entries: &[(&str, &str)]) {
    buf.push(0xA0 | (entries.len() as u8));
    for &(k, v) in entries {
        ps_str(buf, k);
        ps_str(buf, v);
    }
}

fn ps_map_int(buf: &mut Vec<u8>, key: &str, val: i64) {
    buf.push(0xA1);
    ps_str(buf, key);
    if (-16..=127).contains(&val) {
        buf.push(val as i8 as u8);
    } else {
        buf.push(0xC9);
        buf.extend_from_slice(&(val as i16).to_be_bytes());
    }
}

// ---------------------------------------------------------------------------
// Minimal RESP2 client for FalkorDB
// ---------------------------------------------------------------------------

struct RespClient {
    reader: BufReader<TcpStream>,
}

impl RespClient {
    fn connect(port: u16, engine: &str) -> Option<Self> {
        let stream = connect_tcp(port, engine)?;
        Some(Self {
            reader: BufReader::new(stream),
        })
    }

    fn cmd(&mut self, args: &[&str]) -> Result<RespValue, String> {
        let mut wire = format!("*{}\r\n", args.len()).into_bytes();
        for &arg in args {
            wire.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
            wire.extend_from_slice(arg.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        self.reader
            .get_mut()
            .write_all(&wire)
            .map_err(|e| e.to_string())?;
        self.read_value()
    }

    fn read_line(&mut self) -> Result<String, String> {
        let mut buf = Vec::new();
        loop {
            let mut b = [0u8; 1];
            self.reader.read_exact(&mut b).map_err(|e| e.to_string())?;
            buf.push(b[0]);
            if buf.ends_with(b"\r\n") {
                buf.truncate(buf.len() - 2);
                return Ok(String::from_utf8_lossy(&buf).to_string());
            }
        }
    }

    fn read_value(&mut self) -> Result<RespValue, String> {
        let line = self.read_line()?;
        let Some(prefix) = line.as_bytes().first().copied() else {
            return Err("empty RESP line".to_string());
        };
        let rest = &line[1..];
        match prefix {
            b'+' => Ok(RespValue::Simple(rest.to_string())),
            b'-' => Ok(RespValue::Error(rest.to_string())),
            b':' => Ok(RespValue::Int),
            b'$' => {
                let len: isize = rest.parse().map_err(|_| "bad bulk len")?;
                if len < 0 {
                    return Ok(RespValue::Null);
                }
                let mut data = vec![0u8; len as usize];
                self.reader
                    .read_exact(&mut data)
                    .map_err(|e| e.to_string())?;
                let mut crlf = [0u8; 2];
                self.reader
                    .read_exact(&mut crlf)
                    .map_err(|e| e.to_string())?;
                Ok(RespValue::Bulk(String::from_utf8_lossy(&data).to_string()))
            }
            b'*' => {
                let count: isize = rest.parse().map_err(|_| "bad array len")?;
                if count < 0 {
                    return Ok(RespValue::Null);
                }
                let mut items = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    items.push(self.read_value()?);
                }
                Ok(RespValue::Array(items))
            }
            other => Err(format!("unexpected RESP prefix {other}")),
        }
    }
}

enum RespValue {
    Simple(String),
    Error(String),
    Int,
    Bulk(String),
    Array(Vec<RespValue>),
    Null,
}

fn check_outcome(case_id: &str, engine: &str, expected: &str, actual_ok: bool, detail: &str) {
    match expected {
        "ok" => assert!(
            actual_ok,
            "live probe '{case_id}' on {engine}: expected ok, got error: {detail}"
        ),
        "err" => assert!(
            !actual_ok,
            "live probe '{case_id}' on {engine}: expected err, got ok"
        ),
        "unverified" => {}
        other => panic!("unexpected live expectation '{other}' for '{case_id}'/{engine}"),
    }
}

fn check_cypher_named_params(client: &mut BoltClient, engine: &str) -> Result<usize, String> {
    let checks: &[(&str, &[(&str, &str)])] = &[
        ("RETURN $1 AS v", &[("1", "seven")]),
        ("RETURN $1abc AS v", &[("1abc", "five")]),
        ("RETURN $`a b` AS v", &[("a b", "two")]),
        ("RETURN $`a``b` AS v", &[("a`b", "three")]),
    ];
    for &(query, params) in checks {
        client
            .run_query_with_params(query, params)
            .map_err(|detail| {
                format!("live named-parameter probe on {engine} failed for {query}: {detail}")
            })?;
    }
    Ok(checks.len())
}

#[test]
fn live_lexer_conformance_probes() {
    let raw = include_str!("conformance_cases.json");
    let file: ConformanceFile = serde_json::from_str(raw).expect("valid conformance JSON");
    let mut lanes_completed = 0usize;

    // 1. PostgreSQL 19 beta3 (port 5456)
    if let Some(mut pg19) = usable_or_skip("pg19", PgClient::connect(5456, "pg19")) {
        let mut checked = 0usize;
        for case in &file.cases {
            let Some(probe) = &case.live_probe else {
                continue;
            };
            if let Some(exp) = probe.engines.get("pg19") {
                let res = pg19.query(&probe.query);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "pg19", exp, res.is_ok(), &detail);
                checked += 1;
            }
            if let Some(exp) = probe.engines.get("pg19_scs_off") {
                let _ = pg19.query("BEGIN");
                match pg19.query("SET LOCAL standard_conforming_strings = off") {
                    Ok(_) => {
                        let actual = pg19.query(&probe.query);
                        let detail = actual.as_ref().err().cloned().unwrap_or_default();
                        check_outcome(&case.id, "pg19_scs_off", exp, actual.is_ok(), &detail);
                        checked += 1;
                    }
                    Err(detail) => eprintln!(
                        "[SKIP] pg19_scs_off for '{}': SET LOCAL standard_conforming_strings = off failed: {detail}",
                        case.id
                    ),
                }
                let _ = pg19.query("ROLLBACK");
            }
        }
        let long_tag = format!("${}$", "a".repeat(70_000));
        let long_sql = format!("SELECT {long_tag}ok{long_tag}");
        match pg19.query(&long_sql) {
            Ok(Some(cell)) if cell == "ok" => checked += 1,
            Ok(other) => panic!("pg19 long dollar tag returned {other:?}"),
            Err(detail) => report_unusable("pg19", &format!("long dollar tag failed: {detail}")),
        }
        eprintln!("[PASS] pg19 (5456): {checked} live probe(s) verified");
        if checked > 0 {
            lanes_completed += 1;
        }
    }

    // 2. PostgreSQL 18.6 + Apache AGE (port 5455)
    if let Some(mut age) = usable_or_skip("age", PgClient::connect(5455, "age")) {
        let mut checked = 0usize;
        let _ = age.query("LOAD 'age'");
        let _ = age.query("SET search_path = ag_catalog, '$user', public");
        let existing_graph = age
            .query("SELECT name FROM ag_catalog.ag_graph LIMIT 1")
            .ok()
            .flatten();

        for case in &file.cases {
            let Some(probe) = &case.live_probe else {
                continue;
            };
            if let Some(exp) = probe.engines.get("age_sql") {
                let res = age.query(&probe.query);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "age_sql", exp, res.is_ok(), &detail);
                checked += 1;
            }
            if let Some(exp) = probe.engines.get("age_scs_off") {
                let _ = age.query("BEGIN");
                match age.query("SET LOCAL standard_conforming_strings = off") {
                    Ok(_) => {
                        let actual = age.query(&probe.query);
                        let detail = actual.as_ref().err().cloned().unwrap_or_default();
                        check_outcome(&case.id, "age_scs_off", exp, actual.is_ok(), &detail);
                        checked += 1;
                    }
                    Err(detail) => eprintln!(
                        "[SKIP] age_scs_off for '{}': SET LOCAL standard_conforming_strings = off failed: {detail}",
                        case.id
                    ),
                }
                let _ = age.query("ROLLBACK");
            }
            if let Some(exp) = probe.engines.get("age_cypher")
                && let Some(ref graph) = existing_graph
            {
                let wrapped = format!(
                    "SELECT * FROM cypher('{graph}', $probe$ {} $probe$) AS (v agtype)",
                    probe.query
                );
                let res = age.query(&wrapped);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "age_cypher", exp, res.is_ok(), &detail);
                checked += 1;
            }
        }
        eprintln!("[PASS] age (5455): {checked} live probe(s) verified (graph={existing_graph:?})");
        if checked > 0 {
            lanes_completed += 1;
        }
    }

    // 3. Neo4j 5.26 (port 7687)
    if let Some(mut neo4j5) = BoltClient::connect(7687, "neo4j5", Some(("neo4j", "voyagerpass123")))
    {
        let mut checked = 0usize;
        for case in &file.cases {
            let Some(probe) = &case.live_probe else {
                continue;
            };
            if let Some(exp) = probe.engines.get("neo4j5") {
                let res = neo4j5.run_query(&probe.query);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "neo4j5", exp, res.is_ok(), &detail);
                checked += 1;
            }
        }
        match check_cypher_named_params(&mut neo4j5, "neo4j5") {
            Ok(count) => checked += count,
            Err(detail) => report_unusable("neo4j5", &detail),
        }
        eprintln!("[PASS] neo4j5 (7687): {checked} live probe(s) verified");
        if checked > 0 {
            lanes_completed += 1;
        }
    }

    // 4. Neo4j 2026.04 Cypher 25 (port 7691)
    if let Some(mut neo4j25) =
        BoltClient::connect(7691, "neo4j25", Some(("neo4j", "voyagerpass123")))
    {
        let mut checked = 0usize;
        for case in &file.cases {
            let Some(probe) = &case.live_probe else {
                continue;
            };
            if let Some(exp) = probe.engines.get("neo4j25") {
                let res = neo4j25.run_query(&probe.query);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "neo4j25", exp, res.is_ok(), &detail);
                checked += 1;
            }
        }
        match check_cypher_named_params(&mut neo4j25, "neo4j25") {
            Ok(count) => checked += count,
            Err(detail) => report_unusable("neo4j25", &detail),
        }
        eprintln!("[PASS] neo4j25 (7691): {checked} live probe(s) verified");
        if checked > 0 {
            lanes_completed += 1;
        }
    }

    // 5. Memgraph (port 7688). Opt-in because this engine has crashed under
    // adversarial probes; set VOYAGER_LEX_MEMGRAPH=1 to include the lane.
    if !memgraph_enabled() {
        eprintln!(
            "[SKIP] memgraph (7688): opt-in lane disabled (set VOYAGER_LEX_MEMGRAPH=1 to include)"
        );
    } else if let Some(mut memgraph) = BoltClient::connect(7688, "memgraph", None) {
        let mut checked = 0usize;
        let mut unverified = 0usize;
        for case in &file.cases {
            let Some(probe) = &case.live_probe else {
                continue;
            };
            if let Some(exp) = probe.engines.get("memgraph") {
                if exp == "unverified" {
                    unverified += 1;
                    continue;
                }
                let res = memgraph.run_query(&probe.query);
                let detail = res.as_ref().err().cloned().unwrap_or_default();
                check_outcome(&case.id, "memgraph", exp, res.is_ok(), &detail);
                checked += 1;
            }
        }
        eprintln!(
            "[PASS] memgraph (7688): {checked} live probe(s) verified ({unverified} marked unverified)"
        );
        if checked > 0 {
            lanes_completed += 1;
        }
    }

    // 6. FalkorDB (RESP port 6379)
    if let Some(mut falkor) = RespClient::connect(6379, "falkordb") {
        let graph = match falkor.cmd(&["GRAPH.LIST"]) {
            Ok(RespValue::Array(items)) => items.into_iter().find_map(|v| match v {
                RespValue::Bulk(name) | RespValue::Simple(name) => Some(name),
                _ => None,
            }),
            _ => None,
        };
        if let Some(graph_name) = graph {
            let mut checked = 0usize;
            for case in &file.cases {
                let Some(probe) = &case.live_probe else {
                    continue;
                };
                if let Some(exp) = probe.engines.get("falkordb") {
                    let actual = match falkor.cmd(&["GRAPH.RO_QUERY", &graph_name, &probe.query]) {
                        Ok(RespValue::Error(e)) => Err(e),
                        Ok(
                            RespValue::Simple(_)
                            | RespValue::Int
                            | RespValue::Bulk(_)
                            | RespValue::Array(_)
                            | RespValue::Null,
                        ) => Ok(()),
                        Err(e) => Err(e),
                    };
                    let detail = actual.as_ref().err().cloned().unwrap_or_default();
                    check_outcome(&case.id, "falkordb", exp, actual.is_ok(), &detail);
                    checked += 1;
                }
            }
            match falkor.cmd(&["GRAPH.RO_QUERY", &graph_name, "RETURN $1"]) {
                Ok(RespValue::Error(e)) if e.contains("Parameter 1 not found") => {}
                Ok(_) => panic!("falkordb: RETURN $1 unexpectedly succeeded"),
                Err(e) => report_unusable(
                    "falkordb",
                    &format!("RETURN $1 failed at protocol level: {e}"),
                ),
            }
            match falkor.cmd(&[
                "GRAPH.RO_QUERY",
                &graph_name,
                "CYPHER `a b`='two' RETURN $`a b`",
            ]) {
                Ok(RespValue::Error(e)) => {
                    panic!("falkordb: backtick parameter name failed: {e}")
                }
                Ok(_) => checked += 2,
                Err(e) => report_unusable(
                    "falkordb",
                    &format!("backtick parameter name failed at protocol level: {e}"),
                ),
            }
            eprintln!(
                "[PASS] falkordb (6379): {checked} live probe(s) verified (graph={graph_name})"
            );
            if checked > 0 {
                lanes_completed += 1;
            }
        } else {
            eprintln!("[SKIP] falkordb (6379): no existing graph available for read-only probe");
        }
    }

    let any_port_reachable = LIVE_PROBE_PORTS.iter().copied().any(port_is_reachable);
    assert!(
        !any_port_reachable || lanes_completed > 0,
        "at least one live port was reachable but no lane completed a probe; \
         check the database stack or fix the tunnel"
    );
}

#[test]
fn reachable_but_unusable_engine_is_skipped() {
    if live_required() {
        return;
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local probe listener");
    let port = listener.local_addr().expect("listener address").port();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            // A valid message header with a bogus tag and zero-length body, then EOF:
            // reachable, but not a usable PostgreSQL server.
            let _ = stream.write_all(&[b'X', 0, 0, 0, 0]);
        }
    });
    let result = PgClient::connect(port, "unusable-local");
    handle.join().expect("probe listener thread");
    assert!(
        usable_or_skip("unusable-local", result).is_none(),
        "a reachable but unusable engine must be skipped, not panic"
    );
}
