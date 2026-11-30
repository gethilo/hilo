//! MCP-surface telemetry (DF-WARPFS-187): every `tools/call` invocation
//! appends one honest per-invocation record to the project's telemetry
//! ledger, so MCP usage shows up in `.vfs/graph/telemetry.jsonl` next to the
//! CLI verbs' records.
//!
//! The record schema, the append primitive and the freshness helper are the
//! SHARED [`hilo_graph::telemetry`] implementations — the CLI writer, the
//! `serve --http` `/metrics` reader and this MCP wrapper must never drift
//! apart (the DF-WARPFS-76 lesson). This module only adds the MCP-side
//! plumbing:
//!
//! - the verb prefix `mcp.` (e.g. `mcp.vfs_graph_impact`), so a record names
//!   the surface that produced it;
//! - row classification DERIVED FROM THE TOOL'S OWN ANSWER: the CLI verbs
//!   note their consulted rows through a thread-local collector at the point
//!   they produce them (`hilo-cli/src/commands/telemetry.rs`), which the MCP
//!   tool handlers do not carry. This wrapper classifies the serialized
//!   answer's rows with the same rules instead —
//!   [`hilo_graph::telemetry::classify_endpoint`] over each row's
//!   `provenance` + endpoint (`to` for related rows, `path` for impact
//!   rows), subject rows (`scope == "self"`) skipped as anchors, and for the
//!   impact answer ONLY the `review_set` array is classified because
//!   `dependents` re-runs the same traversal (counting both would
//!   double-count the same edges);
//! - the audit's `unknown` bucket count as the unresolved count in scope
//!   (the CLI audit verb does exactly that);
//! - an answer-shape vocabulary mirrored from the CLI verbs: `edges:N` /
//!   `no_edges` (related), `json` (JSON-document answers), `json_report`
//!   (audit), `error` (failed invocation).
//!
//! Failure contract (DF-WARPFS-181, unchanged): the append is strictly
//! best-effort. A missing `.vfs/graph/` (telemetry is never its creator,
//! GAP-086), a read-only filesystem, or any other append error NEVER breaks
//! the answer — the tool result is returned unchanged.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::McpResult;
use hilo_graph::telemetry::{
    self as graph_telemetry, ResolutionClass, ResolutionMix, TelemetryRecord,
};

/// Prefix identifying every MCP-surface verb in the ledger.
pub const VERB_PREFIX: &str = "mcp.";

/// The project root the ledger records against: the process CWD — the same
/// root every graph tool resolves `.vfs/graph/` against, so the record lands
/// in the ledger of the project whose graph was consulted.
#[must_use]
pub fn telemetry_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Wrap one tool invocation with the per-invocation telemetry record.
///
/// Freshness is snapshotted BEFORE the tool runs (the same answer-time rule
/// the CLI wrapper applies); the record is appended AFTER the tool produced
/// its answer, and the append failure is swallowed. An invocation the tool
/// reports as an error still appends an honest record (answer shape
/// `error`).
///
/// The tool's result is returned unchanged in every case: telemetry is an
/// observation about an answer that already exists, never a failure mode for
/// the tool that produced it.
pub fn call_telemetrized<F>(
    project_root: &Path,
    tool_name: &str,
    f: F,
) -> McpResult<serde_json::Value>
where
    F: FnOnce() -> McpResult<serde_json::Value>,
{
    let started = Instant::now();
    let freshness = graph_telemetry::freshness_state(project_root);
    let result = f();

    let (mix, unresolved_count, answer_shape) = match &result {
        Ok(value) => {
            let (mix, unresolved) = classify_result_rows(value);
            let unresolved = unresolved.max(audit_unknown_count(value));
            (mix, unresolved, derive_answer_shape(tool_name, value))
        }
        Err(_) => (ResolutionMix::default(), 0, ANSWER_SHAPE_ERROR.to_string()),
    };

    let record = TelemetryRecord {
        version: graph_telemetry::TELEMETRY_SCHEMA_VERSION,
        verb: format!("{VERB_PREFIX}{tool_name}"),
        duration_ms: started.elapsed().as_millis() as u64,
        resolution_class: mix,
        unresolved_count,
        freshness_state: freshness.to_string(),
        answer_shape,
        // DF-WARPFS-182: timestamp every record so the value report can
        // bucket them by week and window.
        ts_ms: Some(graph_telemetry::now_ms()),
    };
    if let Err(err) = graph_telemetry::append_record(project_root, &record) {
        // Best-effort by contract: a telemetry failure never changes the
        // tool's answer. Named at debug level only (off by default).
        tracing::debug!("MCP telemetry append failed: {err}");
    }
    result
}

