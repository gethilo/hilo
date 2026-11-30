//! Per-invocation usage telemetry for the graph verbs (DF-WARPFS-181).
//!
//! Every `graph warm` / `related` / `impact` / `audit` invocation appends one
//! honest record to the project's `.vfs/graph/telemetry.jsonl`: verb, wall
//! duration, the resolution-class mix of the rows it consulted, an unresolved
//! count in scope, the freshness state at answer time, and the answer's own
//! shape. The record schema and the append primitive live in
//! [`hilo_graph::telemetry`] so the CLI writer and the `hilo serve --http`
//! `/metrics` reader cannot drift apart.
//!
//! Wiring shape: [`run_telemetrized`] wraps the verb at the CLI dispatch site.
//! It snapshots freshness BEFORE the verb runs (at answer time, the guard's
//! own answer), collects per-verb observations through the thread-local
//! [`Collector`] (each verb notes its consulted rows and its answer shape at
//! the point it produces them), and appends the record AFTER the verb has
//! printed its answer — so telemetry can never reorder or alter stdout.
//!
//! Failure contract (the acceptance's read-only arm): the append is strictly
//! best-effort. When the ledger cannot be written — missing `.vfs/graph/`
//! (telemetry is never its creator, GAP-086) or a read-only filesystem — the
//! invocation keeps its exit code and its stdout byte-for-byte; with
//! `HILO_TELEMETRY_DEBUG` set the failure is named on stderr for debugging,
//! but even that stays off stdout and off by default.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use hilo_graph::telemetry::{self as graph_telemetry, ResolutionClass, TelemetryRecord};
use hilo_metadata::inventory::Edge;

/// Thread-local observations the wrapped verb makes while it answers.
#[derive(Debug, Default)]
struct Collector {
    mix: graph_telemetry::ResolutionMix,
    unresolved_count: usize,
    answer_shape: Option<String>,
}

thread_local! {
    static COLLECTOR: RefCell<Collector> = RefCell::default();
}

/// Record the classification of `n` rows the verb consulted.
pub fn note_edge_class(class: ResolutionClass, n: usize) {
    COLLECTOR.with(|collector| {
        let mut collector = collector.borrow_mut();
        match class {
            ResolutionClass::ExactFile => collector.mix.exact_file += n,
            ResolutionClass::Package => collector.mix.package += n,
            ResolutionClass::Guessed => collector.mix.guessed += n,
            ResolutionClass::Unresolved => collector.mix.unresolved += n,
        }
    });
}

/// Classify and record one graph edge the way a forward-facing answer
/// consults it (via the edge's `to` endpoint).
pub fn note_edge(edge: &Edge) {
    note_edge_class(graph_telemetry::classify_edge(edge), 1);
}

/// Record `n` rows in scope the verb could not resolve.
pub fn note_unresolved(n: usize) {
    COLLECTOR.with(|collector| {
        collector.borrow_mut().unresolved_count += n;
    });
}

/// Record the answer's own shape (`dependents:N`, `no_edges`, `summary`, …).
pub fn note_answer(shape: impl Into<String>) {
    COLLECTOR.with(|collector| {
        collector.borrow_mut().answer_shape = Some(shape.into());
    });
}

fn reset() {
    COLLECTOR.with(|collector| {
        *collector.borrow_mut() = Collector::default();
    });
}

/// The freshness state at answer time, from the shared DF-WARPFS-181 helper:
/// `fresh` / `stale` / `unknown` (outside git, git unavailable, or never
/// stamped by a completed warm).
#[must_use]
pub fn freshness_state(project_root: &Path) -> &'static str {
    graph_telemetry::freshness_state(project_root)
}

/// Resolve the project root the graph query verbs (`related`, `impact`)
/// answer for — the same upward rule the verbs themselves use, so telemetry
/// is appended to the ledger of the project whose graph was consulted.
#[must_use]
pub fn query_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    crate::commands::graph::resolve_graph_query_root(&cwd).0
}

