//! Tool definitions and dispatch for the Hilo MCP server.
//!
//! Twenty tools are exposed:
//! - `vfs_get_metadata`     — read Hilo xattrs for a file
//! - `vfs_set_metadata`     — write Hilo xattr for a file
//! - `vfs_graph_related`    — find related files via the dependency graph
//! - `vfs_graph_stats`      — summary statistics about the graph
//! - `vfs_graph_untested`   — list files with imports but no test coverage
//! - `vfs_graph_module`     — per-module file listing and coverage statistics
//! - `vfs_graph_impact`     — transitive impact analysis for a file
//! - `vfs_graph_understand` — harmonic multi-resolution context (signal engine)
//! - `vfs_graph_search`     — semantic code search (TF-IDF + BM25, deterministic)
//! - `vfs_graph_audit`      — symbol-level connection + test audit (COV-5)
//! - `vfs_rule_list`        — list all rules defined in the manifest
//! - `vfs_rule_check`       — execute a named rule query against the graph
//! - `vfs_list_directory`   — list entries in a virtual directory
//! - `vfs_resolve_path`     — resolve a virtual path to real storage
//! - `vfs_backend_status`   — get backend information for a file
//! - `vfs_sync_backend`     — sync the backend for a file
//! - `vfs_workspace_ephemeral` — list ephemeral (rebuildable) files
//! - `vfs_workspace_wipe`   — plan or apply a wipe of ephemeral files
//! - `value_report`         — the DF-WARPFS-182 value-vs-damage verdict over the telemetry ledger
//! - `parity_record`        — append an external verifier's parity check to the telemetry ledger
//!
//! Every tool argument that reaches the filesystem is confined to the
//! workspace root (DF-WARPFS-139): absolute host paths, `..` escapes and
//! symlinks pointing outside the tree are rejected by
//! [`crate::confinement`] before any read, list or xattr write happens.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{McpError, McpResult};
use hilo_backends::{EphemeralClass, EphemeralMatcher, IgnoreMatcher};

// ---------------------------------------------------------------------------
// Tool descriptor
// ---------------------------------------------------------------------------

/// Tool definition returned by `tools/list`.
#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: serde_json::Value,
}

