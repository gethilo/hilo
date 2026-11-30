//! `hilo parity record` (DF-WARPFS-185): the WRITE half of the value
//! verdict's parity signal.
//!
//! Workers already verify answers by hand (grep-check an impact answer
//! against import truth) — until now the result evaporated into chat text
//! because `hilo value report` (DF-WARPFS-182) could READ parity records
//! but nothing could append one. This verb appends one
//! [`hilo_graph::telemetry::ParityRecord`] — the exact schema the report
//! already reads — to `<project>/.vfs/graph/telemetry.jsonl`, so a
//! parity-verified rate >= 80% (with at least one check) can flip the
//! window verdict to value-positive.
//!
//! Field mapping (the record schema is derived from the reader, never
//! reinvented):
//! - `--expected` / `--actual` → the record's `expected` / `actual`
//!   strings; `match` is derived as `expected == actual` (the board's
//!   grep-count form `--expected 181 --actual 181` is just two equal
//!   strings).
//! - `--verifier` → the record's `verifier` (default `hilo-cli`, an honest
//!   label for the recorder when no external verifier is named).
//! - `--subject` → the record's `verb`, the value report's per-verb/week
//!   grouping key: the thing whose answer was verified (a path or any
//!   free-form label; default `manual`).
//! - `--json` prints the appended record as one machine-readable JSON line
//!   — byte-for-byte the ledger line.
//!
//! Failure contract: unlike the best-effort telemetry wrapper
//! ([`crate::commands::telemetry`]), this is an EXPLICIT write — the
//! operator's verification must not silently vanish. When the append fails
//! (missing `.vfs/graph/`, read-only filesystem) the verb exits non-zero
//! naming the ledger path; it still never CREATES `.vfs/` state
//! (GAP-086's rule: telemetry is never the creator of the graph dir).

use anyhow::{Context, Result};
use clap::Subcommand;
use hilo_graph::telemetry::{self as graph_telemetry, ParityRecord, RECORD_TYPE_PARITY};

/// The verb recorded when `--subject` is absent: a by-hand verification
/// not tied to a specific answer subject.
const DEFAULT_SUBJECT: &str = "manual";

