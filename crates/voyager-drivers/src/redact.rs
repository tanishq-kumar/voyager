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
    key.contains("password")
        || key.contains("passwd")
        || key.contains("token")
        || key.contains("secret")
        || key == "pwd"
        || key.ends_with("_pwd")
        || key == "pass"
        || key.ends_with("_pass")
}

const VOYAGER_URI_PREFIXES: &[&str] = &[
    "voyager+native:",
    "voyager+bridge:",
    "voyager-drivers:",
    "voyager:",
    "vn:",
    "voy:",
];

fn looks_like_strict_authority(after_at: &str) -> bool {
    let authority = after_at
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_at)
        .trim();
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return false;
    }
    if authority.starts_with('[') && authority.contains(']') {
        return true;
    }
    if let Some((host, port)) = authority.rsplit_once(':')
        && !host.is_empty()
        && !port.is_empty()
        && port.len() <= 5
        && port.chars().all(|c| c.is_ascii_digit())
        && port.parse::<u16>().is_ok()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return true;
    }
    authority.eq_ignore_ascii_case("localhost")
        || authority.eq_ignore_ascii_case("host")
        || authority.parse::<std::net::Ipv4Addr>().is_ok()
}

fn looks_like_host_after_at(after_at: &str) -> bool {
    if looks_like_strict_authority(after_at) {
        return true;
    }
    let authority = after_at
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_at)
        .trim();
    !authority.is_empty()
        && !authority.chars().any(char::is_whitespace)
        && authority.contains('.')
        && authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn authority_looks_complete(segment: &str) -> bool {
    if segment.eq_ignore_ascii_case("localhost") || segment.eq_ignore_ascii_case("host") {
        return true;
    }
    if segment.contains('.') {
        return true;
    }
    if let Some((host, port)) = segment.rsplit_once(':')
        && !host.is_empty()
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

/// Inspects the substring after `scheme://` for an unencoded `@`, `/`, `?`, or `#`
/// inside a userinfo password, returning `(userinfo_at_index, offending_char)`.
pub(crate) fn find_malformed_userinfo(after_scheme: &str) -> Option<(usize, char)> {
    if after_scheme.starts_with('[') {
        return None;
    }
    let first_at = after_scheme.find('@')?;
    let first_delim = after_scheme.find(['/', '?', '#']);

    if let Some(delim) = first_delim
        && delim < first_at
    {
        let before_delim = &after_scheme[..delim];
        let colon = before_delim.find(':')?;
        let password_prefix = &before_delim[colon + 1..];
        if password_prefix.is_empty() {
            return None;
        }
        let is_numeric_prefix = password_prefix.chars().all(|c| c.is_ascii_digit());
        // Scan `@` positions after `delim` from right to left so a later email in a
        // query string does not hide an authority `@` before it.
        let mut candidates: Vec<usize> = after_scheme[delim + 1..]
            .match_indices('@')
            .map(|(off, _)| delim + 1 + off)
            .collect();
        candidates.reverse();

        let matched_at = if is_numeric_prefix {
            let is_hash = after_scheme.as_bytes()[delim] == b'#';
            candidates.into_iter().find(|&at| {
                let after_at = &after_scheme[at + 1..];
                looks_like_strict_authority(after_at)
                    || (is_hash
                        && !after_scheme[delim + 1..at].contains('=')
                        && looks_like_host_after_at(after_at))
            })
        } else {
            candidates
                .iter()
                .copied()
                .find(|&at| looks_like_strict_authority(&after_scheme[at + 1..]))
                .or_else(|| {
                    candidates
                        .iter()
                        .copied()
                        .find(|&at| looks_like_host_after_at(&after_scheme[at + 1..]))
                })
                .or(Some(first_at))
        }?;
        let offending = after_scheme.as_bytes()[delim] as char;
        return Some((matched_at, offending));
    }

    let userinfo = &after_scheme[..first_at];
    let colon = userinfo.find(':')?;
    let auth_end = first_delim.unwrap_or(after_scheme.len());

    // First check whether a later `@` after `/`, `?`, or `#` looks like the real host.
    if let Some(delim) = first_delim {
        let between_at_and_delim = &after_scheme[first_at + 1..delim];
        let mut candidates: Vec<usize> = after_scheme[delim + 1..]
            .match_indices('@')
            .map(|(off, _)| delim + 1 + off)
            .collect();
        candidates.reverse();
        if let Some(later_at) = candidates.into_iter().find(|&at| {
            let after_at = &after_scheme[at + 1..];
            looks_like_strict_authority(after_at)
                || (!authority_looks_complete(between_at_and_delim)
                    && looks_like_host_after_at(after_at))
        }) {
            let password_span = &after_scheme[colon + 1..later_at];
            let offending = password_span
                .chars()
                .find(|c| matches!(c, '#' | '/' | '?' | '@'))
                .unwrap_or(after_scheme.as_bytes()[delim] as char);
            return Some((later_at, offending));
        }
    }

    // Check for an extra `@` inside the authority before any `/`, `?`, or `#`.
    if let Some(rel_last_at) = after_scheme[first_at + 1..auth_end].rfind('@') {
        let last_auth_at = first_at + 1 + rel_last_at;
        return Some((last_auth_at, '@'));
    }

    None
}

fn uri_userinfo_password_span(raw: &str) -> Option<(usize, usize)> {
    let mut prefix_len = 0usize;
    let mut rest_with_scheme = raw;
    for prefix in VOYAGER_URI_PREFIXES {
        if let Some(after) = raw.strip_prefix(prefix) {
            prefix_len = prefix.len();
            rest_with_scheme = after;
            break;
        }
    }

    let scheme_end = rest_with_scheme.find("://")?;
    let authority_start = prefix_len + scheme_end + 3;
    let after_scheme = &raw[authority_start..];
    if after_scheme.starts_with('[') {
        return None;
    }

    if let Some((malformed_at, _)) = find_malformed_userinfo(after_scheme) {
        let userinfo = &after_scheme[..malformed_at];
        let colon = userinfo.find(':')?;
        let mask_start = if userinfo[..colon].contains('@') {
            // Unencoded `@` before `:` means username/password split is ambiguous; mask all userinfo.
            0
        } else {
            colon + 1
        };
        return Some((authority_start + mask_start, authority_start + malformed_at));
    }

    let first_at = after_scheme.find('@')?;
    let has_ws_before_at = after_scheme[..first_at].chars().any(char::is_whitespace);
    if !has_ws_before_at
        && let Ok(parsed) = url::Url::parse(rest_with_scheme)
        && !parsed.cannot_be_a_base()
    {
        parsed.password()?;
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        let at = authority.rfind('@')?;
        let userinfo = &authority[..at];
        let colon = userinfo.find(':')?;
        return Some((authority_start + colon + 1, authority_start + at));
    }

    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let at = authority.rfind('@')?;
    let userinfo = &authority[..at];
    let colon = userinfo.find(':')?;
    Some((authority_start + colon + 1, authority_start + at))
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
    if let Some((start, end)) = uri_userinfo_password_span(raw) {
        format!("{}***{}", &raw[..start], &raw[end..])
    } else {
        raw.to_string()
    }
}

fn redact_kv_pairs(segment: &str, out: &mut String) -> bool {
    let mut last_was_sensitive = false;
    for (index, pair) in segment.split('&').enumerate() {
        if index > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((key, value)) if is_sensitive_key(key) => {
                last_was_sensitive = true;
                if value.is_empty() {
                    out.push_str(pair);
                } else {
                    out.push_str(key);
                    out.push_str("=***");
                }
            }
            _ => {
                last_was_sensitive = false;
                out.push_str(pair);
            }
        }
    }
    last_was_sensitive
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
    let mut last_query_sensitive = false;
    if let Some((prefix, query)) = before_frag.split_once('?') {
        redacted.push_str(prefix);
        redacted.push('?');
        last_query_sensitive = redact_kv_pairs(query, &mut redacted);
    } else {
        redacted.push_str(before_frag);
    }

    if let Some(frag) = frag_opt {
        let frag_first_pair = frag.split('&').next().unwrap_or(frag);
        if last_query_sensitive && !frag_first_pair.contains('=') {
            // A `#` inside a sensitive query value (e.g. `?password=sup#ersecret`) must not
            // leak the tail after `#`. Ensure the key ends with `=***` and drop/mask the tail.
            if redacted.ends_with('=') {
                redacted.push_str("***");
            }
            if let Some((_, rest_after_amp)) = frag.split_once('&') {
                redacted.push('&');
                redact_kv_pairs(rest_after_amp, &mut redacted);
            }
        } else {
            redacted.push('#');
            if let Some((frag_prefix, frag_query)) = frag.split_once('?') {
                redact_kv_pairs(frag_prefix, &mut redacted);
                redacted.push('?');
                redact_kv_pairs(frag_query, &mut redacted);
            } else {
                redact_kv_pairs(frag, &mut redacted);
            }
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

/// Maximum bytes the free-text scan looks ahead for the `@` that ends a URI
/// password containing spaces.
const URI_SPACED_PASSWORD_LOOKAHEAD: usize = 1024;

fn looks_like_uri_host_start(bytes: &[u8], at: usize) -> bool {
    matches!(bytes.get(at + 1), Some(b) if b.is_ascii_alphanumeric() || *b == b'[')
}

enum SpacedPasswordAction {
    /// Extend the URI span to include the closing `@host`.
    Extend(usize),
    /// Mask `start..end` because no `@` closes the userinfo before the line ends.
    Mask { start: usize, end: usize },
}

/// Extends a whitespace-terminated URI span to the `@` of a userinfo password
/// that contains spaces, or decides which password candidate to mask outright.
///
/// The `@` look-ahead is bounded (at most [`URI_SPACED_PASSWORD_LOOKAHEAD`]
/// bytes and never across a line break or another `://`). When no `@` closes the
/// userinfo, the password candidate is masked from just after the `:` to the end
/// of the line or the next `://`, so a truncated message, a long password, or a
/// following URI cannot leak it.
///
/// A purely numeric token before the space is a port (for example
/// `host:7687`), so it stays readable when no `@` follows. This is a deliberate
/// limitation: without `@` a numeric password prefix cannot be told apart from
/// a port.
///
/// A password containing an unencoded `@` cannot be told apart from the end of
/// the userinfo and is therefore treated as an ordinary userinfo delimiter; such
/// URIs are invalid and must percent-encode `@` as `%40`.
fn spaced_password_action(text: &str, sep: usize, span_end: usize) -> Option<SpacedPasswordAction> {
    let bytes = text.as_bytes();
    let userinfo = text.get(sep + 3..span_end)?;
    if userinfo.contains('@') {
        return None;
    }
    let authority_end = userinfo.find(['/', '?', '#']).unwrap_or(userinfo.len());
    let authority = &userinfo[..authority_end];
    if authority.eq_ignore_ascii_case(":memory:") {
        return None;
    }
    let colon = authority.find(':')?;
    if colon + 1 == authority.len() {
        // A trailing colon with no password prefix is not a credential.
        return None;
    }
    let token = &authority[colon + 1..];
    let password_start = sep + 3 + colon + 1;

    let at_limit = span_end
        .saturating_add(URI_SPACED_PASSWORD_LOOKAHEAD)
        .min(bytes.len());
    let mut region_end = bytes.len();
    let mut i = span_end;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => {
                region_end = i;
                break;
            }
            b':' if bytes.get(i + 1) == Some(&b'/') && bytes.get(i + 2) == Some(&b'/') => {
                // Leave the next URI's scheme out of the masked region.
                let mut next_scheme = i;
                while next_scheme > password_start
                    && !is_scheme_boundary_byte(bytes[next_scheme - 1])
                {
                    next_scheme -= 1;
                }
                region_end = next_scheme;
                break;
            }
            b'@' if i < at_limit && looks_like_uri_host_start(bytes, i) => {
                return Some(SpacedPasswordAction::Extend(i + 1));
            }
            _ => i += 1,
        }
    }

    if token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut mask_end = region_end;
    while mask_end > password_start && bytes[mask_end - 1].is_ascii_whitespace() {
        mask_end -= 1;
    }
    (mask_end > password_start).then_some(SpacedPasswordAction::Mask {
        start: password_start,
        end: mask_end,
    })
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
        let Some(suffix) = prefix.get(start..) else {
            // The scheme length lands inside a multi-byte character.
            continue;
        };
        if suffix.eq_ignore_ascii_case(scheme)
            && (start == 0 || is_scheme_boundary_byte(bytes[start - 1]))
        {
            return Some(start);
        }
    }
    None
}

