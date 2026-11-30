//! Integration tests for the hilo-mcp server.
//!
//! These tests exercise `handle_request` directly rather than spawning a
//! subprocess.  (`env!("CARGO_BIN_EXE_*")` only resolves binaries defined in
//! the *same* crate, so it cannot reference `hilo-cli` from `hilo-mcp`'s
//! test suite.)

use hilo_mcp::server::handle_request;

/// Helper: send a JSON-RPC line and return the response value.
fn rpc(line: &str) -> serde_json::Value {
    handle_request(line)
        .expect("handle_request should not return Err for well-formed requests")
        .expect("response should be Some (not a notification)")
}

/// Serializes tests that depend on the process CWD. The graph tools resolve
/// `.vfs/graph/graph.db` relative to that CWD, while workspace tests scan and
/// mutate files there; both kinds of tests must hold this lock.
fn cwd_test_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

struct RestoreCwd(std::path::PathBuf);

impl Drop for RestoreCwd {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.0).ok();
    }
}

// -------------------------------------------------------------------------
// initialize
// -------------------------------------------------------------------------

#[test]
fn test_initialize() {
    let resp = rpc(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 1);

    let result = &resp["result"];
    assert_eq!(result["protocolVersion"], "2024-11-05");

    let info = &result["serverInfo"];
    assert_eq!(info["name"], "hilo-mcp");
    assert!(info["version"].is_string());

    // DF-WARPFS-17: the handshake must advertise the crate's REAL version,
    // never a hand-written literal — a literal went stale (0.2.0) through the
    // 0.3.0 release while the workspace and `hilo --version` said 0.3.0.
    // Both sides compile from the same package, so `CARGO_PKG_VERSION` is the
    // same string in the server and here; this locks the handshake to the
    // Cargo.toml version across future bumps.
    assert_eq!(
        info["version"],
        env!("CARGO_PKG_VERSION"),
        "serverInfo.version must equal hilo-mcp's Cargo.toml version \
         (env!(\"CARGO_PKG_VERSION\")) — the same string `hilo --version` prints"
    );

    // capabilities should advertise tools
    assert!(result["capabilities"]["tools"].is_object());
}

// -------------------------------------------------------------------------
// tools/list
// -------------------------------------------------------------------------

#[test]
fn test_tools_list() {
    let resp = rpc(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 2);

    let tools = resp["result"]["tools"]
        .as_array()
        .expect("tools should be an array");
    assert_eq!(
        tools.len(),
        20,
        "expected exactly 20 tools, got {}",
        tools.len()
    );

    // Each tool must have name, description, and inputSchema.
    for t in tools {
        assert!(t["name"].is_string());
        assert!(t["description"].is_string());
        assert!(t["inputSchema"].is_object());
    }

    // Verify the expected names.
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"vfs_get_metadata"));
    assert!(names.contains(&"vfs_set_metadata"));
    assert!(names.contains(&"vfs_graph_related"));
    assert!(names.contains(&"vfs_graph_stats"));
    assert!(names.contains(&"vfs_graph_untested"));
    assert!(names.contains(&"vfs_graph_module"));
    assert!(names.contains(&"vfs_graph_impact"));
    assert!(names.contains(&"vfs_graph_understand"));
    assert!(names.contains(&"vfs_graph_search"));
    assert!(names.contains(&"vfs_graph_audit"));
    assert!(names.contains(&"vfs_workspace_ephemeral"));
    assert!(names.contains(&"vfs_workspace_wipe"));
    // DF-WARPFS-187: the telemetry value/parity surface.
    assert!(names.contains(&"value_report"));
    assert!(names.contains(&"parity_record"));
}

// -------------------------------------------------------------------------
// docs/hilo-mcp.md — the documented tool surface must mirror tools/list
// -------------------------------------------------------------------------

/// Path to the MCP server document under test.
fn doc_path() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/hilo-mcp.md")
}

/// The raw text of `docs/hilo-mcp.md`.
fn doc_text() -> String {
    std::fs::read_to_string(doc_path())
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", doc_path()))
}

/// One row of the tool table in `docs/hilo-mcp.md`.
struct DocumentedTool {
    name: String,
    /// `(property, optional)` for every documented input argument, sorted.
    inputs: Vec<(String, bool)>,
}

/// Parse the tool table in `docs/hilo-mcp.md`.
///
/// A row is `| `tool` | `{a, b?}` | output | description |`; a trailing `?`
/// on an input name marks an argument that is *not* in the schema's
/// `required` array.
fn documented_tools(doc: &str) -> Vec<DocumentedTool> {
    let mut tools = Vec::new();
    for line in doc.lines() {
        let line = line.trim();
        // DF-WARPFS-187: the telemetry value/parity tools are not `vfs_*`
        // — match them too so the mirror covers the whole surface.
        if !(line.starts_with("| `vfs_")
            || line.starts_with("| `value_report`")
            || line.starts_with("| `parity_record`"))
        {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        assert!(
            cells.len() >= 2,
            "a tool row needs Tool and Input cells: {line}"
        );
        let name = cells[0].trim_matches('`').to_string();
        let inner = cells[1]
            .trim_matches('`')
            .trim()
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or_else(|| {
                panic!(
                    "Input cell for {name} must be a `{{...}}` argument list, got {:?}",
                    cells[1]
                )
            });
        let mut inputs: Vec<(String, bool)> = inner
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|arg| match arg.strip_suffix('?') {
                Some(a) => (a.to_string(), true),
                None => (arg.to_string(), false),
            })
            .collect();
        inputs.sort();
        tools.push(DocumentedTool { name, inputs });
    }
    assert!(
        !tools.is_empty(),
        "no `| `vfs_…`` tool rows found in {}",
        doc_path()
    );
    tools
}

/// The `(property, optional)` pairs a tool's `inputSchema` declares, sorted.
///
/// `optional` means "absent from the schema's `required` array" — the same
/// thing `?` means in the doc table.
fn declared_inputs(schema: &serde_json::Value) -> Vec<(String, bool)> {
    let props = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .unwrap_or_else(|| panic!("inputSchema has no `properties` object: {schema}"));
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut inputs: Vec<(String, bool)> = props
        .keys()
        .map(|k| (k.clone(), !required.contains(&k.as_str())))
        .collect();
    inputs.sort();
    inputs
}

/// GAP-088: `docs/hilo-mcp.md` must describe exactly the tools `tools/list`
/// returns — every documented tool and argument name must exist in the
/// descriptors, every `inputSchema` property must be documented, and the
/// documented required/optional split must match `required`.
#[test]
fn documented_tools_mirror_tools_list() {
    let doc = doc_text();
    let documented = documented_tools(&doc);
    let tools = hilo_mcp::tools::list_tools();

    assert_eq!(
        documented.len(),
        tools.len(),
        "docs/hilo-mcp.md documents {} tools but tools/list returns {}",
        documented.len(),
        tools.len()
    );

    let mut seen = std::collections::HashSet::new();
    for d in &documented {
        assert!(
            seen.insert(d.name.as_str()),
            "duplicate tool row for {} in {}",
            d.name,
            doc_path()
        );
        let tool = tools
            .iter()
            .find(|t| t.name == d.name)
            .unwrap_or_else(|| panic!("docs/hilo-mcp.md documents unknown tool {}", d.name));
        assert_eq!(
            d.inputs,
            declared_inputs(&tool.input_schema),
            "the documented input for {} must mirror its tools/list inputSchema \
             (a `?` suffix marks an argument outside `required`)",
            d.name
        );
    }

    // The prose count claims must track the real tool count too.
    for claim in [
        format!("exposes {} tools", tools.len()),
        format!("**Tools:** {}", tools.len()),
        format!("exactly {} descriptors", tools.len()),
    ] {
        assert!(
            doc.contains(&claim),
            "docs/hilo-mcp.md must claim {claim:?}, mirroring tools/list"
        );
    }
}

/// GAP-088: every argument name documented for a tool must be accepted by the
/// server. The call is issued with the documented names and type-appropriate
/// dummies; the response may fail for any environmental reason (no graph, no
/// such file), but it must never be the handler's "missing argument" error.
///
/// The probe drives all 18 tools, and the graph and workspace tools resolve
/// their paths against the process CWD, so it runs in the same throwaway-CWD
/// fixture the graph tests use (holding `cwd_test_lock`): that keeps
/// `.vfs/graph/graph.db` out of the crate directory and keeps a fixture graph
/// from leaking into the sibling empty-graph tests.
#[test]
fn documented_arguments_are_accepted_by_the_server() {
    let _cwd = CwdGraphFixture::new();
    let documented = documented_tools(&doc_text());
    let tools = hilo_mcp::tools::list_tools();

    for d in &documented {
        let tool = tools
            .iter()
            .find(|t| t.name == d.name)
            .unwrap_or_else(|| panic!("docs/hilo-mcp.md documents unknown tool {}", d.name));
        let props = tool.input_schema["properties"]
            .as_object()
            .expect("properties object");

        let mut arguments = serde_json::Map::new();
        for (name, _optional) in &d.inputs {
            let declared = props.get(name).unwrap_or_else(|| {
                panic!(
                    "docs/hilo-mcp.md documents argument `{name}` for {} but its inputSchema \
                     has no such property (its properties are {:?})",
                    d.name,
                    props.keys().collect::<Vec<_>>()
                )
            });
            let value = match declared["type"].as_str().unwrap_or("string") {
                "integer" => serde_json::json!(1),
                "boolean" => {
                    // `vfs_workspace_wipe` reads `dry_run: false` as "delete":
                    // the probe only checks that the NAME is accepted, so it
                    // always asks for the planning mode.
                    serde_json::json!(true)
                }
                "array" => serde_json::json!([]),
                _ => serde_json::json!("/nonexistent/hilo-gap088-probe"),
            };
            arguments.insert(name.clone(), value);
        }

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": d.name, "arguments": arguments },
        });
        let resp = rpc(&request.to_string());

        if let Some(err) = resp.get("error") {
            let message = err["message"].as_str().unwrap_or_default();
            // The handler's argument rejection is `missing '<name>' argument`
            // (`missing path` for the older tools) — nothing else in the
            // server or its dependencies produces that shape.
            let rejected_an_argument =
                message.contains("missing '") || message.starts_with("missing ");
            assert!(
                !rejected_an_argument,
                "{} rejected a documented argument name: {message} (arguments: {arguments:?})",
                d.name
            );
        }
    }
}