/// Run `f` as one telemetrized verb invocation.
///
/// Freshness is snapshotted before the verb runs; the record is built from
/// the collector (plus the wrapper's own fallbacks) and appended after the
/// verb has produced its answer. The append is best-effort: a telemetry
/// failure never changes the verb's exit code or its stdout. An invocation
/// the verb reports as an error still appends an honest record (answer
/// shape `error` unless the verb recorded its own shape before failing).
///
/// # Errors
/// Whatever `f` returns, unchanged.
pub fn run_telemetrized<F>(project_root: &Path, verb: &'static str, f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let started = Instant::now();
    let freshness = freshness_state(project_root);
    reset();
    let result = f();

    let (mix, unresolved_count, answer_shape) = COLLECTOR.with(|collector| {
        let mut collector = collector.borrow_mut();
        let answer_shape = collector
            .answer_shape
            .take()
            .unwrap_or_else(|| if result.is_err() { "error" } else { "ok" }.to_string());
        (
            std::mem::take(&mut collector.mix),
            std::mem::take(&mut collector.unresolved_count),
            answer_shape,
        )
    });
    let record = TelemetryRecord {
        version: graph_telemetry::TELEMETRY_SCHEMA_VERSION,
        verb: verb.to_string(),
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
        if std::env::var_os("HILO_TELEMETRY_DEBUG").is_some() {
            eprintln!("warning: telemetry append failed: {err}");
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use hilo_graph::telemetry::{FRESHNESS_UNKNOWN, TELEMETRY_SCHEMA_VERSION};

    fn outside_repo_tempdir() -> tempfile::TempDir {
        let mut roots = vec![std::env::temp_dir()];
        roots.push(std::path::PathBuf::from("/var/tmp"));
        roots.push(std::path::PathBuf::from("/tmp"));
        for base in &roots {
            if let Ok(dir) = tempfile::tempdir_in(base) {
                if hilo_graph::freshness::git_head(dir.path()).is_none() {
                    return dir;
                }
            }
        }
        panic!("no temp root outside a git repository");
    }

    fn test_root() -> (tempfile::TempDir, PathBuf) {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let root = dir.path().to_path_buf();
        (dir, root)
    }

    /// A fresh thread-local collector is guaranteed because `run_telemetrized`
    /// resets at entry — every test invocation below starts from zero.
    #[test]
    fn notes_accumulate_then_reset_per_invocation() {
        let (_dir, root) = test_root();
        note_edge_class(ResolutionClass::Guessed, 2);
        note_unresolved(4);
        note_answer("dependents:2");
        run_telemetrized(&root, "graph.impact", || Ok(())).unwrap();

        // The second invocation must not inherit the first's counters.
        run_telemetrized(&root, "graph.related", || Ok(())).unwrap();
        let raw = std::fs::read_to_string(graph_telemetry::telemetry_path(&root)).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2, "one record per invocation: {raw}");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["verb"], "graph.related");
        assert_eq!(second["resolution_class"]["guessed"], 0);
        assert_eq!(second["unresolved_count"], 0);
        assert_eq!(second["answer_shape"], "ok");
    }

    #[test]
    fn record_carries_every_required_field() {
        let (_dir, root) = test_root();
        // Notes are made by the verb itself, inside the wrapper.
        run_telemetrized(&root, "graph.impact", || {
            note_edge_class(ResolutionClass::ExactFile, 3);
            note_edge_class(ResolutionClass::Package, 1);
            note_answer("json");
            Ok(())
        })
        .unwrap();

        let raw = std::fs::read_to_string(graph_telemetry::telemetry_path(&root)).unwrap();
        let record: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(record["version"], TELEMETRY_SCHEMA_VERSION);
        assert_eq!(record["verb"], "graph.impact");
        assert!(record["duration_ms"].is_u64(), "duration must be populated");
        assert_eq!(record["resolution_class"]["exact_file"], 3);
        assert_eq!(record["resolution_class"]["package"], 1);
        assert_eq!(record["resolution_class"]["guessed"], 0);
        assert_eq!(record["resolution_class"]["unresolved"], 0);
        assert!(record["unresolved_count"].is_u64());
        assert_eq!(record["freshness_state"], FRESHNESS_UNKNOWN);
        assert_eq!(record["answer_shape"], "json");
    }

    #[test]
    fn failed_verb_still_records_with_error_shape() {
        let (_dir, root) = test_root();
        let err = run_telemetrized(&root, "graph.impact", || {
            note_edge_class(ResolutionClass::Guessed, 1);
            anyhow::bail!("not in the graph")
        })
        .unwrap_err();
        assert!(err.to_string().contains("not in the graph"));

        let raw = std::fs::read_to_string(graph_telemetry::telemetry_path(&root)).unwrap();
        let record: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(record["answer_shape"], "error");
        assert_eq!(record["freshness_state"], FRESHNESS_UNKNOWN);
        assert_eq!(record["resolution_class"]["guessed"], 1);
    }

    #[test]
    fn telemetry_failure_preserves_the_verb_result() {
        let dir = outside_repo_tempdir(); // no `.vfs/graph/` — append must fail
        let root = dir.path().to_path_buf();
        let result = run_telemetrized(&root, "graph.impact", || Ok(()));
        assert!(result.is_ok(), "telemetry must never fail the verb");
        assert!(
            !dir.path().join(".vfs").exists(),
            "telemetry must not create .vfs state in a non-project tree"
        );
    }

    #[test]
    fn readonly_ledger_preserves_the_verb_result_and_bytes() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = test_root();
        let ledger = graph_telemetry::telemetry_path(&root);
        run_telemetrized(&root, "graph.related", || Ok(())).unwrap();
        let before = std::fs::read_to_string(&ledger).unwrap();
        let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&ledger, perms).unwrap();

        let result = run_telemetrized(&root, "graph.related", || Ok(()));
        // Restore before assertions so cleanup cannot wedge on a read-only file.
        let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&ledger, perms).unwrap();

        assert!(result.is_ok());
        let after = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(after, before, "a refused append must write nothing");
    }
}
