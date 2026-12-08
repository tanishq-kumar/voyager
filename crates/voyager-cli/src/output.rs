//! Shared terminal output, TTY/color/interactivity detection, tables, and spinners.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use clap::ValueEnum;
use serde_json::{Value, json};

use crate::error::{EXIT_CANCELLED, Failure};
use crate::{OutputFormat, render_json};

/// Serializes writes that may clear or redraw the active spinner line.
static STDERR_GUARD: Mutex<()> = Mutex::new(());
/// Whether a spinner thread currently owns the status line on stderr.
static SPINNER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Resolved output format for the active command (0 = text, 1 = JSON).
static ACTIVE_OUTPUT_FORMAT: AtomicU8 = AtomicU8::new(0);

/// Records the resolved output format as soon as it is known, before dispatch.
pub(crate) fn set_active_output_format(format: OutputFormat) {
    ACTIVE_OUTPUT_FORMAT.store(
        match format {
            OutputFormat::Text => 0,
            OutputFormat::Json => 1,
        },
        Ordering::Relaxed,
    );
}

fn active_output_is_json() -> bool {
    ACTIVE_OUTPUT_FORMAT.load(Ordering::Relaxed) == 1
}

/// Color output mode (`--color`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
pub(crate) enum ColorChoice {
    /// Enable color on terminals when `NO_COLOR`, `CI`, and `[ui] color = false` do not suppress it.
    #[default]
    Auto,
    /// Emit ANSI color sequences even when output is piped (except inside JSON payloads).
    Always,
    /// Disable all ANSI color sequences.
    Never,
}

/// Semantic terminal style roles mapped to ANSI SGR codes when color is enabled.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum StyleRole {
    Heading,
    Key,
    Success,
    Warning,
    Error,
    Dim,
}

impl StyleRole {
    const fn sgr_prefix(self) -> &'static str {
        match self {
            Self::Heading => "\x1b[1;36m",
            Self::Key => "\x1b[1m",
            Self::Success => "\x1b[32m",
            Self::Warning => "\x1b[33m",
            Self::Error => "\x1b[1;31m",
            Self::Dim => "\x1b[2m",
        }
    }
}

/// A structured warning carried by CLI commands (rendered to stderr in text mode and into JSON).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodedWarning {
    pub(crate) code: Option<String>,
    pub(crate) message: String,
}

impl CodedWarning {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    pub(crate) fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
        }
    }

    pub(crate) fn to_json_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(code) = &self.code {
            obj.insert("code".to_string(), Value::String(code.clone()));
        }
        obj.insert("severity".to_string(), Value::String("warning".to_string()));
        obj.insert("message".to_string(), Value::String(self.message.clone()));
        Value::Object(obj)
    }
}

/// Resolved terminal, color, and interactivity capabilities for a CLI invocation.
#[derive(Clone, Debug)]
pub(crate) struct OutputSettings {
    pub(crate) format: OutputFormat,
    pub(crate) stdout_tty: bool,
    pub(crate) stdin_tty: bool,
    pub(crate) stdout_color: bool,
    pub(crate) stderr_color: bool,
    pub(crate) interactive: bool,
    pub(crate) yes: bool,
    pub(crate) quiet: bool,
    pub(crate) show_spinners: bool,
}

impl OutputSettings {
    pub(crate) fn resolve(
        format: OutputFormat,
        color: ColorChoice,
        non_interactive: bool,
        yes: bool,
        quiet: bool,
        config_color: Option<bool>,
    ) -> Self {
        let stdout_tty = io::stdout().is_terminal();
        let stderr_tty = io::stderr().is_terminal();
        let stdin_tty = io::stdin().is_terminal();
        let no_color_env = env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let ci_env = env_truthy("CI");

        let (stdout_color, stderr_color) = match color {
            ColorChoice::Never => (false, false),
            ColorChoice::Always => (format != OutputFormat::Json, true),
            ColorChoice::Auto => {
                let allowed =
                    !no_color_env && !ci_env && !non_interactive && config_color.unwrap_or(true);
                (
                    allowed && stdout_tty && format != OutputFormat::Json,
                    allowed && stderr_tty,
                )
            }
        };

        let interactive =
            stdin_tty && stderr_tty && !non_interactive && !ci_env && format != OutputFormat::Json;
        let show_spinners =
            stderr_tty && !quiet && !ci_env && !non_interactive && format != OutputFormat::Json;

        Self {
            format,
            stdout_tty,
            stdin_tty,
            stdout_color,
            stderr_color,
            interactive,
            yes,
            quiet,
            show_spinners,
        }
    }
}

