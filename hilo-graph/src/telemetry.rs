//! Built-in usage telemetry ledger (DF-WARPFS-181): `.vfs/graph/telemetry.jsonl`.
//!
//! Every graph verb invocation appends one honest record describing how the
//! answer was produced: the verb, its wall duration, the resolution-class mix
//! of the rows it consulted, an unresolved count in scope, the freshness
//! state at answer time (the DF-WARPFS-168 guard), and the answer's own
//! shape. The ledger lives in the product so "is hilo providing value, or
//! chasing damage?" is answerable from the tool's own output instead of
//! scraped from session logs.
//!
//! Two consumers share this module so the writer and the reader can never
//! drift apart (the DF-WARPFS-76 lesson): the CLI verbs append records via
//! [`append_record`], and the `hilo serve --http` transport serves the same
//! numbers as `/metrics` counters via [`aggregate`]. The record schema is
//! versioned ([`TELEMETRY_SCHEMA_VERSION`]); readers skip records they
//! cannot parse rather than failing a metrics request over one bad line.
//!
//! Design rules inherited from the neighbouring ledgers (freshness, GAP-087):
//! the file is append-only JSONL, it lives beside the other rebuildable
//! caches in `.vfs/graph/`, and every failure is best-effort — telemetry is
//! an observation about an answer that already exists, never a failure mode
//! for the verb that produced it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::freshness;
use hilo_metadata::inventory::Edge;

/// Ledger file name, inside `.vfs/graph/`.
pub const TELEMETRY_FILE: &str = "telemetry.jsonl";

/// Current record schema version. Bump when the shape changes in a way old
/// readers must not misread.
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;

/// Freshness-state values recorded in [`TelemetryRecord::freshness_state`].
pub const FRESHNESS_FRESH: &str = "fresh";
pub const FRESHNESS_STALE: &str = "stale";
pub const FRESHNESS_UNKNOWN: &str = "unknown";

/// The `type` tag of a retraction record (DF-WARPFS-182): warm's prune pass
/// removed edges it had served in an earlier answer — a wrong link that was
/// live for a while. Usage records carry no `type` tag; their absence is the
/// usage marker itself, so readers never misread a foreign record.
pub const RECORD_TYPE_RETRACTION: &str = "retraction";
/// The `type` tag of a parity record (DF-WARPFS-182): an external verifier's
/// grep-check of a served answer (`verifier`, `expected`, `actual`, `match`).
pub const RECORD_TYPE_PARITY: &str = "parity";

/// Path of the telemetry ledger for a project root.
#[must_use]
pub fn telemetry_path(project_root: &Path) -> PathBuf {
    project_root.join(".vfs").join("graph").join(TELEMETRY_FILE)
}

/// How one consulted row was established (the honesty labels the impact /
/// related / warm answers carry for every edge they use).
///
/// The classes follow the row's own provenance and endpoint shape:
/// an `unresolved` provenance row is [`ResolutionClass::Unresolved`] no
/// matter where it points, a pseudo-node endpoint (`pkg:`/`sys:`/`std:`/
/// `external:`/`local:`) is [`ResolutionClass::Package`], an `ast_exact`
/// file endpoint is [`ResolutionClass::ExactFile`] — and everything else is
/// a guess by definition: an answer that cannot claim AST ground truth must
/// not be counted as if it could.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionClass {
    /// File endpoint, `ast_exact` provenance — the only ground-truth class.
    ExactFile,
    /// The row resolves through a package/crate pseudo-node, not a file.
    Package,
    /// A file endpoint established by any non-`ast_exact` derivation
    /// (`ast_inferred`, `heuristic`, `lexical`, `latent`), or a row whose
    /// provenance is simply absent — unproven, therefore guessed.
    Guessed,
    /// Static resolution ends here — dynamic dispatch or an unreadable
    /// derivation (`unresolved` provenance).
    Unresolved,
}

impl ResolutionClass {
    /// The lowercase snake_case tag stored in records and metrics.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            ResolutionClass::ExactFile => "exact_file",
            ResolutionClass::Package => "package",
            ResolutionClass::Guessed => "guessed",
            ResolutionClass::Unresolved => "unresolved",
        }
    }
}