// -------------------------------------------------------------------------
// vfs_get_metadata — nonexistent file should produce an error, not a crash
// -------------------------------------------------------------------------

#[test]
fn test_get_metadata_nonexistent() {
    // DF-WARPFS-139: relative in-workspace missing path keeps the original
    // "does not exist" error contract (an absolute /nonexistent/... path is
    // now a confinement rejection — see the escape tests below).
    let _fx = CwdFileFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"vfs_get_metadata","arguments":{"path":"nonexistent/hilo-test-file"}}}"#;
    let resp = rpc(req);

    // Must contain an error (not a result) — the file does not exist.
    assert!(
        resp.get("error").is_some(),
        "expected JSON-RPC error for nonexistent path, got: {resp}"
    );
    assert!(resp.get("result").is_none());
    assert_eq!(resp["error"]["code"], -32603);
}

// -------------------------------------------------------------------------
// vfs_get_metadata — roundtrip with file stats and xattrs
// -------------------------------------------------------------------------

#[test]
fn test_get_metadata_roundtrip() {
    use std::fs;

    // DF-WARPFS-139: tool paths are confined to the workspace root, so the
    // fixture chdirs into a throwaway workspace and uses a relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello world").unwrap();
    let file_str = "test.txt";

    // Set a couple of xattrs via MCP.
    for (k, v) in [("feature", "auth-module"), ("risk", "critical-path")] {
        let set_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"{k}","value":"{v}"}}}}}}"#
        );
        let resp = rpc(&set_req);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let r: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(r["success"], true);
    }

    // Now call vfs_get_metadata.
    let get_req = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"vfs_get_metadata","arguments":{{"path":"{file_str}"}}}}}}"#
    );
    let get_resp = rpc(&get_req);
    let text = get_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    // Top-level fields per spec §21.1.
    assert_eq!(result["path"], file_str);
    assert_eq!(result["size"], 11); // "hello world"
    assert!(result["mtime"].is_string()); // ISO 8601 timestamp
    assert_eq!(result["backend"], "local"); // no user.vfs.backend set
    assert!(result["hash"].is_null()); // no user.vfs.hash set

    // Xattrs nested under "xattrs".
    let xattrs = &result["xattrs"];
    assert_eq!(xattrs["user.vfs.feature"], "auth-module");
    assert_eq!(xattrs["user.vfs.risk"], "critical-path");
}

// -------------------------------------------------------------------------
// vfs_get_metadata — keys filter
// -------------------------------------------------------------------------

#[test]
fn test_get_metadata_keys_filter() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello").unwrap();
    let file_str = "test.txt";

    // Set two xattrs.
    for (k, v) in [("feature", "auth"), ("risk", "low")] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"{k}","value":"{v}"}}}}}}"#
        );
        rpc(&req);
    }

    // Call with keys filter — only request "feature".
    let get_req = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"vfs_get_metadata","arguments":{{"path":"{file_str}","keys":["feature"]}}}}}}"#
    );
    let get_resp = rpc(&get_req);
    let text = get_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    let xattrs = &result["xattrs"];
    // Only the requested key should be present.
    assert_eq!(xattrs["user.vfs.feature"], "auth");
    assert!(
        xattrs.get("user.vfs.risk").is_none(),
        "risk should not be in response when keys filter excludes it"
    );

    // Top-level fields still present.
    assert_eq!(result["path"], file_str);
    assert_eq!(result["size"], 5);
    assert_eq!(result["backend"], "local");
}

// -------------------------------------------------------------------------
// vfs_get_metadata — file with backend + hash xattrs
// -------------------------------------------------------------------------

#[test]
fn test_get_metadata_with_backend_and_hash() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "data").unwrap();
    let file_str = "test.txt";

    // Set backend and hash xattrs.
    for (k, v) in [("backend", "s3"), ("hash", "sha256:abc123")] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"{k}","value":"{v}"}}}}}}"#
        );
        rpc(&req);
    }

    let get_req = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"vfs_get_metadata","arguments":{{"path":"{file_str}"}}}}}}"#
    );
    let get_resp = rpc(&get_req);
    let text = get_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(result["backend"], "s3");
    assert_eq!(result["hash"], "sha256:abc123");
    // Xattrs still contain them too.
    assert_eq!(result["xattrs"]["user.vfs.backend"], "s3");
    assert_eq!(result["xattrs"]["user.vfs.hash"], "sha256:abc123");
}

// -------------------------------------------------------------------------
// vfs_graph_stats — empty graph (no .vfs/graph/graph.db in test CWD)
// -------------------------------------------------------------------------

#[test]
fn test_graph_stats_empty() {
    // Hold the process-CWD lock and run in an isolated directory so a
    // concurrent populated graph fixture cannot leak into this request.
    let _fx = CwdGraphFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"vfs_graph_stats","arguments":{}}}"#;
    let resp = rpc(req);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 4);

    // The tool result is wrapped in a content array.
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");

    let stats: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(stats["total_edges"], 0);
    assert_eq!(stats["total_files"], 0);
    assert!(stats["most_connected"].is_null());
    assert_eq!(stats["orphans"], serde_json::json!([]));
    assert_eq!(stats["edge_types"], serde_json::json!({}));
}

// -------------------------------------------------------------------------
// vfs_graph_stats — GAP-096: cache absent but edges.jsonl present
// -------------------------------------------------------------------------

/// A corpus with `edges.jsonl` but no `graph.db` must reconcile on first
/// use, not answer an empty graph (GAP-096). The one-shot CLI on the same
/// corpus answers the real edge count; the resident MCP tool must agree.
#[test]
fn test_graph_stats_reconciles_edges_jsonl_when_db_absent() {
    use std::fs;

    let _fx = CwdGraphFixture::new();

    // Fresh-corpus shape: data exists, the DuckDB cache does not.
    fs::write(
        ".vfs/graph/edges.jsonl",
        concat!(
            r#"{"from":"src/gap096_a.rs","to":"src/gap096_b.rs","rel":"imports","provenance":"ast_exact","confidence":1.0}"#,
            "\n",
            r#"{"from":"src/gap096_test.rs","to":"src/gap096_a.rs","rel":"tested_by","provenance":"heuristic","confidence":0.8}"#,
            "\n"
        ),
    )
    .unwrap();
    assert!(!std::path::Path::new(".vfs/graph/graph.db").exists());

    let req = r#"{"jsonrpc":"2.0","id":46,"method":"tools/call","params":{"name":"vfs_graph_stats","arguments":{}}}"#;
    let resp = rpc(req);
    assert!(
        resp.get("error").is_none(),
        "stats on an edges.jsonl-only corpus must not error: {resp}"
    );

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let stats: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(
        stats["total_edges"], 2,
        "edges.jsonl must be reconciled into the answer, not silently dropped: {stats}"
    );

    // The reconcile is write-through: the cache now exists for later calls.
    assert!(std::path::Path::new(".vfs/graph/graph.db").exists());
}

// -------------------------------------------------------------------------
// Unknown method
// -------------------------------------------------------------------------

#[test]
fn test_unknown_method() {
    let resp = rpc(r#"{"jsonrpc":"2.0","id":5,"method":"frobnicate","params":{}}"#);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 5);

    let error = &resp["error"];
    assert_eq!(error["code"], -32601);
    let msg = error["message"]
        .as_str()
        .expect("error message should be a string");
    assert!(
        msg.contains("frobnicate"),
        "message should mention the method"
    );
}

// -------------------------------------------------------------------------
// Unknown tool name
// -------------------------------------------------------------------------

#[test]
fn test_unknown_tool() {
    let req = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"nonexistent_tool","arguments":{}}}"#;
    let resp = rpc(req);

    assert_eq!(resp["error"]["code"], -32603);
}

// -------------------------------------------------------------------------
// Malformed JSON → parse error
// -------------------------------------------------------------------------

#[test]
fn test_parse_error() {
    let resp = rpc(r#"this is not json"#);

    assert_eq!(resp["error"]["code"], -32700);
    assert_eq!(resp["id"], serde_json::Value::Null);
}

// -------------------------------------------------------------------------
// Notification (no id) → no response
// -------------------------------------------------------------------------

#[test]
fn test_notification_no_response() {
    let result = handle_request(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#);
    assert!(result.is_ok());
    assert!(
        result.unwrap().is_none(),
        "notifications should return None"
    );
}

// -------------------------------------------------------------------------
// vfs_set_metadata — set an xattr and verify previous value
// -------------------------------------------------------------------------

#[test]
fn test_set_metadata_roundtrip() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello").unwrap();
    let file_str = "test.txt";

    // Set a new attribute (no previous value).
    let set_req = format!(
        r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"feature","value":"auth-module"}}}}}}"#
    );
    let set_resp = rpc(&set_req);
    let text = set_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");
    assert_eq!(result["success"], true);
    assert!(result["previous_value"].is_null());

    // Overwrite and check the previous value is returned.
    let overwrite_req = format!(
        r#"{{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"feature","value":"entrypoint"}}}}}}"#
    );
    let ov_resp = rpc(&overwrite_req);
    let ov_text = ov_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let ov_result: serde_json::Value =
        serde_json::from_str(ov_text).expect("tool output should be valid JSON");
    assert_eq!(ov_result["success"], true);
    assert_eq!(ov_result["previous_value"], "auth-module");
    assert_eq!(ov_result["value"], "entrypoint");
}

#[test]
fn test_set_metadata_empty_key_rejected() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello").unwrap();
    let file_str = "test.txt";

    let req = format!(
        r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{file_str}","key":"","value":"x"}}}}}}"#
    );
    let resp = rpc(&req);
    assert!(resp.get("error").is_some(), "expected error for empty key");
    assert_eq!(resp["error"]["code"], -32603);
}