fn env_truthy(name: &str) -> bool {
    let Some(raw) = env::var_os(name) else {
        return false;
    };
    let s = raw.to_string_lossy();
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
}

fn stderr_guard() -> std::sync::MutexGuard<'static, ()> {
    STDERR_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears an active spinner line before another stderr write (no-op when none is active).
fn clear_spinner_locked() {
    if SPINNER_ACTIVE.load(Ordering::Relaxed) {
        let mut err = io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
    }
}

/// Writes one complete stderr line without letting an active spinner overwrite it.
pub(crate) fn write_stderr_line(_color: bool, text: &str) {
    let _guard = stderr_guard();
    clear_spinner_locked();
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{text}");
    let _ = err.flush();
}

/// Clears the spinner line and exits with the conventional SIGINT status.
///
/// The handler must never block: if another thread owns the stderr guard (for
/// example a spinner blocked writing to an undrained pipe), skip the clear and
/// still terminate with 130.
pub(crate) fn clear_spinner_and_exit_130() -> ! {
    if let Ok(_guard) = STDERR_GUARD.try_lock() {
        clear_spinner_locked();
        if active_output_is_json() {
            let payload = json!({
                "code": "CANCELLED",
                "severity": "error",
                "message": "cancelled by user",
                "cause_kind": "user",
                "context": {},
                "docs_url": null,
                "warnings": [],
            });
            let mut err = io::stderr().lock();
            let _ = writeln!(err, "{}", render_json(&payload));
            let _ = err.flush();
        }
    } else if active_output_is_json() {
        // JSON mode has no spinner and no concurrent progress output, so a best-effort
        // write without the guard still leaves one parseable error object on stderr.
        let payload = json!({
            "code": "CANCELLED",
            "severity": "error",
            "message": "cancelled by user",
            "cause_kind": "user",
            "context": {},
            "docs_url": null,
            "warnings": [],
        });
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{}", render_json(&payload));
        let _ = err.flush();
    }
    std::process::exit(i32::from(EXIT_CANCELLED));
}

/// Installs a panic hook that clears the spinner line before reporting the panic.
pub(crate) fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(_guard) = STDERR_GUARD.try_lock() {
            clear_spinner_locked();
        }
        previous(info);
    }));
}

/// Shared CLI output router enforcing TTY, color, spinner, and non-interactive rules.
#[derive(Clone, Debug)]
pub(crate) struct OutputWriter {
    settings: OutputSettings,
    warnings: Arc<Mutex<Vec<CodedWarning>>>,
}

impl OutputWriter {
    pub(crate) fn new(settings: OutputSettings) -> Self {
        Self {
            settings,
            warnings: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn settings(&self) -> &OutputSettings {
        &self.settings
    }

    /// Records a warning for the JSON payload without printing it.
    pub(crate) fn record_warning(&self, warning: CodedWarning) {
        if let Ok(mut warnings) = self.warnings.lock()
            && !warnings.contains(&warning)
        {
            warnings.push(warning);
        }
    }

    pub(crate) fn warning_values(&self) -> Vec<Value> {
        self.warnings
            .lock()
            .map(|warnings| warnings.iter().map(CodedWarning::to_json_value).collect())
            .unwrap_or_default()
    }

    /// Drops warnings recorded for an earlier result so the shell can scope them
    /// to the document it is about to render.
    #[cfg(feature = "shell")]
    pub(crate) fn clear_warnings(&self) {
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.clear();
        }
    }

    pub(crate) fn style_stdout(&self, role: StyleRole, text: &str) -> String {
        apply_style(self.settings.stdout_color, role, text)
    }

    pub(crate) fn style_stderr(&self, role: StyleRole, text: &str) -> String {
        apply_style(self.settings.stderr_color, role, text)
    }

    pub(crate) fn stdout_line(&self, line: &str) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
    }

    pub(crate) fn stdout_str(&self, text: &str) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    pub(crate) fn json(&self, value: &Value) {
        let mut value = value.clone();
        if let Value::Object(ref mut document) = value {
            document.insert("warnings".to_string(), Value::Array(self.warning_values()));
        }
        self.stdout_line(&render_json(&value));
    }

    pub(crate) fn warn(&self, message: &str) {
        self.record_warning(CodedWarning::plain(message));
        if self.settings.format == OutputFormat::Json || self.settings.quiet {
            return;
        }
        let message = sanitize_terminal_text(message, false);
        let prefix = self.style_stderr(StyleRole::Warning, "warning:");
        write_stderr_line(self.settings.stderr_color, &format!("{prefix} {message}"));
    }

