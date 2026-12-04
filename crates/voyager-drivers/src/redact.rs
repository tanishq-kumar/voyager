//! Credential redaction helpers for `Debug` output and user-facing messages.
//!
//! Nothing in this module ever renders a configured secret: a value is either
//! `None` (not set) or the literal `"***"`, so it stays clear whether a
//! credential is configured without disclosing it.

use std::collections::HashMap;
use std::fmt;

/// A credential rendered as `"***"`, or `None` when it is empty.
pub(crate) struct Secret<'a>(pub(crate) &'a str);

impl fmt::Debug for Secret<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("None")
        } else {
            f.write_str("\"***\"")
        }
    }
}

/// A credential byte string rendered as `"***"`, or `None` when it is empty.
#[cfg(feature = "postgres")]
pub(crate) struct SecretBytes<'a>(pub(crate) &'a [u8]);

#[cfg(feature = "postgres")]
impl fmt::Debug for SecretBytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("None")
        } else {
            f.write_str("\"***\"")
        }
    }
}

/// Query parameters with credential-looking values replaced by `"***"`.
pub(crate) struct RedactedParams<'a>(pub(crate) &'a HashMap<String, String>);

impl fmt::Debug for RedactedParams<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (key, value) in self.0 {
            if is_sensitive_key(key) && !value.is_empty() {
                map.entry(key, &"***");
            } else {
                map.entry(key, value);
            }
        }
        map.finish()
    }
}

/// Whether a field or parameter name conventionally carries a credential.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("password") || key.contains("token") || key.contains("secret")
}

/// Replaces a URI password (in the userinfo or a credential-named query
/// parameter) with `***`, keeping username, host, port, path, and every other
/// query parameter readable.
pub fn redact_uri(raw: &str) -> String {
    let mut redacted = redact_userinfo(raw);
    redact_query_secrets(&mut redacted);
    redacted
}

/// Replaces a URI userinfo password with `***` while leaving `@` inside
/// paths, queries, or fragments untouched on well-formed URIs.
pub fn redact_userinfo(raw: &str) -> String {
    if let Some((start, end)) = voyager_ogm::config::uri_userinfo_password_span(raw) {
        format!("{}***{}", &raw[..start], &raw[end..])
    } else {
        raw.to_string()
    }
}

fn redact_kv_pairs(segment: &str, out: &mut String) {
    for (index, pair) in segment.split('&').enumerate() {
        if index > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((key, value)) if is_sensitive_key(key) && !value.is_empty() => {
                out.push_str(key);
                out.push_str("=***");
            }
            _ => out.push_str(pair),
        }
    }
}

fn redact_query_secrets(raw: &mut String) {
    let (before_frag, frag_opt) = match raw.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (raw.as_str(), None),
    };
    if !before_frag.contains('?') && frag_opt.is_none() {
        return;
    }

    let mut redacted = String::with_capacity(raw.len());
    if let Some((prefix, query)) = before_frag.split_once('?') {
        redacted.push_str(prefix);
        redacted.push('?');
        redact_kv_pairs(query, &mut redacted);
    } else {
        redacted.push_str(before_frag);
    }

    if let Some(frag) = frag_opt {
        redacted.push('#');
        if let Some((frag_prefix, frag_query)) = frag.split_once('?') {
            redact_kv_pairs(frag_prefix, &mut redacted);
            redacted.push('?');
            redact_kv_pairs(frag_query, &mut redacted);
        } else {
            redact_kv_pairs(frag, &mut redacted);
        }
    }

    *raw = redacted;
}

const KNOWN_URI_SCHEMES: &[&str] = &[
    "bolt+ssc",
    "bolt+s",
    "bolt",
    "neo4j+ssc",
    "neo4j+s",
    "neo4j",
    "memgraph+ssc",
    "memgraph+s",
    "memgraph",
    "postgresql+ssc",
    "postgresql+s",
    "postgresql",
    "postgres+ssc",
    "postgres+s",
    "postgres",
    "age+ssc",
    "age+s",
    "age",
    "falkordbs",
    "falkordb",
    "falkor",
    "rediss",
    "redis",
    "valkeys",
    "valkey",
    "duckdb",
    "relatedb",
    "relate",
    "mock",
    "https",
    "http",
    "wss",
    "ws",
];