// -------------------------------------------------------------------------
// vfs_graph_untested — returns empty list when no graph exists
// -------------------------------------------------------------------------

#[test]
fn test_graph_untested_empty() {
    let _fx = CwdGraphFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"vfs_graph_untested","arguments":{}}}"#;
    let resp = rpc(req);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 10);

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");

    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(result["total"], 0);
    assert_eq!(result["files"], serde_json::json!([]));
}

// -------------------------------------------------------------------------
// vfs_graph_untested — populated graph returns untested files
// -------------------------------------------------------------------------

#[test]
fn test_graph_untested_populated() {
    use hilo_graph::GraphDB;
    use hilo_metadata::inventory::Edge;

    // Build an in-memory graph with:
    // - src/main.go imports pkg/utils.go (imports edge)
    // - src/auth.go imports pkg/crypto.go (imports edge)
    // - src/auth_test.go is tested_by src/auth.go (tested_by edge)
    // Expected: src/main.go is untested (has imports edge, no tested_by edge)
    //           src/auth.go IS tested (has tested_by edge from auth_test.go)
    let db = GraphDB::open(":memory:").unwrap();
    db.insert_edges(&[
        Edge {
            from: "src/main.go".into(),
            to: "pkg/utils.go".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/auth.go".into(),
            to: "pkg/crypto.go".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/auth_test.go".into(),
            to: "src/auth.go".into(),
            rel: "tested_by".into(),
            provenance: "heuristic".into(),
            confidence: 0.8,
            granularity: "file".to_string(),
        },
    ])
    .unwrap();

    let untested = db.untested_files().unwrap();
    assert_eq!(untested.len(), 1);
    assert_eq!(untested[0], "src/main.go");
}

// -------------------------------------------------------------------------
// vfs_graph_module — returns empty when no graph exists
// -------------------------------------------------------------------------

#[test]
fn test_graph_module_empty() {
    let _fx = CwdGraphFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"vfs_graph_module","arguments":{"module_name":"src/auth/"}}}"#;
    let resp = rpc(req);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 11);

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");

    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(result["module"], "src/auth/");
    assert_eq!(result["edges_count"], 0);
    assert_eq!(result["test_coverage_pct"], 0.0);
    assert_eq!(result["files"], serde_json::json!([]));
}

// -------------------------------------------------------------------------
// vfs_graph_module — populated graph returns correct module stats
// -------------------------------------------------------------------------

#[test]
fn test_graph_module_populated() {
    use hilo_graph::GraphDB;
    use hilo_metadata::inventory::Edge;

    // Build an in-memory graph with files in src/auth/ and src/main/:
    //   src/auth/login.go imports pkg/crypto.go
    //   src/auth/session.go imports pkg/crypto.go
    //   src/auth/login_test.go tested_by src/auth/login.go
    //   src/main/server.go imports src/auth/login.go
    let db = GraphDB::open(":memory:").unwrap();
    db.insert_edges(&[
        Edge {
            from: "src/auth/login.go".into(),
            to: "pkg/crypto.go".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/auth/session.go".into(),
            to: "pkg/crypto.go".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/auth/login_test.go".into(),
            to: "src/auth/login.go".into(),
            rel: "tested_by".into(),
            provenance: "heuristic".into(),
            confidence: 0.8,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/main/server.go".into(),
            to: "src/auth/login.go".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
    ])
    .unwrap();

    let stats = db.module_files("src/auth").unwrap();

    // Files in src/auth/: login.go, session.go, login_test.go (3)
    // pkg/crypto.go is NOT in src/auth/ (excluded)
    // src/main/server.go is NOT in src/auth/ (excluded)
    assert_eq!(stats.module, "src/auth");
    assert_eq!(stats.files.len(), 3);
    assert!(stats.files.contains(&"src/auth/login.go".to_string()));
    assert!(stats.files.contains(&"src/auth/session.go".to_string()));
    assert!(stats.files.contains(&"src/auth/login_test.go".to_string()));

    // Edges: login.go→crypto, session.go→crypto, login_test.go→login (3)
    // Plus: server.go→login.go (login.go is "to" but server.go is NOT in src/auth/)
    // The "to" side of the server.go→login edge includes login.go as "to" which IS in src/auth/
    // So: 3 edges with "from" in src/auth/ + 1 edge with "to" in src/auth/ but "from" outside = 4
    assert_eq!(stats.edges_count, 4);

    // Coverage: login.go has tested_by from login_test.go (1 tested / 3 total = 33.3%)
    assert!(
        (stats.test_coverage_pct - 33.3).abs() < 0.1,
        "expected ~33.3% coverage, got {}",
        stats.test_coverage_pct
    );
}

// -------------------------------------------------------------------------
// vfs_graph_search — DF-WARPFS-141: zero-edge parse-cache files are searchable
// -------------------------------------------------------------------------

/// Call `vfs_graph_search` over JSON-RPC. `extra` appends raw JSON fields
/// (e.g. `,"limit":5`).
fn graph_search_rpc(query: &str, extra: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":77,"method":"tools/call","params":{{"name":"vfs_graph_search","arguments":{{"query":"{query}"{extra}}}}}}}"#
    );
    rpc(&req)
}

#[test]
fn test_graph_search_finds_zero_edge_symbol_from_warm_parse_cache() {
    use hilo_metadata::inventory::Edge;

    // DF-WARPFS-141: the graph DB stores only edge ENDPOINTS, so a file
    // nothing imports (math.py here) never became a search document and
    // `vfs_graph_search zebra_quicksort` answered {"results":[],"total":0}
    // while the CLI — which feeds warm's parse-cache zero-edge keys into
    // `extra_documents` — found it on the same corpus and binary. The tool
    // must consume the same cache through the same shared loader.
    //
    // The fixture simulates a warmed workspace the way `hilo graph warm`
    // leaves it: graph.db with the import edges, plus
    // `.vfs/graph/.parse_cache.json` keying EVERY discovered file
    // (repo-relative paths), zero-edge ones included. main.py is the only
    // edge endpoint; math.py and constants.py exist only as cache keys.
    let _fx = CwdGraphFixture::new();
    std::fs::write(
        "math.py",
        "def zebra_quicksort(items):\n    return sorted(items)\n",
    )
    .unwrap();
    std::fs::write("constants.py", "TIMEOUT_GRACE_MS = 750\n").unwrap();
    std::fs::write(
        "main.py",
        "from constants import TIMEOUT_GRACE_MS\n\nprint(TIMEOUT_GRACE_MS)\n",
    )
    .unwrap();
    {
        let db = CwdGraphFixture::graph_db(&_fx);
        db.insert_edges(&[Edge {
            from: "main.py".into(),
            to: "pkg:constants".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        }])
        .unwrap();
    }
    let cache = serde_json::json!({
        "math.py": {"m": 1u64, "s": 55u64, "edges": []},
        "constants.py": {"m": 1u64, "s": 25u64, "edges": []},
        "main.py": {"m": 1u64, "s": 66u64, "edges": [
            {"from": "main.py", "to": "pkg:constants", "rel": "imports",
             "provenance": "ast_exact", "confidence": 1.0}
        ]}
    });
    std::fs::write(
        ".vfs/graph/.parse_cache.json",
        serde_json::to_string(&cache).unwrap(),
    )
    .unwrap();

    let resp = graph_search_rpc("zebra_quicksort", "");
    assert!(
        resp.get("error").is_none(),
        "search on a warmed zero-edge corpus must not error: {resp}"
    );
    let payload = tool_payload(&resp);
    let hits = payload["results"]
        .as_array()
        .expect("vfs_graph_search payload should carry a results array");
    assert!(
        hits.iter().any(|r| r["file_path"] == "math.py"),
        "the zero-edge file's def symbol must be found via the parse cache: {payload}"
    );

    // Negative premise: the hit came FROM the parse-cache feed. Remove the
    // cache and math.py is no longer a corpus document — the identical
    // query must go back to the DF-WARPFS-141 defect shape (no math.py
    // hit), proving the positive arm did not pass for some other reason
    // (graph endpoints, path tokens, or a stale db).
    std::fs::remove_file(".vfs/graph/.parse_cache.json").unwrap();
    let resp = graph_search_rpc("zebra_quicksort", "");
    let payload = tool_payload(&resp);
    let hits = payload["results"].as_array().unwrap();
    assert!(
        !hits.iter().any(|r| r["file_path"] == "math.py"),
        "without the parse cache the zero-edge file must be invisible again (pre-fix defect shape): {payload}"
    );
}

// -------------------------------------------------------------------------
// vfs_backend_status — returns backend info for a local file
// -------------------------------------------------------------------------

#[test]
fn test_backend_status_local() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello").unwrap();
    let file_str = "test.txt";

    let req = format!(
        r#"{{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{{"name":"vfs_backend_status","arguments":{{"path":"{file_str}"}}}}}}"#
    );
    let resp = rpc(&req);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 20);

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(result["backend"], "local-only");
    assert_eq!(result["cache_hit"], true);
    assert!(result["cache_path"].is_null());
    assert!(result["remote_url"].is_null());
    assert_eq!(
        result["last_synced"],
        "not applicable (unmanaged local path)"
    );
    assert_eq!(result["managed"], false);
}

// -------------------------------------------------------------------------
// vfs_backend_status — nonexistent file returns not-found sync status
// -------------------------------------------------------------------------

#[test]
fn test_backend_status_nonexistent() {
    // DF-WARPFS-139: relative in-workspace missing path keeps the
    // "not found on disk" contract; absolute paths outside the tree are
    // confinement rejections now.
    let _fx = CwdFileFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"vfs_backend_status","arguments":{"path":"nonexistent/hilo-file-xyz"}}}"#;
    let resp = rpc(req);

    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 21);

    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let result: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");

    assert_eq!(result["backend"], "local-only");
    assert_eq!(result["cache_hit"], false);
    assert_eq!(result["last_synced"], "not found on disk (unmanaged path)");
}