/// Redacts URI userinfo passwords and sensitive query/fragment parameters
/// across freeform text for known database and transport URI schemes.
///
/// As a security-first tradeoff, a line that pairs a `host:port` authority with
/// a later `@host` may have its host and port masked as if they were userinfo.
/// When no `@` closes the userinfo, the password candidate is masked even if the
/// message ends before the host; an authority whose token after `:` is purely
/// numeric is treated as `host:port` and left readable. Passwords containing a
/// literal `@` are not supported: such URIs are invalid, and an unencoded `@`
/// cannot be told apart from the end of the userinfo.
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
        let scheme = &text[scheme_start..sep];
        let is_embedded_or_mock = scheme.eq_ignore_ascii_case("duckdb")
            || scheme.eq_ignore_ascii_case("relate")
            || scheme.eq_ignore_ascii_case("relatedb")
            || scheme.eq_ignore_ascii_case("mock");
        if !is_embedded_or_mock {
            match spaced_password_action(text, sep, span_end) {
                Some(SpacedPasswordAction::Extend(extended)) => {
                    span_end = extended;
                    while span_end < bytes.len() && !is_uri_span_stop_byte(bytes[span_end]) {
                        span_end += 1;
                    }
                }
                Some(SpacedPasswordAction::Mask { start, end }) => {
                    if scheme_start > copied {
                        out.push_str(&text[copied..scheme_start]);
                    }
                    out.push_str(&text[scheme_start..start]);
                    out.push_str("***");
                    copied = end;
                    search_from = end;
                    continue;
                }
                None => {}
            }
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

/// Masks `password` when the whole input reads as `user:password@host`.
///
/// The username and the text after the last `@` must look like a username and a host,
/// so sentences, SQL text and Windows paths stay unchanged. The password itself may hold
/// any character, including `?`, `#`, `/`, `@` and spaces.
fn redact_schemeless_userinfo(raw: &mut String) {
    let (Some(colon), Some(last_at)) = (raw.find(':'), raw.rfind('@')) else {
        return;
    };
    if colon > last_at {
        return;
    }
    let username = &raw[..colon];
    let password = &raw[colon + 1..last_at];
    let host = raw[last_at + 1..].split(['/', '?', '#']).next();
    let is_username = username
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@'));
    let is_host = host.is_some_and(|h| {
        h.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '[' | ']'))
    });
    let is_drive_path = username.len() == 1 && password.starts_with('\\');
    if !is_username || !is_host || is_drive_path {
        return;
    }
    let mask_start = if username.contains('@') { 0 } else { colon + 1 };
    *raw = format!("{}***{}", &raw[..mask_start], &raw[last_at..]);
}

