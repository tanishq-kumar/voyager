//! Loading, ordering, checksum verification, and linting of migration directories.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::schema_diff::EngineTarget;

use super::checksum::{ChecksumManifest, normalize_lf, sha256_prefixed};
use super::compiler::{CompileMigrationOptions, compile_plan};
use super::model::{
    LintIssue, LintReport, LintSeverity, LoadedRevision, MIGRATION_SCHEMA_VERSION, MigrationChain,
    MigrationDirection, MigrationRevision, MigrationStep, StepSafety,
};

/// File name of the migration checksum manifest.
pub const VOYAGER_SUM_FILENAME: &str = "voyager.sum";

fn validate_revision_id(id: &str) -> Result<()> {
    if id.is_empty() || id.eq_ignore_ascii_case("base") || id.eq_ignore_ascii_case("head") {
        return Err(Error::MigrationError(format!(
            "Invalid revision id '{id}': must be non-empty and not reserved ('base', 'head')"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::MigrationError(format!(
            "Invalid revision id '{id}': only ASCII alphanumeric characters, '_', '-', and '.' are allowed"
        )));
    }
    Ok(())
}

fn validate_relative_path(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(Error::MigrationError(format!(
            "Raw migration file path '{rel}' must be relative to the migrations directory"
        )));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(Error::MigrationError(format!(
                "Raw migration file path '{rel}' must not escape the migrations directory"
            )));
        }
    }
    Ok(())
}

fn collect_raw_file_paths(steps: &[MigrationStep], out: &mut Vec<String>) {
    for step in steps {
        if let MigrationStep::RawFile { path, .. } = step {
            out.push(path.clone());
        }
    }
}

fn compute_revision_checksum(
    primary_content: &str,
    raw_files: &BTreeMap<String, String>,
) -> String {
    let mut material = String::new();
    material.push_str(&normalize_lf(primary_content));
    for (rel_path, body) in raw_files {
        material.push_str("\n---raw:");
        material.push_str(rel_path);
        material.push('\n');
        material.push_str(&normalize_lf(body));
    }
    sha256_prefixed(material.as_bytes())
}

/// Metadata parsed from header comments (`// @voyager ...` or `-- @voyager ...`) of standalone raw files.
struct RawFileHeader {
    id: String,
    parent: Option<String>,
    direction: String,
    dialect: Option<String>,
    description: Option<String>,
    safety: Option<StepSafety>,
    body: String,
}

fn parse_raw_header(content: &str, path: &Path) -> Result<Option<RawFileHeader>> {
    let mut id: Option<String> = None;
    let mut parent: Option<String> = None;
    let mut direction = "upgrade".to_string();
    let mut dialect: Option<String> = None;
    let mut description: Option<String> = None;
    let mut safety: Option<StepSafety> = None;
    let mut found_marker = false;
    let mut body_lines = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        let comment_rest = trimmed
            .strip_prefix("//")
            .or_else(|| trimmed.strip_prefix("--"))
            .map(str::trim);
        if let Some(rest) = comment_rest
            && let Some(tag_rest) = rest.strip_prefix("@voyager")
        {
            found_marker = true;
            let kv = tag_rest.trim();
            if let Some((k, v)) = kv.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "id" => id = Some(val.to_string()),
                    "parent" => {
                        if !val.is_empty() && !val.eq_ignore_ascii_case("none") && val != "null" {
                            parent = Some(val.to_string());
                        }
                    }
                    "direction" => direction = val.to_ascii_lowercase(),
                    "dialect" => {
                        if !val.is_empty() {
                            dialect = Some(val.to_string());
                        }
                    }
                    "description" => description = Some(val.to_string()),
                    "safety" => {
                        safety = match val.to_ascii_lowercase().as_str() {
                            "safe" => {
                                return Err(Error::MigrationError(format!(
                                    "Invalid @voyager safety 'safe' in '{}'; raw migrations cannot be 'safe', expected 'caution' or 'destructive'",
                                    path.display()
                                )));
                            }
                            "caution" => Some(StepSafety::Caution),
                            "destructive" => Some(StepSafety::Destructive),
                            other => {
                                return Err(Error::MigrationError(format!(
                                    "Invalid @voyager safety '{other}' in '{}'; expected 'caution' or 'destructive'",
                                    path.display()
                                )));
                            }
                        };
                    }
                    _ => {}
                }
            }
            continue;
        }
        body_lines.push(line);
    }

    if !found_marker {
        return Ok(None);
    }
    let Some(id) = id else {
        return Ok(None);
    };
    Ok(Some(RawFileHeader {
        id,
        parent,
        direction,
        dialect,
        description,
        safety,
        body: body_lines.join("\n"),
    }))
}