// -------------------------------------------------------------------------
// vfs_graph_impact — REV-WARPFS-7: MCP answers with the CLI's review set
// -------------------------------------------------------------------------

/// REV-WARPFS-7: `vfs_graph_impact` must return the SAME review set the CLI
/// `hilo graph impact` prints for the same file and `--max-depth`, not just
/// the reverse-only dependent half.
///
/// The defect shape: the CLI runs `review_or_parse` (GAP-117 review set —
/// subject, dependents, and the bounded forward/reverse neighbourhood), while
/// MCP ran `impact_or_parse` (reverse BFS only). On a Rust-style corpus,
/// where every import lands on `pkg:<crate>` nodes, MCP answered
/// `{"dependents":[],"total":0}` while the same binary's CLI printed rows —
/// an agent via MCP got the misleading half of the answer.
///
/// The corpus mirrors the warm-built graph exactly: edges are derived by the
/// REAL parser (`hilo_graph::Parser`) from the same files on disk, so both
/// surfaces see byte-identical edge sets without duplicating parser logic
/// in the test. The fixture files are laid out so the review set carries a
/// row of every scope the CLI labels:
/// - `self`:       `src/core.rs` (the queried file, depth 0);
/// - `file`:       `src/api.rs`  (real file edge `api.rs → core.rs`, depth 1);
/// - `dependency`: `src/helper.rs` (forward edge `core.rs → helper.rs`);
/// - `link`:       `src/handler.rs` (two reverse hops off the forward walk:
///   `core.rs ← api.rs ← handler.rs`);
/// - `crate`:      `tests/core_test.rs → pkg:mylib` (pkg-only, max-depth 2).
#[test]
fn mcp_graph_impact_matches_cli_review_set_on_mixed_corpus() {
    use hilo_graph::{
        Language, Parser, SCOPE_CRATE, SCOPE_DEPENDENCY, SCOPE_FILE, SCOPE_LINK, SCOPE_SELF,
    };
    use hilo_metadata::inventory::Edge;

    let _fx = CwdGraphFixture::new();

    // The corpus on disk. Real files, so the JIT/parse paths see them too.
    std::fs::create_dir_all("src").unwrap();
    std::fs::create_dir_all("tests").unwrap();
    // GAP-043 rust module resolution needs a Cargo package root: without a
    // Cargo.toml the parser falls back to pkg: edges for `use crate::…`.
    std::fs::write(
        "Cargo.toml",
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        "src/lib.rs",
        "pub mod api;\npub mod core;\npub mod handler;\npub mod helper;\n",
    )
    .unwrap();
    std::fs::write(
        "src/core.rs",
        "use crate::helper;\npub fn magic() -> u32 {\n    helper::join()\n}\n",
    )
    .unwrap();
    std::fs::write("src/helper.rs", "pub fn join() -> u32 {\n    42\n}\n").unwrap();
    std::fs::write(
        "src/api.rs",
        "use crate::core;\npub fn call() -> u32 {\n    core::magic()\n}\n",
    )
    .unwrap();
    std::fs::write(
        "src/handler.rs",
        "use crate::api;\npub fn handle() -> u32 {\n    api::call()\n}\n",
    )
    .unwrap();
    std::fs::write(
        "tests/core_test.rs",
        "use mylib::core;\n#[test]\nfn t() {\n    assert_eq!(core::magic(), 42);\n}\n",
    )
    .unwrap();

    // Derive the edges the way `graph warm` does: parse every file with the
    // shared parser and insert what it emits. No hand-written edge fixture —
    // a stale hand copy is exactly how CLI and MCP drift apart.
    let files = [
        "src/lib.rs",
        "src/core.rs",
        "src/helper.rs",
        "src/api.rs",
        "src/handler.rs",
        "tests/core_test.rs",
    ];
    let mut edges: Vec<Edge> = Vec::new();
    for f in files {
        let source = std::fs::read_to_string(f).unwrap();
        let mut parser = Parser::for_language(Language::Rust).unwrap();
        edges.extend(parser.parse_imports(f, &source).unwrap());
    }
    // Premise: the corpus really carries a file→file edge (api → core) AND
    // a pkg-only edge (test → pkg:mylib) — the mixed shape the parity fix
    // is about. If the parser stops emitting either, this test's subject
    // has drifted and the assertions below would be vacuous.
    assert!(
        edges
            .iter()
            .any(|e| e.from == "src/api.rs" && e.to == "src/core.rs"),
        "premise: parser must emit a real file edge src/api.rs → src/core.rs, got: {edges:?}"
    );
    assert!(
        edges
            .iter()
            .any(|e| e.from == "tests/core_test.rs" && e.to == "pkg:mylib"),
        "premise: parser must emit a pkg-only edge tests/core_test.rs → pkg:mylib, got: {edges:?}"
    );
    {
        let db = CwdGraphFixture::graph_db(&_fx);
        db.insert_edges(&edges).unwrap();
    }

    // MCP arm: the tool under fix.
    let req = r#"{"jsonrpc":"2.0","id":90,"method":"tools/call","params":{"name":"vfs_graph_impact","arguments":{"path":"src/core.rs","max_depth":1}}}"#;
    let resp = rpc(req);
    assert!(
        resp.get("error").is_none(),
        "vfs_graph_impact must not error on the parity corpus: {resp}"
    );
    let payload = tool_payload(&resp);

    let review = payload["review_set"]
        .as_array()
        .expect("response must carry a review_set array (REV-WARPFS-7 shape)");
    let find = |p: &str| {
        review
            .iter()
            .find(|r| r["path"] == p)
            .unwrap_or_else(|| panic!("{p} missing from review_set: {payload}"))
    };

    // The subject leads, with the CLI's self row.
    let self_row = find("src/core.rs");
    assert_eq!(self_row["scope"], SCOPE_SELF, "{payload}");
    assert_eq!(self_row["depth"], 0, "{payload}");

    // Real file edge → the CLI's file scope, depth 1.
    assert_eq!(find("src/api.rs")["scope"], SCOPE_FILE, "{payload}");

    // Forward edge → the CLI's dependency scope.
    assert_eq!(
        find("src/helper.rs")["scope"],
        SCOPE_DEPENDENCY,
        "{payload}"
    );

    // Two reverse hops off the forward walk → the CLI's link scope.
    assert_eq!(find("src/handler.rs")["scope"], SCOPE_LINK, "{payload}");

    // The dependents array must match the CLI's reverse-only dependent set,
    // including direct file dependents at max_depth 1.
    let dependents = payload["dependents"]
        .as_array()
        .expect("response must carry a dependents array");
    let dependent_paths: std::collections::BTreeSet<_> = dependents
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        dependent_paths,
        ["src/api.rs"].into_iter().collect(),
        "dependents must contain the CLI's reverse dependent set at max_depth 1: {payload}"
    );
    assert!(
        !review.iter().any(|r| r["path"] == "tests/core_test.rs"),
        "max_depth 1 must not surface the pkg-only test edge: {payload}"
    );

    let unique_paths: std::collections::BTreeSet<_> = dependents
        .iter()
        .chain(review.iter())
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        payload["total"].as_u64().unwrap(),
        unique_paths.len() as u64,
        "total must count unique returned rows, not overlapping array entries: {payload}"
    );

    // max_depth 2: the pkg-only crate row appears, exactly as the CLI
    // prints it (scope=crate via pkg:mylib at depth 2).
    let req2 = r#"{"jsonrpc":"2.0","id":91,"method":"tools/call","params":{"name":"vfs_graph_impact","arguments":{"path":"src/core.rs","max_depth":2}}}"#;
    let resp2 = rpc(req2);
    let payload2 = tool_payload(&resp2);
    let review2 = payload2["review_set"].as_array().unwrap();
    let crate_row = review2
        .iter()
        .find(|r| r["path"] == "tests/core_test.rs")
        .unwrap_or_else(|| panic!("max-depth 2 must surface the pkg-only test row: {payload2}"));
    assert_eq!(crate_row["scope"], SCOPE_CRATE, "{payload2}");
    assert_eq!(crate_row["depth"], 2, "{payload2}");
    let dependents2 = payload2["dependents"].as_array().unwrap();
    let dependent_paths2: std::collections::BTreeSet<_> = dependents2
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    let review_paths2: std::collections::BTreeSet<_> = review2
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(
        dependent_paths2
            .iter()
            .any(|path| review_paths2.contains(path)),
        "max_depth 2 fixture must exercise overlap between dependents and review_set: {payload2}"
    );
    let unique_paths2: std::collections::BTreeSet<_> = dependents2
        .iter()
        .chain(review2.iter())
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(
        unique_paths2.len() < dependents2.len() + review2.len(),
        "max_depth 2 fixture must prove the union deduplicates overlapping rows: {payload2}"
    );
    assert_eq!(
        payload2["total"].as_u64().unwrap(),
        unique_paths2.len() as u64,
        "max_depth 2 total must count unique returned paths: {payload2}"
    );
    assert_eq!(
        payload2["total"].as_u64().unwrap(),
        review2.len() as u64,
        "max_depth 2 total must match the CLI review-set cardinality: {payload2}"
    );

    // CLI arm — the same review rows the CLI's JSON view prints for the
    // same file and depth. `GraphDB::open` against the fixture's db is the
    // exact library call `hilo graph impact --format json` serializes
    // (main.rs: GraphDB::open_read_only → review_or_parse → ImpactResult
    // {total: files.len(), files}), so parity here IS CLI parity.
    let db = hilo_graph::GraphDB::open(".vfs/graph/graph.db").unwrap();
    let cli_dependents = db.impact_or_parse("src/core.rs", 1).unwrap();
    let cli_dependent_paths: std::collections::BTreeSet<_> =
        cli_dependents.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(
        dependent_paths, cli_dependent_paths,
        "MCP dependents must match the CLI reverse dependent set"
    );
    let cli_rows = db.review_or_parse("src/core.rs", 1).unwrap();
    let cli_json = serde_json::to_value(&hilo_graph::ImpactResult {
        subject: "src/core.rs".into(),
        total: cli_rows.len(),
        files: cli_rows,
    })
    .unwrap();
    let cli_files = cli_json["files"].as_array().unwrap();
    assert_eq!(
        review.len(),
        cli_files.len(),
        "MCP review_set must have exactly the CLI's row count: mcp={review:?} cli={cli_files:?}"
    );
    for (mcp_row, cli_row) in review.iter().zip(cli_files.iter()) {
        assert_eq!(
            mcp_row["path"], cli_row["path"],
            "row-for-row parity with the CLI review set: mcp={review:?} cli={cli_files:?}"
        );
        assert_eq!(mcp_row["scope"], cli_row["scope"], "{cli_row}");
        assert_eq!(mcp_row["relation"], cli_row["relation"], "{cli_row}");
        assert_eq!(mcp_row["depth"], cli_row["depth"], "{cli_row}");
    }
}