#[derive(Subcommand)]
pub enum ParityCommand {
    /// Record one external verifier's parity check in the telemetry ledger.
    ///
    /// Appends one parity record (the DF-WARPFS-182 schema `hilo value
    /// report` reads) to `.vfs/graph/telemetry.jsonl`; `match` is derived
    /// from `--expected` vs `--actual`.
    Record {
        /// The exact text/figure the verifier expected (e.g. a grep hit
        /// count: `181`).
        #[arg(long, value_name = "EXPECTED")]
        expected: String,

        /// What the answer actually contained.
        #[arg(long, value_name = "ACTUAL")]
        actual: String,

        /// Who verified — a free-form identifier (e.g. `grep`).
        #[arg(long, value_name = "NAME", default_value = "hilo-cli")]
        verifier: String,

        /// What was verified — recorded as the ledger record's `verb`, the
        /// value report's grouping key (a path, or any free-form label).
        #[arg(long, value_name = "PATH")]
        subject: Option<String>,

        /// Print the appended record as one machine-readable JSON line
        /// (byte-for-byte the ledger line) instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

/// Build the parity record the verb appends: `matched` is derived from the
/// exact expected/actual strings, `verb` carries the subject, and the
/// timestamp is now.
#[must_use]
fn build_record(
    expected: &str,
    actual: &str,
    verifier: &str,
    subject: Option<&str>,
) -> ParityRecord {
    ParityRecord {
        record_type: RECORD_TYPE_PARITY.to_string(),
        verb: subject.unwrap_or(DEFAULT_SUBJECT).to_string(),
        ts_ms: graph_telemetry::now_ms(),
        verifier: verifier.to_string(),
        expected: expected.to_string(),
        actual: actual.to_string(),
        matched: expected == actual,
    }
}

/// Run `hilo parity record [--expected …] [--actual …] …`.
///
/// # Errors
/// A refused append (missing `.vfs/graph/`, read-only ledger) is a loud
/// error naming the ledger path — an explicit writer must never pretend a
/// verification was recorded when it was not.
pub fn run_record(
    expected: &str,
    actual: &str,
    verifier: &str,
    subject: Option<&str>,
    json: bool,
) -> Result<()> {
    let record = build_record(expected, actual, verifier, subject);

    // The same project-root resolution `hilo value report` uses, so a
    // recorded parity check and the report that judges it read the same
    // ledger.
    let root = crate::commands::telemetry::query_root();
    let path = graph_telemetry::telemetry_path(&root);
    graph_telemetry::append_parity_record(&root, &record).with_context(|| {
        format!(
            "cannot append the parity record to {} (the .vfs/graph directory must exist — run \
             inside a hilo project, e.g. after `hilo graph warm` or `hilo init`)",
            path.display()
        )
    })?;

    if json {
        // One machine-readable line: exactly the record appended above.
        println!("{}", serde_json::to_string(&record)?);
    } else {
        println!(
            "parity recorded: {} — expected {expected:?} vs actual {actual:?}",
            if record.matched { "match" } else { "MISMATCH" }
        );
        println!("verb: {}  verifier: {verifier}", record.verb);
        println!("ledger: {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hilo_graph::telemetry::{LedgerRecord, RetractionRecord, TelemetryRecord};

    fn graph_dir(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join(".vfs").join("graph")).unwrap();
    }

    #[test]
    fn record_derives_match_and_defaults() {
        let record = build_record("181", "181", "grep", None);
        assert!(record.matched, "equal strings are a match");
        assert_eq!(record.record_type, RECORD_TYPE_PARITY);
        assert_eq!(record.verb, DEFAULT_SUBJECT, "no --subject → manual");
        assert_eq!(record.verifier, "grep");
        assert!(record.ts_ms > 0, "the record is timestamped");

        let mismatch = build_record("181", "182", "grep", Some("src/main.rs"));
        assert!(!mismatch.matched, "different strings are NOT a match");
        assert_eq!(mismatch.verb, "src/main.rs", "--subject becomes the verb");
    }

    #[test]
    fn append_round_trips_through_the_ledger() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        graph_dir(dir.path());
        let record = build_record("181", "181", "grep", Some("kotlin-src"));
        graph_telemetry::append_parity_record(dir.path(), &record).unwrap();

        let records = graph_telemetry::read_ledger(&graph_telemetry::telemetry_path(dir.path()));
        assert_eq!(records.len(), 1, "exactly one record appended");
        let LedgerRecord::Parity(read_back) = &records[0] else {
            panic!("expected a parity record, got {:?}", records[0]);
        };
        assert_eq!(read_back, &record, "the reader returns the written record");
    }

    #[test]
    fn json_form_is_byte_identical_to_the_ledger_line() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        graph_dir(dir.path());
        let record = build_record("dependents:3", "dependents:3", "worker-grep", None);
        graph_telemetry::append_parity_record(dir.path(), &record).unwrap();

        let raw = std::fs::read_to_string(graph_telemetry::telemetry_path(dir.path())).unwrap();
        assert_eq!(
            raw.trim(),
            serde_json::to_string(&record).unwrap(),
            "--json echoes exactly the appended line"
        );
    }

    #[test]
    fn append_refused_outside_a_graph_dir_without_creating_vfs() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // `.vfs/graph/` does not exist: the append fails and nothing is
        // scattered into a non-project tree (GAP-086's rule).
        let record = build_record("1", "1", "grep", None);
        assert!(graph_telemetry::append_parity_record(dir.path(), &record).is_err());
        assert!(!dir.path().join(".vfs").exists());
    }

    #[test]
    fn parity_records_do_not_perturb_usage_or_retraction_records() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        graph_dir(dir.path());
        let usage = TelemetryRecord {
            version: graph_telemetry::TELEMETRY_SCHEMA_VERSION,
            verb: "graph.impact".to_string(),
            duration_ms: 12,
            resolution_class: graph_telemetry::ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: graph_telemetry::FRESHNESS_FRESH.to_string(),
            answer_shape: "dependents:2".to_string(),
            ts_ms: Some(graph_telemetry::now_ms()),
        };
        graph_telemetry::append_record(dir.path(), &usage).unwrap();
        graph_telemetry::append_retraction(dir.path(), "graph.warm", &["a -> b".to_string()])
            .unwrap();

        graph_telemetry::append_parity_record(dir.path(), &build_record("1", "1", "grep", None))
            .unwrap();

        let records = graph_telemetry::read_ledger(&graph_telemetry::telemetry_path(dir.path()));
        assert_eq!(records.len(), 3);
        let usages = records
            .iter()
            .filter(|r| matches!(r, LedgerRecord::Usage(_)))
            .count();
        let retractions = records
            .iter()
            .filter(|r| matches!(r, LedgerRecord::Retraction(RetractionRecord { .. })))
            .count();
        let parities = records
            .iter()
            .filter(|r| matches!(r, LedgerRecord::Parity(_)))
            .count();
        assert_eq!(usages, 1, "usage totals unperturbed");
        assert_eq!(retractions, 1, "retraction totals unperturbed");
        assert_eq!(parities, 1, "the parity record is present");
    }
}