/// Masks password credentials in a database URI (any scheme) or libpq DSN.
///
/// Handles URIs with `://` (including unknown schemes), inputs without `://`
/// carrying `user:password@host` or `?password=` secrets, and libpq key/value DSNs.
pub fn mask_uri_password(uri: &str) -> String {
    if uri.contains("://") {
        redact_uri(uri)
    } else {
        let mut out = redact_libpq_dsn(uri);
        redact_query_secrets(&mut out);
        redact_schemeless_userinfo(&mut out);
        out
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
    fn redact_uri_masks_spaced_and_hashed_passwords_up_to_the_last_at() {
        for (raw, expected) in [
            (
                "bolt://neo4j:S3cr3t pa@ss#w0rd@127.0.0.1:7687",
                "bolt://neo4j:***@127.0.0.1:7687",
            ),
            (
                "bolt://neo4j:Hunter2 x@yz#Q@127.0.0.1:7687",
                "bolt://neo4j:***@127.0.0.1:7687",
            ),
            (
                "bolt://neo4j:p#ss@127.0.0.1:7687",
                "bolt://neo4j:***@127.0.0.1:7687",
            ),
        ] {
            let redacted = redact_uri(raw);
            assert_eq!(redacted, expected, "raw={raw}");
            for fragment in ["S3cr3t", "pa@ss", "ss#w0rd", "Hunter2", "yz", "p#ss"] {
                assert!(!redacted.contains(fragment), "{raw} -> {redacted}");
            }
        }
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
    fn redact_uri_credentials_masks_passwords_with_spaces_in_free_text() {
        assert_eq!(
            redact_uri_credentials("connection failed: bolt://user:my pass@host:7687"),
            "connection failed: bolt://user:***@host:7687"
        );
        assert_eq!(
            redact_uri_credentials("connect postgresql://u:p a s s@h/db now"),
            "connect postgresql://u:***@h/db now"
        );
        assert_eq!(
            redact_uri_credentials("failed bolt://user:p  a  s  s@host:7687/db after"),
            "failed bolt://user:***@host:7687/db after"
        );
        assert_eq!(
            redact_uri_credentials("failed to reach bolt://user:my pass@host:7687."),
            "failed to reach bolt://user:***@host:7687."
        );
        // Ordinary text after a URI without userinfo credentials stays visible.
        assert_eq!(
            redact_uri_credentials("failed to reach bolt://host:7687 after 3 retries"),
            "failed to reach bolt://host:7687 after 3 retries"
        );
        // An `@` later on the same line triggers the security-first over-redaction.
        assert_eq!(
            redact_uri_credentials(
                "failed to reach bolt://host:7687 after contacting ops@example.com"
            ),
            "failed to reach bolt://host:***@example.com"
        );
    }

    #[test]
    fn redact_uri_credentials_masks_numeric_spaced_passwords_in_free_text() {
        assert_eq!(
            redact_uri_credentials("bolt://u:1234 abc@host:7687 refused"),
            "bolt://u:***@host:7687 refused"
        );
        assert_eq!(
            redact_uri_credentials("bolt://u:12 34@host"),
            "bolt://u:***@host"
        );
    }

    #[test]
    fn redact_uri_credentials_over_redacts_host_port_before_an_at_sign() {
        let redacted = redact_uri_credentials("bolt://host:7687 refused by admin@example.com");
        assert_eq!(redacted, "bolt://host:***@example.com");
        assert!(!redacted.contains("7687"), "{redacted}");
        assert!(!redacted.contains("admin"), "{redacted}");
        assert!(!redacted.contains("refused"), "{redacted}");
        // Without an `@` on the line, host and port stay readable.
        assert_eq!(
            redact_uri_credentials("failed to reach bolt://host:7687 after 3 retries"),
            "failed to reach bolt://host:7687 after 3 retries"
        );
    }

    #[test]
    fn redact_uri_credentials_does_not_look_past_another_uri() {
        assert_eq!(
            redact_uri_credentials("bolt://host:7687 then postgresql://u:p@h/db"),
            "bolt://host:7687 then postgresql://u:***@h/db"
        );
    }

    #[test]
    fn redact_uri_credentials_masks_a_password_without_a_closing_at_sign() {
        assert_eq!(
            redact_uri_credentials("connect failed for bolt://u:my pass"),
            "connect failed for bolt://u:***"
        );
        assert_eq!(
            redact_uri_credentials("failed bolt://u:my pass after 3 retries"),
            "failed bolt://u:***"
        );
        assert_eq!(
            redact_uri_credentials("failed bolt://u:my pass\nafter 3 retries"),
            "failed bolt://u:***\nafter 3 retries"
        );
        // A numeric first token is a port and stays readable when there is no `@`.
        assert_eq!(
            redact_uri_credentials("bolt://host:7687 after 3 retries"),
            "bolt://host:7687 after 3 retries"
        );
    }

    #[test]
    fn redact_uri_credentials_masks_before_another_uri_and_beyond_the_lookahead() {
        assert_eq!(
            redact_uri_credentials("bolt://u:my pass postgresql://u2:p@h2"),
            "bolt://u:*** postgresql://u2:***@h2"
        );
        let long_password = format!("bolt://u:my {} @h", "x".repeat(2000));
        assert_eq!(redact_uri_credentials(&long_password), "bolt://u:***");
        let inside_lookahead = format!("bolt://u:my {}@h", "x".repeat(1000));
        assert_eq!(redact_uri_credentials(&inside_lookahead), "bolt://u:***@h");
    }

    #[test]
    fn redact_uri_credentials_is_utf8_boundary_safe() {
        assert_eq!(redact_uri_credentials("a€://x"), "a€://x");
        assert_eq!(redact_uri_credentials("a𝄞://x"), "a𝄞://x");
        assert_eq!(redact_uri_credentials("éé://host"), "éé://host");
        assert_eq!(
            redact_uri_credentials("bolt://üser:päss@hôst:7687"),
            "bolt://üser:***@hôst:7687"
        );
        assert_eq!(
            redact_uri_credentials("bolt://ü:my päss@hôst"),
            "bolt://ü:***@hôst"
        );
        // A multi-byte character at the look-ahead boundary must not panic.
        let boundary = format!("bolt://u:my {}é pass@h", "x".repeat(1000));
        assert_eq!(redact_uri_credentials(&boundary), "bolt://u:***@h");
    }

    #[test]
    fn redact_uri_credentials_never_panics_on_utf8_prefixes() {
        let text = "démo€𝄞://üser:my päss@hôst:7ß77 postgresql://écrit:mot de passe@hôte/db";
        for (index, _) in text.char_indices() {
            let _ = redact_uri_credentials(&text[..index]);
        }
        let _ = redact_uri_credentials(text);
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
            mask_uri_password("not_a_uri_u:S3cr3tVal@host"),
            "not_a_uri_u:***@host"
        );
        assert_eq!(
            mask_uri_password("not_a_uri?password=S3cr3tVal"),
            "not_a_uri?password=***"
        );
        assert_eq!(
            mask_uri_password("mysql://host?password=S3cr3tVal"),
            "mysql://host?password=***"
        );
        assert_eq!(
            mask_uri_password("host=db.local user=alice password=secret"),
            "host=db.local user=alice password=***"
        );
        assert_eq!(mask_uri_password("plain_string"), "plain_string");
        for raw in [
            "not_a_uri_u:pa?ss@host",
            "not_a_uri_u:pa#ss@host",
            "not_a_uri_u:pa/s s@host",
            "not_a_uri_u:p@ss@host",
        ] {
            assert_eq!(mask_uri_password(raw), "not_a_uri_u:***@host", "{raw}");
        }
        assert_eq!(
            mask_uri_password("u:pw@[::1]:7687/db?x=1"),
            "u:***@[::1]:7687/db?x=1"
        );
        for text in [
            r"C:\Users\alice\file@2x.png",
            "Connection to 127.0.0.1:5432 failed for ops@example.com",
            "SELECT 'a:b@c' AS val",
            "MATCH (n {email: 'alice@example.com', tag: 'x:y'}) RETURN n",
            "[::1]:7687 contact=ops@example.com",
        ] {
            assert_eq!(mask_uri_password(text), text);
        }
        assert_eq!(
            redact_uri_credentials("relate://:memory:?graph=rg"),
            "relate://:memory:?graph=rg"
        );
        assert_eq!(
            redact_uri_credentials("duckdb://:memory:"),
            "duckdb://:memory:"
        );
        assert_eq!(
            mask_uri_password("relate://:memory:?graph=rg"),
            "relate://:memory:?graph=rg"
        );
        assert_eq!(mask_uri_password("duckdb://:memory:"), "duckdb://:memory:");
    }

    #[test]
    fn redact_uri_masks_review_password_variants_and_preserves_ipv6_paths() {
        for raw in [
            "bolt://neo4j:123#abc@127.0.0.1:7687",
            "bolt://neo4j:123/abc@127.0.0.1:7687",
            "bolt://neo4j:123?abc@127.0.0.1:7687",
            "bolt://neo4j:p@ss/word@127.0.0.1:7687",
            "bolt://neo4j:p@ss?word@127.0.0.1:7687",
            "bolt://neo4j:p@ss#word@127.0.0.1:7687",
            "bolt://neo4j:p@ss@127.0.0.1:7687",
            "postgresql://postgres:123#abc@127.0.0.1:5456/voyager_graph",
            "age://postgres:p@ss/word@127.0.0.1:5455/voyager_graph",
            "falkordb://:p@ss?word@127.0.0.1:6379/g",
            "bolt://neo4j:S3cr3t pass@127.0.0.1:7687",
            "bolt://neo4j:pässwörd@127.0.0.1:7687",
            "bolt://neo4j:p%40ss%2Fw%3Frd%23x@127.0.0.1:7687",
        ] {
            let redacted = redact_uri(raw);
            for fragment in [
                "123#abc",
                "123/abc",
                "123?abc",
                "p@ss",
                "word",
                "S3cr3t",
                "pässwörd",
                "p%40ss",
            ] {
                assert!(!redacted.contains(fragment), "raw={raw} -> {redacted}");
            }
            assert!(
                redacted.contains("***@127.0.0.1"),
                "raw={raw} -> {redacted}"
            );
        }

        // IPv6 literals with `@` in path or query must remain intact.
        for valid_ipv6 in [
            "bolt://[::1]:7687/db/team@prod",
            "bolt://[::1]:7687/db?contact=ops@example.com",
        ] {
            assert_eq!(redact_uri(valid_ipv6), valid_ipv6);
            assert_eq!(redact_userinfo(valid_ipv6), valid_ipv6);
        }

        // Query-string pwd/pass and `#` tails inside sensitive values must be redacted.
        assert_eq!(
            redact_uri("bolt://127.0.0.1:7687/db?pwd=supersecret"),
            "bolt://127.0.0.1:7687/db?pwd=***"
        );
        assert_eq!(
            redact_uri("bolt://127.0.0.1:7687/db?pass=supersecret"),
            "bolt://127.0.0.1:7687/db?pass=***"
        );
        let hash_tail = redact_uri("bolt://127.0.0.1:7687/db?password=sup#ersecret");
        assert!(!hash_tail.contains("ersecret"), "{hash_tail}");
        assert!(!hash_tail.contains("sup"), "{hash_tail}");
        assert!(hash_tail.contains("password=***"), "{hash_tail}");
    }
}