const LIBPQ_PEER_KEYS: &[&str] = &[
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "sslmode",
    "service",
    "connect_timeout",
    "passfile",
];

const LIBPQ_KEYS: &[&str] = &[
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "passfile",
    "channel_binding",
    "connect_timeout",
    "client_encoding",
    "options",
    "application_name",
    "fallback_application_name",
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "keepalives_count",
    "tcp_user_timeout",
    "replication",
    "gssencmode",
    "sslmode",
    "requiressl",
    "sslcompression",
    "sslcert",
    "sslkey",
    "sslrootcert",
    "sslcrl",
    "sslcrldir",
    "sslsni",
    "requirepeer",
    "ssl_min_protocol_version",
    "ssl_max_protocol_version",
    "krbsrvname",
    "gsslib",
    "gssdelegation",
    "service",
    "target_session_attrs",
    "load_balance_hosts",
];

fn is_scheme_boundary_byte(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

fn is_uri_span_stop_byte(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0x0b || matches!(b, b'"' | b'\'' | b'<' | b'>')
}

fn is_libpq_boundary_byte(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
}

fn is_space_byte(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0x0b
}

fn match_known_scheme_at(text: &str, sep: usize) -> Option<usize> {
    let prefix = &text[..sep];
    let bytes = prefix.as_bytes();
    for scheme in KNOWN_URI_SCHEMES {
        let len = scheme.len();
        if bytes.len() < len {
            continue;
        }
        let start = bytes.len() - len;
        if prefix[start..].eq_ignore_ascii_case(scheme)
            && (start == 0 || is_scheme_boundary_byte(bytes[start - 1]))
        {
            return Some(start);
        }
    }
    None
}

/// Redacts URI userinfo passwords and sensitive query/fragment parameters
/// across freeform text for known database and transport URI schemes.
pub fn redact_uri_credentials(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = text[search_from..].find("://") {
        let sep = search_from + rel;
        let Some(scheme_start) = match_known_scheme_at(text, sep) else {
            search_from = sep + 3;
            continue;
        };
        let mut span_end = sep + 3;
        while span_end < bytes.len() && !is_uri_span_stop_byte(bytes[span_end]) {
            span_end += 1;
        }
        // A valid URI span has at least one non-stop byte after "://".
        if span_end == sep + 3 {
            search_from = sep + 3;
            continue;
        }
        if scheme_start > copied {
            out.push_str(&text[copied..scheme_start]);
        }
        out.push_str(&redact_uri(&text[scheme_start..span_end]));
        copied = span_end;
        search_from = span_end;
    }

    if copied == 0 {
        return text.to_string();
    }
    out.push_str(&text[copied..]);
    out
}

#[derive(Clone, Copy)]
struct LibpqToken<'a> {
    key: &'a str,
    val_start: usize,
    val_end: usize,
    pair_end: usize,
}

fn parse_libpq_token(text: &str, start: usize) -> Option<LibpqToken<'_>> {
    let bytes = text.as_bytes();
    if start > 0 && !is_libpq_boundary_byte(bytes[start - 1]) {
        return None;
    }
    let rest = &text[start..];
    let key = LIBPQ_KEYS.iter().copied().find(|k| {
        rest.len() > k.len()
            && rest.is_char_boundary(k.len())
            && rest[..k.len()].eq_ignore_ascii_case(k)
            && bytes[start + k.len()] == b'='
    })?;

    let val_start = start + key.len() + 1;
    if val_start >= bytes.len() {
        return None;
    }

    let val_end = if bytes[val_start] == b'\'' {
        let mut i = val_start + 1;
        let mut closed = false;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                break;
            }
            if bytes[i] == b'\'' {
                i += 1;
                closed = true;
                break;
            }
            i += 1;
        }
        if !closed {
            return None;
        }
        i
    } else {
        let mut i = val_start;
        while i < bytes.len() && !is_space_byte(bytes[i]) && !matches!(bytes[i], b'"' | b'\'') {
            i += 1;
        }
        if i == val_start {
            return None;
        }
        i
    };

    Some(LibpqToken {
        key: &text[start..start + key.len()],
        val_start,
        val_end,
        pair_end: val_end,
    })
}