/// Classify one consulted row from its provenance tag and the endpoint the
/// answer actually leans on (for a forward query that is the row's `to`, for
/// a reverse query its `from`).
///
/// An empty/missing provenance is counted [`ResolutionClass::Guessed`]: a
/// row that does not carry its own proof is not proven.
#[must_use]
pub fn classify_endpoint(provenance: &str, endpoint: &str) -> ResolutionClass {
    if provenance == "unresolved" {
        return ResolutionClass::Unresolved;
    }
    for prefix in ["pkg:", "sys:", "std:", "external:", "local:"] {
        if endpoint.starts_with(prefix) {
            return ResolutionClass::Package;
        }
    }
    if provenance == "ast_exact" {
        ResolutionClass::ExactFile
    } else {
        ResolutionClass::Guessed
    }
}

/// Classify a graph edge the way the verbs consult it: a forward-facing
/// answer leans on the edge's `to` endpoint.
#[must_use]
pub fn classify_edge(edge: &Edge) -> ResolutionClass {
    classify_endpoint(&edge.provenance, &edge.to)
}

/// The per-record resolution-class mix of the rows a verb consulted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionMix {
    pub exact_file: usize,
    pub package: usize,
    pub guessed: usize,
    pub unresolved: usize,
}

impl ResolutionMix {
    /// A mix with `n` rows in one class and zeros everywhere else.
    #[must_use]
    pub fn single(class: ResolutionClass, n: usize) -> Self {
        let mut mix = Self::default();
        match class {
            ResolutionClass::ExactFile => mix.exact_file = n,
            ResolutionClass::Package => mix.package = n,
            ResolutionClass::Guessed => mix.guessed = n,
            ResolutionClass::Unresolved => mix.unresolved = n,
        }
        mix
    }
}

/// One verb invocation's honest ledger record, one JSONL line in
/// `.vfs/graph/telemetry.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryRecord {
    /// Record schema version.
    pub version: u32,
    /// The verb that ran (e.g. `graph.impact`).
    pub verb: String,
    /// Wall duration of the whole invocation, milliseconds.
    pub duration_ms: u64,
    /// Resolution-class mix of the rows the verb consulted.
    pub resolution_class: ResolutionMix,
    /// Rows in scope the verb could not resolve (warm: sources whose imports
    /// could not be read or derived; audit: symbols in the `unknown`
    /// language-extractor bucket; queries: consulted rows with `unresolved`
    /// provenance).
    pub unresolved_count: usize,
    /// Freshness state at answer time: `fresh`, `stale`, or `unknown`
    /// (outside git, git unavailable, or never stamped by a completed warm).
    pub freshness_state: String,
    /// The answer's own shape: `dependents:N` / `no_dependents` / `json` /
    /// `edges:N` / `no_edges` / `summary` / `json_report` / `text_report` /
    /// `error`.
    pub answer_shape: String,
    /// Epoch milliseconds when the invocation was recorded, so the
    /// DF-WARPFS-182 value report can bucket records by week and window.
    /// Optional and absent on DF-WARPFS-181-era records (which are undated):
    /// the report keeps undated records rather than silently dropping data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_ms: Option<u64>,
}

/// One retraction record: warm's prune pass removed edges it had SERVED in
/// an earlier answer — a wrong link that was live until the reconcile found
/// it (DF-WARPFS-182). The value report counts these as damage signals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetractionRecord {
    /// Always [`RECORD_TYPE_RETRACTION`].
    #[serde(rename = "type")]
    pub record_type: String,
    /// The verb that did the removing (the `graph.warm` prune pass).
    pub verb: String,
    /// Epoch milliseconds when the edges were removed.
    pub ts_ms: u64,
    /// The removed edge identities, one `from -> to` string per edge.
    pub edges: Vec<String>,
}

