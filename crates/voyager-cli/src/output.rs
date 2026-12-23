//! Shared terminal output, TTY/color/interactivity detection, tables, and spinners.

use std::env;
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal as _, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use clap::ValueEnum;
use serde_json::{Value, json};

use crate::error::{EXIT_CANCELLED, Failure};
use crate::table_fit::{
    display_width, expand_tabs, fit_table_columns, pad_right, terminal_width,
    truncate_with_ellipsis,
};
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
    pub(crate) non_interactive: bool,
    pub(crate) yes: bool,
    pub(crate) quiet: bool,
    pub(crate) show_spinners: bool,
    #[cfg(feature = "shell")]
    stdout_color_capable: bool,
    #[cfg(feature = "shell")]
    stderr_color_capable: bool,
    #[cfg(feature = "shell")]
    interactive_capable: bool,
    #[cfg(feature = "shell")]
    spinners_capable: bool,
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

        let (stdout_color_capable, stderr_color_capable) = match color {
            ColorChoice::Never => (false, false),
            ColorChoice::Always => (true, true),
            ColorChoice::Auto => {
                let allowed =
                    !no_color_env && !ci_env && !non_interactive && config_color.unwrap_or(true);
                (allowed && stdout_tty, allowed && stderr_tty)
            }
        };
        let interactive_capable = stdin_tty && stderr_tty && !non_interactive && !ci_env;
        let spinners_capable = stderr_tty && !quiet && !ci_env && !non_interactive;
        let json = format == OutputFormat::Json;

        Self {
            format,
            stdout_tty,
            stdin_tty,
            stdout_color: stdout_color_capable && !json,
            stderr_color: stderr_color_capable,
            interactive: interactive_capable && !json,
            non_interactive,
            yes,
            quiet,
            show_spinners: spinners_capable && !json,
            #[cfg(feature = "shell")]
            stdout_color_capable,
            #[cfg(feature = "shell")]
            stderr_color_capable,
            #[cfg(feature = "shell")]
            interactive_capable,
            #[cfg(feature = "shell")]
            spinners_capable,
        }
    }

    /// Re-derives the format-dependent capabilities when the shell changes result format.
    #[cfg(feature = "shell")]
    fn set_format(&mut self, format: OutputFormat) {
        self.format = format;
        let json = format == OutputFormat::Json;
        self.stdout_color = self.stdout_color_capable && !json;
        self.stderr_color = self.stderr_color_capable;
        self.interactive = self.interactive_capable && !json;
        self.show_spinners = self.spinners_capable && !json;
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

    /// Updates the writer's effective format and derived TTY/color capabilities.
    #[cfg(feature = "shell")]
    pub(crate) fn set_format(&mut self, format: OutputFormat) {
        self.settings.set_format(format);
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

    /// Renders a key/value block, fitted to the terminal width on a colour TTY.
    pub(crate) fn kv_block_fitted(&self, rows: &[(&str, String)], hint: &str) {
        if self.fit_tables_on_terminal() {
            let string_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|(k, v)| vec![(*k).to_string(), v.clone()])
                .collect();
            let rendered = render_unicode_table_fitted(
                &["Field", "Value"],
                &string_rows,
                self.settings.stdout_color,
                terminal_width(),
                hint,
            );
            self.stdout_str(&rendered);
            return;
        }
        self.kv_block(rows);
    }

    pub(crate) fn table(&self, headers: &[&str], rows: &[Vec<String>]) {
        let rendered = self.render_table(headers, rows);
        self.stdout_str(&rendered);
    }

    /// Renders and writes a table, fitted to the terminal width on a colour TTY.
    pub(crate) fn table_fitted(&self, headers: &[&str], rows: &[Vec<String>], hint: &str) {
        let rendered = self.render_table_fitted(headers, rows, hint);
        self.stdout_str(&rendered);
    }

    fn fit_tables_on_terminal(&self) -> bool {
        self.settings.stdout_tty && self.settings.stdout_color && !self.settings.non_interactive
    }

    /// Renders a table using the active TTY and color rules without writing it.
    pub(crate) fn render_table(&self, headers: &[&str], rows: &[Vec<String>]) -> String {
        if self.settings.stdout_tty {
            render_unicode_table(headers, rows, self.settings.stdout_color)
        } else {
            render_plain_table(headers, rows, self.settings.stdout_color)
        }
    }

    /// Renders a table fitted to the terminal width on a colour TTY; piped,
    /// `--non-interactive`, `NO_COLOR` and color-disabled output keeps the
    /// shared renderer byte-for-byte.
    pub(crate) fn render_table_fitted(
        &self,
        headers: &[&str],
        rows: &[Vec<String>],
        hint: &str,
    ) -> String {
        if self.fit_tables_on_terminal() {
            render_unicode_table_fitted(
                headers,
                rows,
                self.settings.stdout_color,
                terminal_width(),
                hint,
            )
        } else {
            self.render_table(headers, rows)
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
    ///
    /// A declined prompt is not an error: callers report it with [`Self::cancelled`] and return
    /// success.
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

    /// Reports a declined confirmation as a clean cancellation (exit `0`, no changes made).
    ///
    /// JSON mode is never interactive, so this is only reached in text mode.
    pub(crate) fn cancelled(&self) {
        write_stderr_line(
            self.settings.stderr_color,
            "Cancelled; no changes were made.",
        );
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

fn render_unicode_table_fitted(
    headers: &[&str],
    rows: &[Vec<String>],
    color: bool,
    width: usize,
    hint: &str,
) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let (headers, rows) = sanitize_table_rows(headers, rows);
    let headers: Vec<String> = headers.iter().map(|header| expand_tabs(header)).collect();
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| expand_tabs(cell)).collect())
        .collect();
    let width = width.max(1);
    if width < 5 {
        return format!("{}\n", truncate_with_ellipsis("…", width));
    }
    let total_columns = headers.len();
    let natural = (0..total_columns)
        .map(|index| {
            let header_width = display_width(&headers[index]);
            rows.iter()
                .map(|row| row.get(index).map(|cell| display_width(cell)).unwrap_or(0))
                .fold(header_width, usize::max)
        })
        .collect::<Vec<_>>();
    let (widths, dropped_columns) = fit_table_columns(&natural, width);
    let column_count = widths.len();
    let mut truncated = dropped_columns > 0;
    let mut out = String::new();

    let border = |left: char, mid: char, right: char| -> String {
        let mut line = String::new();
        line.push(left);
        for (index, column_width) in widths.iter().enumerate() {
            if index > 0 {
                line.push(mid);
            }
            for _ in 0..(*column_width + 2) {
                line.push('─');
            }
        }
        line.push(right);
        line.push('\n');
        line
    };

    out.push_str(&border('┌', '┬', '┐'));
    out.push('│');
    for (index, header) in headers[..column_count].iter().enumerate() {
        let fitted = truncate_with_ellipsis(header, widths[index]);
        if fitted != *header {
            truncated = true;
        }
        let padded = pad_right(&fitted, widths[index]);
        let styled = apply_style(color, StyleRole::Heading, &padded);
        let _ = write!(out, " {styled} │");
    }
    out.push('\n');
    out.push_str(&border('├', '┼', '┤'));

    for row in &rows {
        out.push('│');
        for (index, column_width) in widths.iter().enumerate() {
            let cell = row.get(index).map(String::as_str).unwrap_or("");
            let fitted = truncate_with_ellipsis(cell, *column_width);
            if fitted != cell {
                truncated = true;
            }
            let padded = pad_right(&fitted, *column_width);
            let styled = if index == 0 {
                apply_style(color, StyleRole::Key, &padded)
            } else {
                padded
            };
            let _ = write!(out, " {styled} │");
        }
        out.push('\n');
    }
    out.push_str(&border('└', '┴', '┘'));
    if dropped_columns > 0 {
        let note = format!("… {dropped_columns} more columns");
        let note = truncate_with_ellipsis(&note, width);
        out.push_str(&apply_style(color, StyleRole::Dim, &note));
        out.push('\n');
    }
    if truncated {
        let hint = truncate_with_ellipsis(hint, width);
        out.push_str(&apply_style(color, StyleRole::Dim, &hint));
        out.push('\n');
    }
    out
}

/// Streaming atomic file writer shared by `fmt`, `exec --output`, and shell exports.
///
/// This is the same [`voyager_ogm::config::AtomicFile`] implementation used by `init`,
/// `trust`, and migration checksum writes. Writes go to a sibling temporary file and
/// are renamed over the resolved target on commit; symlinks are followed so the link
/// survives, an existing target's permissions are preserved, and a read-only target
/// is refused.
pub(crate) use voyager_ogm::config::AtomicFile as AtomicFileWriter;

/// Opens a streaming atomic writer for `path`.
pub(crate) fn open_atomic_file(path: &Path) -> io::Result<AtomicFileWriter> {
    voyager_ogm::config::AtomicFile::create(path, None)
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

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr as _;

    use super::*;

    const EXEC_HINT: &str = "cells truncated; use --format json or --output <file>";

    fn settings(tty: bool, color: bool, non_interactive: bool) -> OutputSettings {
        let mut settings = OutputSettings::resolve(
            OutputFormat::Text,
            ColorChoice::Never,
            non_interactive,
            false,
            true,
            Some(false),
        );
        settings.stdout_tty = tty;
        settings.stdout_color = color;
        settings.non_interactive = non_interactive;
        settings
    }

    #[test]
    fn fitted_unicode_table_truncates_cells_headers_and_hint_to_width() {
        let headers = ["a_very_long_header", "age"];
        let rows = vec![vec![
            "a very long cell value that would wrap the terminal".to_string(),
            "30".to_string(),
        ]];
        for width in [12, 20, 40, 60] {
            let rendered = render_unicode_table_fitted(&headers, &rows, false, width, EXEC_HINT);
            for line in rendered.lines() {
                assert!(
                    line.width() <= width,
                    "width {width} overflowed ({}): {line:?}",
                    line.width()
                );
            }
            assert!(rendered.contains('…'), "width {width}: {rendered}");
            assert!(
                rendered.contains("cells truncated") || width < EXEC_HINT.width(),
                "width {width}: missing hint in:\n{rendered}"
            );
            assert!(
                !rendered.contains(&rows[0][0]),
                "width {width}: full cell leaked:\n{rendered}"
            );
        }
    }

    #[test]
    fn fitted_unicode_table_drops_trailing_columns_when_too_narrow() {
        let headers = ["first", "second", "third", "fourth", "fifth"];
        let rows = vec![vec![
            "one".to_string(),
            "two".to_string(),
            "three".to_string(),
            "four".to_string(),
            "five".to_string(),
        ]];
        let rendered = render_unicode_table_fitted(&headers, &rows, false, 18, EXEC_HINT);
        for line in rendered.lines() {
            assert!(line.width() <= 18, "overflow: {line:?}");
        }
        assert!(rendered.contains("more columns"), "{rendered}");
        assert!(rendered.contains("cells truncated"), "{rendered}");
        assert!(!rendered.contains("fifth"), "{rendered}");
    }

    #[test]
    fn fitted_table_keeps_full_values_without_a_fitted_colour_tty() {
        let headers = ["name"];
        let long = "x".repeat(200);
        let rows = vec![vec![long.clone()]];
        for (tty, color, non_interactive) in [
            (false, false, false),
            (true, false, false),
            (true, true, true),
            (false, true, false),
        ] {
            let out = OutputWriter::new(settings(tty, color, non_interactive));
            let rendered = out.render_table_fitted(&headers, &rows, EXEC_HINT);
            assert_eq!(
                rendered,
                out.render_table(&headers, &rows),
                "tty={tty} color={color} non_interactive={non_interactive}"
            );
            assert!(rendered.contains(&long), "full value was truncated");
            assert!(!rendered.contains('…'), "piped output was truncated");
            assert!(!rendered.contains("cells truncated"), "hint leaked");
        }
    }
}