#[test]
fn test_backend_surfaces_follow_mounts_yaml_and_never_fake_sync() {
    let _guard = cwd_test_lock().lock().unwrap();
    let previous = std::env::current_dir().unwrap();
    let _restore = RestoreCwd(previous);
    let root = tempfile::TempDir::new().unwrap();
    std::env::set_current_dir(root.path()).unwrap();
    std::fs::create_dir_all(".vfs/backends").unwrap();
    std::fs::create_dir_all("s3data/src").unwrap();
    std::fs::write("s3data/src/main.rs", "fn main() {}\n").unwrap();
    std::fs::write(
        ".vfs/backends/mounts.yaml",
        "- name: dog\n  type: s3\n  bucket: hilo-s3-dogfood\n  prefix: dog/\n  at: /s3data\n  tool: native\n  mode: mirror\n",
    )
    .unwrap();

    let status_req = r#"{"jsonrpc":"2.0","id":24,"method":"tools/call","params":{"name":"vfs_backend_status","arguments":{"path":"s3data/src/main.rs"}}}"#;
    let status = rpc(status_req);
    let text = status["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["backend"], "s3");
    assert_eq!(result["remote_url"], "s3://hilo-s3-dogfood/dog/");
    assert_eq!(result["cache_hit"], true);
    assert_ne!(result["last_synced"], "synced");

    let resolve_req = r#"{"jsonrpc":"2.0","id":25,"method":"tools/call","params":{"name":"vfs_resolve_path","arguments":{"path":"s3data/src/main.rs"}}}"#;
    let resolved = rpc(resolve_req);
    let text = resolved["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["backend"], "s3");
    assert_eq!(result["remote_url"], "s3://hilo-s3-dogfood/dog/");

    let sync_req = r#"{"jsonrpc":"2.0","id":26,"method":"tools/call","params":{"name":"vfs_sync_backend","arguments":{"path":"s3data/src/main.rs"}}}"#;
    let sync = rpc(sync_req);
    assert!(
        sync.get("error").is_some(),
        "sync must execute or return an error, never fake success: {sync}"
    );

    std::fs::write(
        ".vfs/backends/mounts.yaml",
        "- name: checkout\n  type: local\n  prefix: s3data\n  at: /s3data\n  tool: native\n  mode: mirror\n",
    )
    .unwrap();
    let changed = rpc(status_req);
    let text = changed["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["backend"], "local");
    assert!(result["remote_url"].is_null());
}

// -------------------------------------------------------------------------
// vfs_sync_backend — local file reports synced
// -------------------------------------------------------------------------

#[test]
fn test_sync_backend_local() {
    use std::fs;

    // DF-WARPFS-139: confined tools — fixture workspace + relative path.
    let _fx = CwdFileFixture::new();
    fs::write("test.txt", "hello").unwrap();
    let file_str = "test.txt";

    let req = format!(
        r#"{{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{{"name":"vfs_sync_backend","arguments":{{"path":"{file_str}"}}}}}}"#
    );
    let resp = rpc(&req);

    assert!(
        resp.get("error").is_some(),
        "unmanaged local paths must not report a fake sync: {resp}"
    );
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("backend sync is not supported"));
}

// -------------------------------------------------------------------------
// vfs_sync_backend — nonexistent file reports error
// -------------------------------------------------------------------------

#[test]
fn test_sync_backend_nonexistent() {
    // DF-WARPFS-139: relative in-workspace missing path keeps the
    // "backend sync is not supported" contract; absolute paths outside the
    // tree are confinement rejections now.
    let _fx = CwdFileFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"vfs_sync_backend","arguments":{"path":"nonexistent/hilo-file-xyz"}}}"#;
    let resp = rpc(req);

    assert!(resp.get("error").is_some());
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("backend sync is not supported"));
}

// -------------------------------------------------------------------------
// vfs_workspace_ephemeral — builtin catalog finds target/ files (spec §10)
// -------------------------------------------------------------------------
//
// The tools resolve the workspace root from the process CWD (cargo test runs
// with CWD = the hilo-mcp crate root). `target/` matches the built-in
// ephemeral catalog, so a marker file under hilo-mcp/target/ is classified
// ephemeral without touching any global state. Each test uses its own marker
// file so parallel execution cannot interleave.

#[test]
fn test_workspace_ephemeral_lists_target_files() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    // Per-test subdirectory under target/ so parallel tests cannot delete
    // each other's markers (target/ itself is the shared builtin-catalog hit).
    let dir = std::path::Path::new("target").join("mcp-eph");
    fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("mcp-ephemeral-test.bin");
    fs::write(&marker, b"hello").unwrap();

    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_workspace_ephemeral","arguments":{"path":"target"}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();

    let entries = result["entries"].as_array().unwrap();
    let entry = entries
        .iter()
        .find(|e| {
            e["path"]
                .as_str()
                .unwrap()
                .ends_with("mcp-ephemeral-test.bin")
        })
        .expect("marker file should be listed as ephemeral");
    assert_eq!(entry["size"], 5);
    assert!(entry["reason"].is_string());
    assert!(result["total_bytes"].as_u64().unwrap() >= 5);

    fs::remove_dir_all(&dir).ok();
}

// -------------------------------------------------------------------------
// vfs_workspace_wipe — dry_run default plans; dry_run=false deletes (spec §10)
// -------------------------------------------------------------------------

#[test]
fn test_workspace_wipe_dry_run_then_apply() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    let dir = std::path::Path::new("target").join("mcp-wipe");
    fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("mcp-wipe-test.bin");
    fs::write(&marker, b"data").unwrap();

    // Default dry_run=true: planned only, file must survive.
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_workspace_wipe","arguments":{"path":"target"}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    let planned = result["removed"].as_array().unwrap();
    assert!(planned
        .iter()
        .any(|r| r["path"].as_str().unwrap().ends_with("mcp-wipe-test.bin")));
    assert!(result["freed_bytes"].as_u64().unwrap() >= 4);
    assert!(marker.exists(), "dry-run must not delete");

    // DF-WARPFS-105: the response echoes the resolved mode, so a consumer can
    // tell a PLAN from an EXECUTION without remembering what it sent.
    assert_eq!(
        result["dry_run"], true,
        "default args must echo dry_run:true (plan)"
    );
    assert!(
        result["removed_count"].as_u64().unwrap() >= 1,
        "removed_count (total) must be present on a plan"
    );
    assert!(
        result.get("removed_truncated").is_some(),
        "removed_truncated must be present unconditionally (state-independent output)"
    );

    // dry_run=false: delete and report freed bytes.
    let req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"vfs_workspace_wipe","arguments":{"path":"target","dry_run":false}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    let removed = result["removed"].as_array().unwrap();
    assert!(removed
        .iter()
        .any(|r| r["path"].as_str().unwrap().ends_with("mcp-wipe-test.bin")));
    assert_eq!(
        result["dry_run"], false,
        "explicit dry_run:false must echo dry_run:false (execution)"
    );
    assert!(
        result["removed_count"].as_u64().unwrap() >= 1,
        "removed_count (total) must be present on an apply"
    );
    assert!(!marker.exists(), "apply must delete the ephemeral file");

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_workspace_wipe_removed_capped_at_200_with_truncation_flag() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    // Fresh fixture dir (wiped first) so the counts below are exact and
    // immune to ambient litter under target/.
    let dir = std::path::Path::new("target").join("mcp-wipe-trunc");
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    const TOTAL: usize = 210; // > REMOVED_CAP (200)
    const PAYLOAD: &[u8] = b"trunc-payload"; // 13 bytes each
    for i in 0..TOTAL {
        fs::write(dir.join(format!("trunc-{i:03}.bin")), PAYLOAD).unwrap();
    }

    // Plan (default dry_run) limited to the fixture subtree so the scan sees
    // exactly TOTAL entries.
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_workspace_wipe","arguments":{"path":"target/mcp-wipe-trunc"}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();

    // Totals stay whole: removed_count and freed_bytes count ALL entries,
    // even though the array is capped.
    assert_eq!(result["removed_count"].as_u64().unwrap(), TOTAL as u64);
    assert_eq!(
        result["freed_bytes"].as_u64().unwrap(),
        (TOTAL * PAYLOAD.len()) as u64
    );
    let removed = result["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 200, "removed[] must cap at 200 entries");
    assert_eq!(result["removed_truncated"], true);
    assert_eq!(result["dry_run"], true, "default args plan (dry_run echo)");

    // Control: an under-cap scan carries removed_truncated:false — the field
    // is unconditional so probes are deterministic.
    for i in 10..TOTAL {
        fs::remove_file(dir.join(format!("trunc-{i:03}.bin"))).unwrap();
    }
    let req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"vfs_workspace_wipe","arguments":{"path":"target/mcp-wipe-trunc"}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["removed_count"].as_u64().unwrap(), 10);
    assert_eq!(result["removed"].as_array().unwrap().len(), 10);
    assert_eq!(result["removed_truncated"], false);

    // Apply-phase echo: explicit dry_run:false echoes false and deletes.
    let req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"vfs_workspace_wipe","arguments":{"path":"target/mcp-wipe-trunc","dry_run":false}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["dry_run"], false);
    assert_eq!(result["removed_count"].as_u64().unwrap(), 10);
    assert!(
        fs::read_dir(&dir).unwrap().next().is_none(),
        "apply must delete the remaining fixture files"
    );

    fs::remove_dir_all(&dir).ok();
}

