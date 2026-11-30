# hilo-mcp — MCP Server

A Model Context Protocol server that exposes 20 tools over stdio JSON-RPC 2.0.
Agents query the dependency graph, search semantically, read/write metadata, and
manage backends and workspace files through MCP without file reads.

**Crate:** `hilo-mcp`
**Transport:** stdio — newline-delimited JSON-RPC 2.0 on stdin/stdout
**Tools:** 20 — `hilo_mcp::tools::list_tools()`, the exact descriptor list `tools/list` returns
**Protocol version** (reported by `initialize`): `2024-11-05`

## Public API Surface

The crate is a library plus a stdio server loop — there is no `McpServer`
builder type and no `ToolRegistry`: `tools/list` is served directly from
`tools::list_tools()`.

| Item | Description |
|------|-------------|
| `server::run(rate_limit_rps: u32) -> McpResult<()>` | Run the stdio server loop. Blocks until stdin reaches EOF. `0` disables rate limiting. |
| `server::handle_request(line: &str) -> McpResult<Option<serde_json::Value>>` | Route one JSON-RPC request line and return the response value; `None` for a notification (a request without `id`). |
| `tools::list_tools() -> Vec<Tool>` | All tool descriptors (`name`, `description`, `inputSchema`) returned by `tools/list`. |
| `tools::call_tool(name: &str, arguments: &serde_json::Value) -> McpResult<serde_json::Value>` | Execute one tool by name; an unknown name is a protocol error. |
| `rate_limiter::RateLimiter` | Token bucket. `RateLimiter::new(rate_rps: u32)` (an integer, not a float), `check() -> bool`, `retry_after_secs() -> f64`. |
| `error::McpError`, `error::McpResult<T>` | Error type; handler errors surface as JSON-RPC `-32603` with the error's `Display` text as `message`. |

## MCP Tools

`tools/list` returns exactly 20 descriptors. The table below mirrors
`hilo-mcp/src/tools/mod.rs` (and `hilo-mcp/tests/mcp_test.rs` keeps it that
way).