    pub(crate) fn warn_coded(&self, code: &str, message: &str) {
        self.record_warning(CodedWarning::coded(code, message));
        if self.settings.format == OutputFormat::Json || self.settings.quiet {
            return;
        }
        let message = sanitize_terminal_text(message, false);
        let prefix = self.style_stderr(StyleRole::Warning, "warning:");
        let code_badge = self.style_stderr(StyleRole::Dim, &format!("({code})"));
        write_stderr_line(
            self.settings.stderr_color,
            &format!("{prefix} {message} {code_badge}"),
        );
    }

    pub(crate) fn emit_warning(&self, warning: &CodedWarning) {
        match &warning.code {
            Some(code) => self.warn_coded(code, &warning.message),
            None => self.warn(&warning.message),
        }
    }

    #[cfg(feature = "shell")]
    pub(crate) fn err_line(&self, message: &str) {
        let message = sanitize_terminal_text(message, false);
        let styled = if let Some(rest) = message.strip_prefix("error:") {
            format!("{}{}", self.style_stderr(StyleRole::Error, "error:"), rest)
        } else {
            message
        };
        write_stderr_line(self.settings.stderr_color, &styled);
    }

    pub(crate) fn emit_failure(&self, failure: &Failure) {
        match self.settings.format {
            OutputFormat::Text => {
                let text = sanitize_terminal_text(&failure.format_text(), false);
                let rendered = if self.settings.stderr_color {
                    if let Some((head, tail)) = text.split_once(':') {
                        format!("{}:{tail}", self.style_stderr(StyleRole::Error, head))
                    } else {
                        self.style_stderr(StyleRole::Error, &text)
                    }
                } else {
                    text
                };
                write_stderr_line(self.settings.stderr_color, &rendered);
            }
            OutputFormat::Json => {
                let mut payload = failure.to_json_value();
                if let Value::Object(ref mut document) = payload {
                    document.insert("warnings".to_string(), Value::Array(self.warning_values()));
                }
                write_stderr_line(false, &render_json(&payload));
            }
        }
    }

    pub(crate) fn kv_block(&self, rows: &[(&str, String)]) {
        if self.settings.stdout_tty {
            let string_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|(k, v)| vec![(*k).to_string(), v.clone()])
                .collect();
            let rendered = render_unicode_kv(&string_rows, self.settings.stdout_color);
            self.stdout_str(&rendered);
            return;
        }
        let mut out = String::new();
        for (k, v) in rows {
            let key_label = self.style_stdout(StyleRole::Key, &format!("{k}:"));
            let val_str = if *k == "status" && v == "ok" {
                self.style_stdout(StyleRole::Success, v)
            } else {
                v.clone()
            };
            let _ = writeln!(out, "{key_label} {val_str}");
        }
        self.stdout_str(&out);
    }

    pub(crate) fn table(&self, headers: &[&str], rows: &[Vec<String>]) {
        let rendered = self.render_table(headers, rows);
        self.stdout_str(&rendered);
    }

    /// Renders a table using the active TTY and color rules without writing it.
    pub(crate) fn render_table(&self, headers: &[&str], rows: &[Vec<String>]) -> String {
        if self.settings.stdout_tty {
            render_unicode_table(headers, rows, self.settings.stdout_color)
        } else {
            render_plain_table(headers, rows, self.settings.stdout_color)
        }
    }

    /// Renders a plain ASCII table with no ANSI escapes, for file destinations.
    pub(crate) fn render_table_plain(&self, headers: &[&str], rows: &[Vec<String>]) -> String {
        render_plain_table(headers, rows, false)
    }

    pub(crate) fn spinner(&self, label: &str) -> SpinnerGuard {
        if !self.settings.show_spinners {
            return SpinnerGuard::noop();
        }
        SpinnerGuard::start(label.to_string(), self.settings.stderr_color)
    }

    /// Prompts for confirmation on an interactive terminal, honors `--yes`, or fails fast
    /// with `NON_INTERACTIVE_PROMPT` when running non-interactively.
    pub(crate) fn confirm(&self, prompt: &str) -> Result<bool, Failure> {
        if self.settings.yes {
            return Ok(true);
        }
        if !self.settings.interactive {
            let msg = format!(
                "cannot prompt for confirmation ({prompt}) in non-interactive mode; pass --yes to confirm"
            );
            return Err(
                Failure::new(voyager_ogm::ErrorCode::NonInteractivePrompt, msg)
                    .with_context("prompt", json!(prompt)),
            );
        }

        {
            let mut err = io::stderr().lock();
            let q = self.style_stderr(StyleRole::Warning, prompt);
            let _ = write!(err, "{q} [y/N]: ");
            let _ = err.flush();
        }

        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).map_err(|error| {
            Failure::new(
                voyager_ogm::ErrorCode::IoError,
                format!("failed reading confirmation input: {error}"),
            )
        })?;
        let trimmed = line.trim();
        Ok(trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes"))
    }
}