/// One parity record: an external verifier's check of a served answer
/// (DF-WARPFS-182). Workers grep-verify impact answers and feed the result
/// back so the value report can quote a parity-verified rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParityRecord {
    /// Always [`RECORD_TYPE_PARITY`].
    #[serde(rename = "type")]
    pub record_type: String,
    /// The verb whose answer was verified.
    pub verb: String,
    /// Epoch milliseconds when the verification ran.
    pub ts_ms: u64,
    /// Who verified (a free-form identifier, e.g. `worker-grep`).
    pub verifier: String,
    /// The expected text the verifier looked for.
    pub expected: String,
    /// What the answer actually contained.
    pub actual: String,
    /// Whether the verification matched (`match` on the wire).
    #[serde(rename = "match")]
    pub matched: bool,
}

/// Every record shape the ledger carries, after tolerant parsing
/// ([`read_ledger`]). Unknown or malformed lines are skipped by the reader —
/// one bad line never takes down a report, matching [`aggregate`]'s posture.
#[derive(Debug, Clone, PartialEq)]
pub enum LedgerRecord {
    /// A per-invocation usage record ([`TelemetryRecord`]).
    Usage(TelemetryRecord),
    /// A retraction emitted by warm's prune pass.
    Retraction(RetractionRecord),
    /// An external verifier's parity check.
    Parity(ParityRecord),
}

/// Epoch milliseconds now.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Append one record to `<root>/.vfs/graph/telemetry.jsonl`.
///
/// The graph directory is NOT created here: telemetry is never the creator
/// of `.vfs/graph` (GAP-086 — a refused warm must not scatter `.vfs` state
/// into a non-project tree). When the directory is missing the append fails
/// and the caller skips, exactly like a read-only filesystem.
///
/// # Errors
/// Any filesystem or serialization error, for the caller to treat as
/// best-effort.
pub fn append_record(project_root: &Path, record: &TelemetryRecord) -> std::io::Result<()> {
    append_line(project_root, record)
}

/// Append one arbitrary serializable record as a JSONL line — the shared
/// body of [`append_record`], [`append_retraction`], and [`append_parity`].
/// Same contract: the graph directory is NOT created here; errors are for
/// the caller to treat as best-effort.
fn append_line<T: serde::Serialize>(project_root: &Path, record: &T) -> std::io::Result<()> {
    let path = telemetry_path(project_root);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)?;
    serde_json::to_writer(&mut file, record)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    file.write_all(b"\n")
}

/// Append one retraction record (DF-WARPFS-182): `edges` are the identities
/// warm's prune pass removed, timestamped now. Best-effort — see
/// [`append_record`].
///
/// # Errors
/// Any filesystem or serialization error, for the caller to treat as
/// best-effort.
pub fn append_retraction(project_root: &Path, verb: &str, edges: &[String]) -> std::io::Result<()> {
    append_line(
        project_root,
        &RetractionRecord {
            record_type: RECORD_TYPE_RETRACTION.to_string(),
            verb: verb.to_string(),
            ts_ms: now_ms(),
            edges: edges.to_vec(),
        },
    )
}

/// Append one parity record (DF-WARPFS-182): an external verifier's check of
/// a served answer, timestamped now. Best-effort — see [`append_record`].
///
/// # Errors
/// Any filesystem or serialization error, for the caller to treat as
/// best-effort.
pub fn append_parity(
    project_root: &Path,
    verb: &str,
    verifier: &str,
    expected: &str,
    actual: &str,
    matched: bool,
) -> std::io::Result<()> {
    append_line(
        project_root,
        &ParityRecord {
            record_type: RECORD_TYPE_PARITY.to_string(),
            verb: verb.to_string(),
            ts_ms: now_ms(),
            verifier: verifier.to_string(),
            expected: expected.to_string(),
            actual: actual.to_string(),
            matched,
        },
    )
}

/// Append one already-built parity record (DF-WARPFS-185): the `hilo parity
/// record` CLI verb builds the record once — so its `--json` form can echo
/// the exact appended line — and hands it here. Same contract as
/// [`append_record`]: the graph directory is NOT created here; errors are
/// for the caller to treat as best-effort.
///
/// # Errors
/// Any filesystem or serialization error, for the caller to treat as
/// best-effort.
pub fn append_parity_record(project_root: &Path, record: &ParityRecord) -> std::io::Result<()> {
    append_line(project_root, record)
}