/// Return all registered tool definitions.
pub fn list_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "vfs_get_metadata".into(),
            description: "Read Hilo extended attributes for a file.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file"
                    },
                    "keys": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "Optional xattr short-name filter (e.g. ['feature', 'risk'])"
                    }
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_set_metadata".into(),
            description: "Set a Hilo extended attribute on a file.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file"
                    },
                    "key": {
                        "type": "string",
                        "description": "Attribute name (e.g., 'feature', 'risk', 'purpose')"
                    },
                    "value": {
                        "type": "string",
                        "description": "Attribute value to set"
                    }
                },
                "required": ["path", "key", "value"]
            }),
        },
        Tool {
            name: "vfs_graph_related".into(),
            description: "Find files related to the given file via the dependency graph. Supports forward (outgoing) and reverse (incoming) queries.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path to find related files for"
                    },
                    "relation": {
                        "type": "string",
                        "description": "Filter by relation type (e.g. 'imports', 'tested_by', 'tests')"
                    },
                    "direction": {
                        "type": "string",
                        "description": "Query direction: 'forward' (outgoing, default) or 'reverse' (incoming)"
                    }
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_graph_stats".into(),
            description: "Get summary statistics about the dependency graph.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
        },
        Tool {
            name: "vfs_graph_untested".into(),
            description: "List files that have import edges but no test coverage (no tested_by edges).".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
        },
        Tool {
            name: "vfs_graph_module".into(),
            description: "Get per-module file listing and test coverage statistics from the dependency graph.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "module_name": {
                        "type": "string",
                        "description": "Directory prefix to query (e.g., 'src/auth/')"
                    }
                },
                "required": ["module_name"]
            }),
        },
        Tool {
            name: "vfs_graph_impact".into(),
            description: "Find all files that depend on the given file, directly or transitively.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path to compute impact for"},
                    "max_depth": {"type": "integer", "description": "Maximum traversal depth (default: 5)"}
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_graph_understand".into(),
            description: concat!(
                "Get harmonic multi-resolution context for a task — MAP (file→symbols), ",
                "SIGNATURES (one-line per symbol), DETAIL (whitespace-minified source). ",
                "Position-ordered, budget-controlled, deterministic. Definitions that name the ",
                "task are always listed; `local:` import specifiers are resolved to the file ",
                "they name.\n\n",
                "ANCHORING IS LITERAL: task words are matched against file paths and symbol ",
                "names, so the task text IS the query. Name the subsystem plus what it does, ",
                "in 3-6 concrete words.\n\n",
                "Good task descriptions (every word names something in the tree):\n",
                "- \"trigger debounce middleware\" → the debounce engine and its trigger config\n",
                "- \"parse edges duckdb\" → the graph parser and the DuckDB store\n",
                "- \"workspace mount preflight\" → the mount preflight path\n\n",
                "Too vague:\n",
                "- \"workspace\", \"config\", \"auth\" → a single generic word matches weakly, so ",
                "the map comes back thin and unfocused\n\n",
                "If the MAP looks thin, or the output says nothing anchored: do NOT retry the ",
                "same words. Add the subsystem and the action (\"fuse workspace mount ",
                "preflight\", \"debounce should_fire per file\") and call again. The no-anchor ",
                "output names the subsystems this repository actually has; vfs_graph_search ",
                "is the keyword-sweep fallback."
            )
            .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Natural-language task description — 3-6 words naming the subsystem and what it does (e.g. 'trigger debounce middleware'), not a single generic word (e.g. 'workspace')"},
                    "budget": {"type": "integer", "description": "Token budget (default: 6000)"},
                    "resolution": {"type": "string", "description": "Output mode: 'harmonic' (3-tier, default) or 'flat' (single-tier)"}
                },
                "required": ["task"]
            }),
        },
        Tool {
            name: "vfs_graph_search".into(),
            description: "Semantic code search using TF-IDF + BM25 + Reciprocal Rank Fusion. Finds files by meaning, not just literal text matches. Deterministic, no external API calls.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query (e.g. 'authentication middleware', 'rate limiter')"},
                    "limit": {"type": "integer", "description": "Max results to return (default: 20)"}
                },
                "required": ["query"]
            }),
        },
        Tool {
            name: "vfs_graph_audit".into(),
            description: "COV-5 symbol-level connection + test audit. Per public function, answers whether it is reachable from a declared entrypoint and whether it carries a test link, and returns the NAMED list partitioned into three buckets — unreachable (no caller path from an entrypoint), unlinked (reachable, no test link), ok (reachable AND linked) — each with a count and the rule that produced it. Languages without a public-function extractor are named under `unknown` rather than counted as ok. Pure source analysis: needs no warmed graph.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional project root to audit (defaults to the server's working directory)"}
                }
            }),
        },
        Tool {
            name: "vfs_rule_list".into(),
            description: "List all rules defined in the Hilo manifest (stale-files, untested-critical, transitive-impact, etc.).".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
        },
        Tool {
            name: "vfs_rule_check".into(),
            description: "Execute a named rule query against the dependency graph and return matching files.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the rule to execute (e.g., 'stale-files')"
                    }
                },
                "required": ["name"]
            }),
        },
        Tool {
            name: "vfs_list_directory".into(),
            description: "List entries in a virtual directory: backends mount table entries first, then the real local filesystem when the virtual listing is empty. Empty result means an empty directory; nonexistent paths and file paths return an error.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Virtual directory path to list"}
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_resolve_path".into(),
            description: "Resolve a virtual path to its real storage location.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Virtual path to resolve"}
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_backend_status".into(),
            description: "Get backend information for a file — which backend owns it, cache status, remote URL, and last sync state.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path to query backend status for"}
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_sync_backend".into(),
            description: "Sync the backend for a file — returns count of synced files and any errors. Ignored/ephemeral paths are local-only and report skipped_ignored instead of transferring.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path to sync the backend for"}
                },
                "required": ["path"]
            }),
        },
        Tool {
            name: "vfs_workspace_ephemeral".into(),
            description: "List ephemeral (rebuildable/redownloadable) files in the workspace — path, size, and the deciding rule. Defaults to the workspace root; an optional path limits the listing to that subtree.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional path limiting the listing to a subtree"}
                }
            }),
        },
        Tool {
            name: "vfs_workspace_wipe".into(),
            description: "Plan or apply a wipe of ephemeral files. dry_run defaults to true (planned only); pass dry_run=false to delete. The response echoes the resolved mode as dry_run. Files with user.vfs.ephemeral=false are never removed. removed_count is the total number of matched entries; removed[] carries at most the first 200 entries and removed_truncated is true when it was cut off.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional path limiting the wipe to a subtree"},
                    "dry_run": {"type": "boolean", "description": "When true (default) only plan; when false, delete"}
                }
            }),
        },
        // DF-WARPFS-187: the telemetry value/parity surface. Both tools read
        // and write the SAME `.vfs/graph/telemetry.jsonl` ledger the CLI
        // verbs and the serve --http /metrics endpoint use, so MCP usage,
        // CLI usage and grep-verified parity all show up in one value
        // report (mcp.* verbs alongside graph.* verbs).
        Tool {
            name: "value_report".into(),
            description: concat!(
                "Aggregate the telemetry ledger into the value-vs-damage verdict, per verb and week. ",
                "Reads .vfs/graph/telemetry.jsonl (usage, retraction and parity records; mcp.* and ",
                "graph.* verbs in one table) and returns rows with calls, median duration, stale ",
                "share, guessed-or-unresolved share, parity rate and retractions, plus the window ",
                "verdict (value-positive / neutral / damage-suspect / no-data) with the thresholds ",
                "printed alongside — the same aggregation and verdict rule `hilo value report` prints."
            )
            .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "window": {"type": "string", "description": "Look-back window: '<days>d' (e.g. 7d, default), 14d, 30d"}
                }
            }),
        },
        Tool {
            name: "parity_record".into(),
            description: concat!(
                "Record an external verifier's check of a served answer into the telemetry ledger ",
                "(a DF-WARPFS-182 parity record). Arguments: subject (the verb whose answer was ",
                "verified, e.g. graph.impact or mcp.vfs_graph_impact), expected (the text the ",
                "verifier looked for), actual (what the answer contained), verifier (free-form ",
                "identifier, e.g. 'worker-grep'). The record matches when actual (trimmed) equals ",
                "expected (trimmed); value_report then reports the parity-verified rate and the ",
                "verdict can reach value-positive at >= 80%."
            )
            .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "subject": {"type": "string", "description": "The verb whose answer was verified (e.g. 'graph.impact')"},
                    "expected": {"type": "string", "description": "The text the verifier looked for"},
                    "actual": {"type": "string", "description": "What the answer actually contained"},
                    "verifier": {"type": "string", "description": "Free-form verifier identifier (e.g. 'worker-grep')"}
                },
                "required": ["subject", "expected", "actual", "verifier"]
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Call a tool by name with the given JSON arguments.
///
/// Returns a JSON value on success or an [`McpError`] for unknown tools /
/// invalid arguments.
pub fn call_tool(name: &str, arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    match name {
        "vfs_get_metadata" => get_metadata(arguments),
        "vfs_set_metadata" => set_metadata(arguments),
        "vfs_graph_related" => graph_related(arguments),
        "vfs_graph_stats" => graph_stats(arguments),
        "vfs_graph_untested" => graph_untested(arguments),
        "vfs_graph_module" => graph_module(arguments),
        "vfs_graph_impact" => graph_impact(arguments),
        "vfs_graph_understand" => graph_understand(arguments),
        "vfs_graph_search" => graph_search(arguments),
        "vfs_graph_audit" => graph_audit(arguments),
        "vfs_rule_list" => rule_list(arguments),
        "vfs_rule_check" => rule_check(arguments),
        "vfs_list_directory" => list_directory(arguments),
        "vfs_resolve_path" => resolve_path_mcp(arguments),
        "vfs_backend_status" => backend_status(arguments),
        "vfs_sync_backend" => sync_backend(arguments),
        "vfs_workspace_ephemeral" => workspace_ephemeral(arguments),
        "vfs_workspace_wipe" => workspace_wipe(arguments),
        "value_report" => value_report(arguments),
        "parity_record" => parity_record(arguments),
        other => Err(McpError::Protocol(format!("Unknown tool: {other}"))),
    }
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

/// Default path to the DuckDB graph database (relative to CWD).
const GRAPH_DB_PATH: &str = ".vfs/graph/graph.db";

/// Whether any on-disk graph data exists for the current workspace.
///
/// True when the DuckDB cache exists OR a sibling `edges.jsonl` does. The
/// graph tools use this to decide between "genuinely no graph yet" (all-zero
/// / empty answers) and "cache absent but data available" — in the latter
/// case [`hilo_graph::GraphDB::open`] reconciles `edges.jsonl` into a fresh
/// cache, so answering zeros would silently report an empty graph
/// (GAP-096).
fn graph_data_present() -> bool {
    const EDGES_JSONL_PATH: &str = ".vfs/graph/edges.jsonl";
    Path::new(GRAPH_DB_PATH).exists() || Path::new(EDGES_JSONL_PATH).exists()
}

/// Resolution root for `pkg:`-node coverage lookups (GAP-066).
///
/// Graph edge paths and [`GRAPH_DB_PATH`] are both relative to the process
/// working directory (the repo root when the MCP server is launched there),
/// so coverage queries must join the file paths onto that same directory
/// before resolving them to package nodes.
fn graph_root() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Default path to the manifest file (relative to CWD).
const MANIFEST_PATH: &str = "manifest.yaml";

/// Fallback manifest path used when the primary path doesn't exist.
const MANIFEST_FALLBACK_PATH: &str = ".vfs/manifest.yaml";

/// `vfs_get_metadata` — read file stats + Hilo xattrs.
///
/// Returns `{path, size, mtime, backend, hash, xattrs: {…}}` per spec §21.1.
/// Optional `keys` array filters xattrs to only the requested short names
/// (e.g. `["feature", "risk"]`).
///
/// `size` and `mtime` come from `std::fs::metadata`.  `backend` is read from
/// the `user.vfs.backend` xattr (default `"local"`).  `hash` is read from
/// `user.vfs.hash` (default `null`).
fn get_metadata(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    use std::time::UNIX_EPOCH;

    let path_str = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;

    // DF-WARPFS-139: the read surface is agent-facing — canonicalize and
    // confine before touching the filesystem (symlink-resolved prefix check).
    let path = crate::confinement::ensure_inside_workspace(path_str)?;

    // ── file stats from the OS ──────────────────────────────────────────
    let meta = std::fs::metadata(&path)
        .map_err(|e| McpError::Protocol(format!("cannot stat '{path_str}': {e}")))?;
    let size = meta.len();
    let mtime: Option<String> = meta.modified().ok().and_then(|st| {
        let secs = st.duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(format_iso8601(secs))
    });

    // ── optional keys filter ────────────────────────────────────────────
    let keys_filter: Option<Vec<String>> =
        arguments.get("keys").and_then(|v| v.as_array()).map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        });

    // ── collect xattrs ──────────────────────────────────────────────────
    let full_names = hilo_metadata::list_vfs_xattrs(&path)?;

    let mut xattrs = serde_json::Map::new();
    let mut backend: String = "local".into();
    let mut hash: Option<String> = None;

    for full_name in full_names {
        let short_name = full_name.strip_prefix("user.vfs.").unwrap_or(&full_name);

        // Honour the optional keys filter (match on short name).
        if let Some(ref keys) = keys_filter {
            if !keys.iter().any(|k| k == short_name) {
                continue;
            }
        }

        match hilo_metadata::get_vfs_xattr(&path, short_name)? {
            Some(val) => {
                // Capture backend / hash for the top-level fields.
                if short_name == "backend" {
                    backend = val.clone();
                }
                if short_name == "hash" {
                    hash = Some(val.clone());
                }
                xattrs.insert(full_name, serde_json::Value::String(val));
            }
            None => {
                xattrs.insert(full_name, serde_json::Value::Null);
            }
        }
    }

    Ok(serde_json::json!({
        "path": path_str,
        "size": size,
        "mtime": mtime,
        "backend": backend,
        "hash": hash,
        "xattrs": xattrs,
    }))
}