const ANSWER_SHAPE_ERROR: &str = "error";
const ANSWER_SHAPE_NO_EDGES: &str = "no_edges";
const ANSWER_SHAPE_JSON: &str = "json";
const ANSWER_SHAPE_JSON_REPORT: &str = "json_report";

/// Derive the answer's own shape from the tool result, mirroring the shapes
/// the CLI verbs record (`edges:N` / `no_edges` / `json` / `json_report` /
/// `error`).
#[must_use]
fn derive_answer_shape(tool_name: &str, value: &serde_json::Value) -> String {
    match tool_name {
        "vfs_graph_related" => match value.as_array() {
            Some(rows) if rows.is_empty() => ANSWER_SHAPE_NO_EDGES.to_string(),
            Some(rows) => format!("edges:{}", rows.len()),
            None => ANSWER_SHAPE_JSON.to_string(),
        },
        "vfs_graph_audit" => ANSWER_SHAPE_JSON_REPORT.to_string(),
        _ => ANSWER_SHAPE_JSON.to_string(),
    }
}

/// Classify the consulted rows of a tool's JSON answer.
///
/// Mirrors the CLI verbs' classification rules:
/// - a top-level array (the `vfs_graph_related` answer): every object row is
///   classified by its `provenance` and its `to` endpoint — the endpoint a
///   forward-facing answer leans on;
/// - an object carrying `review_set` (the `vfs_graph_impact` answer): ONLY
///   that array's rows are classified. The `dependents` compatibility array
///   re-runs the same traversal, so classifying both would count every
///   shared edge twice; the CLI counts its review set once;
/// - a row whose `scope` is `self` is the query's ANCHOR, not a consulted
///   edge — skipped, exactly like the CLI skips it;
/// - a row without its own `provenance` is unproven, therefore
///   [`ResolutionClass::Guessed`] (the CLI's `provenance.unwrap_or("")`
///   fallback);
/// - any other shape (stats, module listings, search results, understand) —
///   answers that carry no per-row provenance at all — contributes no rows,
///   so the mix stays zero rather than pretending provenance that isn't
///   there.
///
/// Returns the mix and the count of rows in scope whose provenance is
/// `unresolved` (the CLI's unresolved count for query verbs).
#[must_use]
fn classify_result_rows(value: &serde_json::Value) -> (ResolutionMix, usize) {
    let rows: Vec<&serde_json::Value> = match value {
        serde_json::Value::Array(items) => items.iter().collect(),
        serde_json::Value::Object(map) => {
            match map.get("review_set").and_then(|v| v.as_array()) {
                Some(rows) => rows.iter().collect(),
                // No per-row consulted surface in this answer shape.
                None => return (ResolutionMix::default(), 0),
            }
        }
        _ => return (ResolutionMix::default(), 0),
    };

    let mut mix = ResolutionMix::default();
    let mut unresolved = 0usize;
    for row in rows {
        let Some(map) = row.as_object() else {
            continue;
        };
        // The subject row is the query's anchor, not a consulted edge
        // (CLI parity: `hilo graph impact` skips its own subject row).
        if map.get("scope").and_then(|v| v.as_str()) == Some(hilo_graph::SCOPE_SELF) {
            continue;
        }
        let provenance = map.get("provenance").and_then(|v| v.as_str()).unwrap_or("");
        let endpoint = map
            .get("to")
            .and_then(|v| v.as_str())
            .or_else(|| map.get("path").and_then(|v| v.as_str()))
            .unwrap_or("");
        let class = graph_telemetry::classify_endpoint(provenance, endpoint);
        match class {
            ResolutionClass::ExactFile => mix.exact_file += 1,
            ResolutionClass::Package => mix.package += 1,
            ResolutionClass::Guessed => mix.guessed += 1,
            ResolutionClass::Unresolved => {
                mix.unresolved += 1;
                unresolved += 1;
            }
        }
    }
    (mix, unresolved)
}

