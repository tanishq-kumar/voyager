//! SHA-256 hashing, `voyager.sum` checksum manifest, and deterministic plan hashing.

use std::collections::BTreeMap;

use crate::error::{Error, Result};
pub use crate::fs_digest::{sha256_bytes, sha256_hex, sha256_prefixed};

/// Normalizes `sha256:<hex>` or `<64-hex>` into canonical `sha256:<lowercase-hex>`.
pub fn normalize_checksum(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let hex_part = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::MigrationError(
            "Invalid SHA-256 digest: expected 'sha256:<64 hex chars>'".to_string(),
        ));
    }
    Ok(format!("sha256:{}", hex_part.to_ascii_lowercase()))
}

/// Parsed `voyager.sum` checksum manifest mapping revision id -> `sha256:<hex>`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChecksumManifest {
    /// Ordered revision entries (`revision_id` -> `sha256:<hex>`).
    pub entries: BTreeMap<String, String>,
}

impl ChecksumManifest {
    /// Parses a `voyager.sum` manifest string.
    pub fn parse(content: &str) -> Result<Self> {
        let mut entries = BTreeMap::new();
        for (line_idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_no = line_idx + 1;
            let mut parts = line.split_whitespace();
            let Some(rev_id) = parts.next() else {
                continue;
            };
            let Some(digest) = parts.next() else {
                return Err(Error::MigrationChecksumMismatch(format!(
                    "Malformed voyager.sum: invalid entry on line {line_no}: expected '<revision_id> <sha256:...>'"
                )));
            };
            if parts.next().is_some() {
                return Err(Error::MigrationChecksumMismatch(format!(
                    "Malformed voyager.sum: invalid entry on line {line_no}: unexpected trailing tokens"
                )));
            }
            let normalized = normalize_checksum(digest).map_err(|_| {
                Error::MigrationChecksumMismatch(format!(
                    "Malformed voyager.sum: invalid entry on line {line_no}: expected 'sha256:<64 hex chars>'"
                ))
            })?;
            if entries.insert(rev_id.to_string(), normalized).is_some() {
                return Err(Error::MigrationChecksumMismatch(format!(
                    "Malformed voyager.sum: invalid entry on line {line_no}: duplicate revision"
                )));
            }
        }
        Ok(Self { entries })
    }

    /// Serializes the manifest in deterministic LF-delimited format.
    pub fn render(&self) -> String {
        let mut out = String::from("# Voyager migrations checksum manifest v1\n");
        for (id, digest) in &self.entries {
            out.push_str(&format!("{id} {digest}\n"));
        }
        out
    }

    /// Verifies that every entry in `voyager.sum` matches `actual` (`id -> checksum`),
    /// and that every revision on disk is recorded when `require_complete` is true.
    pub fn verify(&self, actual: &BTreeMap<String, String>, require_complete: bool) -> Result<()> {
        for (rev_id, expected) in &self.entries {
            let Some(found) = actual.get(rev_id) else {
                return Err(Error::MigrationChecksumMismatch(format!(
                    "Revision '{rev_id}' listed in voyager.sum is missing from migrations directory"
                )));
            };
            if found != expected {
                return Err(Error::MigrationChecksumMismatch(format!(
                    "Checksum mismatch for revision '{rev_id}': voyager.sum has {expected}, disk has {found}"
                )));
            }
        }
        if require_complete {
            for rev_id in actual.keys() {
                if !self.entries.contains_key(rev_id) {
                    return Err(Error::MigrationChecksumMismatch(format!(
                        "Revision '{rev_id}' on disk is missing from voyager.sum"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Normalizes text line endings (`\r\n` -> `\n`) so checksums are OS-independent.
pub(crate) fn normalize_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}
