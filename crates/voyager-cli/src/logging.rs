//! Lightweight stderr `tracing` subscriber for the `voyager` CLI.
//!
//! All diagnostic events write strictly to `stderr` so `stdout` stays clean
//! for machine-readable `--format json` output.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// Filter controlling which `tracing` targets and levels are emitted.
#[derive(Debug, Clone)]
pub struct EnvFilter {
    default_level: Option<Level>,
    directives: Vec<(String, Option<Level>)>,
}

impl EnvFilter {
    /// Builds a filter from `RUST_LOG` when non-empty, otherwise from the CLI verbosity flags and JSON mode.
    pub fn from_cli_or_env(verbose: u8, quiet: bool, json_mode: bool) -> Self {
        if let Ok(raw) = std::env::var("RUST_LOG")
            && !raw.trim().is_empty()
        {
            return Self::parse(&raw);
        }
        let default_level = if quiet {
            Some(Level::ERROR)
        } else {
            match verbose {
                0 => Some(if json_mode { Level::ERROR } else { Level::WARN }),
                1 => Some(Level::INFO),
                2 => Some(Level::DEBUG),
                _ => Some(Level::TRACE),
            }
        };
        Self {
            default_level,
            directives: Vec::new(),
        }
    }

    /// Parses a `RUST_LOG`-style comma-separated filter specification.
    pub fn parse(spec: &str) -> Self {
        let mut default_level = Some(Level::WARN);
        let mut directives = Vec::new();
        for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((target, lvl)) = part.split_once('=') {
                directives.push((target.trim().to_string(), parse_level(lvl)));
            } else if part.eq_ignore_ascii_case("off")
                || part.eq_ignore_ascii_case("error")
                || part.eq_ignore_ascii_case("warn")
                || part.eq_ignore_ascii_case("info")
                || part.eq_ignore_ascii_case("debug")
                || part.eq_ignore_ascii_case("trace")
            {
                default_level = parse_level(part);
            } else {
                directives.push((part.to_string(), Some(Level::DEBUG)));
            }
        }
        Self {
            default_level,
            directives,
        }
    }

    fn allows(&self, target: &str, level: &Level) -> bool {
        let mut matched: Option<&(String, Option<Level>)> = None;
        for d in &self.directives {
            if (target == d.0
                || target.starts_with(&format!("{}::", d.0))
                || target.starts_with(&d.0))
                && matched.is_none_or(|prev| d.0.len() >= prev.0.len())
            {
                matched = Some(d);
            }
        }
        let effective = matched.map(|d| d.1).unwrap_or(self.default_level);
        match effective {
            Some(max_level) => *level <= max_level,
            None => false,
        }
    }
}

fn parse_level(s: &str) -> Option<Level> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => None,
        "error" => Some(Level::ERROR),
        "warn" | "warning" => Some(Level::WARN),
        "info" => Some(Level::INFO),
        "debug" => Some(Level::DEBUG),
        "trace" => Some(Level::TRACE),
        _ => Some(Level::WARN),
    }
}

#[derive(Default)]
struct FieldCollector {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl FieldCollector {
    fn format_kv_inline(&self) -> String {
        let mut out = String::new();
        for (idx, (k, v)) in self.fields.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            let _ = write!(out, "{k}={v}");
        }
        out
    }
}

impl Visit for FieldCollector {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }
}

#[derive(Clone)]
struct SpanState {
    meta: &'static Metadata<'static>,
    fields: Vec<(String, String)>,
}

/// `tracing` subscriber that writes diagnostic events to stderr.
pub struct StderrSubscriber {
    filter: EnvFilter,
    use_color: bool,
    next_id: AtomicU64,
    spans: Mutex<HashMap<u64, SpanState>>,
    stack: Mutex<Vec<u64>>,
}

impl StderrSubscriber {
    /// Creates a subscriber with the given filter and colour setting.
    pub fn new(filter: EnvFilter, use_color: bool) -> Self {
        Self {
            filter,
            use_color,
            next_id: AtomicU64::new(1),
            spans: Mutex::new(HashMap::new()),
            stack: Mutex::new(Vec::new()),
        }
    }

    fn span_context(&self) -> String {
        let stack = self
            .stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let spans = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut parts = Vec::new();
        for id in stack {
            if let Some(s) = spans.get(&id) {
                if s.fields.is_empty() {
                    parts.push(s.meta.name().to_string());
                } else {
                    let kvs: Vec<String> =
                        s.fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    parts.push(format!("{}{{{}}}", s.meta.name(), kvs.join(" ")));
                }
            }
        }
        parts.join(":")
    }
}

impl Subscriber for StderrSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.allows(metadata.target(), metadata.level())
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut collector = FieldCollector::default();
        attrs.record(&mut collector);
        let state = SpanState {
            meta: attrs.metadata(),
            fields: collector.fields,
        };
        if let Ok(mut guard) = self.spans.lock() {
            guard.insert(raw, state);
        }
        Id::from_u64(raw)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        let mut collector = FieldCollector::default();
        values.record(&mut collector);
        if let Ok(mut guard) = self.spans.lock()
            && let Some(state) = guard.get_mut(&span.into_u64())
        {
            state.fields.extend(collector.fields);
        }
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if !self.filter.allows(meta.target(), meta.level()) {
            return;
        }
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        let span_ctx = self.span_context();
        let lvl = meta.level().as_str();
        let lvl_fmt = if self.use_color {
            match *meta.level() {
                Level::ERROR => "\x1b[31mERROR\x1b[0m",
                Level::WARN => "\x1b[33mWARN\x1b[0m",
                Level::INFO => "\x1b[32mINFO\x1b[0m",
                Level::DEBUG => "\x1b[36mDEBUG\x1b[0m",
                Level::TRACE => "\x1b[35mTRACE\x1b[0m",
            }
        } else {
            lvl
        };

        let mut line = String::new();
        if span_ctx.is_empty() {
            let _ = write!(line, "{lvl_fmt} {}: ", meta.target());
        } else {
            let _ = write!(line, "{lvl_fmt} {span_ctx} {}: ", meta.target());
        }
        if let Some(ref msg) = collector.message {
            line.push_str(msg);
        }
        let kv = collector.format_kv_inline();
        if !kv.is_empty() {
            if collector.message.is_some() {
                line.push(' ');
            }
            line.push_str(&kv);
        }
        crate::output::write_stderr_line(self.use_color, &line);
    }

    fn enter(&self, span: &Id) {
        if let Ok(mut stack) = self.stack.lock() {
            stack.push(span.into_u64());
        }
    }

    fn exit(&self, span: &Id) {
        let id = span.into_u64();
        if let Ok(mut stack) = self.stack.lock()
            && let Some(pos) = stack.iter().rposition(|x| *x == id)
        {
            stack.remove(pos);
        }
    }

    fn try_close(&self, id: Id) -> bool {
        if let Ok(mut guard) = self.spans.lock() {
            guard.remove(&id.into_u64());
        }
        true
    }
}

/// Installs the CLI's stderr subscriber as the global default, ignoring an already-set subscriber.
pub fn init_cli_logging(verbose: u8, quiet: bool, use_color: bool, json_mode: bool) {
    let filter = EnvFilter::from_cli_or_env(verbose, quiet, json_mode);
    let subscriber = StderrSubscriber::new(filter, use_color);
    let _ = tracing::subscriber::set_global_default(subscriber);
}