/// Read the ledger at `path` into typed records, tolerantly.
///
/// Missing file → empty vec. Every line is parsed on its own: a malformed
/// line, an unknown `type` tag, or a usage record that fails to deserialize
/// is skipped — never a failure for the reader. Usage records are
/// type-tagged by ABSENCE (`version` + verb + duration), retraction and
/// parity records by their `type` tag, so foreign future record types the
/// report does not understand are skipped rather than miscounted.
#[must_use]
pub fn read_ledger(path: &Path) -> Vec<LedgerRecord> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some(RECORD_TYPE_RETRACTION) => {
                if let Ok(record) = serde_json::from_value::<RetractionRecord>(value) {
                    out.push(LedgerRecord::Retraction(record));
                }
            }
            Some(RECORD_TYPE_PARITY) => {
                if let Ok(record) = serde_json::from_value::<ParityRecord>(value) {
                    out.push(LedgerRecord::Parity(record));
                }
            }
            _ => {
                if let Ok(record) = serde_json::from_value::<TelemetryRecord>(value) {
                    if record.version == TELEMETRY_SCHEMA_VERSION {
                        out.push(LedgerRecord::Usage(record));
                    }
                }
            }
        }
    }
    out
}

/// The per-verb counters `/metrics` serves, aggregated over the whole ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VerbAggregate {
    /// How many invocations of this verb the ledger records.
    pub calls: usize,
    /// Sum of every recorded invocation's wall duration, milliseconds.
    pub total_duration_ms: u64,
    /// Sum of the recorded unresolved counts.
    pub unresolved_total: usize,
    /// How many answers were served while the DF-WARPFS-168 freshness guard
    /// reported the graph stale.
    pub stale_answers: usize,
    /// Summed resolution-class mix over the verb's consulted rows.
    pub resolution_class: ResolutionMix,
}

/// Aggregate the ledger at `path` into per-verb counters.
///
/// Missing file → empty map. Malformed or wrong-version lines are skipped
/// (one bad line never takes down a metrics request); every parseable
/// record with the current schema version counts.
#[must_use]
pub fn aggregate(path: &Path) -> BTreeMap<String, VerbAggregate> {
    let mut out: BTreeMap<String, VerbAggregate> = BTreeMap::new();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<TelemetryRecord>(line) else {
            continue;
        };
        if record.version != TELEMETRY_SCHEMA_VERSION {
            continue;
        }
        let stale = record.freshness_state == FRESHNESS_STALE;
        let entry = out.entry(record.verb).or_default();
        entry.calls += 1;
        entry.total_duration_ms += record.duration_ms;
        entry.unresolved_total += record.unresolved_count;
        if stale {
            entry.stale_answers += 1;
        }
        entry.resolution_class.exact_file += record.resolution_class.exact_file;
        entry.resolution_class.package += record.resolution_class.package;
        entry.resolution_class.guessed += record.resolution_class.guessed;
        entry.resolution_class.unresolved += record.resolution_class.unresolved;
    }
    out
}