fn apply_style(enabled: bool, role: StyleRole, text: &str) -> String {
    if !enabled {
        return text.to_string();
    }
    format!("{}{text}\x1b[0m", role.sgr_prefix())
}

/// Escapes terminal control characters in database-provided text.
///
/// `table` additionally renders embedded newlines as `\n` so a cell cannot
/// break the table layout. Tabs, printable characters and non-control Unicode
/// (including zero-width and double-width glyphs) are kept as-is.
pub(crate) fn sanitize_terminal_text(text: &str, table: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => out.push('\t'),
            '\n' if !table => out.push('\n'),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{1b}' => out.push_str("\\u{1b}"),
            '\u{7f}' => out.push_str("\\u{7f}"),
            '\u{00}'..='\u{1f}' | '\u{80}'..='\u{9f}' => {
                let _ = write!(out, "\\u{{{:x}}}", ch as u32);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_table_rows(headers: &[&str], rows: &[Vec<String>]) -> (Vec<String>, Vec<Vec<String>>) {
    let headers = headers
        .iter()
        .map(|header| sanitize_terminal_text(header, true))
        .collect();
    let rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| sanitize_terminal_text(cell, true))
                .collect()
        })
        .collect();
    (headers, rows)
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn pad_right(text: &str, width: usize) -> String {
    let w = display_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - w))
    }
}

fn cell_lines(cell: &str) -> Vec<&str> {
    cell.split('\n').collect()
}

fn compute_col_widths(headers: &[&str], rows: &[Vec<String>]) -> Vec<usize> {
    let mut widths: Vec<usize> = headers.iter().map(|h| display_width(h)).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if idx < widths.len() {
                for line in cell_lines(cell) {
                    widths[idx] = widths[idx].max(display_width(line));
                }
            }
        }
    }
    widths
}

fn render_unicode_kv(rows: &[Vec<String>], color: bool) -> String {
    render_unicode_table(&["Field", "Value"], rows, color)
}

fn render_unicode_table(headers: &[&str], rows: &[Vec<String>], color: bool) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let (headers, rows) = sanitize_table_rows(headers, rows);
    let headers = headers.iter().map(String::as_str).collect::<Vec<_>>();
    let widths = compute_col_widths(&headers, &rows);
    let mut out = String::new();

    let border = |left: char, mid: char, right: char| -> String {
        let mut line = String::new();
        line.push(left);
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                line.push(mid);
            }
            for _ in 0..(*w + 2) {
                line.push('─');
            }
        }
        line.push(right);
        line.push('\n');
        line
    };

    out.push_str(&border('┌', '┬', '┐'));
    out.push('│');
    for (i, header) in headers.iter().enumerate() {
        let padded = pad_right(header, widths[i]);
        let styled = apply_style(color, StyleRole::Heading, &padded);
        let _ = write!(out, " {styled} │");
    }
    out.push('\n');
    out.push_str(&border('├', '┼', '┤'));

    for row in rows {
        let split: Vec<Vec<&str>> = (0..widths.len())
            .map(|i| cell_lines(row.get(i).map(String::as_str).unwrap_or("")))
            .collect();
        let height = split.iter().map(Vec::len).max().unwrap_or(1);
        for line_idx in 0..height {
            out.push('│');
            for (i, width) in widths.iter().enumerate() {
                let cell = split
                    .get(i)
                    .and_then(|lines| lines.get(line_idx))
                    .copied()
                    .unwrap_or("");
                let padded = pad_right(cell, *width);
                let styled = if i == 0 {
                    apply_style(color, StyleRole::Key, &padded)
                } else {
                    padded
                };
                let _ = write!(out, " {styled} │");
            }
            out.push('\n');
        }
    }
    out.push_str(&border('└', '┴', '┘'));
    out
}

/// Streaming atomic file writer shared by `fmt` and `exec --output`.
///
/// Writes to a sibling temporary file and renames it over the resolved target on
/// commit. Symlinks are followed so the link survives, an existing target's
/// permissions are preserved, and a read-only target is refused.
pub(crate) struct AtomicFileWriter {
    writer: io::BufWriter<fs::File>,
    temp: PathBuf,
    target: PathBuf,
    permissions: Option<fs::Permissions>,
    committed: bool,
}