| Tool | Input | Output | Description |
|------|-------|--------|-------------|
| `vfs_get_metadata` | `{path, keys?}` | `{path, size, mtime, backend, hash, xattrs}` | Read `user.vfs.*` xattrs plus file stats for a file |
| `vfs_set_metadata` | `{path, key, value}` | `{success, path, key, value, previous_value}` | Set one `user.vfs.*` xattr, returning the previous value |
| `vfs_graph_related` | `{path, relation?, direction?}` | array of `{from, to, relation, scope, provenance, confidence}` | Forward (outgoing) or reverse (incoming) dependency edges |
| `vfs_graph_stats` | `{}` | `{total_edges, total_files, discovered_files, edge_types, orphans, most_connected}` | Aggregate statistics about the dependency graph. `total_files` is the edge-source census; `discovered_files` is warm's on-disk file count and is `null` before the first warm (DF-WARPFS-72) |
| `vfs_graph_untested` | `{}` | `{files, total}` | Files with import edges but no `tested_by` edges |
| `vfs_graph_module` | `{module_name}` | `{module, files, edges_count, test_coverage_pct}` | Per-module file listing and test coverage |
| `vfs_graph_impact` | `{path, max_depth?}` | `{dependents, review_set, total, max_depth_reached}` — `review_set` is the full CLI answer (`hilo graph impact`, GAP-117): the queried file first (scope `self`), then its dependents (scopes `file`/`crate`), then the forward/reverse neighbourhood (scopes `dependency`/`link`); every row carries a `scope` field, and `total` counts unique paths across `dependents` and `review_set` | Files that depend on this file, directly or transitively, plus the CLI's full review set |
| `vfs_graph_understand` | `{task, budget?, resolution?}` | `{text, files, anchors, tokens_estimate}` | Harmonic multi-resolution context for a task (MAP → SIGNATURES → DETAIL) |
| `vfs_graph_search` | `{query, limit?}` | `{results, total}` (or a `message` when `.vfs/graph/graph.db` is missing) | Deterministic semantic search (TF-IDF + BM25 + reciprocal rank fusion) |
| `vfs_graph_audit` | `{path?}` | `{schema, root, scanned_files, public_symbols, entrypoints, buckets {unreachable, unlinked, ok}, unknown, census, symbols, rules}` | COV-5 symbol-level connection + test audit: per public function, is it reachable from a declared entrypoint and does it carry a test link (the NAMED list, bucketed, never a score) |
| `vfs_rule_list` | `{}` | `{rules, total}` | Rules defined in the manifest |
| `vfs_rule_check` | `{name}` | `{rule, description, matches, total}` (or `{rule, error}` when the rule's query fails) | Execute a named rule query against the graph |
| `vfs_list_directory` | `{path}` | `{entries, total}` | Entries in a virtual directory (backends mount table), with the real local filesystem as fallback when the virtual listing is empty; errors on nonexistent paths and file paths |
| `vfs_resolve_path` | `{path}` | `{real_path, backend, cached, sync_status}` (or `{error, path}` when unresolved) | Resolve a virtual path to its real storage location |
| `vfs_backend_status` | `{path}` | `{backend, cache_path, cache_hit, remote_url, last_synced}` | Backend/cache/sync state for a file |
| `vfs_sync_backend` | `{path}` | `{synced_files, errors, skipped_ignored}` | Sync the backend for a file; ignored/ephemeral paths report `skipped_ignored` |
| `vfs_workspace_ephemeral` | `{path?}` | `{entries, total_bytes}` | List ephemeral (rebuildable/redownloadable) files in the workspace |
| `vfs_workspace_wipe` | `{path?, dry_run?}` | `{removed, freed_bytes}` | Plan (`dry_run` defaults to true) or apply a wipe of ephemeral files |
| `value_report` | `{window?}` | `{window_days, ledger, rows, excluded_old, totals, verdict, thresholds}` | The DF-WARPFS-182 value-vs-damage aggregation over `.vfs/graph/telemetry.jsonl` — per-verb/per-week rows (calls, median, stale share, guessed-or-unresolved share, parity rate, retractions; `mcp.*` verbs alongside `graph.*` verbs) plus the window verdict (`value-positive` / `neutral` / `damage-suspect` / `no-data`) with the thresholds attached. The same aggregation and verdict rule `hilo value report` prints |
| `parity_record` | `{subject, expected, actual, verifier}` | `{recorded, type, verb, verifier, expected, actual, match}` | Append a DF-WARPFS-182 parity record — an external verifier's check of a served answer — to the telemetry ledger. `match` is derived: it is true when `actual` (trimmed) equals `expected` (trimmed). `value_report` then reports the parity-verified rate; the verdict reaches `value-positive` at >= 80% with at least one check |

`Input` lists **every** property of the tool's `tools/list` `inputSchema`; a
trailing `?` marks an argument that is *not* in the schema's `required` array,
i.e. optional. Arguments without `?` are required, and a `tools/call` that
omits one is answered with JSON-RPC `-32603` naming the missing argument.
`vfs_workspace_wipe` never removes a file carrying `user.vfs.ephemeral` of
`false` (or `0`).

## Rate Limiting

Rate limiting is **manifest-configured**, never a command-line option:
`hilo serve` reads `performance.rate_limit_rps` from the project manifest
(`.vfs/manifest.yaml`, falling back to a root-level `manifest.yaml`) and
passes it to `hilo_mcp::server::run` when `--mcp` is selected.

```yaml
# .vfs/manifest.yaml
performance:
  rate_limit_rps: 100  # requests per second, 0 = unlimited (default)
```

The limiter is a token bucket whose capacity and refill rate are both the
configured rate. When a request arrives with an empty bucket, the server
answers with a JSON-RPC error frame — code `-32000`, message
`Rate limit exceeded. Retry after N seconds.`, and
`data.retry_after_seconds` — carrying `"id": null`, because the limiter runs
before the request is parsed.

## Usage

```bash
# Inside a Hilo project (hilo init creates .vfs/manifest.yaml).
hilo init
hilo serve --mcp
```

`hilo serve --mcp` speaks JSON-RPC 2.0 on stdin/stdout; diagnostics go to
stderr, leaving stdout for JSON-RPC frames. `hilo serve --http` instead starts
an HTTP server on `0.0.0.0` serving `GET /health` and `GET /metrics`; it does
not serve MCP over HTTP. Its port comes from `interfaces.mcp.port` in the
manifest (default 8766), overridden by `--port <PORT>`, which requires `--http`.

Either mode or both may be selected; selecting neither is a usage error. Both require an
initialized project, and the server names `hilo init` if the manifest is missing.

Set the rate limiting in the manifest (above): the server takes no
command-line override for it.

## DF-WARPFS-187 — MCP-surface telemetry + value/parity tools

Every stdio `tools/call` invocation appends one per-invocation record to
`.vfs/graph/telemetry.jsonl` with verb prefixed `mcp.` (see
`hilo-mcp/src/telemetry.rs`); `value_report` and `parity_record` expose the
DF-WARPFS-182 value aggregation and the parity write path as MCP tools.
The stdio telemetry wrapper is best-effort by the DF-WARPFS-181 failure
contract: a missing or read-only ledger never breaks an answer.

ch:trace row=DF-WARPFS-187 spec=.coding-hermes/board/tasks.jsonl#DF-WARPFS-187 wave=warpfs-foreman-2026-11-30-17-20-36.json#rows[2] test=hilo-mcp/src/telemetry.rs::tests + hilo-mcp/tests/mcp_test.rs::stdio_tool_call_appends_a_ledger_record_with_every_field_populated doc=docs/hilo-mcp.md evidence=/home/kara/.hermes/cache/scratch/warpfs-187-probe/proj/run-log.txt witness=/home/kara/.hermes/cache/scratch/warpfs-187-probe/proj/responses.ndjson verdict=none

