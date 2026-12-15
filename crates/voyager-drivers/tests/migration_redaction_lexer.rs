//! Migration error-message redaction probes: lexer-based implementation vs the
//! hand-written scanners kept here as the origin/main oracle.

use voyager_drivers::migrations::{
    redact_statement_fragments, redact_statement_fragments_for_dialect,
};

#[path = "support/migration_redaction_legacy.rs"]
mod legacy;

fn old_for_dialect(raw: &str, is_sql: bool) -> String {
    legacy::redact_statement_fragments_for_dialect(raw, is_sql)
}

fn old_auto(raw: &str) -> String {
    legacy::redact_statement_fragments(raw)
}

include!("migration_redaction_probes.inc");
include!("support/migration_redaction_review2_probes.inc");
include!("support/migration_redaction_review3_probes.inc");

fn all_probes() -> Vec<Probe> {
    let mut probes = probe_set();
    probes.extend(review2_probe_set());
    probes.extend(review3_probe_set());
    probes
}

#[test]
fn pre_existing_scs_gap_probes_match_origin_main_when_unmasked() {
    let probes = mask_probe_set();
    assert!(!probes.is_empty());
    let mut failures = Vec::new();
    for probe in &probes {
        let old = old_for_dialect(probe.input, probe.is_sql);
        let new = redact_statement_fragments_for_dialect(probe.input, probe.is_sql);
        let still_visible = probe.must_mask.iter().any(|marker| new.contains(marker));
        if still_visible && new != old {
            failures.push(format!(
                "{}: pre-existing visible marker changed non-masked text\n  input: {:?}\n  old:   {:?}\n  new:   {:?}",
                probe.name, probe.input, old, new
            ));
        }
        for kept in probe.keeps {
            if !new.contains(kept) {
                failures.push(format!(
                    "{}: expected text {kept:?} missing\n  input: {:?}\n  new:   {:?}",
                    probe.name, probe.input, new
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "pre-existing SCS gap probe failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn legacy_oracle_masks_the_probe_secrets() {
    let probes = all_probes();
    assert!(!probes.is_empty());
    for probe in &probes {
        let old = old_for_dialect(probe.input, probe.is_sql);
        for secret in probe.secrets {
            assert!(
                !old.contains(secret),
                "probe {} oracle leaked marker {secret:?}: {old:?}",
                probe.name
            );
        }
        for kept in probe.keeps {
            assert!(
                old.contains(kept),
                "probe {} oracle dropped expected text {kept:?}: {old:?}",
                probe.name
            );
        }
    }
}

#[test]
fn probe_report_and_invariants() {
    let probes = all_probes();
    let want_report = std::env::var_os("VOYAGER_REDACTION_REPORT").is_some();
    let mut by_surface: std::collections::BTreeMap<&'static str, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut leaks = Vec::new();
    let mut dropped = Vec::new();
    let mut diffs = Vec::new();
    for probe in &probes {
        let old = old_for_dialect(probe.input, probe.is_sql);
        let new = redact_statement_fragments_for_dialect(probe.input, probe.is_sql);
        let entry = by_surface.entry(probe.surface).or_insert((0, 0, 0));
        entry.0 += 1;
        let mut leaked = false;
        for secret in probe.secrets {
            if old.contains(secret) {
                continue;
            }
            entry.1 += 1;
            if new.contains(secret) {
                leaked = true;
                leaks.push(format!(
                    "{}: marker {secret:?} masked by old, visible in new\n  input: {:?}\n  old:   {:?}\n  new:   {:?}",
                    probe.name, probe.input, old, new
                ));
            }
        }
        if leaked {
            entry.2 += 1;
        }
        for kept in probe.keeps {
            if !new.contains(kept) {
                dropped.push(format!(
                    "{}: expected text {kept:?} missing\n  input: {:?}\n  old:   {:?}\n  new:   {:?}",
                    probe.name, probe.input, old, new
                ));
            }
        }
        if old != new {
            diffs.push(format!(
                "{} [{}] (is_sql={})\n  input: {:?}\n  old:   {:?}\n  new:   {:?}",
                probe.name, probe.surface, probe.is_sql, probe.input, old, new
            ));
        }
        let old_auto = old_auto(probe.input);
        let new_auto = redact_statement_fragments(probe.input);
        if old_auto != new_auto {
            diffs.push(format!(
                "{} [{} auto]\n  input: {:?}\n  old:   {:?}\n  new:   {:?}",
                probe.name, probe.surface, probe.input, old_auto, new_auto
            ));
        }
    }
    eprintln!("=== per-surface probe counts (probes, masked markers, leaking probes) ===");
    for (surface, (total, masked, leaked)) in &by_surface {
        eprintln!("{surface}: probes={total} masked_markers={masked} leaking_probes={leaked}");
    }
    eprintln!("=== diffs: {} ===", diffs.len());
    if want_report {
        for d in &diffs {
            eprintln!("DIFF {d}");
        }
    }
    eprintln!("=== leaks: {} ===", leaks.len());
    for l in &leaks {
        eprintln!("LEAK {l}");
    }
    eprintln!("=== dropped expected text: {} ===", dropped.len());
    for d in &dropped {
        eprintln!("DROPPED {d}");
    }
    assert!(
        leaks.is_empty(),
        "newly unmasked values: {}",
        leaks.join("\n")
    );
    assert!(
        dropped.is_empty(),
        "legitimate text was dropped: {}",
        dropped.join("\n")
    );
}