// -------------------------------------------------------------------------
// vfs_sync_backend — ignore-aware (spec §10): ignored paths skip the sync
// -------------------------------------------------------------------------

#[test]
fn test_sync_backend_ignored_path_reports_skipped() {
    let _guard = cwd_test_lock().lock().unwrap();
    // target/ is in the built-in ignore catalog: a path under it is
    // local-only and reports skipped_ignored instead of transferring.
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_sync_backend","arguments":{"path":"target/mcp-sync-ignored.bin"}}}"#;
    let resp = rpc(req);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["synced_files"], 0);
    assert_eq!(result["skipped_ignored"], 1);
    assert_eq!(result["errors"].as_array().unwrap().len(), 0);
}

#[test]
fn test_sync_backend_normal_path_errors_instead_of_faking_sync() {
    let _guard = cwd_test_lock().lock().unwrap();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_sync_backend","arguments":{"path":"src/lib.rs"}}}"#;
    let resp = rpc(req);
    assert!(
        resp.get("error").is_some(),
        "unexpected fake success: {resp}"
    );
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("backend sync is not supported"));
}

// -------------------------------------------------------------------------
// vfs_graph_related — GAP-062
// -------------------------------------------------------------------------
//
// The graph tools resolve `GRAPH_DB_PATH` (`.vfs/graph/graph.db`) relative to
// the process CWD. These tests therefore run inside a throwaway CWD while
// holding `cwd_test_lock`, which keeps the crate directory clean AND keeps a
// populated fixture graph from leaking into the sibling "empty graph" tests
// (`test_graph_stats_empty` / `test_graph_untested_empty` /
// `test_graph_module_empty`), which assert exact zeroed results.

/// Test CWD fixture: an isolated directory with an empty `.vfs/graph/`.
struct CwdGraphFixture {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev_cwd: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl CwdGraphFixture {
    fn new() -> Self {
        let guard = cwd_test_lock().lock().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        std::fs::create_dir_all(".vfs/graph").unwrap();
        Self {
            _guard: guard,
            prev_cwd,
            _dir: dir,
        }
    }

    /// Open the fixture graph DB at the same relative path the tools use.
    fn graph_db(&self) -> hilo_graph::GraphDB {
        hilo_graph::GraphDB::open(".vfs/graph/graph.db").unwrap()
    }
}

impl Drop for CwdGraphFixture {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.prev_cwd).ok();
    }
}

/// Call `vfs_graph_related` over JSON-RPC. `extra` appends raw JSON fields
/// (e.g. `,"direction":"reverse"`).
fn graph_related_rpc(path: &str, extra: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":41,"method":"tools/call","params":{{"name":"vfs_graph_related","arguments":{{"path":"{path}"{extra}}}}}}}"#
    );
    rpc(&req)
}

/// CWD fixture for the filesystem tools (DF-WARPFS-139).
///
/// MCP tool paths are confined to the workspace root (the process CWD), so
/// tests that exercise those tools must chdir into a throwaway directory and
/// address their files with RELATIVE paths — an absolute TempDir path outside
/// the CWD is now (correctly) rejected as an escape.
struct CwdFileFixture {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev_cwd: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl CwdFileFixture {
    fn new() -> Self {
        let guard = cwd_test_lock().lock().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        Self {
            _guard: guard,
            prev_cwd,
            _dir: dir,
        }
    }
}

impl Drop for CwdFileFixture {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.prev_cwd).ok();
    }
}

/// Extract the edge array from a successful `vfs_graph_related` result.
fn related_edges(resp: &serde_json::Value) -> Vec<serde_json::Value> {
    assert!(
        resp.get("error").is_none(),
        "expected a result, got JSON-RPC error: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    let parsed: serde_json::Value =
        serde_json::from_str(text).expect("tool output should be valid JSON");
    parsed
        .as_array()
        .expect("vfs_graph_related result should be an array")
        .clone()
}

/// A path that is neither in the graph nor on disk must fail loudly
/// (JSON-RPC -32603, "is not in the graph") — not return `[]`, which is
/// indistinguishable from a real node with no matching edges.
#[test]
fn test_graph_related_unknown_path_is_loud_error() {
    let _fx = CwdGraphFixture::new();

    // Exact, ./-prefixed, and absolute spellings all miss both disk and graph.
    for path in [
        "no/such/file_gap062.rs",
        "./no/such/file_gap062.rs",
        "/no/such/file_gap062.rs",
    ] {
        let resp = graph_related_rpc(path, "");
        assert!(
            resp.get("result").is_none(),
            "absent path {path} must not produce a result: {resp}"
        );
        assert_eq!(
            resp["error"]["code"], -32603,
            "absent path {path} must be a -32603 error: {resp}"
        );
        let msg = resp["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("is not in the graph"),
            "absent path {path} message should contain 'is not in the graph', got: {msg}"
        );
    }

    // Reverse direction honours the same contract.
    let resp = graph_related_rpc("no/such/file_gap062.rs", r#","direction":"reverse""#);
    assert!(resp.get("result").is_none(), "unexpected result: {resp}");
    assert_eq!(resp["error"]["code"], -32603);
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap_or("")
        .contains("is not in the graph"));
}

/// Real graph nodes keep answering — including via the normalized spellings
/// the candidate resolver has always supported — and a node with no matching
/// edges stays a valid empty array rather than an error.
#[test]
fn test_graph_related_resolves_nodes_and_keeps_valid_empty_results() {
    use hilo_metadata::inventory::Edge;

    let fx = CwdGraphFixture::new();
    let db = fx.graph_db();
    db.insert_edges(&[
        Edge {
            from: "src/gap062_a.rs".into(),
            to: "src/gap062_b.rs".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        },
        Edge {
            from: "src/gap062_test.rs".into(),
            to: "src/gap062_a.rs".into(),
            rel: "tested_by".into(),
            provenance: "heuristic".into(),
            confidence: 0.8,
            granularity: "file".to_string(),
        },
    ])
    .unwrap();
    drop(db);

    // Exact, ./-prefixed, and leading-slash spellings all resolve to the
    // cached node's outgoing edge (existing prefix-normalization behavior).
    for path in ["src/gap062_a.rs", "./src/gap062_a.rs", "/src/gap062_a.rs"] {
        let resp = graph_related_rpc(path, "");
        let edges = related_edges(&resp);
        assert_eq!(edges.len(), 1, "path {path} should resolve: {resp}");
        assert_eq!(edges[0]["to"], "src/gap062_b.rs");
        assert_eq!(edges[0]["relation"], "imports");
    }

    // Relation + direction filters still plumb through to the graph query.
    let resp = graph_related_rpc(
        "src/gap062_a.rs",
        r#","direction":"reverse","relation":"tested_by""#,
    );
    let edges = related_edges(&resp);
    assert_eq!(edges.len(), 1, "reverse tested_by should resolve: {resp}");
    assert_eq!(edges[0]["from"], "src/gap062_test.rs");

    // A node that IS in the graph with zero matching edges → empty array.
    let resp = graph_related_rpc("src/gap062_b.rs", "");
    assert!(
        resp.get("error").is_none(),
        "an in-graph node must never error: {resp}"
    );
    assert_eq!(related_edges(&resp).len(), 0);
}

/// JIT: a real source file not yet cached is parsed on the fly and answers.
#[test]
fn test_graph_related_jit_parses_uncached_source_file() {
    use std::fs;

    let _fx = CwdGraphFixture::new();

    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("gap062_jit.go");
    fs::write(
        &file,
        "package main\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n\nfunc main() {\n\tfmt.Println(os.Args)\n}\n",
    )
    .unwrap();
    let path = file.to_str().unwrap();

    let resp = graph_related_rpc(path, "");
    let edges = related_edges(&resp);
    assert_eq!(
        edges.len(),
        2,
        "JIT parse of a Go file with two imports should yield two edges: {resp}"
    );
    assert!(edges.iter().all(|e| e["relation"] == "imports"));
    assert!(edges.iter().all(|e| e["from"].as_str().unwrap() == path));
}

// -------------------------------------------------------------------------
// vfs_list_directory — DF-WARPFS-41: silent-empty on populated dirs
// -------------------------------------------------------------------------

/// Call `vfs_list_directory` over JSON-RPC and return the full response.
fn list_dir_rpc(path: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_list_directory","arguments":{{"path":"{path}"}}}}}}"#
    );
    rpc(&req)
}

#[test]
fn test_list_directory_lists_populated_local_dir() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    // Fixture manifest: the tool requires a manifest to load (any manifest
    // works — the fallback path is what we exercise here).
    let dir = tempfile::TempDir::new().unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let _prev = RestoreCwd(prev_cwd);
    fs::write(
        dir.path().join("manifest.yaml"),
        "project:\n  name: \"t\"\n",
    )
    .unwrap();

    let sub = dir.path().join("populated");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("alpha.bin"), b"a").unwrap();
    fs::create_dir_all(sub.join("beta_dir")).unwrap();

    // DF-WARPFS-139: tool paths are confined to the workspace root, so the
    // populated dir is addressed relatively (an absolute TempDir path is a
    // confinement rejection now). Must still return entries (was
    // silent-empty pre-DF-WARPFS-41).
    let resp = list_dir_rpc("populated");
    assert!(
        resp.get("error").is_none(),
        "populated dir must not error: {resp}"
    );
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["name"] == "alpha.bin" && e["type"] == "file"),
        "alpha.bin missing from entries: {text}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["name"] == "beta_dir" && e["type"] == "directory"),
        "beta_dir missing from entries: {text}"
    );
    assert_eq!(result["total"], entries.len());
    assert_eq!(result["total"], 2);
}