/// Redacts `password=...` in space-separated libpq key/value connection strings.
///
/// A DSN is redacted only when `password=...` appears alongside at least one
/// peer connection keyword (`host`, `hostaddr`, `port`, `dbname`, `user`,
/// `sslmode`, `service`, `connect_timeout`, or `passfile`), so standalone query
/// tokens remain untouched.
pub fn redact_libpq_dsn(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut pos = 0usize;

    while pos < bytes.len() {
        if !bytes[pos].is_ascii_alphabetic() {
            pos += 1;
            continue;
        }
        let Some(first) = parse_libpq_token(text, pos) else {
            pos += 1;
            continue;
        };

        let mut tokens = vec![first];
        let mut cur_end = first.pair_end;
        loop {
            let mut ws = cur_end;
            while ws < bytes.len() && is_space_byte(bytes[ws]) {
                ws += 1;
            }
            if ws == cur_end || ws >= bytes.len() {
                break;
            }
            let Some(next) = parse_libpq_token(text, ws) else {
                break;
            };
            cur_end = next.pair_end;
            tokens.push(next);
        }

        if tokens.len() >= 2 {
            let has_password = tokens
                .iter()
                .any(|t| t.key.eq_ignore_ascii_case("password"));
            let has_peer = tokens.iter().any(|t| {
                LIBPQ_PEER_KEYS
                    .iter()
                    .any(|p| t.key.eq_ignore_ascii_case(p))
            });
            if has_password && has_peer {
                for tok in &tokens {
                    if tok.key.eq_ignore_ascii_case("password") {
                        out.push_str(&text[copied..tok.val_start]);
                        out.push_str("***");
                        copied = tok.val_end;
                    }
                }
            }
            pos = cur_end;
        } else {
            pos = first.pair_end;
        }
    }

    if copied == 0 {
        return text.to_string();
    }
    out.push_str(&text[copied..]);
    out
}

/// Redacts both known-scheme URIs and libpq key/value DSN passwords.
pub fn redact_connection_credentials(text: &str) -> String {
    redact_libpq_dsn(&redact_uri_credentials(text))
}

