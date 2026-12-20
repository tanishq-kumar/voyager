//! Offline diagnostic code registry lookup (`voyager errors [<CODE>]`).

use clap::Args;
use serde_json::{Value, json};

use crate::OutputFormat;
use crate::error::Failure;
use crate::output::OutputWriter;
use voyager_ogm::diagnostics::{DIAGNOSTICS, DiagnosticEntry, REGISTRY_RETIRED, REGISTRY_VERSION};

const ERRORS_TABLE_HINT: &str = "cells truncated; use --format json";

#[derive(Args, Debug)]
#[command(after_help = crate::EXIT_HELP)]
pub(crate) struct ErrorsArgs {
    /// Diagnostic code to inspect (e.g. `UNSUPPORTED_DIALECT`). Lists all codes when omitted.
    pub(crate) code: Option<String>,

    /// Output format (overrides `[ui] format`)
    #[arg(short, long, value_enum)]
    pub(crate) format: Option<OutputFormat>,
}

fn entry_json(entry: &DiagnosticEntry) -> Value {
    json!({
        "code": entry.code,
        "severity": entry.severity,
        "area": entry.area,
        "cause_kind": entry.cause_kind,
        "raised_as": entry.raised_as,
        "engines": entry.engines,
        "rust": entry.rust,
        "summary": entry.summary,
        "why": entry.why,
        "fix": entry.fix,
        "example": entry.example.trim(),
    })
}

pub(crate) fn run_errors(args: ErrorsArgs, out: &OutputWriter) -> Result<(), Failure> {
    let fmt = args.format.unwrap_or(out.settings().format);

    let Some(requested) = args.code.as_deref() else {
        match fmt {
            OutputFormat::Json => {
                let items: Vec<Value> = DIAGNOSTICS.iter().map(entry_json).collect();
                out.json(&json!({
                    "version": REGISTRY_VERSION,
                    "retired": REGISTRY_RETIRED,
                    "count": items.len(),
                    "diagnostics": items,
                }));
            }
            OutputFormat::Text => {
                let rows: Vec<Vec<String>> = DIAGNOSTICS
                    .iter()
                    .map(|d| {
                        vec![
                            d.code.to_string(),
                            d.severity.to_string(),
                            d.area.to_string(),
                            d.cause_kind.to_string(),
                            d.summary.to_string(),
                        ]
                    })
                    .collect();
                out.table_fitted(
                    &["Code", "Severity", "Area", "Cause", "Summary"],
                    &rows,
                    ERRORS_TABLE_HINT,
                );
            }
        }
        return Ok(());
    };

    let normalized = requested.trim().to_ascii_uppercase();
    let Some(entry) = DIAGNOSTICS
        .iter()
        .find(|d| d.code.eq_ignore_ascii_case(&normalized))
    else {
        let msg = format!(
            "unknown diagnostic code '{requested}'; run `voyager errors` to list registered codes"
        );
        return Err(Failure::new(voyager_ogm::ErrorCode::InvalidInput, msg)
            .with_command("errors")
            .with_context("code", Value::String(requested.to_string())));
    };

    match fmt {
        OutputFormat::Json => {
            out.json(&entry_json(entry));
        }
        OutputFormat::Text => {
            let mut rows = vec![
                ("code", entry.code.to_string()),
                ("severity", entry.severity.to_string()),
                ("area", entry.area.to_string()),
                ("cause_kind", entry.cause_kind.to_string()),
                ("raised_as", entry.raised_as.to_string()),
                ("engines", entry.engines.join(", ")),
                ("summary", entry.summary.to_string()),
                ("why", entry.why.to_string()),
                ("fix", entry.fix.to_string()),
            ];
            let trimmed_example = entry.example.trim();
            if !trimmed_example.is_empty() {
                rows.push(("example", trimmed_example.to_string()));
            }
            out.kv_block_fitted(&rows, ERRORS_TABLE_HINT);
        }
    }
    Ok(())
}