#[test]
fn test_list_directory_error_on_nonexistent_and_file() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    let dir = tempfile::TempDir::new().unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let _prev = RestoreCwd(prev_cwd);
    fs::write(
        dir.path().join("manifest.yaml"),
        "project:\n  name: \"t\"\n",
    )
    .unwrap();

    // Nonexistent path: explicit error, never silent-empty.
    // DF-WARPFS-139: addressed relatively — the path is confined to the
    // workspace root now.
    let resp = list_dir_rpc("no_such_dir_41");
    let err = resp
        .get("error")
        .unwrap_or_else(|| panic!("nonexistent path must return a JSON-RPC error, got: {resp}"));
    assert!(
        err["message"].as_str().unwrap().contains("does not exist"),
        "error should name the problem: {err}"
    );

    // File (not a directory): explicit error, never silent-empty.
    // DF-WARPFS-139: addressed relatively.
    let file = dir.path().join("plain_file.txt");
    fs::write(&file, b"x").unwrap();
    let resp = list_dir_rpc("plain_file.txt");
    let err = resp
        .get("error")
        .unwrap_or_else(|| panic!("file path must return a JSON-RPC error, got: {resp}"));
    assert!(
        err["message"].as_str().unwrap().contains("not a directory"),
        "error should say not a directory: {err}"
    );
}

#[test]
fn test_list_directory_dot_and_root_still_populate() {
    let _guard = cwd_test_lock().lock().unwrap();
    use std::fs;

    let dir = tempfile::TempDir::new().unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let _prev = RestoreCwd(prev_cwd);
    fs::write(
        dir.path().join("manifest.yaml"),
        "project:\n  name: \"t\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("marker.txt"), b"m").unwrap();

    // "." was one of the silent-empty shapes in the dogfood run.
    let resp = list_dir_rpc(".");
    assert!(resp.get("error").is_none(), "`.` must not error: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["name"] == "manifest.yaml"),
        "manifest.yaml should be listed for `.`: {text}"
    );

    // "/" must still populate (pre-fix special case preserved).
    let resp = list_dir_rpc("/");
    assert!(resp.get("error").is_none(), "`/` must not error: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert!(
        !entries.is_empty(),
        "`/` must still fall back to the CWD listing: {text}"
    );
}

// =========================================================================
// DF-WARPFS-139 — workspace confinement of the MCP filesystem surface
// =========================================================================
//
// The MCP server is agent-facing: every path argument that reaches the
// filesystem must resolve INSIDE the workspace root. Dogfood run 40 proved
// the open surface (vfs_get_metadata{"/etc/passwd"} returned real host
// metadata; vfs_list_directory{"/home/kara"} listed 1129 home entries).
// Each read/list/write path tool gets both rejection arms: an out-of-tree
// ABSOLUTE path and a RELATIVE '..' escape. In-tree requests stay green.

/// Extract the tool-level JSON payload from a tools/call response.
fn tool_payload(resp: &serde_json::Value) -> serde_json::Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("content[0].text should be a string");
    serde_json::from_str(text).expect("tool output should be valid JSON")
}

/// `path` must be rejected with an error that names the workspace root.
fn assert_confinement_error(resp: &serde_json::Value, path: &str) {
    let err = resp
        .get("error")
        .unwrap_or_else(|| panic!("path '{path}' must be rejected, got: {resp}"));
    let message = err["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("path escapes the workspace"),
        "rejection of '{path}' must name the escape, got: {message}"
    );
    assert!(
        message.contains("workspace root"),
        "rejection of '{path}' must name the workspace root, got: {message}"
    );
}

fn escape_paths() -> Vec<String> {
    vec![
        "/etc/passwd".to_string(),
        "../outside_df139.txt".to_string(),
        "sub/../../../etc/passwd".to_string(),
    ]
}

#[test]
fn test_confinement_get_metadata_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_get_metadata","arguments":{{"path":"{path}"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }

    // In-tree paths still work.
    std::fs::write("in_tree_df139.txt", b"x").unwrap();
    let resp = rpc(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"vfs_get_metadata","arguments":{"path":"in_tree_df139.txt"}}}"#,
    );
    assert!(
        resp.get("error").is_none(),
        "in-tree read must work: {resp}"
    );
    assert_eq!(tool_payload(&resp)["size"], 1);
}

#[test]
fn test_confinement_set_metadata_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_set_metadata","arguments":{{"path":"{path}","key":"feature","value":"x"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }

    // No xattr was written outside the tree (the /etc/passwd arm must not
    // have landed user.vfs.feature on the host file).
    assert!(
        std::fs::metadata("/etc/passwd").is_ok(),
        "precondition: host /etc/passwd exists"
    );
}

#[test]
fn test_confinement_list_directory_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    std::fs::write("manifest.yaml", "project:\n  name: \"t\"\n").unwrap();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_list_directory","arguments":{{"path":"{path}"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }

    // In-tree listing still works.
    std::fs::create_dir_all("in_tree_df139").unwrap();
    let resp = list_dir_rpc("in_tree_df139");
    assert!(
        resp.get("error").is_none(),
        "in-tree list must work: {resp}"
    );
    assert_eq!(tool_payload(&resp)["total"], 0);
}

#[test]
fn test_confinement_resolve_path_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_resolve_path","arguments":{{"path":"{path}"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }
}

#[test]
fn test_confinement_backend_status_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_backend_status","arguments":{{"path":"{path}"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }

    // In-tree existing path keeps the unmanaged-local contract.
    std::fs::write("in_tree_df139.txt", b"x").unwrap();
    let resp = rpc(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"vfs_backend_status","arguments":{"path":"in_tree_df139.txt"}}}"#,
    );
    assert!(
        resp.get("error").is_none(),
        "in-tree status must work: {resp}"
    );
    let payload = tool_payload(&resp);
    assert_eq!(payload["backend"], "local-only");
    assert_eq!(payload["cache_hit"], true);
}

#[test]
fn test_confinement_sync_backend_rejects_out_of_tree_paths() {
    let _fx = CwdFileFixture::new();
    for path in escape_paths() {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"vfs_sync_backend","arguments":{{"path":"{path}"}}}}}}"#
        );
        assert_confinement_error(&rpc(&req), &path);
    }

    // In-tree path keeps the honest no-fake-sync error contract.
    std::fs::write("in_tree_df139.txt", b"x").unwrap();
    let resp = rpc(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"vfs_sync_backend","arguments":{"path":"in_tree_df139.txt"}}}"#,
    );
    assert!(
        resp.get("error").is_some(),
        "unmanaged local paths must not report a fake sync: {resp}"
    );
    assert!(resp["error"]["message"]
        .as_str()
        .unwrap()
        .contains("backend sync is not supported"));
}

#[test]
fn test_confinement_symlink_escape_rejected_end_to_end() {
    let _fx = CwdFileFixture::new();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret_df139.txt"), b"x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path().join("secret_df139.txt"), "innocent_df139").unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(outside.path().join("secret_df139.txt"), "innocent_df139")
        .unwrap();

    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_get_metadata","arguments":{"path":"innocent_df139"}}}"#;
    assert_confinement_error(&rpc(req), "innocent_df139");
}

#[test]
fn test_confinement_backend_status_lenient_missing_in_tree_path() {
    // DF-WARPFS-139 contract preservation: an unmanaged IN-TREE path that is
    // not on disk still answers "not found on disk" — confinement must not
    // turn it into a rejection.
    let _fx = CwdFileFixture::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_backend_status","arguments":{"path":"not_on_disk_df139.bin"}}}"#;
    let resp = rpc(req);
    assert!(
        resp.get("error").is_none(),
        "missing in-tree path must answer, not error: {resp}"
    );
    let payload = tool_payload(&resp);
    assert_eq!(payload["backend"], "local-only");
    assert_eq!(payload["cache_hit"], false);
    assert_eq!(payload["last_synced"], "not found on disk (unmanaged path)");
}

// =========================================================================
// DF-WARPFS-187 — MCP-surface telemetry + value/parity tools
// =========================================================================
//
// The stdio `tools/call` dispatch appends one per-invocation ledger record
// per call (verb prefixed `mcp.`), the `value_report` tool answers the
// DF-WARPFS-182 aggregation over the same ledger, and `parity_record`
// appends a parity record the same aggregation reads back. The ledger lives
// in `.vfs/graph/telemetry.jsonl` relative to the process CWD, so these
// tests run in the throwaway-CWD graph fixture (holding cwd_test_lock).

/// The ledger path of the fixture's project root.
fn fixture_ledger_path() -> std::path::PathBuf {
    std::path::PathBuf::from(".vfs/graph/telemetry.jsonl")
}

/// One `tools/call` with the given tool name and arguments object.
fn tools_call(tool: &str, arguments: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":187,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    );
    rpc(&req)
}

/// A stdio tool call appends exactly one ledger record with verb `mcp.<tool>`
/// and every schema field populated (DF-WARPFS-187 acceptance arm a).
#[test]
fn stdio_tool_call_appends_a_ledger_record_with_every_field_populated() {
    let _fx = CwdGraphFixture::new();
    let _ = std::fs::remove_file(fixture_ledger_path());

    let resp = tools_call("vfs_graph_stats", "{}");
    assert!(
        resp.get("error").is_none(),
        "stats must keep answering: {resp}"
    );

    let raw = std::fs::read_to_string(fixture_ledger_path()).expect("ledger written");
    let records: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("each ledger line is JSON"))
        .collect();
    assert_eq!(
        records.len(),
        1,
        "exactly one record per tool call, got: {raw}"
    );
    let record = &records[0];
    assert_eq!(record["verb"], "mcp.vfs_graph_stats");
    assert_eq!(
        record["version"],
        hilo_graph::telemetry::TELEMETRY_SCHEMA_VERSION
    );
    assert!(
        record["duration_ms"].is_u64(),
        "duration_ms must be populated: {record}"
    );
    assert!(
        record["resolution_class"].is_object(),
        "resolution_class must be populated: {record}"
    );
    assert!(
        record["unresolved_count"].is_u64(),
        "unresolved_count must be populated: {record}"
    );
    assert!(
        record["freshness_state"].is_string(),
        "freshness_state must be populated: {record}"
    );
    assert_eq!(record["answer_shape"], "json", "{record}");
    assert!(
        record["ts_ms"].is_u64(),
        "records are timestamped: {record}"
    );

    // Every tool call gets its own record: a second call appends a second.
    let _ = tools_call("vfs_graph_untested", "{}");
    let raw = std::fs::read_to_string(fixture_ledger_path()).unwrap();
    assert_eq!(raw.lines().count(), 2, "two calls → two records");
}