/// Opens a streaming atomic writer for `path`.
pub(crate) fn open_atomic_file(path: &Path) -> io::Result<AtomicFileWriter> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let raw_str = path.to_string_lossy();
    if path.as_os_str().is_empty() || raw_str.ends_with(['/', '\\']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }

    let symlink_meta = match fs::symlink_metadata(path) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(meta) = &symlink_meta
        && meta.file_type().is_symlink()
        && let Err(error) = fs::metadata(path)
    {
        if error.kind() == io::ErrorKind::NotFound {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a dangling symlink", path.display()),
            ));
        }
        return Err(error);
    }

    // Write through existing symlinks so the link itself survives and the target is updated.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let permissions = match fs::metadata(&target) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a regular file", target.display()),
                ));
            }
            if metadata.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} is read-only", target.display()),
                ));
            }
            Some(metadata.permissions())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_metadata = fs::metadata(parent).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "{} is not a usable output directory: {error}",
                parent.display()
            ),
        )
    })?;
    if !parent_metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", parent.display()),
        ));
    }
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "voyager-output".to_string());
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{name}.voyager-tmp-{}-{sequence}",
        std::process::id()
    ));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    if let Some(permissions) = permissions.clone() {
        fs::set_permissions(&temp, permissions)?;
    }
    Ok(AtomicFileWriter {
        writer: io::BufWriter::new(file),
        temp,
        target,
        permissions,
        committed: false,
    })
}

impl AtomicFileWriter {
    /// Writes bytes to the temporary file.
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.write_all(bytes)
    }

    /// Flushes buffered bytes to the temporary file.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }

    /// Flushes, syncs and renames the temporary file over the target.
    pub(crate) fn commit(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        if let Some(permissions) = self.permissions.clone() {
            fs::set_permissions(&self.temp, permissions)?;
        }
        match fs::symlink_metadata(&self.target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is a symlink", self.target.display()),
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is not a regular file", self.target.display()),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&self.temp, &self.target)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicFileWriter {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

fn render_plain_table(headers: &[&str], rows: &[Vec<String>], color: bool) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let (headers, rows) = sanitize_table_rows(headers, rows);
    let headers = headers.iter().map(String::as_str).collect::<Vec<_>>();
    let widths = compute_col_widths(&headers, &rows);
    let mut out = String::new();

    for (i, header) in headers.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        let cell = if i + 1 < headers.len() {
            pad_right(header, widths[i])
        } else {
            (*header).to_string()
        };
        out.push_str(&apply_style(color, StyleRole::Heading, &cell));
    }
    out.push('\n');

    for row in rows {
        let split: Vec<Vec<&str>> = (0..widths.len())
            .map(|i| cell_lines(row.get(i).map(String::as_str).unwrap_or("")))
            .collect();
        let height = split.iter().map(Vec::len).max().unwrap_or(1);
        for line_idx in 0..height {
            for (i, width) in widths.iter().enumerate() {
                if i > 0 {
                    out.push_str("  ");
                }
                let raw = split
                    .get(i)
                    .and_then(|lines| lines.get(line_idx))
                    .copied()
                    .unwrap_or("");
                if i + 1 < widths.len() {
                    out.push_str(&pad_right(raw, *width));
                } else {
                    out.push_str(raw);
                }
            }
            out.push('\n');
        }
    }
    out
}

/// RAII guard for a terminal spinner running on stderr when attached to an interactive TTY.
pub(crate) struct SpinnerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SpinnerGuard {
    fn noop() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            handle: None,
        }
    }

    fn start(label: String, color: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        SPINNER_ACTIVE.store(true, Ordering::Relaxed);
        let handle = thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut idx = 0usize;
            while !flag.load(Ordering::Relaxed) {
                let frame = apply_style(color, StyleRole::Heading, FRAMES[idx % FRAMES.len()]);
                let guard = stderr_guard();
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                {
                    let mut err = io::stderr().lock();
                    let _ = write!(err, "\r\x1b[2K{frame} {label}");
                    let _ = err.flush();
                }
                drop(guard);
                idx = idx.wrapping_add(1);
                thread::sleep(Duration::from_millis(80));
            }
            let _guard = stderr_guard();
            let mut err = io::stderr().lock();
            let _ = write!(err, "\r\x1b[2K");
            let _ = err.flush();
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SpinnerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        SPINNER_ACTIVE.store(false, Ordering::Relaxed);
    }
}