fn parse_dollar_quote_tag(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'$') {
        return None;
    }
    let len = chars.len();
    if start + 1 < len && chars[start + 1] == '$' {
        return Some(start + 2);
    }
    let first = *chars.get(start + 1)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut i = start + 2;
    while i < len {
        let ch = chars[i];
        if ch == '$' {
            return Some(i + 1);
        }
        if !(ch.is_ascii_alphanumeric() || ch == '_') {
            return None;
        }
        i += 1;
    }
    None
}

fn is_cypher_family_dialect(dialect: Option<&str>) -> bool {
    dialect
        .and_then(|raw| EngineTarget::parse(raw, None).ok())
        .is_some_and(EngineTarget::is_cypher_family)
}

fn is_escape_string_prefix(chars: &[char], quote_idx: usize) -> bool {
    if quote_idx == 0 || chars[quote_idx] != '\'' {
        return false;
    }
    let prev = chars[quote_idx - 1];
    if prev != 'E' && prev != 'e' {
        return false;
    }
    if quote_idx >= 2 {
        let before = chars[quote_idx - 2];
        if before.is_ascii_alphanumeric() || before == '_' {
            return false;
        }
    }
    true
}

/// Splits raw SQL or Cypher text on `;` outside quotes, dollar-quoted strings, line comments, and block comments.
///
/// Uses standard-conforming SQL string rules by default (`\'` is only an escape inside `E'...'`
/// literals), while allowing backslash escapes in Cypher-family dialects.
pub fn split_raw_statements(text: &str) -> Vec<String> {
    split_raw_statements_for_dialect(text, None)
}

/// Dialect-aware version of [`split_raw_statements`].
pub fn split_raw_statements_for_dialect(text: &str, dialect: Option<&str>) -> Vec<String> {
    let mut stmts = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut quote: Option<(char, bool)> = None;
    let cypher_escapes = is_cypher_family_dialect(dialect);

    while i < len {
        let ch = chars[i];
        if let Some((q, allow_backslash)) = quote {
            current.push(ch);
            if allow_backslash && ch == '\\' && i + 1 < len {
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == q {
                if (q == '\'' || q == '"') && i + 1 < len && chars[i + 1] == q {
                    current.push(q);
                    i += 2;
                    continue;
                }
                quote = None;
            }
            i += 1;
            continue;
        }

        // Line comments: // ... or -- ...
        if (ch == '/' && i + 1 < len && chars[i + 1] == '/')
            || (ch == '-' && i + 1 < len && chars[i + 1] == '-')
        {
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            if !current.ends_with(char::is_whitespace) && !current.is_empty() {
                current.push(' ');
            }
            continue;
        }

        // Block comments: /* ... */ (supports nesting)
        if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if chars[i] == '/' && i + 1 < len && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if !current.ends_with(char::is_whitespace) && !current.is_empty() {
                current.push(' ');
            }
            continue;
        }

        // PostgreSQL dollar-quoted strings: $$...$$ or $tag$...$tag$
        if ch == '$'
            && let Some(tag_end) = parse_dollar_quote_tag(&chars, i)
        {
            let tag: Vec<char> = chars[i..tag_end].to_vec();
            let tag_len = tag.len();
            for &tc in &tag {
                current.push(tc);
            }
            i = tag_end;
            while i < len {
                if i + tag_len <= len && chars[i..i + tag_len] == tag[..] {
                    for &tc in &tag {
                        current.push(tc);
                    }
                    i += tag_len;
                    break;
                }
                current.push(chars[i]);
                i += 1;
            }
            continue;
        }

        if ch == '\'' || ch == '"' || ch == '`' {
            let allow_backslash = match ch {
                '`' => false,
                '"' => cypher_escapes,
                '\'' => cypher_escapes || is_escape_string_prefix(&chars, i),
                _ => false,
            };
            quote = Some((ch, allow_backslash));
            current.push(ch);
            i += 1;
            continue;
        }

        if ch == ';' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                stmts.push(trimmed.to_string());
            }
            current.clear();
            i += 1;
            continue;
        }

        current.push(ch);
        i += 1;
    }
    let tail = current.trim();
    if !tail.is_empty() {
        stmts.push(tail.to_string());
    }
    stmts
}