/// The audit's `unknown` bucket count — files whose language has no
/// public-function extractor — is the audit verb's unresolved count in
/// scope, exactly what the CLI audit verb records. Zero for any other
/// answer shape.
#[must_use]
fn audit_unknown_count(value: &serde_json::Value) -> usize {
    value
        .get("unknown")
        .and_then(|v| v.get("count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use hilo_graph::telemetry::TELEMETRY_SCHEMA_VERSION;

    fn outside_repo_tempdir() -> tempfile::TempDir {
        for base in [
            std::env::temp_dir(),
            std::path::PathBuf::from("/var/tmp"),
            std::path::PathBuf::from("/tmp"),
        ] {
            if let Ok(dir) = tempfile::tempdir_in(base) {
                if hilo_graph::freshness::git_head(dir.path()).is_none() {
                    return dir;
                }
            }
        }
        panic!("no temp root outside a git repository");
    }

    fn project_dir() -> tempfile::TempDir {
        let dir = outside_repo_tempdir();
        std::fs::create_dir_all(dir.path().join(".vfs").join("graph")).unwrap();
        dir
    }

    fn read_ledger_raw(root: &Path) -> Vec<serde_json::Value> {
        let raw = std::fs::read_to_string(graph_telemetry::telemetry_path(root)).unwrap();
        raw.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn classify_related_rows_by_their_to_endpoint() {
        let answer = serde_json::json!([
            {"from": "a.rs", "to": "b.rs", "provenance": "ast_exact"},
            {"from": "a.rs", "to": "pkg:mylib", "provenance": "ast_exact"},
            {"from": "t.rs", "to": "a.rs", "provenance": "heuristic"},
            {"from": "x.rs", "to": "y.rs", "provenance": "unresolved"}
        ]);
        let (mix, unresolved) = classify_result_rows(&answer);
        assert_eq!(mix.exact_file, 1, "file endpoint, ast_exact");
        assert_eq!(mix.package, 1, "pkg: endpoint is package-class");
        assert_eq!(mix.guessed, 1, "heuristic provenance is guessed");
        assert_eq!(mix.unresolved, 1);
        assert_eq!(unresolved, 1, "unresolved rows count as unresolved");
    }

    #[test]
    fn classify_impact_review_set_only_and_skip_the_subject_row() {
        // `dependents` re-runs the same traversal: classifying it too would
        // double-count. Only `review_set` is consulted once, subject skipped.
        let answer = serde_json::json!({
            "dependents": [
                {"path": "src/api.rs", "scope": "file", "provenance": "ast_exact"}
            ],
            "review_set": [
                {"path": "src/core.rs", "scope": "self", "provenance": "ast_exact"},
                {"path": "src/api.rs", "scope": "file", "provenance": "ast_exact"},
                {"path": "tests/core_test.rs", "scope": "crate", "via": "pkg:mylib"}
            ],
            "total": 2
        });
        let (mix, unresolved) = classify_result_rows(&answer);
        // The subject row (self) is an anchor: not counted. The crate row
        // has no provenance → guessed (CLI's unwrap_or("") fallback).
        assert_eq!(mix.exact_file, 1, "{mix:?}");
        assert_eq!(mix.guessed, 1, "{mix:?}");
        assert_eq!(mix.package, 0, "{mix:?}");
        assert_eq!(mix.unresolved, 0);
        assert_eq!(unresolved, 0);
    }

    #[test]
    fn shapes_without_consulted_rows_contribute_nothing() {
        let (mix, unresolved) = classify_result_rows(&serde_json::json!({
            "total_edges": 0, "total_files": 0
        }));
        assert_eq!(mix, ResolutionMix::default());
        assert_eq!(unresolved, 0);
        let (mix, _) = classify_result_rows(&serde_json::json!({"results": []}));
        assert_eq!(mix, ResolutionMix::default());
    }

    #[test]
    fn audit_unknown_bucket_is_the_unresolved_count() {
        let answer = serde_json::json!({
            "schema": 1, "unknown": {"count": 7, "rule": "no extractor"}
        });
        assert_eq!(audit_unknown_count(&answer), 7);
        assert_eq!(audit_unknown_count(&serde_json::json!({"total": 1})), 0);
    }

    #[test]
    fn shapes_mirror_the_cli_vocabulary() {
        assert_eq!(
            derive_answer_shape("vfs_graph_related", &serde_json::json!([])),
            "no_edges"
        );
        assert_eq!(
            derive_answer_shape(
                "vfs_graph_related",
                &serde_json::json!([{"from": "a", "to": "b"}])
            ),
            "edges:1"
        );
        assert_eq!(
            derive_answer_shape("vfs_graph_impact", &serde_json::json!({"total": 2})),
            "json"
        );
        assert_eq!(
            derive_answer_shape("vfs_graph_audit", &serde_json::json!({})),
            "json_report"
        );
        assert_eq!(
            derive_answer_shape("vfs_graph_stats", &serde_json::json!({})),
            "json"
        );
    }

    #[test]
    fn wrapped_call_appends_one_record_with_every_field_populated() {
        let dir = project_dir();
        let root = dir.path().to_path_buf();
        let value = call_telemetrized(&root, "vfs_graph_stats", || {
            Ok(serde_json::json!({"total_edges": 0, "total_files": 0}))
        })
        .unwrap();
        assert_eq!(
            value["total_edges"], 0,
            "the answer passes through unchanged"
        );

        let records = read_ledger_raw(&root);
        assert_eq!(records.len(), 1, "one record per invocation");
        let record = &records[0];
        assert_eq!(record["version"], TELEMETRY_SCHEMA_VERSION);
        assert_eq!(record["verb"], "mcp.vfs_graph_stats");
        assert!(record["duration_ms"].is_u64(), "duration must be populated");
        assert_eq!(
            record["resolution_class"],
            serde_json::json!({
                "exact_file": 0, "package": 0, "guessed": 0, "unresolved": 0
            })
        );
        assert_eq!(record["unresolved_count"], 0);
        assert_eq!(
            record["freshness_state"], "unknown",
            "outside git freshness is undecidable"
        );
        assert_eq!(record["answer_shape"], "json");
        assert!(
            record["ts_ms"].is_u64(),
            "records are timestamped (DF-WARPFS-182)"
        );
    }

    #[test]
    fn failed_tool_still_records_with_error_shape() {
        let dir = project_dir();
        let root = dir.path().to_path_buf();
        let err = call_telemetrized(&root, "vfs_graph_impact", || {
            Err(crate::error::McpError::Protocol(
                "is not in the graph".into(),
            ))
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("is not in the graph"),
            "error propagates"
        );

        let records = read_ledger_raw(&root);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["verb"], "mcp.vfs_graph_impact");
        assert_eq!(records[0]["answer_shape"], "error");
        assert_eq!(records[0]["resolution_class"]["exact_file"], 0);
    }

    #[test]
    fn append_failure_never_breaks_the_answer() {
        // No `.vfs/graph/`: the append must fail (and must not create the
        // directory, GAP-086) while the tool answer returns unchanged.
        let dir = outside_repo_tempdir();
        let root = dir.path().to_path_buf();
        let value = call_telemetrized(&root, "vfs_graph_stats", || {
            Ok(serde_json::json!({"total_edges": 3}))
        })
        .unwrap();
        assert_eq!(
            value["total_edges"], 3,
            "telemetry must never fail the answer"
        );
        assert!(
            !dir.path().join(".vfs").exists(),
            "telemetry must not create .vfs state in a non-project tree"
        );
    }

    #[test]
    fn readonly_ledger_preserves_the_answer() {
        use std::os::unix::fs::PermissionsExt;

        let dir = project_dir();
        let root = dir.path().to_path_buf();
        let ledger = graph_telemetry::telemetry_path(&root);
        std::fs::write(&ledger, "").unwrap();
        let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&ledger, perms).unwrap();

        let result = call_telemetrized(&root, "vfs_graph_related", || Ok(serde_json::json!([])));
        // Restore before assertions so cleanup cannot wedge on a read-only file.
        let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&ledger, perms).unwrap();

        let value = result.unwrap();
        assert_eq!(
            value,
            serde_json::json!([]),
            "answer unchanged under a dead ledger"
        );
        assert_eq!(
            std::fs::read_to_string(&ledger).unwrap(),
            "",
            "a refused append must write nothing"
        );
    }
}