/// Masks password credentials in a database URI (any scheme) or libpq DSN.
///
/// Plain strings without `://` or a libpq DSN are returned unchanged.
pub fn mask_uri_password(uri: &str) -> String {
    if uri.contains("://") {
        redact_uri(uri)
    } else {
        redact_libpq_dsn(uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_shows_none_when_absent() {
        assert_eq!(format!("{:?}", Secret("")), "None");
        assert_eq!(format!("{:?}", Secret("s3cr3t-326")), "\"***\"");
    }

    #[test]
    fn redact_uri_masks_userinfo_password_only() {
        assert_eq!(
            redact_uri("bolt://neo4j:s3cr3t-326@db:7687/movies"),
            "bolt://neo4j:***@db:7687/movies"
        );
        assert_eq!(
            redact_uri("voyager+bridge:postgresql://user:pw@[::1]:5456/graph?sslmode=require"),
            "voyager+bridge:postgresql://user:***@[::1]:5456/graph?sslmode=require"
        );
        assert_eq!(redact_uri("bolt://neo4j@db:7687"), "bolt://neo4j@db:7687");
        assert_eq!(redact_uri("duckdb://graph.db"), "duckdb://graph.db");
        assert_eq!(redact_uri("plain"), "plain");
    }

    #[test]
    fn redact_uri_masks_passwords_with_delimiters() {
        for raw in [
            "bolt://user:p/ss@host:7687/db",
            "bolt://user:p?ss@host:7687",
            "bolt://user:p#ss@host:7687",
            "bolt://user:p@ss:w/o?r#d@host:7687/db",
            "bolt://user:p%2Fss@host:7687/db",
        ] {
            let redacted = redact_uri(raw);
            assert!(
                redacted.starts_with("bolt://user:***@host:7687"),
                "raw={raw} -> {redacted}"
            );
            assert!(!redacted.contains("p/ss"), "{redacted}");
            assert!(!redacted.contains("p?ss"), "{redacted}");
            assert!(!redacted.contains("p#ss"), "{redacted}");
            assert!(!redacted.contains("p%2Fss"), "{redacted}");
        }
        assert_eq!(
            redact_uri("bolt://user:p/ss?q=1#f@host:7687/db?token=sec1#secret=sec2"),
            "bolt://user:***@host:7687/db?token=***#secret=***"
        );
    }

    #[test]
    fn redact_uri_preserves_at_in_path_or_query_when_no_userinfo() {
        for raw in [
            "bolt://localhost:7687/db?contact=ops@example.com",
            "bolt://localhost:7687/db/team@prod",
            "bolt://neo4j@localhost:7687/db?contact=ops@example.com",
            "voyager+bridge:postgresql://localhost:5456/graph?contact=ops@example.com",
        ] {
            assert_eq!(redact_uri(raw), raw);
            assert_eq!(redact_userinfo(raw), raw);
        }
        assert_eq!(
            redact_uri("bolt://neo4j:pw123@localhost:7687/db?contact=ops@example.com"),
            "bolt://neo4j:***@localhost:7687/db?contact=ops@example.com"
        );
        assert_eq!(
            redact_uri("bolt://localhost:7687/db?contact=ops@example.com&token=topsec"),
            "bolt://localhost:7687/db?contact=ops@example.com&token=***"
        );
    }

    #[test]
    fn redact_uri_masks_sensitive_query_parameters() {
        assert_eq!(
            redact_uri("bolt://db:7687?token=s3cr3t-326&database=movies"),
            "bolt://db:7687?token=***&database=movies"
        );
        assert_eq!(
            redact_uri("bolt://db:7687?password=&ssl=true"),
            "bolt://db:7687?password=&ssl=true"
        );
    }

    #[test]
    fn redact_uri_masks_sensitive_fragment_parameters() {
        assert_eq!(
            redact_uri("bolt://db:7687#token=s3cr3t-326&section=1"),
            "bolt://db:7687#token=***&section=1"
        );
        assert_eq!(
            redact_uri("bolt://db:7687?database=movies#password=s3cr3t-326"),
            "bolt://db:7687?database=movies#password=***"
        );
        assert_eq!(
            redact_uri("bolt://db:7687?token=s3cr3t-326#secret=topsecret"),
            "bolt://db:7687?token=***#secret=***"
        );
    }

    #[test]
    fn redact_uri_credentials_respects_known_schemes_and_boundaries() {
        assert_eq!(
            redact_uri_credentials(
                "connect failed for bolt+s://neo4j:pw123@h1:7687 and falkordb://:pw456@h2:6379/g"
            ),
            "connect failed for bolt+s://neo4j:***@h1:7687 and falkordb://:***@h2:6379/g"
        );
        assert_eq!(
            redact_uri_credentials("voyager+bridge:postgresql://user:pw@[::1]:5456/db"),
            "voyager+bridge:postgresql://user:***@[::1]:5456/db"
        );
        assert_eq!(
            redact_uri_credentials("not_bolt://u:secret@h and ratio a://b:c@d"),
            "not_bolt://u:secret@h and ratio a://b:c@d"
        );
        assert_eq!(
            redact_uri_credentials("not_bolt://h?password=secret"),
            "not_bolt://h?password=secret"
        );
        assert_eq!(
            redact_uri_credentials("bolt://host/db?token=s3cr3t&database=neo4j — café"),
            "bolt://host/db?token=***&database=neo4j — café"
        );
    }

    #[test]
    fn redact_libpq_dsn_and_mask_uri_password_cases() {
        assert_eq!(
            redact_libpq_dsn("host=db.local port=5432 user=alice password=super_secret dbname=app"),
            "host=db.local port=5432 user=alice password=*** dbname=app"
        );
        assert_eq!(
            redact_libpq_dsn(
                "user='alice' password='my\\' secret pw' host=db.local sslmode=require"
            ),
            "user='alice' password=*** host=db.local sslmode=require"
        );
        // Query tokens without libpq peer context stay untouched.
        assert_eq!(
            redact_libpq_dsn("SELECT * FROM users WHERE password=keep_me"),
            "SELECT * FROM users WHERE password=keep_me"
        );
        assert_eq!(
            redact_libpq_dsn("sslmode=require password='héllo world' host=db.local"),
            "sslmode=require password=*** host=db.local"
        );
        assert_eq!(
            mask_uri_password("mysql://u:secret_pw@host:3306/db"),
            "mysql://u:***@host:3306/db"
        );
        assert_eq!(
            mask_uri_password("host=db.local user=alice password=secret"),
            "host=db.local user=alice password=***"
        );
        assert_eq!(mask_uri_password("plain_string"), "plain_string");
    }
}