/// The impact answer's consulted rows are classified from the serialized
/// answer: the subject row (scope=self) is an anchor, not a consulted edge,
/// and the file row lands in the exact_file class (CLI parity).
#[test]
fn stdio_impact_call_records_the_consulted_rows_resolution_mix() {
    use hilo_metadata::inventory::Edge;

    let _fx = CwdGraphFixture::new();
    let _ = std::fs::remove_file(fixture_ledger_path());
    {
        let db = CwdGraphFixture::graph_db(&_fx);
        db.insert_edges(&[Edge {
            from: "src/api.rs".into(),
            to: "src/core.rs".into(),
            rel: "imports".into(),
            provenance: "ast_exact".into(),
            confidence: 1.0,
            granularity: "file".to_string(),
        }])
        .unwrap();
    }

    let resp = tools_call("vfs_graph_impact", r#"{"path":"src/core.rs"}"#);
    assert!(
        resp.get("error").is_none(),
        "impact must keep answering: {resp}"
    );

    let raw = std::fs::read_to_string(fixture_ledger_path()).unwrap();
    let record: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(record["verb"], "mcp.vfs_graph_impact");
    // review_set = [self (skipped), api.rs (ast_exact file endpoint)] —
    // exactly one exact_file row, subject NOT counted.
    assert_eq!(
        record["resolution_class"]["exact_file"], 1,
        "the subject row is an anchor and must not be counted: {record}"
    );
    assert_eq!(record["resolution_class"]["guessed"], 0, "{record}");
    assert_eq!(record["answer_shape"], "json");
}

/// A failed tool call still records with answer_shape=error (the CLI
/// wrapper's failed-verb contract), and the failure itself propagates
/// unchanged.
#[test]
fn stdio_failed_tool_call_still_records_with_error_shape() {
    let _fx = CwdGraphFixture::new();
    let _ = std::fs::remove_file(fixture_ledger_path());

    let resp = tools_call("vfs_graph_related", r#"{"path":"no/such/file_187.rs"}"#);
    assert_eq!(resp["error"]["code"], -32603, "{resp}");

    let raw = std::fs::read_to_string(fixture_ledger_path()).unwrap();
    let record: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(record["verb"], "mcp.vfs_graph_related");
    assert_eq!(record["answer_shape"], "error", "{record}");
}

/// AC (d): a read-only ledger never breaks the answer — the tool returns
/// its correct answer byte-unchanged and the ledger file is untouched.
#[test]
fn readonly_ledger_never_breaks_the_stdio_answer() {
    use std::os::unix::fs::PermissionsExt;

    let _fx = CwdGraphFixture::new();
    // Seed one record so the before/after comparison is non-trivial.
    let _ = tools_call("vfs_graph_stats", "{}");
    let ledger = fixture_ledger_path();
    let before = std::fs::read_to_string(&ledger).unwrap();
    let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(&ledger, perms).unwrap();

    let resp = tools_call("vfs_graph_stats", "{}");

    // Restore before assertions so cleanup cannot wedge on a read-only file.
    let mut perms = std::fs::metadata(&ledger).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&ledger, perms).unwrap();

    let payload = tool_payload(&resp);
    assert_eq!(
        payload["total_edges"], 0,
        "answer correct under a dead ledger: {resp}"
    );
    assert_eq!(
        std::fs::read_to_string(&ledger).unwrap(),
        before,
        "a refused append must write nothing"
    );
}

/// AC (b): the MCP value_report tool returns the same verdict JSON the CLI
/// prints — the seeded ledger (4/5 parity matches on graph.impact usage)
/// verdicts value-positive with the 80% threshold printed alongside, and the
/// mcp.* verb rows sit in the SAME table (AC e's aggregation arm).
#[test]
fn value_report_tool_answers_the_verdict_with_mcp_and_graph_verbs() {
    let _fx = CwdGraphFixture::new();
    let ledger = fixture_ledger_path();
    let _ = std::fs::remove_file(&ledger);

    let now = hilo_graph::telemetry::now_ms();
    let graph_dir = std::path::Path::new(".vfs/graph");
    for verb in ["graph.impact", "mcp.vfs_graph_impact"] {
        let record = hilo_graph::telemetry::TelemetryRecord {
            version: hilo_graph::telemetry::TELEMETRY_SCHEMA_VERSION,
            verb: verb.to_string(),
            duration_ms: 10,
            resolution_class: hilo_graph::telemetry::ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: hilo_graph::telemetry::FRESHNESS_FRESH.to_string(),
            answer_shape: "json".to_string(),
            ts_ms: Some(now),
        };
        hilo_graph::telemetry::append_record(std::path::Path::new("."), &record).unwrap();
    }
    // 4 matched + 1 mismatched parity check on graph.impact → exactly 80%.
    for matched in [true, true, true, true, false] {
        hilo_graph::telemetry::append_parity(
            std::path::Path::new("."),
            "graph.impact",
            "worker-grep",
            "181",
            if matched { "181" } else { "999" },
            matched,
        )
        .unwrap();
    }
    let _ = graph_dir;

    let resp = tools_call("value_report", "{}");
    assert!(
        resp.get("error").is_none(),
        "value_report must keep answering: {resp}"
    );
    let payload = tool_payload(&resp);

    // The verdict rule: exactly 80% parity-verified with >= 1 check →
    // value-positive (the CLI prints the same verdict for the same ledger).
    assert_eq!(payload["verdict"], "value-positive", "{payload}");
    assert_eq!(payload["totals"]["parity_checks"], 5);
    assert_eq!(payload["totals"]["parity_matched"], 4);
    assert_eq!(payload["totals"]["calls"], 2, "{payload}");
    assert_eq!(
        payload["thresholds"]["value_positive_parity_verified_at_least_pct"], 80.0,
        "the thresholds travel with the verdict (self-describing): {payload}"
    );
    assert_eq!(payload["window_days"], 7);
    assert!(
        payload["ledger"]
            .as_str()
            .unwrap()
            .ends_with("telemetry.jsonl"),
        "{payload}"
    );

    // mcp.* verbs alongside graph.* verbs in ONE table (AC e's arm).
    let rows = payload["rows"].as_object().unwrap();
    assert!(
        rows.keys().any(|k| k.starts_with("mcp.vfs_graph_impact ")),
        "the mcp.* verb row must be present: {rows:?}"
    );
    assert!(
        rows.keys().any(|k| k.starts_with("graph.impact ")),
        "the graph.* verb row must be present: {rows:?}"
    );
}

/// A malformed window is a loud error naming the accepted forms (never a
/// silent default).
#[test]
fn value_report_rejects_a_malformed_window_loudly() {
    let _fx = CwdGraphFixture::new();
    let resp = tools_call("value_report", r#"{"window":"7w"}"#);
    let err = resp
        .get("error")
        .expect("a malformed window must be an error");
    let message = err["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("7w") && message.contains("7d"),
        "the error must name the rejected value and the accepted forms: {message}"
    );
}

/// AC (c): the parity_record tool appends a record the value-report
/// aggregation reads back — 1/1 match on mcp.vfs_graph_impact.
#[test]
fn parity_record_round_trips_through_the_value_report_aggregation() {
    let _fx = CwdGraphFixture::new();
    let _ = std::fs::remove_file(fixture_ledger_path());

    // A matching check and a mismatched one on the same subject.
    let ok = tools_call(
        "parity_record",
        r#"{"subject":"mcp.vfs_graph_impact","expected":"dependents:1","actual":"dependents:1","verifier":"worker-grep"}"#,
    );
    let payload = tool_payload(&ok);
    assert_eq!(payload["recorded"], true, "{ok}");
    assert_eq!(payload["match"], true, "{payload}");
    assert_eq!(payload["type"], "parity", "{payload}");
    assert_eq!(payload["verb"], "mcp.vfs_graph_impact");

    let bad = tools_call(
        "parity_record",
        r#"{"subject":"mcp.vfs_graph_impact","expected":"dependents:2","actual":"dependents:1","verifier":"worker-grep"}"#,
    );
    assert_eq!(tool_payload(&bad)["match"], false, "{bad}");

    // The appended records are readable through the shared reader — the
    // exact surface `hilo value report` consumes.
    let ledger = hilo_graph::telemetry::read_ledger(&fixture_ledger_path());
    let parity: Vec<_> = ledger
        .iter()
        .filter_map(|r| match r {
            hilo_graph::telemetry::LedgerRecord::Parity(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(parity.len(), 2, "both parity checks landed: {parity:?}");
    assert_eq!(parity[0].verifier, "worker-grep");
    assert!(parity[0].matched);
    assert!(!parity[1].matched);

    // And the aggregation reads them back (1/2 parity → neutral verdict).
    let resp = tools_call("value_report", "{}");
    let report = tool_payload(&resp);
    assert_eq!(report["totals"]["parity_checks"], 2, "{report}");
    assert_eq!(report["totals"]["parity_matched"], 1);
    assert_eq!(
        report["verdict"], "neutral",
        "1/2 parity is below the 80% bar: {report}"
    );
}

/// Missing or empty arguments are loud protocol errors.
#[test]
fn parity_record_rejects_missing_and_empty_arguments() {
    let _fx = CwdGraphFixture::new();
    for args in [
        r#"{"expected":"a","actual":"a","verifier":"v"}"#, // missing subject
        r#"{"subject":"s","actual":"a","verifier":"v"}"#,  // missing expected
        r#"{"subject":"s","expected":"a","actual":"a"}"#,  // missing verifier
        r#"{"subject":"","expected":"a","actual":"a","verifier":"v"}"#, // empty subject
    ] {
        let resp = tools_call("parity_record", args);
        assert!(
            resp.get("error").is_some(),
            "args {args} must be rejected: {resp}"
        );
        assert_eq!(resp["error"]["code"], -32603);
    }
}