/// Loads and validates a linear revision chain from `dir`.
pub fn load_migrations_dir(dir: &Path) -> Result<MigrationChain> {
    if !dir.exists() {
        return Err(Error::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Migrations directory '{}' does not exist", dir.display()),
        )));
    }
    if !dir.is_dir() {
        return Err(Error::MigrationError(format!(
            "Migrations path '{}' is not a directory",
            dir.display()
        )));
    }

    let mut json_paths = Vec::new();
    let mut raw_paths = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("json") {
            json_paths.push(path);
        } else if ext.eq_ignore_ascii_case("cypher") || ext.eq_ignore_ascii_case("sql") {
            raw_paths.push(path);
        }
    }
    json_paths.sort();
    raw_paths.sort();

    let mut loaded: Vec<LoadedRevision> = Vec::new();
    let mut claimed_raw_files: HashSet<PathBuf> = HashSet::new();

    for path in json_paths {
        let content = fs::read_to_string(&path)?;
        let rev: MigrationRevision = serde_json::from_str(&content).map_err(|err| {
            Error::MigrationError(format!(
                "Invalid migration JSON in '{}': {err}",
                path.display()
            ))
        })?;
        if rev.schema_version != MIGRATION_SCHEMA_VERSION {
            return Err(Error::MigrationError(format!(
                "Unsupported migration schema_version {} in '{}' (expected {MIGRATION_SCHEMA_VERSION})",
                rev.schema_version,
                path.display()
            )));
        }
        validate_revision_id(&rev.id)?;

        let mut rel_raw_paths = Vec::new();
        collect_raw_file_paths(&rev.upgrade, &mut rel_raw_paths);
        collect_raw_file_paths(&rev.downgrade, &mut rel_raw_paths);
        let mut raw_files = BTreeMap::new();
        for rel in rel_raw_paths {
            validate_relative_path(&rel)?;
            let target = dir.join(&rel);
            let body = fs::read_to_string(&target).map_err(|err| {
                Error::MigrationError(format!(
                    "Cannot read raw migration file '{}' referenced by '{}': {err}",
                    target.display(),
                    rev.id
                ))
            })?;
            if let Ok(canon) = fs::canonicalize(&target) {
                claimed_raw_files.insert(canon);
            }
            raw_files.insert(rel, body);
        }

        let checksum = compute_revision_checksum(&content, &raw_files);
        loaded.push(LoadedRevision {
            revision: rev,
            checksum,
            source_path: path,
            raw_files,
        });
    }

    // Standalone opt-in raw `.cypher` / `.sql` revisions (not already claimed by a JSON revision).
    struct PendingRaw {
        header: RawFileHeader,
        raw_content: String,
        path: PathBuf,
        default_dialect: String,
    }
    let mut standalone_by_id: BTreeMap<String, Vec<PendingRaw>> = BTreeMap::new();
    for path in raw_paths {
        if let Ok(canon) = fs::canonicalize(&path)
            && claimed_raw_files.contains(&canon)
        {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        let Some(header) = parse_raw_header(&content, &path)? else {
            continue;
        };
        validate_revision_id(&header.id)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("cypher")
            .to_ascii_lowercase();
        let default_dialect = if ext == "sql" { "sql" } else { "cypher" }.to_string();
        standalone_by_id
            .entry(header.id.clone())
            .or_default()
            .push(PendingRaw {
                header,
                raw_content: content,
                path,
                default_dialect,
            });
    }

    for (id, parts) in standalone_by_id {
        let mut parent = None;
        let mut description = None;
        let mut upgrade = Vec::new();
        let mut downgrade = Vec::new();
        let mut combined_content = String::new();
        let mut first_path = None;

        for part in parts {
            if first_path.is_none() {
                first_path = Some(part.path.clone());
            }
            if part.header.parent.is_some() {
                if parent.is_some() && parent != part.header.parent {
                    return Err(Error::MigrationError(format!(
                        "Conflicting parent declarations across raw files for revision '{id}'"
                    )));
                }
                parent = part.header.parent.clone();
            }
            if description.is_none() {
                description = part.header.description.clone();
            }
            let resolved_dialect = part
                .header
                .dialect
                .clone()
                .unwrap_or_else(|| part.default_dialect.clone());
            let stmts = split_raw_statements_for_dialect(
                &part.header.body,
                Some(resolved_dialect.as_str()),
            );
            let step = MigrationStep::Raw {
                dialect: Some(resolved_dialect),
                statement: None,
                statements: stmts,
                statements_by_dialect: BTreeMap::new(),
                safety: part.header.safety,
            };
            match part.header.direction.as_str() {
                "upgrade" | "up" => upgrade.push(step),
                "downgrade" | "down" => downgrade.push(step),
                other => {
                    return Err(Error::MigrationError(format!(
                        "Invalid @voyager direction '{other}' in '{}'; expected upgrade or downgrade",
                        part.path.display()
                    )));
                }
            }
            combined_content.push_str(&normalize_lf(&part.raw_content));
            combined_content.push('\n');
        }

        let checksum = sha256_prefixed(combined_content.as_bytes());
        loaded.push(LoadedRevision {
            revision: MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id,
                parent,
                description,
                upgrade,
                downgrade,
            },
            checksum,
            source_path: first_path.unwrap_or_default(),
            raw_files: BTreeMap::new(),
        });
    }

    order_revisions(loaded)
}