/// Format a Unix timestamp (seconds since epoch) as ISO 8601.
///
/// Uses Hinnant's civil-from-days algorithm so no external date library is
/// required.  Output: `"2026-06-28T14:30:00Z"`.
fn format_iso8601(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let (year, month, day) = days_to_ymd(days);
    let remaining = secs % 86400;
    let hours = remaining / 3600;
    let minutes = (remaining % 3600) / 60;
    let secs_rem = remaining % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hours, minutes, secs_rem
    )
}

/// Convert days since Unix epoch to (year, month, day).
///
/// Algorithm: civil_from_days (Howard Hinnant).  Works for the full
/// `chrono` date range — no 2038 problem.
fn days_to_ymd(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// `vfs_set_metadata` — set a Hilo xattr on a file.
///
/// Returns the previous value if the attribute was already set (useful
/// for agents that want to restore state), or `null` if this is a new
/// attribute.
fn set_metadata(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path_str = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;
    let key = arguments["key"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'key' argument".into()))?;
    let value = arguments["value"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'value' argument".into()))?;

    // DF-WARPFS-139: xattr writes are agent-facing too — confine before the
    // read-back and the set.
    let path = crate::confinement::ensure_inside_workspace(path_str)?;
    let path = path.as_path();

    // Reject empty keys.
    if key.is_empty() {
        return Err(McpError::Protocol("'key' must not be empty".into()));
    }

    // Read the previous value before overwriting.
    let previous = hilo_metadata::get_vfs_xattr(path, key)?;

    // Set the new value.
    hilo_metadata::set_vfs_xattr(path, key, value)?;

    Ok(serde_json::json!({
        "success": true,
        "path": path_str,
        "key": format!("user.vfs.{}", key.trim_start_matches("user.vfs.")),
        "value": value,
        "previous_value": previous,
    }))
}

/// `vfs_graph_related` — find related files for a given path.
///
/// Supports both forward (outgoing) and reverse (incoming) queries, with
/// optional relation-type filtering (e.g. "imported_by", "tested_by").
///
/// JIT: on first access the file is parsed on-the-fly and cached — no
/// `hilo graph warm` pre-requisite needed.
///
/// GAP-062: a path that is neither cached nor on disk fails loudly with the
/// same error contract CLI `graph related` / `vfs_graph_impact` use — a silent
/// empty list is indistinguishable from a real node with no edges.
fn graph_related(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let target = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;

    let relation = arguments["relation"].as_str();
    let direction = arguments["direction"].as_str().unwrap_or("forward");

    // Ensure the .vfs/graph directory exists (create on first use).
    let db_parent = Path::new(GRAPH_DB_PATH).parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(db_parent).ok();

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    let dir = hilo_graph::Direction::parse(direction);

    // Try exact path first, then common prefixes. A candidate that IS in the
    // graph is authoritative: its edge list is the answer, even when that list
    // is empty (a real node with no matching edges is a valid empty result).
    let candidates = [
        target.to_string(),
        target.trim_start_matches("/home/").to_string(),
        target.trim_start_matches("./").to_string(),
        target.trim_start_matches('/').to_string(),
    ];

    let mut resolved = false;
    let mut edges = Vec::new();
    for candidate in &candidates {
        if db.file_in_graph(candidate)? {
            resolved = true;
            edges = db.related(candidate, relation, dir)?;
            if !edges.is_empty() {
                break;
            }
        }
    }

    // No candidate is cached: fall through to the shared JIT contract
    // (`GraphDB::related_or_parse`, the same call CLI `graph related` and
    // `vfs_graph_impact` make). It parses an on-disk file on the fly and, for a
    // path that is neither cached nor on disk, returns the loud
    // "is not in the graph" GraphError instead of an empty list.
    if !resolved {
        edges = db.related_or_parse(target, relation, dir)?;
    }

    let result: Vec<serde_json::Value> = edges
        .iter()
        .map(|e| {
            // GAP-083: name the granularity of this row's `to` endpoint. A row
            // matched through a `pkg:<crate>` node (GAP-034) is crate-level;
            // a row whose `to` is a file is file-level. Without it an MCP
            // client cannot tell "0 files import this" from "N files import
            // this file's crate" — the CLI prints the same distinction.
            serde_json::json!({
                "from": e.from,
                "to": e.to,
                "relation": e.rel,
                "scope": if e.to.starts_with("pkg:") || e.to.starts_with("sys:") {
                    "crate"
                } else {
                    "file"
                },
                "provenance": e.provenance,
                "confidence": e.confidence,
            })
        })
        .collect();
    Ok(serde_json::Value::Array(result))
}

/// `vfs_graph_stats` — aggregate statistics about the dependency graph.
///
/// When no graph data exists yet (neither the DuckDB cache nor a sibling
/// `edges.jsonl` — common in a fresh project) we return an all-zeros stats
/// object instead of an error. When the cache is absent but `edges.jsonl`
/// exists, `GraphDB::open` reconciles it first, so the answer reflects the
/// real edge set (GAP-096: this used to answer zeros and silently disagree
/// with the CLI on the same corpus).
///
/// DF-WARPFS-72: `total_files` is the DISTINCT EDGE SOURCES census (files with
/// outgoing edges), not the project's file count. `discovered_files` carries
/// warm's on-disk discovery census from `.vfs/graph/coverage.json` and is
/// `null` when the project has not been warmed — a consumer that needs the
/// project file count must read that field and treat `null` as unknown rather
/// than falling back to `total_files`.
fn graph_stats(_arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    if !graph_data_present() {
        return Ok(serde_json::json!({
            "total_edges": 0,
            "total_files": 0,
            "discovered_files": null,
            "most_connected": null,
            "orphans": [],
            "edge_types": {}
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    let stats = db.stats()?;
    Ok(serde_json::to_value(stats)?)
}

/// `vfs_graph_untested` — list files that import others but have no tests.
///
/// Queries the DuckDB graph for source files that have `imports` edges
/// (they import other files) but no `tested_by` edge pointing at them
/// (no test file claims to cover them).
///
/// When no graph database exists, returns an empty list.
fn graph_untested(_arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    if !graph_data_present() {
        return Ok(serde_json::json!({
            "files": [],
            "total": 0
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    // GAP-066: resolve covered files through their `pkg:` nodes, relative to
    // the same root the graph paths are stored against.
    let files = db.untested_files_at(&graph_root())?;
    Ok(serde_json::json!({
        "files": files,
        "total": files.len()
    }))
}

/// `vfs_graph_module` — per-module file listing and coverage statistics.
///
/// Queries the DuckDB graph for all distinct files whose path starts with
/// `module_name` (directory prefix).  Returns the file list, total edge
/// count touching the module, and test coverage percentage.
///
/// When no graph database exists, returns an empty result.
fn graph_module(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let module_name = arguments["module_name"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'module_name' argument".into()))?;

    if module_name.is_empty() {
        return Err(McpError::Protocol("'module_name' must not be empty".into()));
    }

    if !graph_data_present() {
        return Ok(serde_json::json!({
            "module": module_name,
            "files": [],
            "edges_count": 0,
            "test_coverage_pct": 0.0,
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    let stats = db.module_files_at(&graph_root(), module_name)?;
    Ok(serde_json::to_value(stats)?)
}

/// `vfs_graph_impact` — transitive impact analysis for a file.
///
/// REV-WARPFS-7: answers with the SAME review set the CLI computes
/// (`review_or_parse`, GAP-117) — the queried file itself first (scope
/// `self`), then its transitive dependents (the reverse blast radius,
/// scopes `file`/`crate`), then the bounded forward/reverse neighbourhood
/// (scopes `dependency`/`link`) that carries the change's helpers, tests,
/// fixtures and build targets. The previous reverse-only `impact_or_parse`
/// answer was the CLI's dependents half only: a file whose importers reach
/// it through `pkg:` nodes (the Rust/Java shape) returned
/// `{"dependents":[],"total":0}` from MCP while the same binary's CLI
/// printed the full review set.
///
/// JIT: on first access the start file is parsed on-the-fly and cached —
/// no `hilo graph warm` pre-requisite needed.
///
/// Response shape (additive — pre-existing `dependents` consumers are
/// unaffected):
/// - `dependents`: the reverse-only dependent rows, unchanged from the
///   historical contract;
/// - `review_set`: the full CLI answer as `ImpactFile` rows, each carrying
///   a `scope` field (`self`/`file`/`crate`/`dependency`/`link`);
/// - `total`: the number of unique paths across both arrays. The compatibility
///   arrays may overlap, so their lengths must not be added directly.
fn graph_impact(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path_str = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;

    let max_depth: u32 = arguments["max_depth"]
        .as_u64()
        .unwrap_or(5)
        .try_into()
        .unwrap_or(5);

    // Ensure the .vfs/graph directory exists (create on first use).
    let db_parent = Path::new(GRAPH_DB_PATH).parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(db_parent).ok();

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;

    // REV-WARPFS-7: `review_or_parse` is the exact non-external code path
    // `hilo graph impact` runs (impact BFS + GAP-117 expansion), so MCP and
    // CLI agree row-for-row on the same graph. `dependents` re-runs the
    // BFS to keep the historical array byte-compatible for existing
    // consumers; the JIT parse from the first call is cached, so the
    // second traversal is cache-only.
    let review_set = db.review_or_parse(path_str, max_depth)?;
    let dependents = db.impact_or_parse(path_str, max_depth)?;
    let total = dependents
        .iter()
        .map(|row| row.path.as_str())
        .chain(review_set.iter().map(|row| row.path.as_str()))
        .collect::<std::collections::HashSet<_>>()
        .len();

    Ok(serde_json::json!({
        "dependents": dependents,
        "review_set": review_set,
        "total": total,
        "max_depth_reached": false
    }))
}

/// `vfs_graph_understand` — harmonic multi-resolution context for a task.
///
/// Produces budgeted, tiered output (MAP → SIGNATURES → DETAIL) from the
/// dependency graph. The agent gets the shape of the code first, exact lines
/// last — position-ordered to beat "lost in the middle" attention loss.
///
/// If the graph database doesn't exist, returns an empty result with a
/// helpful message.
fn graph_understand(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let task = arguments["task"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'task' argument".into()))?;

    let token_budget = arguments["budget"].as_u64().unwrap_or(6000) as usize;
    let resolution_str = arguments["resolution"].as_str().unwrap_or("harmonic");
    let resolution = match resolution_str.to_lowercase().as_str() {
        "flat" => hilo_graph::Resolution::Flat,
        _ => hilo_graph::Resolution::Harmonic,
    };

    // Ensure the .vfs/graph directory exists (create on first use).
    let db_parent = Path::new(GRAPH_DB_PATH).parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(db_parent).ok();

    if !graph_data_present() {
        return Ok(serde_json::json!({
            "text": format!("No graph database found at {GRAPH_DB_PATH}. Run `hilo graph warm` first."),
            "files": [],
            "tokens_estimate": 0,
            "anchors": []
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    // REV-WARPFS-6: the manifest's `graph.map_exclude_paths` drives the MAP
    // fixture demotion (defaults: tests/fixtures, examples, vendor). The
    // manifest only overrides the default — absent or unreadable, the same
    // default list still applies.
    let map_exclude_paths = match load_manifest() {
        Ok(manifest) => manifest.graph.map_exclude_paths,
        Err(_) => hilo_graph::signal::MAP_EXCLUDE_PATHS_DEFAULT
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let opts = hilo_graph::SignalOpts {
        token_budget,
        resolution,
        map_exclude_paths,
        // DF-WARPFS-118: warm's parse-cache keys are the discovery census —
        // every file warm parsed, including zero-edge owners the edge
        // universe never stores. Anchor discovery scores them like any other
        // path so a definition-only owner can still lead the answer.
        discovered_files: hilo_graph::parse_cache_keys(&graph_root()),
        ..Default::default()
    };

    let result = hilo_graph::understand(&db, task, &opts)?;

    Ok(serde_json::json!({
        "text": result.text,
        "files": result.files,
        "tokens_estimate": result.tokens_estimate,
        "anchors": result.anchors
    }))
}

/// `vfs_graph_search` — semantic code search using TF-IDF + BM25 + RRF.
///
/// Finds files by meaning (camelCase/snake_case tokenization + classical
/// NLP ranking) rather than literal substring matching. Fully
/// deterministic: same query + same graph → byte-identical results.
fn graph_search(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let query = arguments["query"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'query' argument".into()))?;

    let limit = arguments["limit"].as_u64().unwrap_or(20) as usize;

    // Ensure the .vfs/graph directory exists.
    let db_parent = Path::new(GRAPH_DB_PATH).parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(db_parent).ok();

    if !graph_data_present() {
        return Ok(serde_json::json!({
            "results": [],
            "total": 0,
            "message": format!("No graph database found at {GRAPH_DB_PATH}. Run `hilo graph warm` first.")
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;
    // GAP-077: MCP search indexes file-defined symbols so exact symbol
    // names surface their defining file for agents.
    //
    // DF-WARPFS-141: feed warm's parse-cache zero-edge files into the
    // corpus, exactly as `hilo graph search` does. The cache lives under
    // the served root (`.vfs/graph/`), so it is read through
    // [`graph_root`] — the same confinement root every other graph tool
    // resolves paths against — and the filter itself is the SHARED
    // `hilo_graph::zero_edge_documents` implementation the CLI calls, so
    // the two surfaces can't drift again. Without this feed a symbol
    // defined in a file nothing imports (constants, config, docstring-only
    // modules) answered the CLI with a hit and MCP with
    // `{"results":[],"total":0}` on the identical corpus.
    let opts = hilo_graph::SearchOpts {
        limit,
        index_symbols: true,
        root: None,
        extra_documents: hilo_graph::zero_edge_documents(&graph_root()),
    };
    let results = hilo_graph::search(&db, query, &opts)?;

    Ok(serde_json::json!({
        "results": results,
        "total": results.len()
    }))
}

/// `vfs_graph_audit` — COV-5 symbol-level connection + test audit.
///
/// Walks the project rooted at `path` (or the server's working directory) and
/// returns the two-question audit as the NAMED list partitioned into
/// `unreachable` / `unlinked` / `ok`, each with a count and the rule that
/// produced it. Pure source analysis — it needs no `.vfs/graph/graph.db`, so it
/// is answerable before a `hilo graph warm`, and the same call covers a
/// foreign repo (where the surface inventory legitimately has nothing to say).
///
/// An explicit `path` that is not a directory is an error, not an empty
/// report: a success-shaped empty answer for a typo'd root is the defect class
/// this row exists to remove.
fn graph_audit(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let root = match arguments["path"].as_str() {
        Some(p) => {
            let path = PathBuf::from(p);
            if !path.is_dir() {
                return Err(McpError::Protocol(format!("path is not a directory: {p}")));
            }
            path
        }
        None => std::env::current_dir().map_err(McpError::Io)?,
    };

    let corpus = hilo_graph::audit::collect_corpus(&root);
    // COV-2 links on disk enrich the test-link evidence when present; their
    // absence is not an error — the corpus-derived test-name evidence stands.
    let links_path = root.join(".vfs").join("graph").join("coverage_links.jsonl");
    let coverage_links = hilo_graph::coverage_links::read_links(&links_path).unwrap_or_default();
    let opts = hilo_graph::audit::AuditOptions {
        max_evidence: 10,
        coverage_links,
        ..Default::default()
    };
    let report = hilo_graph::audit::audit(&corpus, &root.to_string_lossy(), &opts);
    Ok(serde_json::to_value(report)?)
}

// ---------------------------------------------------------------------------
// Rule tools
// ---------------------------------------------------------------------------
/// Load the manifest from the primary or fallback path.
fn load_manifest() -> McpResult<hilo_core::manifest::Manifest> {
    let primary = Path::new(MANIFEST_PATH);
    let fallback = Path::new(MANIFEST_FALLBACK_PATH);

    let path = if primary.exists() {
        primary
    } else if fallback.exists() {
        fallback
    } else {
        return Err(McpError::Protocol(
            "No manifest found. Run `hilo init` in the project directory first.".into(),
        ));
    };

    let path_str = path.to_str().unwrap_or(MANIFEST_PATH);
    hilo_core::manifest::Manifest::from_file(path_str)
        .map_err(|e| McpError::Protocol(format!("Failed to load manifest: {e}")))
}

/// `vfs_rule_list` — return all rules defined in the manifest.
///
/// Each rule includes its name, description, and SQL query.
fn rule_list(_arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let manifest = load_manifest()?;
    let rules: Vec<serde_json::Value> = manifest
        .rules
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "description": r.description,
                "query": r.query,
            })
        })
        .collect();
    Ok(serde_json::json!({ "rules": rules, "total": rules.len() }))
}

/// `vfs_rule_check` — execute a named rule query against the graph.
///
/// Returns matching rows.  If the rule's SQL is invalid the error is
/// returned as a structured JSON object (never a panic).
fn rule_check(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let rule_name = arguments["name"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'name' argument".into()))?;

    let manifest = load_manifest()?;

    let query_rule = manifest
        .rules
        .iter()
        .find(|r| r.name == rule_name)
        .ok_or_else(|| {
            McpError::Protocol(format!(
                "Rule '{rule_name}' not found in manifest. Available: {}",
                manifest
                    .rules
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;

    // Build the engine-compatible rule.
    let rule = hilo_graph::Rule {
        name: query_rule.name.clone(),
        description: query_rule.description.clone(),
        query: query_rule.query.clone(),
    };

    // Open the graph database.  If it doesn't exist, return empty results
    // rather than an error — the graph just hasn't been populated yet.
    if !graph_data_present() {
        return Ok(serde_json::json!({
            "rule": rule.name,
            "description": rule.description,
            "matches": [],
            "total": 0,
        }));
    }

    let db = hilo_graph::GraphDB::open_read_only(GRAPH_DB_PATH)?;

    match hilo_graph::RuleEngine::check(db.conn(), &rule) {
        Ok(result) => Ok(serde_json::json!({
            "rule": result.rule,
            "description": result.description,
            "matches": result.matches,
            "total": result.total,
        })),
        Err(err) => {
            // Return the error as structured JSON — never panic.
            Ok(serde_json::json!({
                "rule": err.rule,
                "error": err.error,
            }))
        }
    }
}

fn list_directory(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing path".into()))?;
    let manifest = load_manifest()?;
    let mut entries = hilo_core::virtual_dir::list_directory(&manifest, path);

    // DF-WARPFS-41: fall back to the real local filesystem for ANY path when
    // the virtual listing is empty. An empty result must mean "the directory
    // is empty", never "the tool could not enumerate" — the pre-fix code only
    // fell back when `path == "/"`, so every other populated path silently
    // returned {entries: [], total: 0}.
    if entries.is_empty() {
        // DF-WARPFS-139: the filesystem fallback is confined to the workspace
        // (symlink-resolved prefix check). "/" keeps its pre-existing meaning
        // (DF-WARPFS-41): the workspace root itself. Lenient so in-tree
        // not-yet-on-disk paths keep the original "path does not exist"
        // error below instead of a raw canonicalize failure; out-of-tree
        // paths are rejected with the workspace root named.
        let base = if path == "/" {
            crate::confinement::workspace_root()?
        } else {
            crate::confinement::ensure_inside_workspace_lenient(path)?
        };
        if base.is_file() {
            return Err(McpError::Protocol(format!(
                "list_directory: not a directory: {path}"
            )));
        }
        match std::fs::read_dir(&base) {
            Ok(dir_entries) => {
                for entry in dir_entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    entries.push(hilo_core::virtual_dir::DirEntry {
                        name,
                        entry_type: if is_dir {
                            "directory".to_string()
                        } else {
                            "file".to_string()
                        },
                        backend: Some("local".to_string()),
                        size: entry.metadata().ok().map(|m| m.len()),
                        r#virtual: false,
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(McpError::Protocol(format!(
                    "list_directory: path does not exist: {path}"
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }

    Ok(serde_json::json!({ "entries": entries, "total": entries.len() }))
}
fn resolve_path_mcp(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing path".into()))?;
    let resolved = resolve_backend(path)?;
    Ok(serde_json::json!({
        "real_path": resolved.real_path,
        "backend": resolved.backend,
        "cached": resolved.cached,
        "sync_status": resolved.sync_status,
        "remote_url": resolved.remote_url,
    }))
}

// ---------------------------------------------------------------------------
// Backend tools
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct BackendResolution {
    real_path: String,
    backend: String,
    cached: bool,
    sync_status: String,
    remote_url: Option<String>,
    cache_path: Option<String>,
    managed: bool,
}

fn mount_remote_url(mount: &hilo_backends::MountEntry) -> Option<String> {
    if mount.kind == "s3" {
        mount.bucket.as_ref().map(|bucket| {
            let prefix = mount
                .prefix
                .as_deref()
                .unwrap_or("")
                .trim_start_matches('/');
            format!("s3://{bucket}/{prefix}")
        })
    } else {
        mount.remote.clone()
    }
}

/// Resolve ownership from the canonical `.vfs/backends/mounts.yaml` store.
/// No network client is constructed for this read-only status operation.
fn resolve_backend(path: &str) -> McpResult<BackendResolution> {
    let cwd = std::env::current_dir().map_err(McpError::Io)?;
    let mounts_path = cwd.join(".vfs/backends/mounts.yaml");
    let mount = if mounts_path.is_file() {
        let entries = hilo_backends::read_mount_entries(&mounts_path)
            .map_err(|error| McpError::Protocol(error.to_string()))?;
        // Mount ownership is matched on the RAW request: `at` entries are
        // workspace-relative virtual roots (e.g. `/s3data`), so a canonical
        // absolute path would never match them.
        hilo_backends::mount_for_path(&entries, path).cloned()
    } else {
        None
    };

    // DF-WARPFS-139: resolve_backend feeds vfs_resolve_path, vfs_backend_status
    // and vfs_sync_backend — all agent-facing. Confine the location that will
    // actually be touched: mount-owned requests are rewritten under the
    // workspace root first (the pre-existing rewrite), everything else is
    // confined as requested. Lenient, because an unmanaged in-workspace path
    // that is not on disk must keep answering ("not found on disk"), never
    // error. The confinement is re-applied to the rewrite so a `..` or a
    // symlink inside a mount-owned request cannot escape either.
    let effective = if mount.is_some() {
        cwd.join(path.trim_start_matches('/'))
    } else {
        crate::confinement::ensure_inside_workspace_lenient(path)?
    };
    let real_path = crate::confinement::ensure_inside_workspace_lenient(&effective)?;
    let cached = real_path.exists();

    if let Some(mount) = mount {
        let remote_url = mount_remote_url(&mount);
        Ok(BackendResolution {
            real_path: real_path.to_string_lossy().into_owned(),
            backend: mount.kind,
            cached,
            sync_status: "unknown (no sync timestamp recorded)".into(),
            cache_path: cached.then(|| real_path.to_string_lossy().into_owned()),
            remote_url,
            managed: true,
        })
    } else {
        Ok(BackendResolution {
            real_path: real_path.to_string_lossy().into_owned(),
            backend: "local-only".into(),
            cached,
            sync_status: if cached {
                "not applicable (unmanaged local path)".into()
            } else {
                "not found on disk (unmanaged path)".into()
            },
            cache_path: None,
            remote_url: None,
            managed: false,
        })
    }
}

/// `vfs_backend_status` — return backend-level details for a file.
fn backend_status(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;
    let resolved = resolve_backend(path)?;

    Ok(serde_json::json!({
        "backend": resolved.backend,
        "cache_hit": resolved.cached,
        "cache_path": resolved.cache_path,
        "remote_url": resolved.remote_url,
        "last_synced": resolved.sync_status,
        "managed": resolved.managed,
    }))
}

/// `vfs_sync_backend` — reject unimplemented syncs rather than fabricate success.
///
/// Ignore-aware paths still report an intentional skip. Every other path is
/// directed to the real CLI sync engine until MCP owns an executable sync
/// implementation.
fn sync_backend(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let path = arguments["path"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'path' argument".into()))?;

    if let Some(skipped) = skipped_ignore_count(path)? {
        return Ok(serde_json::json!({
            "synced_files": 0,
            "errors": [],
            "skipped_ignored": skipped,
        }));
    }

    let resolved = resolve_backend(path)?;
    let target = resolved
        .remote_url
        .as_deref()
        .unwrap_or("unmanaged local storage");
    Err(McpError::Protocol(format!(
        "backend sync is not supported by this MCP surface for '{}' (backend {}, origin {}); use 'hilo backend sync'",
        path, resolved.backend, target
    )))
}

/// Returns `Some(n)` when `path` is excluded from sync (ignored by the
/// workspace ignore rules, or ephemeral without `user.vfs.sync = upstream`),
/// and `None` when it is a normal sync candidate or the check cannot be
/// applied (path outside the workspace, no matcher loadable).
fn skipped_ignore_count(path: &str) -> McpResult<Option<u32>> {
    let cwd = std::env::current_dir().map_err(McpError::Io)?;
    // DF-WARPFS-139: fold `.`/`..` lexically FIRST. `Path::strip_prefix` is
    // purely lexical component matching, so `cwd.join("../x")` would still
    // strip and send the xattr reads below outside the tree; a fold with
    // leading `..` is an escape attempt — it has no ignore context (None)
    // here and is rejected by resolve_backend afterwards.
    let (folded, leading_dotdot) = crate::confinement::fold_lexical(Path::new(path));
    if leading_dotdot > 0 {
        return Ok(None);
    }
    let p: PathBuf = folded;
    let abs = if p.is_absolute() { p } else { cwd.join(p) };
    // Only paths inside the workspace have an ignore context.
    let rel = match abs.strip_prefix(&cwd) {
        Ok(r) => r.to_path_buf(),
        Err(_) => return Ok(None),
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");

    if let Ok(matcher) = IgnoreMatcher::load(&cwd, None, false) {
        if matcher.is_ignored(&rel_str) {
            return Ok(Some(1));
        }
    }
    if let Ok(matcher) = EphemeralMatcher::load(&cwd, None) {
        // DF-WARPFS-139: a missing in-tree path has no xattrs — probing it
        // hard-errored the whole sync call with ENOENT (surfaced when the
        // nonexistent-path contract test moved to a relative spelling).
        // Probe only paths that exist; missing paths carry no explicit
        // xattrs and fall through to classification.
        let xattr_ephemeral = if abs.exists() {
            hilo_metadata::xattr::get_vfs_xattr(&abs, "ephemeral")
                .map_err(|e| McpError::Protocol(format!("failed to read user.vfs.ephemeral: {e}")))?
                .map(|v| v == "true" || v == "1")
        } else {
            None
        };
        if matcher.classify(&rel, abs.is_dir(), xattr_ephemeral) == EphemeralClass::Ephemeral {
            // Explicit `user.vfs.sync = upstream` re-includes an ephemeral
            // file (spec §13.16); everything else is skipped.
            let sync_upstream = if abs.exists() {
                hilo_metadata::xattr::get_vfs_xattr(&abs, "sync")
                    .map_err(|e| McpError::Protocol(format!("failed to read user.vfs.sync: {e}")))?
                    .map(|v| v == "upstream")
                    .unwrap_or(false)
            } else {
                false
            };
            if !sync_upstream {
                return Ok(Some(1));
            }
        }
    }
    Ok(None)
}

/// `vfs_workspace_ephemeral` — list ephemeral (rebuildable/redownloadable)
/// files in the workspace.
///
/// Mirrors `hilo workspace ephemeral`: classification uses the built-in
/// ephemeral catalog (spec §5.1) plus the workspace `.hiloephemeral` file
/// when present. Defaults to the whole workspace root; the optional `path`
/// argument limits the listing to that subtree.
fn workspace_ephemeral(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let root = std::env::current_dir().map_err(McpError::Io)?;
    let matcher = EphemeralMatcher::load(&root, None)
        .map_err(|e| McpError::Protocol(format!("failed to load ephemeral catalog: {e}")))?;
    let entries = matcher
        .scan(&root)
        .map_err(|e| McpError::Protocol(format!("failed to scan workspace: {e}")))?;

    let filter = arguments["path"].as_str();
    let mut out = Vec::new();
    let mut total_bytes: u64 = 0;
    for e in entries {
        if let Some(f) = filter {
            if !e.path.starts_with(f) {
                continue;
            }
        }
        total_bytes += e.size;
        out.push(serde_json::json!({
            "path": e.path,
            "size": e.size,
            "reason": e.reason,
        }));
    }

    Ok(serde_json::json!({ "entries": out, "total_bytes": total_bytes }))
}

/// `vfs_workspace_wipe` — plan or apply a wipe of ephemeral files.
///
/// Mirrors `hilo workspace wipe --ephemeral`: the default is a dry-run plan;
/// with `dry_run: false` the ephemeral files are deleted and the freed bytes
/// reported. `user.vfs.ephemeral = false` is the only wipe protector (spec
/// §5.2.2); the optional `path` argument limits the wipe to a subtree.
///
/// The response echoes the resolved `dry_run` mode so a consumer can tell a
/// plan from an execution without remembering what it sent (DF-WARPFS-105).
/// `removed_count` and `freed_bytes` are always totals over every matched
/// entry, while the `removed` array is capped at the first [`REMOVED_CAP`]
/// entries — `removed_truncated` is `true` whenever that cap bit.
const REMOVED_CAP: usize = 200;

fn workspace_wipe(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let root = std::env::current_dir().map_err(McpError::Io)?;
    let matcher = EphemeralMatcher::load(&root, None)
        .map_err(|e| McpError::Protocol(format!("failed to load ephemeral catalog: {e}")))?;
    let entries = matcher
        .scan(&root)
        .map_err(|e| McpError::Protocol(format!("failed to scan workspace: {e}")))?;

    let filter = arguments["path"].as_str();
    let dry_run = arguments["dry_run"].as_bool().unwrap_or(true);

    let mut removed = Vec::new();
    let mut freed_bytes: u64 = 0;
    let mut total_removed: usize = 0;
    for e in entries {
        if let Some(f) = filter {
            if !e.path.starts_with(f) {
                continue;
            }
        }
        let full = root.join(&e.path);
        // user.vfs.ephemeral = false is the ONLY wipe protector.
        if let Some(v) = hilo_metadata::xattr::get_vfs_xattr(&full, "ephemeral").map_err(|err| {
            McpError::Protocol(format!("failed to read user.vfs.ephemeral: {err}"))
        })? {
            if v == "false" || v == "0" {
                continue;
            }
        }
        if !dry_run {
            std::fs::remove_file(&full).map_err(|err| {
                McpError::Protocol(format!("failed to remove {}: {err}", full.display()))
            })?;
        }
        freed_bytes += e.size;
        total_removed += 1;
        // Cap the array, never the totals: freed_bytes/removed_count stay
        // whole-tree numbers so a truncated plan is still an honest plan.
        if removed.len() < REMOVED_CAP {
            removed.push(serde_json::json!({
                "path": e.path,
                "bytes": e.size,
            }));
        }
    }

    Ok(serde_json::json!({
        "removed": removed,
        "removed_count": total_removed,
        "removed_truncated": total_removed > REMOVED_CAP,
        "freed_bytes": freed_bytes,
        "dry_run": dry_run,
    }))
}

// ---------------------------------------------------------------------------
// Telemetry value/parity tools (DF-WARPFS-187)
// ---------------------------------------------------------------------------

/// `value_report` — the DF-WARPFS-182 value-vs-damage aggregation over the
/// project's telemetry ledger, as JSON.
///
/// The aggregation logic is the ported CLI `hilo value report`
/// implementation ([`crate::value_report`]); the ledger is the same
/// `.vfs/graph/telemetry.jsonl` the CLI verbs, the stdio telemetry wrapper
/// and `serve --http`'s `/metrics` all use, so the answer sees `mcp.*`
/// verbs alongside `graph.*` verbs in one table. A malformed `window`
/// argument is a loud error naming the accepted forms.
fn value_report(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let window = arguments["window"].as_str().unwrap_or("7d");
    let root = crate::telemetry::telemetry_root();
    let report = crate::value_report::build_report(&root, window).map_err(McpError::Protocol)?;
    serde_json::to_value(&report).map_err(McpError::from)
}

/// `parity_record` — append one DF-WARPFS-182 parity record to the project's
/// telemetry ledger.
///
/// Arguments (all required): `subject` (the verb whose answer was verified —
/// stored as the record's `verb`), `expected`, `actual`, `verifier`. The
/// record's `match` flag is derived here: the check matches when `actual`
/// (trimmed) equals `expected` (trimmed) — the same arithmetic the
/// number-shaped CLI form (`--expected 181 --actual 181`) implies.
///
/// Unlike the per-invocation usage telemetry (best-effort by contract), the
/// parity record IS this tool's deliverable, so an append failure is an
/// honest `-32603` error, never a silently dropped verification.
fn parity_record(arguments: &serde_json::Value) -> McpResult<serde_json::Value> {
    let subject = arguments["subject"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'subject' argument".into()))?;
    let expected = arguments["expected"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'expected' argument".into()))?;
    let actual = arguments["actual"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'actual' argument".into()))?;
    let verifier = arguments["verifier"]
        .as_str()
        .ok_or_else(|| McpError::Protocol("missing 'verifier' argument".into()))?;

    if subject.trim().is_empty() {
        return Err(McpError::Protocol("'subject' must not be empty".into()));
    }
    if verifier.trim().is_empty() {
        return Err(McpError::Protocol("'verifier' must not be empty".into()));
    }

    let matched = actual.trim() == expected.trim();
    let root = crate::telemetry::telemetry_root();
    hilo_graph::telemetry::append_parity(&root, subject, verifier, expected, actual, matched)
        .map_err(|e| McpError::Protocol(format!("failed to append the parity record: {e}")))?;

    Ok(serde_json::json!({
        "recorded": true,
        "type": hilo_graph::telemetry::RECORD_TYPE_PARITY,
        "verb": subject,
        "verifier": verifier,
        "expected": expected,
        "actual": actual,
        "match": matched,
    }))
}