/// The freshness state at answer time, as three honest values.
///
/// `stale` is exactly the DF-WARPFS-168 guard's warn condition. Outside a
/// git repository (or with git unavailable) and before the first completed
/// warm, freshness is undecidable — recorded `unknown` rather than
/// mislabelled `fresh`, because the guard's fail-open "not stale" is a
/// decision not to block, not a proof of freshness.
#[must_use]
pub fn freshness_state(project_root: &Path) -> &'static str {
    if freshness::git_head(project_root).is_none() {
        return FRESHNESS_UNKNOWN;
    }
    let state = freshness::FreshnessState::load(&project_root.join(".vfs").join("graph"));
    if state.last_warm_head.is_none() {
        return FRESHNESS_UNKNOWN;
    }
    if freshness::check_query_staleness(project_root).is_some() {
        FRESHNESS_STALE
    } else {
        FRESHNESS_FRESH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outside_repo_tempdir() -> tempfile::TempDir {
        let mut roots = vec![std::env::temp_dir()];
        roots.push(std::path::PathBuf::from("/var/tmp"));
        roots.push(std::path::PathBuf::from("/tmp"));
        for base in &roots {
            if let Ok(dir) = tempfile::tempdir_in(base) {
                if freshness::git_head(dir.path()).is_none() {
                    return dir;
                }
            }
        }
        panic!("no temp root outside a git repository");
    }

    fn edge(provenance: &str, to: &str) -> Edge {
        Edge {
            from: "src/lib.rs".to_string(),
            to: to.to_string(),
            rel: "imports".to_string(),
            provenance: provenance.to_string(),
            confidence: 1.0,
            granularity: "file".to_string(),
        }
    }

    #[test]
    fn classify_endpoint_table() {
        assert_eq!(
            classify_endpoint("ast_exact", "src/foo.rs"),
            ResolutionClass::ExactFile
        );
        assert_eq!(
            classify_endpoint("ast_exact", "pkg:hilo_graph"),
            ResolutionClass::Package
        );
        assert_eq!(
            classify_endpoint("heuristic", "src/lib.rs"),
            ResolutionClass::Guessed
        );
        assert_eq!(
            classify_endpoint("ast_inferred", "src/lib.rs"),
            ResolutionClass::Guessed
        );
        // Unresolved provenance wins over any endpoint shape.
        assert_eq!(
            classify_endpoint("unresolved", "pkg:hilo_graph"),
            ResolutionClass::Unresolved
        );
        // A row without provenance is unproven, therefore guessed.
        assert_eq!(
            classify_endpoint("", "src/foo.rs"),
            ResolutionClass::Guessed
        );
        for prefix in ["local:", "sys:", "std:", "external:"] {
            assert_eq!(
                classify_endpoint("ast_exact", &format!("{prefix}thing")),
                ResolutionClass::Package,
                "{prefix} endpoints are package-class"
            );
        }
    }

    #[test]
    fn classify_edge_uses_the_to_endpoint() {
        assert_eq!(
            classify_edge(&edge("ast_exact", "src/foo.rs")),
            ResolutionClass::ExactFile
        );
        assert_eq!(
            classify_edge(&edge("heuristic", "pkg:probea.util")),
            ResolutionClass::Package
        );
    }

    #[test]
    fn class_tags_are_snake_case_and_distinct() {
        let tags: Vec<&str> = [
            ResolutionClass::ExactFile,
            ResolutionClass::Package,
            ResolutionClass::Guessed,
            ResolutionClass::Unresolved,
        ]
        .iter()
        .map(|c| c.as_str())
        .collect();
        assert_eq!(
            tags,
            ["exact_file", "package", "guessed", "unresolved"],
            "these are the board's honesty labels"
        );
    }

    #[test]
    fn mix_single_counts_one_class() {
        let mix = ResolutionMix::single(ResolutionClass::Guessed, 3);
        assert_eq!(
            mix,
            ResolutionMix {
                exact_file: 0,
                package: 0,
                guessed: 3,
                unresolved: 0,
            }
        );
    }

    #[test]
    fn append_then_aggregate_roundtrips() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let record = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.impact".to_string(),
            duration_ms: 42,
            resolution_class: ResolutionMix::single(ResolutionClass::ExactFile, 2),
            unresolved_count: 1,
            freshness_state: FRESHNESS_FRESH.to_string(),
            answer_shape: "dependents:2".to_string(),
            ts_ms: None,
        };
        append_record(dir.path(), &record).unwrap();
        append_record(dir.path(), &record).unwrap();

        let agg = aggregate(&telemetry_path(dir.path()));
        let impact = agg.get("graph.impact").expect("impact aggregated");
        assert_eq!(impact.calls, 2);
        assert_eq!(impact.total_duration_ms, 84);
        assert_eq!(impact.unresolved_total, 2);
        assert_eq!(impact.stale_answers, 0);
        assert_eq!(impact.resolution_class.exact_file, 4);
    }

    #[test]
    fn aggregate_skips_malformed_and_foreign_version_lines() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let path = telemetry_path(dir.path());
        let good = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.related".to_string(),
            duration_ms: 7,
            resolution_class: ResolutionMix::single(ResolutionClass::Guessed, 1),
            unresolved_count: 0,
            freshness_state: FRESHNESS_STALE.to_string(),
            answer_shape: "edges:1".to_string(),
            ts_ms: None,
        };
        std::fs::write(
            &path,
            format!(
                "{}\nnot json at all\n{}\n",
                serde_json::to_string(&good).unwrap(),
                // A future/foreign schema version must not inflate counters.
                r#"{"version":999,"verb":"graph.related","duration_ms":9999,"resolution_class":{"exact_file":0,"package":0,"guessed":0,"unresolved":0},"unresolved_count":0,"freshness_state":"stale","answer_shape":"edges:1"}"#
            ),
        )
        .unwrap();

        let agg = aggregate(&path);
        let related = agg.get("graph.related").expect("related aggregated");
        assert_eq!(
            related.calls, 1,
            "malformed + foreign-version lines skipped"
        );
        assert_eq!(related.stale_answers, 1);
        assert_eq!(related.total_duration_ms, 7);
    }

    #[test]
    fn aggregate_empty_when_file_missing() {
        let dir = outside_repo_tempdir();
        assert!(aggregate(&telemetry_path(dir.path())).is_empty());
    }

    #[test]
    fn append_does_not_create_the_graph_dir() {
        let dir = outside_repo_tempdir();
        let record = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.warm".to_string(),
            duration_ms: 1,
            resolution_class: ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: FRESHNESS_UNKNOWN.to_string(),
            answer_shape: "summary".to_string(),
            ts_ms: None,
        };
        // `.vfs/graph/` does not exist: the append must fail (the caller
        // skips), never scatter `.vfs` state into a non-project tree.
        assert!(append_record(dir.path(), &record).is_err());
        assert!(!dir.path().join(".vfs").exists());
    }

    #[test]
    fn append_fails_when_the_ledger_is_read_only() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let path = telemetry_path(dir.path());
        std::fs::write(&path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o444);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        let record = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.related".to_string(),
            duration_ms: 1,
            resolution_class: ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: FRESHNESS_UNKNOWN.to_string(),
            answer_shape: "edges:0".to_string(),
            ts_ms: None,
        };
        let result = append_record(dir.path(), &record);
        // Restore before the tempdir cleanup so removal cannot wedge.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        assert!(result.is_err(), "read-only ledger must refuse the append");
        // The refused append wrote nothing: the file is still empty.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn freshness_state_unknown_outside_git() {
        let dir = outside_repo_tempdir();
        assert_eq!(freshness_state(dir.path()), FRESHNESS_UNKNOWN);
    }

    // ───────────────── DF-WARPFS-182: ledger record types + reader ─────────

    #[test]
    fn retraction_and_parity_append_then_read_back() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        append_retraction(
            dir.path(),
            "graph.warm",
            &["src/a.rs -> src/b.rs".to_string()],
        )
        .unwrap();
        append_parity(
            dir.path(),
            "graph.impact",
            "worker-grep",
            "dependents:2",
            "dependents:3",
            false,
        )
        .unwrap();

        let records = read_ledger(&telemetry_path(dir.path()));
        assert_eq!(records.len(), 2);
        match &records[0] {
            LedgerRecord::Retraction(r) => {
                assert_eq!(r.record_type, RECORD_TYPE_RETRACTION);
                assert_eq!(r.verb, "graph.warm");
                assert_eq!(r.edges, vec!["src/a.rs -> src/b.rs"]);
                assert!(r.ts_ms > 0, "retraction must be timestamped");
            }
            other => panic!("expected a retraction record, got {other:?}"),
        }
        match &records[1] {
            LedgerRecord::Parity(p) => {
                assert_eq!(p.record_type, RECORD_TYPE_PARITY);
                assert_eq!(p.verb, "graph.impact");
                assert_eq!(p.verifier, "worker-grep");
                assert!(!p.matched);
            }
            other => panic!("expected a parity record, got {other:?}"),
        }
    }

    // ───────────── DF-WARPFS-185: caller-built parity append helper ─────────

    #[test]
    fn append_parity_record_roundtrips_and_echoes_the_exact_line() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let record = ParityRecord {
            record_type: RECORD_TYPE_PARITY.to_string(),
            verb: "graph.impact".to_string(),
            ts_ms: now_ms(),
            verifier: "grep".to_string(),
            expected: "181".to_string(),
            actual: "181".to_string(),
            matched: true,
        };
        append_parity_record(dir.path(), &record).unwrap();

        // The appended line is byte-for-byte the serialized record, so the
        // CLI's --json echo describes exactly what landed in the ledger.
        let raw = std::fs::read_to_string(telemetry_path(dir.path())).unwrap();
        assert_eq!(raw.trim(), serde_json::to_string(&record).unwrap());

        let records = read_ledger(&telemetry_path(dir.path()));
        assert_eq!(records.len(), 1);
        match &records[0] {
            LedgerRecord::Parity(p) => {
                assert_eq!(p.record_type, RECORD_TYPE_PARITY);
                assert_eq!(p.verb, "graph.impact");
                assert_eq!(p.verifier, "grep");
                assert_eq!(p.expected, "181");
                assert_eq!(p.actual, "181");
                assert!(p.matched);
            }
            other => panic!("expected a parity record, got {other:?}"),
        }
    }

    #[test]
    fn read_ledger_is_tolerant_to_malformed_and_foreign_records() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let usage = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.related".to_string(),
            duration_ms: 7,
            resolution_class: ResolutionMix::single(ResolutionClass::Guessed, 1),
            unresolved_count: 0,
            freshness_state: FRESHNESS_STALE.to_string(),
            answer_shape: "edges:1".to_string(),
            ts_ms: Some(1_700_000_000_000),
        };
        std::fs::write(
            telemetry_path(dir.path()),
            format!(
                "{}\nnot json at all\n{}\n{}\n{}\n",
                serde_json::to_string(&usage).unwrap(),
                r#"{"type":"retraction","verb":"graph.warm","ts_ms":1,"edges":["a -> b"]}"#,
                // A foreign record type must be skipped, not miscounted.
                r#"{"type":"vaporware","verb":"graph.warm","ts_ms":2}"#,
                // A usage record of a foreign schema version must be skipped.
                r#"{"version":999,"verb":"graph.related","duration_ms":1,"resolution_class":{"exact_file":0,"package":0,"guessed":0,"unresolved":0},"unresolved_count":0,"freshness_state":"fresh","answer_shape":"edges:1"}"#
            ),
        )
        .unwrap();

        let records = read_ledger(&telemetry_path(dir.path()));
        assert_eq!(records.len(), 2, "malformed + foreign types skipped");
        assert!(matches!(records[0], LedgerRecord::Usage(_)));
        assert!(matches!(records[1], LedgerRecord::Retraction(_)));
    }

    #[test]
    fn usage_record_with_ts_roundtrips_and_old_shape_is_undated() {
        let dir = outside_repo_tempdir();
        let graph = dir.path().join(".vfs").join("graph");
        std::fs::create_dir_all(&graph).unwrap();
        let stamped = TelemetryRecord {
            version: TELEMETRY_SCHEMA_VERSION,
            verb: "graph.impact".to_string(),
            duration_ms: 5,
            resolution_class: ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: FRESHNESS_FRESH.to_string(),
            answer_shape: "dependents:1".to_string(),
            ts_ms: Some(1_700_000_000_000),
        };
        append_record(dir.path(), &stamped).unwrap();
        let records = read_ledger(&telemetry_path(dir.path()));
        let LedgerRecord::Usage(record) = &records[0] else {
            panic!("expected usage record");
        };
        assert_eq!(record.ts_ms, Some(1_700_000_000_000));

        // An 181-era record without ts_ms parses as undated (None) — the
        // additive field must never strand old ledgers.
        let path = telemetry_path(dir.path());
        std::fs::write(
            &path,
            r#"{"version":1,"verb":"graph.impact","duration_ms":5,"resolution_class":{"exact_file":0,"package":0,"guessed":0,"unresolved":0},"unresolved_count":0,"freshness_state":"fresh","answer_shape":"dependents:1"}"#,
        )
        .unwrap();
        let records = read_ledger(&path);
        let LedgerRecord::Usage(record) = &records[0] else {
            panic!("expected usage record");
        };
        assert_eq!(record.ts_ms, None, "old-shape record reads as undated");
    }
}