/// Validates and topologically orders a linear chain of revisions (`id`, `parent`).
pub fn order_revisions(items: Vec<LoadedRevision>) -> Result<MigrationChain> {
    if items.is_empty() {
        return Ok(MigrationChain {
            revisions: Vec::new(),
        });
    }

    let mut by_id: BTreeMap<String, LoadedRevision> = BTreeMap::new();
    for item in items {
        let id = item.revision.id.clone();
        if by_id.contains_key(&id) {
            return Err(Error::MigrationError(format!(
                "Duplicate migration revision id '{id}'"
            )));
        }
        if item.revision.parent.as_deref() == Some(id.as_str()) {
            return Err(Error::MigrationError(format!(
                "Revision '{id}' cannot have itself as parent"
            )));
        }
        by_id.insert(id, item);
    }

    let mut roots = Vec::new();
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (id, item) in &by_id {
        match &item.revision.parent {
            None => roots.push(id.clone()),
            Some(parent_id) => {
                if !by_id.contains_key(parent_id) {
                    return Err(Error::MigrationError(format!(
                        "Revision '{id}' references missing parent '{parent_id}'"
                    )));
                }
                children
                    .entry(parent_id.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
    }

    if roots.is_empty() {
        return Err(Error::MigrationError(
            "Migration cycle detected: no root revision with parent=null found".to_string(),
        ));
    }
    if roots.len() > 1 {
        return Err(Error::MigrationError(format!(
            "Multiple root revisions with parent=null found: {}",
            roots.join(", ")
        )));
    }

    for (parent, kids) in &children {
        if kids.len() > 1 {
            return Err(Error::MigrationError(format!(
                "Branched migration history at parent '{parent}': multiple children ({}); linear chain required",
                kids.join(", ")
            )));
        }
    }

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut visited = BTreeSet::new();
    let mut cursor = Some(roots[0].clone());

    while let Some(current_id) = cursor {
        if !visited.insert(current_id.clone()) {
            return Err(Error::MigrationError(format!(
                "Cycle detected at revision '{current_id}'"
            )));
        }
        let rev = by_id.remove(&current_id).ok_or_else(|| {
            Error::MigrationError(format!("Internal ordering error for '{current_id}'"))
        })?;
        cursor = children
            .get(&current_id)
            .and_then(|kids| kids.first().cloned());
        ordered.push(rev);
    }

    if !by_id.is_empty() {
        let remaining: Vec<String> = by_id.keys().cloned().collect();
        return Err(Error::MigrationError(format!(
            "Disconnected cycle or unreachable revisions: {}",
            remaining.join(", ")
        )));
    }

    Ok(MigrationChain { revisions: ordered })
}

/// Resolves the manifest path given a migrations directory and optional explicit sum file.
pub fn resolve_sum_path(dir: &Path, sum_file: Option<&Path>) -> PathBuf {
    match sum_file {
        Some(path) => path.to_path_buf(),
        None => dir.join(VOYAGER_SUM_FILENAME),
    }
}

/// Loads `voyager.sum` from `dir` if it exists (`None` when absent).
pub fn load_voyager_sum(dir: &Path) -> Result<Option<ChecksumManifest>> {
    load_voyager_sum_at(&dir.join(VOYAGER_SUM_FILENAME))
}

/// Loads a checksum manifest from an explicit `sum_path` if it exists (`None` when absent).
pub fn load_voyager_sum_at(sum_path: &Path) -> Result<Option<ChecksumManifest>> {
    if !sum_path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(sum_path)?;
    Ok(Some(ChecksumManifest::parse(&text)?))
}

/// Verifies `voyager.sum` against `chain` if `voyager.sum` is present.
pub fn verify_voyager_sum_if_present(dir: &Path, chain: &MigrationChain) -> Result<bool> {
    verify_voyager_sum_at_if_present(&dir.join(VOYAGER_SUM_FILENAME), chain)
}

/// Verifies an explicit checksum manifest against `chain` if present.
pub fn verify_voyager_sum_at_if_present(sum_path: &Path, chain: &MigrationChain) -> Result<bool> {
    let Some(manifest) = load_voyager_sum_at(sum_path)? else {
        return Ok(false);
    };
    manifest.verify(&chain.checksum_map(), true)?;
    Ok(true)
}

/// Writes `voyager.sum` for `chain` in `dir`.
pub fn write_voyager_sum(dir: &Path, chain: &MigrationChain) -> Result<PathBuf> {
    write_voyager_sum_at(&dir.join(VOYAGER_SUM_FILENAME), chain)
}

/// Writes a checksum manifest for `chain` to `sum_path`.
pub fn write_voyager_sum_at(sum_path: &Path, chain: &MigrationChain) -> Result<PathBuf> {
    let manifest = ChecksumManifest {
        entries: chain.checksum_map(),
    };
    if let Some(parent) = sum_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(sum_path, manifest.render())?;
    Ok(sum_path.to_path_buf())
}

/// Lints and validates a migrations directory (chain ordering, `voyager.sum`, downgrade presence,
/// safety, and optional target-engine compilation).
pub fn lint_migrations(dir: &Path, target: Option<EngineTarget>) -> Result<LintReport> {
    lint_migrations_with_sum(dir, None, target)
}

/// Lints and validates a migrations directory using an optional custom checksum manifest path.
pub fn lint_migrations_with_sum(
    dir: &Path,
    sum_file: Option<&Path>,
    target: Option<EngineTarget>,
) -> Result<LintReport> {
    let chain = load_migrations_dir(dir)?;
    let mut issues = Vec::new();
    let mut has_error = false;

    let sum_path = resolve_sum_path(dir, sum_file);
    let checksum_manifest_present = match load_voyager_sum_at(&sum_path)? {
        Some(manifest) => {
            if let Err(err) = manifest.verify(&chain.checksum_map(), true) {
                has_error = true;
                issues.push(LintIssue {
                    severity: LintSeverity::Error,
                    revision_id: None,
                    code: err.code().as_str().to_string(),
                    message: err.to_string(),
                });
            }
            true
        }
        None => {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: None,
                code: "MISSING_CHECKSUM_MANIFEST".to_string(),
                message: format!(
                    "Checksum manifest '{}' is missing; run `voyager migrate validate --write-sum`",
                    sum_path.display()
                ),
            });
            false
        }
    };

    for loaded in &chain.revisions {
        let rev = &loaded.revision;
        if rev.upgrade.is_empty() && rev.downgrade.is_empty() {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: Some(rev.id.clone()),
                code: "EMPTY_REVISION".to_string(),
                message: format!("Revision '{}' has no upgrade or downgrade steps", rev.id),
            });
        } else if !rev.upgrade.is_empty() && rev.downgrade.is_empty() {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                revision_id: Some(rev.id.clone()),
                code: "MISSING_DOWNGRADE".to_string(),
                message: format!("Revision '{}' defines no downgrade steps", rev.id),
            });
        }
    }

    if let Some(engine) = target {
        let opts = CompileMigrationOptions {
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        };
        match compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            engine,
            &opts,
        ) {
            Ok(plan) => {
                for planned_rev in &plan.revisions {
                    for step in &planned_rev.steps {
                        if step.safety == StepSafety::Destructive {
                            issues.push(LintIssue {
                                severity: LintSeverity::Warning,
                                revision_id: Some(planned_rev.id.clone()),
                                code: "DESTRUCTIVE_UPGRADE_STEP".to_string(),
                                message: format!(
                                    "Upgrade step {} in '{}' is destructive: {}",
                                    step.step_index, planned_rev.id, step.description
                                ),
                            });
                        }
                        for msg in &step.unsupported {
                            issues.push(LintIssue {
                                severity: LintSeverity::Warning,
                                revision_id: Some(planned_rev.id.clone()),
                                code: "UNSUPPORTED_BY_ENGINE".to_string(),
                                message: msg.clone(),
                            });
                        }
                    }
                }
            }
            Err(err) => {
                has_error = true;
                issues.push(LintIssue {
                    severity: LintSeverity::Error,
                    revision_id: None,
                    code: err.code().as_str().to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    Ok(LintReport {
        valid: !has_error,
        revision_ids: chain
            .revisions
            .iter()
            .map(|r| r.revision.id.clone())
            .collect(),
        head: chain.head().map(|r| r.revision.id.clone()),
        checksum_manifest_present,
        issues,
    })
}
