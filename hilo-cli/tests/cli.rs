//! Integration tests for the Hilo CLI binary.
//!
//! These tests exercise the compiled `hilo` binary via [`std::process::Command`].
//! They intentionally avoid tree-sitter, DuckDB, and xattr dependencies so they
//! pass in any CI environment — only filesystem operations are exercised.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Path to the compiled CLI binary, injected by Cargo at compile time.
const BIN: &str = env!("CARGO_BIN_EXE_hilo");

/// Number of spawn retries after a concurrent-relink casualty.
const RELINK_RETRIES: usize = 3;
/// Pause between spawn retries.
const RELINK_RETRY_SLEEP: Duration = Duration::from_secs(2);

/// Start building a `hilo` command, hardened against concurrent relinks.
///
/// INT-GITREINS-004: while another `cargo build` relinks `target/debug/hilo`,
/// every spawn in this file can fail with ENOENT ("No such file or
/// directory"), fail with ETXTBSY, or die instantly with a dynamic-linker
/// error (empty stdout+stderr, no exit code). That made all 33+ integration
/// tests fail in milliseconds whenever a concurrent build ran — the
/// documented false-red. Always build spawn chains from this constructor and
/// run them through [`run_hilo_with_retry`] / [`spawn_hilo_with_retry`],
/// which detect those signatures and retry.
fn hilo_cmd() -> Command {
    Command::new(BIN)
}

/// Classify a spawn result as a concurrent-relink casualty (INT-GITREINS-004).
///
/// A casualty is one of:
/// - the spawn call itself failed with `NotFound` (the linker has the path
///   mid-rename) or ETXTBSY (os error 26: the old image is still executing
///   while the linker swaps the file), or
/// - the child died instantly with empty stdout+stderr and either no exit
///   code (killed by a signal) or code 132/134 (a wrapper shell reporting
///   128+SIGILL / 128+SIGABRT for a link-time crash).
fn spawn_hit_relink(
    spawn_err: Option<&std::io::Error>,
    output: Option<&std::process::Output>,
) -> bool {
    if let Some(err) = spawn_err {
        if err.kind() == std::io::ErrorKind::NotFound {
            return true;
        }
        if err.raw_os_error() == Some(26) {
            return true; // ETXTBSY
        }
    }
    if let Some(out) = output {
        let empty = out.stdout.is_empty() && out.stderr.is_empty();
        let instant_link_death = empty
            && (!out.status.success())
            && (out.status.code().is_none()
                || out.status.code() == Some(132)
                || out.status.code() == Some(134));
        if instant_link_death {
            return true;
        }
    }
    false
}

/// Run `hilo` to completion, retrying concurrent-relink casualties.
///
/// INT-GITREINS-004: up to [`RELINK_RETRIES`] retries with
/// [`RELINK_RETRY_SLEEP`] pauses; the final attempt's output is always
/// returned so genuine failures still surface to the caller's asserts.
fn run_hilo_with_retry(cmd: &mut Command) -> std::process::Output {
    for attempt in 0..=RELINK_RETRIES {
        match cmd.output() {
            Ok(out) => {
                if attempt < RELINK_RETRIES && spawn_hit_relink(None, Some(&out)) {
                    eprintln!(
                        "INT-GITREINS-004: hilo died like a relink casualty (status {:?}, \
                         stdout {}B, stderr {}B); retry {}/{} in 2s",
                        out.status,
                        out.stdout.len(),
                        out.stderr.len(),
                        attempt + 1,
                        RELINK_RETRIES
                    );
                    std::thread::sleep(RELINK_RETRY_SLEEP);
                    continue;
                }
                return out;
            }
            Err(err) => {
                if attempt < RELINK_RETRIES && spawn_hit_relink(Some(&err), None) {
                    eprintln!(
                        "INT-GITREINS-004: spawn failed with {err}; retry {}/{} in 2s",
                        attempt + 1,
                        RELINK_RETRIES
                    );
                    std::thread::sleep(RELINK_RETRY_SLEEP);
                    continue;
                }
                panic!("failed to spawn hilo: {err}");
            }
        }
    }
    unreachable!("retry loop always returns or panics")
}

/// Spawn `hilo` with piped stdio, retrying concurrent-relink casualties.
fn spawn_hilo_with_retry(cmd: &mut Command) -> std::process::Child {
    for attempt in 0..=RELINK_RETRIES {
        match cmd.spawn() {
            Ok(child) => return child,
            Err(err) if attempt < RELINK_RETRIES && spawn_hit_relink(Some(&err), None) => {
                eprintln!(
                    "INT-GITREINS-004: spawn failed with {err}; retry {}/{} in 2s",
                    attempt + 1,
                    RELINK_RETRIES
                );
                std::thread::sleep(RELINK_RETRY_SLEEP);
            }
            Err(err) => panic!("failed to spawn hilo: {err}"),
        }
    }
    unreachable!("retry loop always returns or panics")
}

/// Create a unique temporary directory under the system temp dir.
///
/// Uses `std::env::temp_dir` instead of the `tempfile` crate (which is not a
/// dependency of this crate). Each call produces a unique path from the process
/// id and the current nanosecond timestamp to avoid collisions between parallel
/// test runs.
fn unique_tempdir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock moved backwards")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("hilo-test-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    dir
}

/// Run `hilo init` in `dir` and assert it succeeded.
///
/// GAP-086: `graph warm` and `serve --mcp` require a project root, so any
/// test that expects them to proceed has to initialize first.
fn init_project(dir: &std::path::Path) {
    let output = run_hilo_with_retry(hilo_cmd().arg("init").current_dir(dir));
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Create a temp dir that is its OWN project root for graph queries.
///
/// QA-WARPFS-029: `resolve_graph_query_root` adopts the nearest ANCESTOR that
/// holds `.vfs/graph/graph.db` or `.vfs/graph/edges.jsonl` when no ancestor
/// carries a manifest — so a temp dir under a `$HOME` that carries a stray
/// `~/.vfs/graph/` makes `hilo graph …` answer from the operator's real graph
/// (TMPDIR is frequently handed to the suite already inside `$HOME`).
/// Planting the graph inventory in the fixture terminates that walk here, so
/// the fixture owns the (empty) graph.
///
/// Deliberately NOT `init_project`: a manifest makes `graph stats`/`graph
/// impact` refuse an unwarmed graph (`require_completed_warm`), which is a
/// different contract — see `df_warpfs_64_r2_fresh_project_requires_completed_warm`.
fn isolated_graph_root(label: &str) -> PathBuf {
    let dir = unique_tempdir(label);
    let graph_dir = dir.join(".vfs").join("graph");
    fs::create_dir_all(&graph_dir).expect("failed to create fixture graph dir");
    // A zero-byte edges inventory is a valid, genuinely empty graph: it claims
    // the ancestor walk without pretending any edge was ever parsed.
    fs::write(graph_dir.join("edges.jsonl"), "")
        .expect("failed to write the fixture's empty edges inventory");
    dir
}

/// Run `hilo <args>` in `dir`, asserting it exited 0, and return stdout.
fn run_hilo_ok(dir: &std::path::Path, args: &[&str]) -> String {
    let output = run_hilo_with_retry(hilo_cmd().args(args).current_dir(dir));
    assert!(
        output.status.success(),
        "hilo {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Plant the three Hilo workspace markers in `dir` so `detect_scope` (GAP-112)
/// classifies it as `self`. The COV chain's downstream commands are
/// self-hosted-only (DF-WARPFS-159): tests that exercise their downstream
/// logic through the compiled binary opt their fixture into the self class
/// this way. The foreign-refusal contract itself is covered by the unit
/// tests in the command modules.
fn plant_hilo_markers(dir: &std::path::Path) {
    for marker in [
        "hilo-cli/src/cli.rs",
        "hilo-mcp/src/tools/mod.rs",
        "hilo-graph/src/lib.rs",
    ] {
        let path = dir.join(marker);
        fs::create_dir_all(path.parent().expect("marker path has a parent"))
            .expect("failed to create marker dir");
        fs::write(&path, "").expect("failed to write marker");
    }
}

// ─────────────────────── init ───────────────────────

#[test]
fn init_creates_vfs_and_manifest() {
    let dir = unique_tempdir("init");
    let output = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");

    assert!(
        output.status.success(),
        "init exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // .vfs/ directory tree must exist.
    assert!(dir.join(".vfs").exists(), ".vfs/ was not created");

    // manifest.yaml must exist and contain version: 2.
    let manifest_path = dir.join(".vfs").join("manifest.yaml");
    assert!(manifest_path.exists(), "manifest.yaml was not created");
    let manifest = fs::read_to_string(&manifest_path).expect("failed to read manifest");
    assert!(
        manifest.contains("version: 2"),
        "manifest should contain 'version: 2', got:\n{manifest}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_is_idempotent() {
    let dir = unique_tempdir("idempotent");

    for i in 0..2 {
        let output = hilo_cmd()
            .arg("init")
            .current_dir(&dir)
            .output()
            .expect("failed to spawn hilo init");
        assert!(
            output.status.success(),
            "init pass {i} exited non-zero: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Running twice should not have destroyed or corrupted the manifest.
    let manifest = fs::read_to_string(dir.join(".vfs").join("manifest.yaml"))
        .expect("failed to read manifest after double-init");
    assert!(manifest.contains("version: 2"));

    let _ = fs::remove_dir_all(&dir);
}

/// GAP-087: `hilo init --no-hooks` must not create or modify anything under
/// `.git/hooks/` — byte-identical opt-out, even with pre-existing hook content.
#[test]
fn init_no_hooks_preserves_existing_hooks() {
    let dir = unique_tempdir("init-no-hooks");
    let hooks = dir.join(".git").join("hooks");
    fs::create_dir_all(&hooks).expect("failed to create .git/hooks");
    let custom = "#!/bin/sh\necho 'pre-existing project hook'\n";
    fs::write(hooks.join("post-commit"), custom).expect("failed to write hook");

    run_hilo_ok(&dir, &["init", "--no-hooks"]);

    assert!(
        dir.join(".vfs").join("manifest.yaml").exists(),
        "--no-hooks must still create the manifest"
    );
    assert_eq!(
        fs::read_to_string(hooks.join("post-commit")).expect("failed to read hook"),
        custom,
        "pre-existing hook must be byte-identical after --no-hooks"
    );
    assert!(
        !hooks.join("post-merge").exists(),
        "--no-hooks must not create a post-merge hook"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// GAP-087: the opt-out does not even create `.git/hooks/`.
#[test]
fn init_no_hooks_does_not_create_git_hooks_dir() {
    let dir = unique_tempdir("init-no-hooks-no-git");

    run_hilo_ok(&dir, &["init", "--no-hooks"]);

    assert!(dir.join(".vfs").join("manifest.yaml").exists());
    assert!(
        !dir.join(".git").exists(),
        "--no-hooks must not create .git/ or .git/hooks/"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Control for the opt-out: a plain `hilo init` still installs both hooks.
#[test]
fn init_without_flag_installs_hooks_by_default() {
    let dir = unique_tempdir("init-hooks-default");
    fs::create_dir_all(dir.join(".git").join("hooks")).expect("failed to create .git/hooks");

    run_hilo_ok(&dir, &["init"]);

    let post_commit =
        fs::read_to_string(dir.join(".git").join("hooks").join("post-commit")).expect("no hook");
    assert!(
        post_commit.contains("### HILO"),
        "default init must install the Hilo block, got:\n{post_commit}"
    );
    assert!(
        dir.join(".git").join("hooks").join("post-merge").exists(),
        "default init must install post-merge"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// GAP-087: the opt-out is documented in `hilo init --help`.
#[test]
fn init_help_documents_no_hooks() {
    let out = hilo_cmd()
        .args(["init", "--help"])
        .output()
        .expect("failed to spawn hilo init --help");
    assert!(out.status.success(), "--help must exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--no-hooks"),
        "help must document --no-hooks, got:\n{stdout}"
    );
}

// ─────────────────────── meta ───────────────────────

#[test]
fn meta_nonexistent_file_errors() {
    let output = hilo_cmd()
        .args(["meta", "/nonexistent/path/to/no/such/file"])
        .output()
        .expect("failed to spawn hilo meta");

    assert!(
        !output.status.success(),
        "meta should exit non-zero for a nonexistent file"
    );
}

#[test]
fn meta_set_with_equals_in_name_is_usage_error() {
    let dir = unique_tempdir("meta-eq");
    let file = dir.join("sample.txt");
    fs::write(&file, b"data").expect("write file");

    // GAP-067: `--set role=core` used to exit 0 and create a garbage xattr
    // literally named user.vfs.role=core with an empty value.
    let output = hilo_cmd()
        .args([
            "meta",
            file.to_str().expect("utf8 path"),
            "--set",
            "role=core",
        ])
        .output()
        .expect("failed to spawn hilo meta");

    assert!(
        !output.status.success(),
        "meta --set role=core must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid attribute name") && stderr.contains("role=core"),
        "usage error must name the rejected attribute, got: {stderr}"
    );
    assert!(
        stderr.contains("--value"),
        "usage error must show the correct --set/--value syntax, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── graph ───────────────────────

#[test]
fn df_warpfs_64_r2_fresh_project_requires_completed_warm() {
    let dir = unique_tempdir("df-warpfs-64-r2");
    init_project(&dir);

    let output = run_hilo_with_retry(hilo_cmd().args(["graph", "stats"]).current_dir(&dir));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "DF-WARPFS-64-R2: fresh initialized project must refuse an unwarmed graph, stderr: {stderr}"
    );
    assert!(
        stderr.contains("No complete graph warm found") && stderr.contains("hilo graph warm"),
        "DF-WARPFS-64-R2: warm-gate refusal must name the missing completed warm, stderr: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_no_data_prints_message() {
    // QA-WARPFS-029: the fixture is the QUERY ROOT (its own empty graph
    // inventory), so this asserts "empty project" instead of borrowing
    // whatever the host happens to have above TMPDIR.
    let dir = isolated_graph_root("graph-stats");

    let output = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph stats");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "graph stats should succeed (exit 0) when there is no data: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Graph cache is empty"),
        "expected a 'Graph cache is empty' message, got:\n{stdout}"
    );
    // An ancestor store answering for this fixture shows up as the populated
    // stats line — fail on that shape explicitly (the leaked-store signature).
    assert!(
        !stdout.contains("Total edges:"),
        "graph stats must answer for the fixture, not an ancestor graph, got:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_lists_top_level_components() {
    // GAP-097: stats must answer "what is this system?" with a component
    // roster — one entry per top-level directory, root files under ".",
    // and no pkg:/sys:/std: pseudo-nodes in the list.
    let dir = unique_tempdir("graph-stats-components");
    fs::create_dir_all(dir.join("render")).expect("failed to create render");
    fs::create_dir_all(dir.join("codec")).expect("failed to create codec");
    fs::write(
        dir.join("render/a.go"),
        "package render\n\nimport \"fmt\"\n\nfunc A() { fmt.Println(\"a\") }\n",
    )
    .expect("failed to write render/a.go");
    fs::write(
        dir.join("render/b.go"),
        "package render\n\nimport \"os\"\n\nfunc B() { _ = os.Getenv(\"X\") }\n",
    )
    .expect("failed to write render/b.go");
    fs::write(
        dir.join("codec/c.go"),
        "package codec\n\nimport \"encoding/json\"\n\nfunc C() { _ = json.Valid([]byte(\"{}\")) }\n",
    )
    .expect("failed to write codec/c.go");
    fs::write(
        dir.join("root.go"),
        "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"root\") }\n",
    )
    .expect("failed to write root.go");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats");
    assert!(
        stats.status.success(),
        "graph stats failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stdout = String::from_utf8_lossy(&stats.stdout);
    assert!(
        stdout.contains("Components (3 total):"),
        "expected a 'Components (3 total):' header, got:\n{stdout}"
    );
    assert!(
        stdout.contains("  render: 2 files, 2 edges"),
        "expected render with 2 files / 2 edges, got:\n{stdout}"
    );
    assert!(
        stdout.contains("  codec: 1 files, 1 edges"),
        "expected codec with 1 file / 1 edge, got:\n{stdout}"
    );
    assert!(
        stdout.contains("  .: 1 files, 1 edges"),
        "expected root files aggregated under '.', got:\n{stdout}"
    );

    // The roster itself must never contain pseudo-node families: scope the
    // check to the lines between the Components header and the next section.
    let section: Vec<&str> = stdout
        .lines()
        .skip_while(|l| !l.starts_with("Components ("))
        .skip(1)
        .take_while(|l| *l != "Most connected:" && *l != "Edge types:")
        .collect();
    assert!(
        !section.is_empty(),
        "components section must list at least one entry, got:\n{stdout}"
    );
    for line in &section {
        assert!(
            !line.starts_with("  pkg:")
                && !line.starts_with("  sys:")
                && !line.starts_with("  std:"),
            "pseudo-node leaked into the component roster: {line}"
        );
    }

    // --limit caps the roster display the same way it caps orphans.
    let capped = hilo_cmd()
        .args(["graph", "stats", "--limit", "2"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn capped graph stats");
    let capped_stdout = String::from_utf8_lossy(&capped.stdout);
    assert!(
        capped_stdout.contains("Components (3 total):"),
        "header must always show the full count, got:\n{capped_stdout}"
    );
    assert!(
        capped_stdout.contains("  render: 2 files, 2 edges"),
        "largest component still shown when capped, got:\n{capped_stdout}"
    );
    assert!(
        !capped_stdout.contains("  codec:"),
        "components beyond the limit must not be printed, got:\n{capped_stdout}"
    );
    assert!(
        capped_stdout.contains("  ... 1 more components (use --limit 0 to show all)"),
        "expected the cap trailer, got:\n{capped_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── classify ───────────────────────

#[test]
fn classify_dry_run_does_not_require_vfs() {
    // `classify --dry-run` on an empty directory should exit 0 gracefully.
    let dir = unique_tempdir("classify-dry");

    let output = hilo_cmd()
        .args(["classify", "--dry-run"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo classify");

    assert!(
        output.status.success(),
        "classify --dry-run should succeed even on empty dir: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn classify_dry_run_with_source_file() {
    // `classify --dry-run` with a source file should print a classification.
    let dir = unique_tempdir("classify-src");
    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).expect("failed to create src dir");
    fs::write(src_dir.join("main.rs"), "fn main() {}").expect("failed to write main.rs");

    let output = hilo_cmd()
        .args(["classify", "--dry-run", "-v"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo classify");

    assert!(
        output.status.success(),
        "classify --dry-run -v should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("entrypoint") || stdout.contains("library") || stdout.contains("main.rs"),
        "classify --dry-run -v should mention a classification for main.rs, got:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────── backend list / mount (DF-WARPFS-11) ───────────────────

// DF-WARPFS-11: `hilo backend mount` (the §9 flag-rich form) registers the
// mount in `.vfs/backends/mounts.yaml`; `hilo backend list` must read that
// SAME canonical store and name the mount in one run. Regression: list read
// `.vfs/manifest.yaml` and printed "No backends configured in manifest."
// after a successful mount.
#[test]
fn backend_list_reads_s9_mounts_yaml() {
    let dir = unique_tempdir("backend-list");
    init_project(&dir);

    let out = run_hilo_ok(
        &dir,
        &[
            "backend",
            "mount",
            "--type",
            "s3",
            "--bucket",
            "round-trip-bucket",
            "--prefix",
            "dog/",
            "--at",
            "/s3data",
            "--tool",
            "native",
        ],
    );
    assert!(out.contains("mounted s3"), "mount output: {out}");

    let list = run_hilo_ok(&dir, &["backend", "list"]);
    for needle in [
        "s3data",            // mount name
        "round-trip-bucket", // bucket
        "dog/",              // prefix
        "/s3data",           // mount point
        "tool=native",       // resolved tool
        "mode=mirror",       // resolved mode
    ] {
        assert!(
            list.contains(needle),
            "list output {list:?} missing {needle:?}"
        );
    }
    assert!(
        !list.contains("No backends configured"),
        "list must not report the stale manifest message: {list}"
    );
}

// An initialized workspace with no mounts lists empty without requiring a
// manifest — the message reflects the mounts.yaml store, not manifest.yaml.
#[test]
fn backend_list_empty_workspace_reports_no_mounts() {
    let dir = unique_tempdir("backend-list-empty");
    init_project(&dir);
    let list = run_hilo_ok(&dir, &["backend", "list"]);
    assert!(
        list.contains("No backends mounted"),
        "expected the no-mounts message, got: {list}"
    );
}

// ─────────────── backend/workspace sync disclosure (DF-WARPFS-12) ───────────────

// DF-WARPFS-12: the plan header on every sync run names the resolved
// endpoint and bucket — "which store am I writing to" is never a guess.
// The explicit `--endpoint` flag is echoed verbatim and beats the env.
#[test]
fn workspace_sync_prints_explicit_endpoint_in_plan_header() {
    let dir = unique_tempdir("ws-sync-endpoint");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();

    let mut cmd = hilo_cmd();
    cmd.args([
        "workspace",
        "sync",
        "--bucket",
        "proof-bucket",
        "--at",
        ".",
        "--endpoint",
        "http://127.0.0.1:1",
    ])
    .current_dir(&ws)
    .env_remove("AWS_ENDPOINT_URL");
    let out = run_hilo_with_retry(&mut cmd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("endpoint=http://127.0.0.1:1"),
        "must print the explicit endpoint, got: {stdout}"
    );
    assert!(stdout.contains("bucket=proof-bucket"), "got: {stdout}");
}

// DF-WARPFS-12 (the sharp one): with AWS_ENDPOINT_URL unset the client
// resolves the ambient AWS config chain — the CLI must SAY so instead of
// silently planning against production.
#[test]
fn workspace_sync_discloses_default_chain_when_env_unset() {
    let dir = unique_tempdir("ws-sync-default-chain");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();

    let mut cmd = hilo_cmd();
    cmd.args(["workspace", "sync", "--bucket", "chain-bucket", "--at", "."])
        .current_dir(&ws)
        .env_remove("AWS_ENDPOINT_URL");
    let out = run_hilo_with_retry(&mut cmd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("endpoint=default AWS config chain"),
        "must disclose the default-chain resolution, got: {stdout}"
    );
    assert!(stdout.contains("bucket=chain-bucket"), "got: {stdout}");
}

// DF-WARPFS-12 (consolidation): workspace sync accepts the same
// --pull/--push/--both vocabulary as backend sync (they were different
// programs with different flags), and every run still discloses the store.
#[test]
fn workspace_sync_accepts_direction_flags() {
    let dir = unique_tempdir("ws-sync-direction");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();

    for (flag, label) in [
        ("--both", "two-way"),
        ("--pull", "pull"),
        ("--push", "push"),
    ] {
        let mut cmd = hilo_cmd();
        cmd.args([
            "workspace",
            "sync",
            "--bucket",
            "flags-bucket",
            "--at",
            ".",
            flag,
            "--endpoint",
            "http://127.0.0.1:1",
        ])
        .current_dir(&ws)
        .env_remove("AWS_ENDPOINT_URL");
        let out = run_hilo_with_retry(&mut cmd);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("sync {label} ")),
            "run with {flag} must name sync direction '{label}', got: {stdout}"
        );
        assert!(
            stdout.contains("endpoint=http://127.0.0.1:1"),
            "{flag}: endpoint must be disclosed: {stdout}"
        );
    }
}

// DF-WARPFS-12: `hilo backend sync` plan lines name the resolved endpoint
// and bucket. Mount with an explicit --endpoint (persisted into
// mounts.yaml), then sync with the env UNSET: the printed endpoint must be
// the one the client was constructed with — if the entry's endpoint failed
// to persist, the driver would silently resolve the ambient AWS chain
// instead and this assertion fails.
#[test]
fn backend_sync_plan_line_prints_mounted_endpoint_and_bucket() {
    let dir = unique_tempdir("backend-sync-endpoint");
    init_project(&dir);
    run_hilo_ok(
        &dir,
        &[
            "backend",
            "mount",
            "--type",
            "s3",
            "--bucket",
            "disclose-bucket",
            "--prefix",
            "p/",
            "--at",
            "/s3data",
            "--tool",
            "native",
            "--endpoint",
            "http://127.0.0.1:1",
        ],
    );

    let mut cmd = hilo_cmd();
    cmd.args(["backend", "sync", "--push"])
        .current_dir(&dir)
        .env_remove("AWS_ENDPOINT_URL");
    let out = run_hilo_with_retry(&mut cmd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The target disclosure prints BEFORE any remote call, so it appears
    // even though planning against the dead endpoint fails afterwards.
    assert!(stdout.contains("sync target s3data:"), "got: {stdout}");
    assert!(
        stdout.contains("endpoint=http://127.0.0.1:1"),
        "target line must carry the mount's endpoint, got: {stdout}"
    );
    assert!(
        stdout.contains("bucket=disclose-bucket"),
        "target line must carry the bucket, got: {stdout}"
    );
}

// ─────────────────────────── graph warm ───────────────────────────

#[test]
fn graph_warm_reports_exclusions_on_normal_and_cached_runs() {
    let dir = unique_tempdir("warm-exclusions");
    fs::create_dir_all(dir.join("src")).expect("failed to create src");
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("failed to write main.rs");

    let excluded_sources = [
        "vendor/dep.rs",
        "go/pkg/mod/example/dep.go",
        "node_modules/index.js",
        ".hidden/secret.py",
    ];
    for rel in excluded_sources {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().expect("source parent")).expect("failed to create parent");
        fs::write(path, "fn excluded() {}\n").expect("failed to write excluded source");
    }
    // These must not inflate the supported-source count.
    fs::write(dir.join("vendor/README.txt"), "documentation\n").expect("failed to write README");
    fs::write(dir.join("vendor/asset.bin"), [0_u8, 1, 2]).expect("failed to write asset");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn first graph warm");
    assert!(
        warm.status.success(),
        "first graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let first_stdout = String::from_utf8_lossy(&warm.stdout);
    let first_summary = first_stdout
        .lines()
        .find(|line| line.starts_with("Excluded "))
        .expect("first warm should report exclusions");
    assert_eq!(
        first_summary,
        "Excluded 4 supported source files (vendor: 1, go/pkg/mod: 1, node_modules: 1, hidden: 1)"
    );

    let cached = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn cached graph warm");
    assert!(
        cached.status.success(),
        "cached graph warm failed: {}",
        String::from_utf8_lossy(&cached.stderr)
    );
    let cached_stdout = String::from_utf8_lossy(&cached.stdout);
    assert!(
        cached_stdout.contains("[all cached, graph unchanged]"),
        "second warm should use the full cache-hit path: {cached_stdout}"
    );
    let cached_summary = cached_stdout
        .lines()
        .find(|line| line.starts_with("Excluded "))
        .expect("cached warm should report exclusions");
    assert_eq!(cached_summary, first_summary);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_accounts_for_every_discovered_file() {
    // GAP-065: warm must classify every discovered file — contributes /
    // package facade / no imports / unreadable — and the summary arithmetic
    // must close.  The unreadable case needs a chmod-000 file (unix, non-root).
    let dir = unique_tempdir("warm-coverage");

    fs::write(
        dir.join("app.py"),
        "import helper\n\n\ndef run():\n    helper.go()\n",
    )
    .expect("failed to write app.py");
    fs::write(
        dir.join("helper.py"),
        "import os\n\n\ndef go():\n    os.path.join('x')\n",
    )
    .expect("failed to write helper.py");
    // Package facade: an empty __init__.py has zero edges by design.
    let pkg = dir.join("pkg");
    fs::create_dir_all(&pkg).expect("failed to create pkg");
    fs::write(pkg.join("__init__.py"), "").expect("failed to write __init__.py");
    // No imports: a constant-only module has zero edges and no facade name.
    fs::write(dir.join("constants.py"), "MAX = 1\n").expect("failed to write constants.py");
    // Unreadable: chmod 000 — readable only to root, so the chmod is skipped
    // (and the expectations adjusted) when the test runs as root.
    fs::write(dir.join("locked.rs"), "fn locked() {}\n").expect("failed to write locked.rs");
    #[cfg(unix)]
    // SAFETY: `geteuid` is a trivially safe libc call (reads the real uid).
    let is_root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let is_root = true;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !is_root {
            fs::set_permissions(dir.join("locked.rs"), fs::Permissions::from_mode(0o000))
                .expect("failed to chmod locked.rs to 000");
        }
    }

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let stdout = String::from_utf8_lossy(&warm.stdout);
    let (expected_no_imports, expected_unreadable) = if is_root { (2, 0) } else { (1, 1) };
    let expected_summary = format!(
        "Coverage: 5 files = 2 contribute edges + 1 package facades (__init__.py) \
         + {expected_no_imports} no imports + 0 parse-miss + {expected_unreadable} unreadable \
         + 0 unsupported extension"
    );
    let summary = stdout
        .lines()
        .find(|line| line.starts_with("Coverage: "))
        .expect("warm should print the coverage summary");
    assert_eq!(summary, expected_summary, "stdout:\n{stdout}");
    if !is_root {
        assert!(
            stdout.contains("  unreadable source: locked.rs"),
            "unreadable file must be named in the summary:\n{stdout}"
        );
    }

    // Restore the locked file and warm twice more: the re-parse fills its
    // cache entry, then the final run takes the full-cache-hit return path —
    // which must print the same arithmetic, with the (now readable) former
    // locked file classified as a no-imports file straight from the cache.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("locked.rs"), fs::Permissions::from_mode(0o644))
            .expect("failed to restore locked.rs permissions");
    }
    for round in 2..=3 {
        let rewarm = hilo_cmd()
            .args(["graph", "warm"])
            .current_dir(&dir)
            .output()
            .expect("failed to spawn rewarm");
        assert!(
            rewarm.status.success(),
            "rewarm {round} failed: {}",
            String::from_utf8_lossy(&rewarm.stderr)
        );
        let rewarm_stdout = String::from_utf8_lossy(&rewarm.stdout);
        let rewarm_summary = rewarm_stdout
            .lines()
            .find(|line| line.starts_with("Coverage: "))
            .expect("rewarm should print the coverage summary");
        assert_eq!(
            rewarm_summary,
            "Coverage: 5 files = 2 contribute edges + 1 package facades (__init__.py) \
             + 2 no imports + 0 parse-miss + 0 unreadable + 0 unsupported extension",
            "rewarm {round} stdout:\n{rewarm_stdout}"
        );
        if round == 3 {
            assert!(
                rewarm_stdout.contains("[all cached, graph unchanged]"),
                "third warm should take the full-cache-hit path:\n{rewarm_stdout}"
            );
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_reconciles_census_against_warm_ledger() {
    // DF-WARPFS-43: after a warm, `graph stats` must reconcile its
    // edge-derived census against warm's own coverage accounting instead of
    // reporting two headline numbers that silently disagree. The reconcile
    // block appears on BOTH warm paths (fresh write and full-cache hit).
    let dir = unique_tempdir("stats-census-reconcile");
    fs::write(
        dir.join("app.py"),
        "import helper\n\ndef run():\n    helper.go()\n",
    )
    .expect("failed to write app.py");
    fs::write(
        dir.join("helper.py"),
        "import os\n\ndef go():\n    os.path.join('x')\n",
    )
    .expect("failed to write helper.py");
    // Zero-edge: counted by warm's Coverage line, absent from the census.
    fs::write(dir.join("constants.py"), "MAX = 1\n").expect("failed to write constants.py");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "hilo init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats");
    assert!(
        stats.status.success(),
        "graph stats failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stdout = String::from_utf8_lossy(&stats.stdout);
    let census_line = stdout
        .lines()
        .find(|l| l.starts_with("File census: "))
        .expect("stats must carry the census reconcile block:\n{stdout}");
    // 2 discovered files carry edges; constants.py is a no-imports file.
    assert!(
        census_line.contains(
            "3 discovered files = 2 contribute + 1 zero-edge (1 no imports + 0 package facades)"
        ),
        "census line must reconcile both definitions:\n  {census_line}\nfull stdout:\n{stdout}"
    );

    // The ledger refresh also happens on the full-cache-hit fast path.
    let rewarm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn cached graph warm");
    assert!(rewarm.status.success(), "rewarm failed");
    let ledger: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(dir.join(".vfs/graph/coverage.json"))
            .expect("warm must persist the coverage ledger"),
    )
    .expect("coverage ledger must be valid JSON");
    assert_eq!(ledger["schema"], 1);
    assert_eq!(ledger["discovered_files"], 3);
    assert_eq!(ledger["contributes"], 2);
    assert_eq!(ledger["no_imports"], 1);
    assert_eq!(ledger["unique_edge_sources"], 2);

    // Healed state (DF-WARPFS-170): delete a source file, re-warm, and the
    // prune must actually REMOVE the dead rows — from edges.jsonl AND the
    // DuckDB cache — so the census reconciles with NO delta clause at all.
    fs::remove_file(dir.join("helper.py")).expect("failed to remove helper.py");
    let rewarm2 = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm after deletion");
    assert!(
        rewarm2.status.success(),
        "warm after deletion failed: {}",
        String::from_utf8_lossy(&rewarm2.stderr)
    );
    let rewarm2_out = format!(
        "{}{}",
        String::from_utf8_lossy(&rewarm2.stdout),
        String::from_utf8_lossy(&rewarm2.stderr)
    );
    // The prune pass proves it dropped the dead rows, not just recounted.
    assert!(
        rewarm2_out.contains(
            "Pruned 1 stale edge(s) from edges.jsonl: 1 missing path, 0 superseded (2 rows -> 1)"
        ) && rewarm2_out.contains("cache prune: 1 stale row(s) removed from graph.db"),
        "warm after deletion must prune the dead rows from inventory and cache:\n{rewarm2_out}"
    );
    let inventory = fs::read_to_string(dir.join(".vfs/graph/edges.jsonl"))
        .expect("edges.jsonl must exist after warm");
    assert!(
        !inventory.contains("helper.py"),
        "prune must remove the deleted source's rows from edges.jsonl:\n{inventory}"
    );
    let stats2 = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats after deletion");
    assert!(stats2.status.success(), "stats after deletion failed");
    let stdout2 = String::from_utf8_lossy(&stats2.stdout);
    let census_line2 = stdout2
        .lines()
        .find(|l| l.starts_with("File census: "))
        .expect("stats must keep the reconcile block after a source deletion:\n{stdout2}");
    assert!(
        census_line2.contains(
            "1 files with edges (distinct edge sources) — warm last counted 2 discovered files = 1 contribute + 1 zero-edge (1 no imports + 0 package facades)"
        ) && !census_line2.contains("predates the last warm")
            && !census_line2.contains("stale"),
        "warm must HEAL a deleted source (census == contributes, no delta clause):\n  {census_line2}\nfull stdout:\n{stdout2}"
    );
    // The deleted source's rows left the DuckDB cache too: `related` can no
    // longer resolve the removed path as a graph id.
    let related2 = hilo_cmd()
        .args(["graph", "related", "helper.py"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph related after deletion");
    let related2_err = String::from_utf8_lossy(&related2.stderr);
    assert!(
        !related2.status.success() && related2_err.contains("'helper.py' is not in the graph"),
        "the deleted source must no longer resolve in the graph (stderr: {related2_err})"
    );

    // Drift that SURVIVES a full warm — the census>contributes clause's only
    // remaining live trigger. A hand-maintained row whose source is a file
    // warm never re-derives (constants.py carries no imports) is exempt from
    // BOTH prune rules: its endpoints exist on disk (no missing-path), and
    // `stale_reason` (hilo-graph/src/prune.rs) returns early for a `from`
    // outside the derived set, before the provenance check. The row rides
    // every full warm into the DuckDB census, which then sits ahead of the
    // ledger's contributor count — without it, the clause is reachable only
    // when the graph predates the last warm.
    let drift_row = r#"{"from":"constants.py","to":"app.py","rel":"imports","provenance":"manual","confidence":1.0}"#;
    {
        use std::io::Write as _;
        let mut inventory = fs::OpenOptions::new()
            .append(true)
            .open(dir.join(".vfs/graph/edges.jsonl"))
            .expect("edges.jsonl must exist after warm");
        writeln!(inventory, "{drift_row}").expect("failed to append the drift row");
    }
    let rewarm3 = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm after drift append");
    assert!(
        rewarm3.status.success(),
        "warm after drift append failed: {}",
        String::from_utf8_lossy(&rewarm3.stderr)
    );
    let inventory3 = fs::read_to_string(dir.join(".vfs/graph/edges.jsonl"))
        .expect("edges.jsonl must exist after the drift warm");
    assert!(
        inventory3
            .lines()
            .any(|l| l.contains(r#""from":"constants.py""#)
                && l.contains(r#""provenance":"manual""#)),
        "a full warm must NOT drop a hand-maintained row (live endpoints, manual \
         provenance) — that survival is what makes the drift reachable:\n{inventory3}"
    );
    let stats3 = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats after drift warm");
    assert!(stats3.status.success(), "stats after drift warm failed");
    let stdout3 = String::from_utf8_lossy(&stats3.stdout);
    let census_line3 = stdout3
        .lines()
        .find(|l| l.starts_with("File census: "))
        .expect("stats must keep the reconcile block after a drift append:\n{stdout3}");
    assert!(
        census_line3.contains(
            "2 files with edges (distinct edge sources) — warm last counted 2 discovered files = 1 contribute + 1 zero-edge (1 no imports + 0 package facades); 2 > 1 means the graph predates the last warm — `hilo graph warm` prunes sources whose file is gone (DF-WARPFS-170)"
        ),
        "surviving drift must surface the census>contributes clause verbatim:\n  {census_line3}\nfull stdout:\n{stdout3}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_without_ledger_prints_no_census_block() {
    // Degraded mode (ledger absent/corrupt): stats keeps its pre-ledger
    // output shape — no census block, no failure.
    let dir = unique_tempdir("stats-no-ledger");
    fs::write(
        dir.join("app.py"),
        "import os\n\ndef go():\n    os.path.join('x')\n",
    )
    .expect("failed to write app.py");
    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "hilo init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm");
    assert!(warm.status.success(), "warm failed");
    fs::remove_file(dir.join(".vfs/graph/coverage.json"))
        .expect("failed to remove the ledger for the degraded-mode probe");

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats");
    assert!(
        stats.status.success(),
        "stats without a ledger must still succeed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stdout = String::from_utf8_lossy(&stats.stdout);
    assert!(
        !stdout.contains("File census:"),
        "no census block without a ledger:\n{stdout}"
    );
    assert!(
        stdout.contains("Total files with edges: 1"),
        "the edge census is still reported (labelled):\n{stdout}"
    );
    // DF-WARPFS-72: without a ledger the discovery census must be named as
    // UNKNOWN — printing a fabricated 0 or silently echoing the edge census
    // would re-create the misleading single number this row exists for.
    assert!(
        stdout.contains("Total files discovered: unknown"),
        "an unwarmed project must say the discovery census is unknown:\n{stdout}"
    );
    assert!(
        !stdout.contains("Total files:"),
        "no bare unlabelled `Total files:` headline:\n{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_reports_the_real_file_count_of_a_two_file_project() {
    // DF-WARPFS-72 acceptance, verbatim: "in a fresh 2-file project,
    // `hilo graph stats` prints a Total files count of 2 even when only one
    // file has an import edge". `src/util.rs` carries no imports, so it never
    // becomes an edge SOURCE and the edge census alone says 1 — the discovery
    // census from warm's ledger is what carries the project's real 2.
    let dir = unique_tempdir("stats-two-file-census");
    fs::create_dir_all(dir.join("src")).expect("failed to create src");
    // The Cargo manifest is what gives the Rust extractor its crate context —
    // without it the `use crate::util;` below emits no edge at all and the
    // graph stays empty (verified live, DF-WARPFS-72).
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("failed to write Cargo.toml");
    fs::write(
        dir.join("src/lib.rs"),
        "mod util;\n\nuse crate::util;\n\npub fn run() -> usize {\n    util::twice(2)\n}\n",
    )
    .expect("failed to write src/lib.rs");
    fs::write(
        dir.join("src/util.rs"),
        "pub fn twice(n: usize) -> usize {\n    n * 2\n}\n",
    )
    .expect("failed to write src/util.rs");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "hilo init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats");
    assert!(
        stats.status.success(),
        "graph stats failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stdout = String::from_utf8_lossy(&stats.stdout);
    assert!(
        stdout.contains("Total files discovered: 2"),
        "the 2-file project must headline 2 discovered files:\n{stdout}"
    );
    assert!(
        stdout.contains("Total files with edges: 1"),
        "and name the edge census separately (util.rs has no imports):\n{stdout}"
    );
    assert!(
        !stdout.contains("Total files:"),
        "no bare unlabelled `Total files:` headline:\n{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_stats_headlines_cannot_diverge_from_the_warm_ledger() {
    // DF-WARPFS-72 criterion 3: the two headline counts `graph stats` prints
    // are exactly the two numbers warm's ledger records — discovered files and
    // contributors. A tree with BOTH edge-less and edge-ful files is the case
    // where a silent divergence is possible, so both are asserted against the
    // ledger written by the same run's warm.
    let dir = unique_tempdir("stats-ledger-parity");
    fs::write(
        dir.join("app.py"),
        "import helper\n\ndef run():\n    helper.go()\n",
    )
    .expect("failed to write app.py");
    fs::write(
        dir.join("helper.py"),
        "import os\n\ndef go():\n    os.path.join('x')\n",
    )
    .expect("failed to write helper.py");
    // Zero-edge: discovered by warm, never an edge source.
    fs::write(dir.join("constants.py"), "MAX = 1\n").expect("failed to write constants.py");

    for args in [vec!["init"], vec!["graph", "warm"]] {
        let out = hilo_cmd()
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("failed to spawn hilo");
        assert!(
            out.status.success(),
            "hilo {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let ledger: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(dir.join(".vfs/graph/coverage.json"))
            .expect("warm must persist the coverage ledger"),
    )
    .expect("coverage ledger must be valid JSON");
    let discovered = ledger["discovered_files"]
        .as_u64()
        .expect("ledger must carry discovered_files");
    let contributes = ledger["contributes"]
        .as_u64()
        .expect("ledger must carry contributes");
    assert_eq!(
        (discovered, contributes),
        (3, 2),
        "fixture premise: 3 discovered files, 2 of which emit edges"
    );

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats");
    assert!(
        stats.status.success(),
        "graph stats failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stdout = String::from_utf8_lossy(&stats.stdout);
    assert!(
        stdout.contains(&format!("Total files discovered: {discovered}")),
        "stats' discovered headline must equal the ledger's discovered_files ({discovered}):\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("Total files with edges: {contributes}")),
        "stats' edge census must equal the ledger's contributes ({contributes}):\n{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_help_documents_discovery_overrides() {
    let output = hilo_cmd()
        .args(["graph", "warm", "--help"])
        .output()
        .expect("failed to spawn graph warm help");
    assert!(
        output.status.success(),
        "graph warm --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    for term in [
        "dependency",
        "cache",
        "vendor",
        "hidden",
        "graph.include_paths",
        ".vfs/manifest.yaml",
        "manifest.yaml",
        ".hiloignore",
        "backend sync",
        "does not override graph discovery",
    ] {
        assert!(
            help.contains(term),
            "warm help should contain {term:?}: {help}"
        );
    }
}

// ─────────────────────── graph warm ───────────────────────

#[test]
fn graph_warm_workspace_indexes_members_and_marks_cross_repo_edges_external() {
    let dir = unique_tempdir("warm-workspace-external");
    let auth = dir.join("auth-service/src");
    let shared = dir.join("shared-lib/src");
    fs::create_dir_all(&auth).expect("create auth-service source tree");
    fs::create_dir_all(&shared).expect("create shared-lib source tree");
    fs::write(
        auth.join("index.ts"),
        "import { authenticate } from '../../shared-lib/src/index';\nexport const login = () => authenticate();\n",
    )
    .expect("write auth-service import");
    fs::write(
        shared.join("index.ts"),
        "export function authenticate() { return true; }\n",
    )
    .expect("write shared-lib export");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::write(
        dir.join(".vfs/manifest.yaml"),
        "version: 2\nproject:\n  name: workspace\nrepos:\n  - name: auth-service\n    url: /tmp/auth-service\n    ref: main\n    at: auth-service\n  - name: shared-lib\n    url: /tmp/shared-lib\n    ref: main\n    at: shared-lib\n",
    )
    .expect("write workspace manifest");

    let warm = hilo_cmd()
        .args(["graph", "warm", "--workspace"])
        .current_dir(&dir)
        .output()
        .expect("spawn workspace graph warm");
    assert!(
        warm.status.success(),
        "workspace warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_stdout = String::from_utf8_lossy(&warm.stdout);
    assert!(
        warm_stdout.contains("Coverage: 2 files"),
        "workspace warm must count both member files: {warm_stdout}"
    );
    let edges = fs::read_to_string(dir.join(".vfs/graph/edges.jsonl"))
        .expect("read workspace edge inventory");
    assert!(
        edges.contains("external:shared-lib:src/index.ts"),
        "cross-repo import must be stored as an external edge: {edges}"
    );

    let related = hilo_cmd()
        .args([
            "graph",
            "related",
            "auth-service/src/index.ts",
            "--direction",
            "both",
        ])
        .current_dir(&dir)
        .output()
        .expect("spawn related query");
    assert!(
        related.status.success(),
        "related query failed: {}",
        String::from_utf8_lossy(&related.stderr)
    );
    let related_stdout = String::from_utf8_lossy(&related.stdout);
    assert!(
        related_stdout.contains("external:shared-lib:src/index.ts"),
        "related query must show the imported workspace member: {related_stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_creates_graph_directory() {
    // `graph warm` should create `.vfs/graph/` and produce edges.
    let dir = unique_tempdir("warm");

    // Create a small project with imports.
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    // main.go imports fmt and helper — helper.go defines helper.
    fs::write(
        src.join("main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");
    fs::write(
        src.join("helper.go"),
        "package main\nfunc Helper() string { return \"help\" }\n",
    )
    .expect("failed to write helper.go");

    // Initialize VFS first.
    let init_output = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init_output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_output.stderr)
    );

    // Run graph warm.
    let output = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");

    assert!(
        output.status.success(),
        "graph warm should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The .vfs/graph/ directory should exist.
    assert!(
        dir.join(".vfs").join("graph").exists(),
        ".vfs/graph/ was not created by graph warm"
    );

    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Excluded "),
        "warm with no pruned sources must not print a zero-exclusion summary"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_clean_rewarms_after_invalidating_parse_cache() {
    // GAP-070: cleaning the graph must also invalidate the per-file parse
    // cache, otherwise the immediate warm takes the all-cached fast path and
    // never recreates edges.jsonl or graph.db.
    let dir = unique_tempdir("graph-clean-rewarm");
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    fs::write(
        src.join("main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn first graph warm");
    assert!(
        warm.status.success(),
        "first graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let parse_cache = dir.join(".vfs/graph/.parse_cache.json");
    assert!(
        parse_cache.exists(),
        "first warm must populate the parse cache"
    );

    let clean = hilo_cmd()
        .args(["graph", "clean"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph clean");
    assert!(
        clean.status.success(),
        "graph clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(
        String::from_utf8_lossy(&clean.stdout).contains(".parse_cache.json"),
        "graph clean must report removing the parse cache: {}",
        String::from_utf8_lossy(&clean.stdout)
    );
    assert!(
        !parse_cache.exists(),
        "graph clean must remove the per-file parse cache"
    );

    // Do not touch the source between clean and warm: this is the stale-cache
    // recovery path that previously hit the all-cached early return.
    let rewarm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph warm after clean");
    assert!(
        rewarm.status.success(),
        "graph warm after clean failed: {}",
        String::from_utf8_lossy(&rewarm.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&rewarm.stdout).contains("[all cached, graph unchanged]"),
        "rewarm must reparse files after clean: {}",
        String::from_utf8_lossy(&rewarm.stdout)
    );

    let stats = hilo_cmd()
        .args(["graph", "stats"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph stats after rewarm");
    assert!(
        stats.status.success(),
        "graph stats failed after rewarm: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats_stdout = String::from_utf8_lossy(&stats.stdout);
    let total_edges = stats_stdout
        .lines()
        .find_map(|line| {
            line.strip_prefix("Total edges: ")?
                .split_whitespace()
                .next()?
                .parse::<usize>()
                .ok()
        })
        .expect("graph stats must report total edges after rewarm");
    assert!(
        total_edges > 0,
        "graph stats must prove the rebuilt graph is non-empty: {stats_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_language_filter_unknown_errors() {
    // `--language` with an unsupported language should exit non-zero.
    let dir = unique_tempdir("warm-lang");

    // Init first.
    let init_output = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init_output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_output.stderr)
    );

    let output = hilo_cmd()
        .args(["graph", "warm", "--language", "cobol"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");

    assert!(
        !output.status.success(),
        "graph warm with unknown language should exit non-zero"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown language") || stderr.contains("cobol"),
        "stderr should mention the unknown language, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── graph impact (absent path) ───────────────────────

#[test]
fn graph_impact_nonexistent_file_errors() {
    // QA-WARPFS-029: fixture-owned query root, so the subject is resolved and
    // looked up against THIS project's empty graph — never an ancestor's.
    let dir = isolated_graph_root("impact");

    let output = hilo_cmd()
        .args(["graph", "impact", "nonexistent.rs"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph impact");

    // Contract (GAP-039): a path absent from the graph AND from disk must fail
    // loudly with a non-zero exit and a "not in the graph" error — not silently
    // succeed with an empty result that is indistinguishable from a real node
    // with no dependents.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "graph impact on nonexistent file should exit non-zero, stderr: {stderr}"
    );
    assert!(
        stderr.contains("is not in the graph"),
        "stderr should identify the path as not in the graph, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_impact_bare_symbol_matches_owner_file_and_reports_resolution_errors() {
    let dir = unique_tempdir("impact-symbol");
    fs::create_dir_all(dir.join("src")).expect("failed to create source dir");
    fs::write(dir.join("src/__init__.py"), "").expect("failed to write package init");
    fs::write(
        dir.join("src/owner.py"),
        "from src.dep import dep_symbol\n\ndef unique_symbol():\n    return dep_symbol()\n",
    )
    .expect("failed to write owner");
    fs::write(dir.join("src/dep.py"), "def dep_symbol():\n    return 1\n")
        .expect("failed to write dependency");
    fs::write(
        dir.join("src/consumer.py"),
        "from src.owner import unique_symbol\n",
    )
    .expect("failed to write consumer");
    init_project(&dir);
    run_hilo_ok(&dir, &["graph", "warm"]);

    let owner = run_hilo_ok(
        &dir,
        &[
            "graph",
            "impact",
            "src/owner.py",
            "--max-depth",
            "3",
            "--format",
            "json",
        ],
    );
    let symbol = run_hilo_ok(
        &dir,
        &[
            "graph",
            "impact",
            "unique_symbol",
            "--max-depth",
            "3",
            "--format",
            "json",
        ],
    );
    let owner_json: serde_json::Value = serde_json::from_str(&owner).expect("owner JSON");
    let symbol_json: serde_json::Value = serde_json::from_str(&symbol).expect("symbol JSON");
    assert_eq!(symbol_json, owner_json);
    assert_eq!(symbol_json["subject"], "src/owner.py");

    let unknown = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "impact", "missing_symbol"])
            .current_dir(&dir),
    );
    assert!(!unknown.status.success());
    let unknown_stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        unknown_stderr.contains("is not in the graph"),
        "{unknown_stderr}"
    );

    fs::write(
        dir.join("src/other.py"),
        "from src.dep import dep_symbol\n\ndef unique_symbol():\n    return dep_symbol()\n",
    )
    .expect("failed to write ambiguous owner");
    run_hilo_ok(&dir, &["graph", "warm"]);
    let ambiguous = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "impact", "unique_symbol"])
            .current_dir(&dir),
    );
    assert!(!ambiguous.status.success());
    let ambiguous_stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        ambiguous_stderr.contains("is ambiguous"),
        "{ambiguous_stderr}"
    );
    assert!(
        ambiguous_stderr.contains("src/owner.py"),
        "{ambiguous_stderr}"
    );
    assert!(
        ambiguous_stderr.contains("src/other.py"),
        "{ambiguous_stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── graph module (unknown prefix, GAP-085) ───────────────────────

#[test]
fn graph_module_unknown_prefix_errors() {
    let dir = unique_tempdir("module");

    let output = hilo_cmd()
        .args(["graph", "module", "no/such/dir"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph module");

    // Contract (GAP-085): a prefix that is neither a directory on disk nor
    // named by the graph must fail loudly with a non-zero exit and an error
    // naming the prefix — never a success-shaped `Files: 0` report that an
    // agent reads as "this module has no files". The directory is fresh and
    // unwarmed, so this also pins that the check runs before the "No graph
    // data" path.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "graph module on an unknown prefix should exit non-zero, stderr: {stderr}"
    );
    assert!(
        stderr.contains("no/such/dir"),
        "stderr should name the prefix, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── graph related (absent path) ─────────────────────

#[test]
fn graph_related_nonexistent_file_errors() {
    let dir = unique_tempdir("related");

    let cases: [&[&str]; 2] = [
        &["graph", "related", "nonexistent.rs"],
        &[
            "graph",
            "related",
            "nonexistent.rs",
            "--direction",
            "reverse",
        ],
    ];

    for args in cases {
        let output = hilo_cmd()
            .args(args)
            .current_dir(&dir)
            .output()
            .expect("failed to spawn hilo graph related");

        // Contract (GAP-059): `related` must fail loudly on a path absent
        // from the graph AND from disk, exactly like `graph impact` does — a
        // silent "No outgoing/incoming edges" line with exit 0 is
        // indistinguishable from a real node with no edges.
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "graph related {args:?} on nonexistent file should exit non-zero, stderr: {stderr}"
        );
        assert!(
            stderr.contains("is not in the graph"),
            "stderr should identify the path as not in the graph, got: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────── graph: file: prefix + id-form teaching (DF-WARPFS-2) ───────

/// DF-WARPFS-2: `hilo graph impact/related` must accept a `file:`-prefixed
/// repo-relative path exactly like the bare path (the dogfood run showed the
/// CLI rejecting the documented id form with a file-not-found-shaped error),
/// and an unresolvable target's error must teach the three accepted id
/// shapes instead of reading as plain file-not-found.
#[test]
fn graph_accepts_file_prefixed_path_and_teaches_id_forms() {
    // QA-WARPFS-029: fixture-owned query root. `file:main.go` must resolve
    // against the fixture's own empty graph; an ancestor store would answer
    // (or mis-answer) from the operator's tree.
    let dir = isolated_graph_root("file-prefix");
    fs::write(dir.join("main.go"), "package main\n\nimport \"fmt\"\n")
        .expect("failed to write main.go");

    // Both subcommands: the `file:` form must resolve like the bare form
    // (exit 0, and NOT the unresolvable-target error).
    for args in [
        vec!["graph", "impact", "file:main.go"],
        vec!["graph", "related", "file:main.go"],
    ] {
        let output = hilo_cmd()
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("failed to spawn hilo graph");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{args:?} on file:main.go should succeed, stderr: {stderr}"
        );
        assert!(
            !stderr.contains("is not in the graph"),
            "{args:?} must not read as file-not-found, stderr: {stderr}"
        );
        assert!(
            !stdout.contains("is not in the graph"),
            "{args:?} must not read as file-not-found, stdout: {stdout}"
        );
    }

    // An unresolvable target (bare and `file:` forms) must exit non-zero
    // with the stable "is not in the graph" substring AND the id-form hint.
    for target in ["nonexistent.rs", "file:nonexistent.rs"] {
        let output = hilo_cmd()
            .args(["graph", "impact", target])
            .current_dir(&dir)
            .output()
            .expect("failed to spawn hilo graph impact");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "graph impact {target} should exit non-zero, stderr: {stderr}"
        );
        for form in [
            "is not in the graph",
            "Accepted id forms",
            "bare repo-relative path",
            "sys:<header>",
            "local:<specifier>",
            "local:adlist.h",
            "pkg:<crate>",
        ] {
            assert!(
                stderr.contains(form),
                "stderr must name '{form}' for {target}, got: {stderr}"
            );
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────── graph related (GAP-083 file vs crate level) ───────────────

/// GAP-083: a reverse query on a file with ZERO file-level importers but N
/// crate-level ones must say so. The summary line comes first (so "0 files
/// import this" can never be mistaken for "N files import this file's crate")
/// and every row is explicitly labelled crate-level instead of the misleading
/// `[external package]` tag, which hid that the row is crate-scoped.
#[test]
fn graph_related_reverse_reports_file_level_and_crate_level_counts() {
    let dir = unique_tempdir("related-crate-level");

    // Two-crate workspace: only crates/b imports crate `a`, so the sole
    // dependents of crates/a/src/lib.rs live on the `pkg:a` node.
    fs::create_dir_all(dir.join("crates/a/src")).expect("failed to create crates/a/src");
    fs::create_dir_all(dir.join("crates/b/src")).expect("failed to create crates/b/src");
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
    )
    .expect("failed to write workspace Cargo.toml");
    fs::write(
        dir.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
    )
    .expect("failed to write crates/a/Cargo.toml");
    fs::write(dir.join("crates/a/src/lib.rs"), "pub struct Glob;\n")
        .expect("failed to write crates/a/src/lib.rs");
    fs::write(
        dir.join("crates/b/Cargo.toml"),
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
    )
    .expect("failed to write crates/b/Cargo.toml");
    fs::write(
        dir.join("crates/b/src/main.rs"),
        "use a::Glob;\nfn main() {}\n",
    )
    .expect("failed to write crates/b/src/main.rs");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // The importer's edge must exist in the graph: `related` only lazily parses
    // the QUERIED file, so warm is what puts crates/b/src/main.rs in.
    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    let output = hilo_cmd()
        .args([
            "graph",
            "related",
            "crates/a/src/lib.rs",
            "--direction",
            "reverse",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph related");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "graph related failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "expected output, got: {stdout:?}");

    // 1. The summary line comes FIRST and names 0 direct (file-level)
    //    dependents plus the real crate-level count and node.
    let summary = lines[0];
    assert!(
        summary.starts_with("0 direct (file-level) dependents;"),
        "first line must be the file-level summary, got: {summary:?}"
    );
    assert!(
        summary.contains("1 crate-level dependents via pkg:a"),
        "summary must name the crate-level count and node, got: {summary:?}"
    );

    // 2. Rows come after the summary; here every row is crate-level and must
    //    say so explicitly (and never be called an external package — pkg:a is
    //    an in-repo workspace member).
    assert!(
        lines.len() > 1,
        "crate-level rows must still be listed after the summary: {stdout:?}"
    );
    for row in &lines[1..] {
        assert!(
            row.contains("[crate-level pkg:a]"),
            "every crate-level row must be explicitly labelled, got: {row:?}"
        );
        assert!(
            !row.contains("[external package]"),
            "an in-repo crate node must not be called an external package: {row:?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────── project preconditions (GAP-086) ───────────────

#[test]
fn graph_warm_without_init_errors_naming_init() {
    // A tree that is not a Hilo project must be refused: warm used to walk it
    // and leave a partial `.vfs/graph/` (parse cache, edges.jsonl, DuckDB
    // cache) with no manifest and none of the standard `.vfs/` layout.
    let dir = unique_tempdir("warm-without-init");
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    fs::write(
        src.join("main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");

    let output = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");

    assert!(
        !output.status.success(),
        "warm without a project must exit non-zero; stdout was:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("hilo init"),
        "the error must name the fix (`hilo init`), got: {stderr}"
    );
    assert!(
        !dir.join(".vfs").exists(),
        "a refused warm must not scatter .vfs state into a non-project tree"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_without_init_creates_no_partial_graph() {
    // Same refusal, asserted on the exact artifacts the defect produced: no
    // parse cache, no edges, no DuckDB cache, no warm marker.
    let dir = unique_tempdir("warm-without-init-artifacts");
    fs::write(dir.join("lib.rs"), "fn lib() {}\n").expect("failed to write lib.rs");

    let output = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");
    assert!(!output.status.success(), "warm without init must fail");

    for artifact in [
        ".vfs/graph/.parse_cache.json",
        ".vfs/graph/.last_warm",
        ".vfs/graph/.last_reconcile",
        ".vfs/graph/edges.jsonl",
        ".vfs/graph/graph.db",
    ] {
        assert!(
            !dir.join(artifact).exists(),
            "{artifact} must not exist after a refused warm"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_warm_after_init_still_warms() {
    // Positive control for the refusal: with a manifest present the same tree
    // warms exactly as before, producing the graph artifacts.
    let dir = unique_tempdir("warm-after-init");
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    fs::write(
        src.join("main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");

    init_project(&dir);
    let stdout = run_hilo_ok(&dir, &["graph", "warm"]);
    assert!(
        stdout.contains("Discovered"),
        "warm must report its discovery summary, got: {stdout}"
    );
    assert!(
        dir.join(".vfs").join("graph").join("edges.jsonl").exists(),
        "init + warm must still produce edges.jsonl"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────── graph surfaces scope (GAP-112) ───────────────

/// Build a minimal tree carrying the Hilo workspace markers so `hilo graph
/// surfaces` classifies it as `self` without touching the real checkout.
fn hilo_marker_fixture(label: &str) -> PathBuf {
    let dir = unique_tempdir(label);
    for marker in [
        "hilo-cli/src/cli.rs",
        "hilo-mcp/src/tools/mod.rs",
        "hilo-graph/src/lib.rs",
    ] {
        let path = dir.join(marker);
        fs::create_dir_all(path.parent().expect("marker path has a parent"))
            .expect("failed to create marker dir");
        fs::write(&path, "").expect("failed to write marker");
    }
    dir
}

#[test]
fn graph_surfaces_declares_self_scope_on_a_hilo_tree() {
    // A tree carrying the Hilo workspace markers keeps the Hilo self-audit:
    // the compiled rows are returned, `scope` is `self`, and the inventory is
    // written into the tree's own `.vfs/graph/surfaces.jsonl`.
    let dir = hilo_marker_fixture("surfaces-self");

    let output = hilo_cmd()
        .args(["graph", "surfaces", "--json"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph surfaces");

    assert!(
        output.status.success(),
        "a Hilo tree must keep surfacing its self-inventory: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value =
        serde_json::from_str(&stdout).expect("graph surfaces --json must print JSON");
    assert_eq!(value["scope"], "self", "Hilo tree scope: {stdout}");
    let surfaces = value["surfaces"]
        .as_array()
        .expect("surfaces must be a JSON array");
    assert!(!surfaces.is_empty(), "the self-inventory must not be empty");
    for row in surfaces {
        let owner = row["owner_file"].as_str().unwrap_or_default();
        assert!(
            owner.starts_with("hilo-"),
            "every self row must be owned by a Hilo source file, got {owner:?}"
        );
    }
    assert!(
        dir.join(".vfs/graph/surfaces.jsonl").exists(),
        "the self-inventory must be persisted"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_surfaces_declares_foreign_scope_without_hilo_rows() {
    // A repository that is not Hilo must never receive Hilo's own rows as its
    // surfaces: the result is an explicit self-only scope, zero rows, no
    // write, and a non-zero exit so a caller cannot read it as a passing
    // empty report (GAP-112).
    let dir = unique_tempdir("surfaces-foreign");
    fs::create_dir_all(dir.join("src")).expect("failed to create src");
    fs::write(dir.join("src/main.go"), "package main\n").expect("failed to write main.go");

    let output = hilo_cmd()
        .args(["graph", "surfaces", "--json"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph surfaces");

    assert!(
        !output.status.success(),
        "a foreign repo must be refused, not answered with Hilo self-data"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .expect("a foreign --json run must still print the scope marker");
    assert_eq!(value["scope"], "foreign", "foreign scope: {stdout}");
    assert_eq!(
        value["surfaces"].as_array().map(|a| a.len()),
        Some(0),
        "no Hilo-owned row may be presented as target coverage: {stdout}"
    );
    assert_eq!(value["census"].as_array().map(|a| a.len()), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a Hilo workspace"),
        "the refusal must name the reason, got: {stderr}"
    );
    assert!(
        !dir.join(".vfs").exists(),
        "a refused foreign run must not scatter .vfs state into the target tree"
    );

    // Text mode states the same explicit scope.
    let text = hilo_cmd()
        .args(["graph", "surfaces"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph surfaces");
    assert!(!text.status.success(), "text mode must refuse too");
    let text_stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        text_stdout.contains("scope: foreign"),
        "text mode must declare the foreign scope, got: {text_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────── ignored cache artifacts (GAP-086) ───────────────

/// The repository root — this crate lives in `<root>/hilo-cli`.
#[cfg(unix)]
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hilo-cli must have a parent directory")
        .to_path_buf()
}

/// `git` in `dir`, isolated from the developer's global/system config so the
/// verdict comes from the repository's own committed `.gitignore`.
#[cfg(unix)]
fn git_in(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .expect("failed to run git")
}

#[cfg(unix)]
#[test]
fn repo_gitignore_ignores_only_the_rebuildable_cache_artifacts() {
    let root = repo_root();
    let out = git_in(
        &root,
        &[
            "check-ignore",
            "-v",
            ".vfs/graph/.parse_cache.json",
            ".vfs/graph/.last_reconcile",
        ],
    );
    assert!(
        out.status.success(),
        "both cache artifacts must be ignored, check-ignore said: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        text.lines().count(),
        2,
        "expected one ignore verdict per artifact, got: {text}"
    );
    assert!(
        text.lines().all(|l| l.starts_with(".gitignore:")),
        "the rules must come from the committed .gitignore, got: {text}"
    );

    // Precision: inventory truth must NOT be swallowed by a broad rule.
    for path in [".vfs/manifest.yaml", ".vfs/graph/edges.jsonl"] {
        let out = git_in(&root, &["check-ignore", "-v", path]);
        assert!(
            !out.status.success(),
            "{path} is inventory truth and must stay visible, but it is ignored: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let tracked = git_in(&root, &["ls-files", "--error-unmatch", path]);
        assert!(
            tracked.status.success(),
            "{path} must be tracked in this repository: {}",
            String::from_utf8_lossy(&tracked.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn init_warm_classify_leaves_no_untracked_cache_artifacts_in_a_fresh_clone() {
    let dir = unique_tempdir("gap086-fresh-clone");
    // A fresh clone's ignore rules come from the repo's committed .gitignore.
    fs::copy(repo_root().join(".gitignore"), dir.join(".gitignore"))
        .expect("failed to copy the repository .gitignore");

    // A real project: two Go files so warm emits edges and reconcile stamps.
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    fs::write(
        src.join("main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");
    fs::write(
        src.join("helper.go"),
        "package main\nfunc Helper() string { return \"help\" }\n",
    )
    .expect("failed to write helper.go");

    let init = git_in(&dir, &["init", "-q"]);
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    init_project(&dir);
    run_hilo_ok(&dir, &["graph", "warm"]);
    run_hilo_ok(&dir, &["classify"]);

    // Premise: the artifacts the acceptance criterion names really exist.
    for artifact in [".vfs/graph/.parse_cache.json", ".vfs/graph/.last_reconcile"] {
        assert!(
            dir.join(artifact).exists(),
            "premise failed: {artifact} must exist after init+warm+classify"
        );
    }

    let status = git_in(
        &dir,
        &[
            "status",
            "--porcelain",
            "-uall",
            "--",
            ".vfs/graph/.parse_cache.json",
            ".vfs/graph/.last_reconcile",
        ],
    );
    assert!(
        status.status.success(),
        "git status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.is_empty(),
        "cache artifacts must not be untracked after init+warm+classify: {text}"
    );

    // Precision control in the same tree: inventory truth is still reported
    // as untracked (nothing committed here), so the ignore rule hides only
    // the cache files.
    let inventory = git_in(
        &dir,
        &[
            "status",
            "--porcelain",
            "-uall",
            "--",
            ".vfs/manifest.yaml",
            ".vfs/graph/edges.jsonl",
        ],
    );
    let text = String::from_utf8_lossy(&inventory.stdout);
    for path in [".vfs/manifest.yaml", ".vfs/graph/edges.jsonl"] {
        assert!(
            text.contains(&format!("?? {path}")),
            "{path} must stay visible as untracked, got: {text}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── serve ───────────────────────

#[test]
fn serve_mcp_exits_cleanly_on_eof() {
    // `serve --mcp` starts the MCP stdio server.  With no stdin piped
    // (Command::output gives an empty/closed stdin) the server reads EOF
    // immediately and exits 0.  GAP-086: the server requires a project root,
    // so run it in an initialized project (an empty one is valid).
    let dir = unique_tempdir("serve-eof");
    init_project(&dir);
    let output = hilo_cmd()
        .args(["serve", "--mcp"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo serve --mcp");

    assert!(
        output.status.success(),
        "serve --mcp should exit 0 on stdin EOF: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("MCP server started"),
        "an initialized (empty) project must start the server"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_mcp_without_project_errors_naming_init() {
    // GAP-086: outside a Hilo project the server used to start and answer
    // from a zeroed graph. It must refuse up front and name `hilo init`.
    let dir = unique_tempdir("serve-without-project");
    let output = hilo_cmd()
        .args(["serve", "--mcp"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo serve --mcp");

    assert!(
        !output.status.success(),
        "serve --mcp outside a project must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("hilo init"),
        "the error must name the fix (`hilo init`), got: {stderr}"
    );
    assert!(
        !stderr.contains("MCP server started"),
        "the server must not start before the project precondition: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a refused server must not emit JSON-RPC bytes on stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_without_flag_errors() {
    let output = hilo_cmd()
        .args(["serve"])
        .output()
        .expect("failed to spawn hilo serve");

    assert!(
        !output.status.success(),
        "serve without --mcp should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--mcp"),
        "stderr should mention --mcp, got: {stderr}"
    );
}

/// Extract the tool count from `hilo serve --help`.
///
/// The help states it as `Exposes <N> vfs_* tools`; reading the number out of
/// that sentence keeps the assertion tied to the tool set instead of to a
/// literal copied into the test.
fn advertised_tool_count(help: &str) -> usize {
    const MARKER: &str = "Exposes ";
    let start = help.find(MARKER).unwrap_or_else(|| {
        panic!("help must state the tool count as `{MARKER}<N> vfs_* tools`, got:\n{help}")
    }) + MARKER.len();
    let rest = &help[start..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    assert!(
        !digits.is_empty(),
        "expected a digit after `{MARKER}` in the help text:\n{help}"
    );
    assert!(
        rest[digits.len()..].starts_with(" vfs_* tools"),
        "the advertised count must be followed by ` vfs_* tools`:\n{help}"
    );
    digits.parse().expect("tool count must fit in usize")
}

/// GAP-088: `hilo serve --help` advertises a tool count that must equal the
/// number of descriptors `tools/list` returns — `hilo_mcp::tools::list_tools()`
/// is the single source of truth (its absolute value, 17, is pinned by
/// `hilo-mcp/tests/mcp_test.rs::test_tools_list`). A tool added or removed
/// without updating the help text fails here, naming the number to write.
#[test]
fn serve_help_tool_count_matches_tools_list() {
    let output = hilo_cmd()
        .args(["serve", "--help"])
        .output()
        .expect("failed to spawn hilo serve --help");

    assert!(
        output.status.success(),
        "serve --help should exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let help = String::from_utf8_lossy(&output.stdout);
    let advertised = advertised_tool_count(&help);
    let actual = hilo_mcp::tools::list_tools().len();

    assert_eq!(
        advertised, actual,
        "`hilo serve --help` advertises {advertised} tools but tools/list returns {actual} — \
         update the Serve doc comment in hilo-cli/src/main.rs:\n{help}"
    );
}

/// GAP-090: every live top-level doc that advertises an MCP tool count must
/// agree with `hilo_mcp::tools::list_tools()` — the same source of truth the
/// `serve --help` guard above pins. The list below is an explicit ALLOWLIST,
/// not a tree walk, by construction: `docs/dogfood/**`, `CHANGELOG.md`,
/// `.gitreins/history/**` and `SKILL.md` are dated historical records that
/// legitimately quote older counts (SKILL.md's `15 tools` mentions sit inside
/// its "Field Notes — dogfood 2026-08-13" section), and scanning them would
/// fail the suite for history that was true when it was written. Never
/// "improve" this into an unbounded repo walk.
///
/// `AGENTS.md` was in this list and is deliberately out (COV-5): it is a
/// harness-protected agent-instruction file — a write to it is refused outside
/// an interactive approval — so it cannot be kept in lockstep with
/// `list_tools()` by a worker, and a guard that can only go red is not a
/// guard. The count it carries is therefore stale by design, not by neglect.
#[cfg(unix)]
#[test]
fn live_docs_tool_count_matches_tools_list() {
    const LIVE_DOCS: &[&str] = &[
        "README.md",
        "CONTRIBUTING.md",
        "docs/index.md",
        "docs/hilo-mcp.md",
        "docs/mcp-tools.md",
    ];
    let root = repo_root();
    let actual = hilo_mcp::tools::list_tools().len();

    let mut problems: Vec<String> = Vec::new();
    for doc in LIVE_DOCS {
        let path = root.join(doc);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                problems.push(format!("{doc}: missing or unreadable ({err})"));
                continue;
            }
        };
        let mut claims = 0;
        for (idx, line) in text.lines().enumerate() {
            for count in tool_count_claims(line) {
                claims += 1;
                if count != actual {
                    problems.push(format!(
                        "{doc}:{}: advertises {count} tools but the server \
                         exposes {actual} — line reads: {line}",
                        idx + 1
                    ));
                }
            }
        }
        if claims == 0 {
            problems.push(format!(
                "{doc}: no `<N> tools` claim found — every file in this \
                 allowlist carries one today; if the wording changed, check \
                 it by hand against the real count ({actual})"
            ));
        }
    }

    assert!(
        problems.is_empty(),
        "live docs disagree with hilo_mcp::tools::list_tools() ({actual} tools):\n  {}",
        problems.join("\n  ")
    );
}

/// All `<N> tools` / `<N> vfs_* tools` counts advertised on one line.
/// Total parse: a line without a count claim yields an empty vec, never a
/// panic, so docs gaining unrelated prose later cannot break the suite.
fn tool_count_claims(line: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    let mut counts = Vec::new();
    let mut from = 0;
    while let Some(rel) = line[from..].find("tools") {
        let abs = from + rel;
        // Optional literal `vfs_* ` prefix (`17 vfs_* tools`).
        let head = line[..abs]
            .strip_suffix("vfs_* ")
            .map_or(abs, |stem| stem.len() + "vfs_* ".len());
        // `<N> ` must sit immediately before the (prefix-stripped) word.
        if head > 0 && bytes[head - 1] == b' ' {
            let digits_end = head - 1;
            let mut start = digits_end;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            if start < digits_end {
                if let Ok(n) = line[start..digits_end].parse::<usize>() {
                    counts.push(n);
                }
            }
        }
        from = abs + "tools".len();
    }
    counts
}

#[test]
fn mcp_stdio_stdout_is_pure_jsonrpc() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = unique_tempdir("mcp-purity");
    // GAP-086: the MCP server requires a project root.
    init_project(&dir);
    let mut child = spawn_hilo_with_retry(
        hilo_cmd()
            .args(["serve", "--mcp"])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );

    // Naive client: send initialize -> tools/list -> tools/call, then EOF.
    {
        let stdin = child.stdin.as_mut().expect("stdin not piped");
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .expect("failed to write initialize");
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
            .expect("failed to write tools/list");
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"vfs_get_metadata\",\"arguments\":{\"path\":\"/nonexistent/hilo-mcp-purity-test\"}}}\n")
            .expect("failed to write tools/call");
    } // stdin dropped -> EOF -> server exits

    let output = child
        .wait_with_output()
        .expect("failed to wait for hilo serve --mcp");
    assert!(
        output.status.success(),
        "serve --mcp exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Every stdout line must be a JSON-RPC response — zero non-JSON-RPC bytes.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected exactly 3 JSON-RPC responses, got {lines:?}"
    );
    for (line, id) in lines.iter().zip([1i64, 2, 3]) {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout line is not valid JSON ({e}): {line:?}"));
        assert_eq!(v["jsonrpc"], "2.0", "stdout line is not JSON-RPC: {line}");
        assert_eq!(v["id"].as_i64(), Some(id), "response id mismatch: {line}");
    }

    // Tracing logs must have gone to stderr, proving stdout is protocol-only.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("MCP server started"),
        "startup log should be on stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── ignore check ───────────────────────

#[test]
fn ignore_check_reports_decision_and_rule() {
    let dir = unique_tempdir("ignore-check");
    fs::write(dir.join(".hiloignore"), "*.bin\nbuild/\n!keep.bin\n").expect("write .hiloignore");

    // Ignored path: prints ignored:true with the matching rule.
    let out = hilo_cmd()
        .args(["ignore", "check", "a.bin"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    assert!(
        out.status.success(),
        "ignore check exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: true"),
        "expected ignored:true, got: {stdout}"
    );
    assert!(
        stdout.contains("rule: *.bin"),
        "expected rule line, got: {stdout}"
    );
    assert!(
        stdout.contains("source: "),
        "expected source line, got: {stdout}"
    );

    // Re-included path: not ignored, but the deciding rule is reported.
    let out = hilo_cmd()
        .args(["ignore", "check", "keep.bin"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: false"),
        "expected ignored:false for re-included path, got: {stdout}"
    );
    assert!(
        stdout.contains("rule: !keep.bin"),
        "expected negation rule reported, got: {stdout}"
    );

    // Unmatched path: not ignored, no rule.
    let out = hilo_cmd()
        .args(["ignore", "check", "src/main.rs"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: false"),
        "expected ignored:false for unmatched path, got: {stdout}"
    );
    assert!(
        stdout.contains("rule: (none)"),
        "expected rule: (none) for unmatched path, got: {stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── ignore check: builtins + nested ───────────────────────

#[test]
fn ignore_check_reports_builtin_defaults_and_no_defaults_flag() {
    let dir = unique_tempdir("ignore-check-builtins");
    // No .hiloignore: built-in defaults apply (spec §4.2).
    let out = hilo_cmd()
        .args(["ignore", "check", "target/artifact.bin"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: true"),
        "builtin target/ should apply: {stdout}"
    );
    assert!(
        stdout.contains("source: builtin defaults"),
        "expected builtin source, got: {stdout}"
    );

    // --no-default-ignores disables the builtins.
    let out = hilo_cmd()
        .args([
            "ignore",
            "check",
            "target/artifact.bin",
            "--no-default-ignores",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: false"),
        "no-default-ignores should disable builtins, got: {stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ignore_check_reports_nested_ignore_source() {
    let dir = unique_tempdir("ignore-check-nested");
    fs::create_dir(dir.join("sub")).expect("mkdir sub");
    fs::write(dir.join("sub/.hiloignore"), "secret.txt\n").expect("write nested");
    let out = hilo_cmd()
        .args(["ignore", "check", "sub/secret.txt"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo ignore check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ignored: true"),
        "nested rule should apply, got: {stdout}"
    );
    assert!(
        stdout.contains("source: nested sub"),
        "expected nested source, got: {stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── workspace ephemeral / wipe ───────────────────────

/// Build a scratch workspace: src/main.rs (persistent), target/artifact.bin
/// and node_modules/pkg/index.js (ephemeral by the built-in catalog).
fn ephemeral_fixture(label: &str) -> PathBuf {
    let dir = unique_tempdir(label);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::create_dir_all(dir.join("target")).expect("mkdir target");
    fs::create_dir_all(dir.join("node_modules/pkg")).expect("mkdir node_modules");
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
    fs::write(dir.join("target/artifact.bin"), vec![0u8; 64]).expect("write artifact");
    fs::write(dir.join("node_modules/pkg/index.js"), vec![0u8; 32]).expect("write index");
    dir
}

#[test]
fn workspace_ephemeral_lists_ephemeral_files_as_tsv() {
    let dir = ephemeral_fixture("ephemeral-list");
    let out = hilo_cmd()
        .args(["workspace", "ephemeral"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo workspace ephemeral");
    assert!(
        out.status.success(),
        "workspace ephemeral exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("target/artifact.bin\t64\t"),
        "expected ephemeral TSV row for target/artifact.bin, got: {stdout}"
    );
    assert!(
        stdout.contains("node_modules/pkg/index.js\t32\t"),
        "expected ephemeral TSV row for node_modules/pkg/index.js, got: {stdout}"
    );
    assert!(
        !stdout.contains("src/main.rs"),
        "persistent src/main.rs must not be listed, got: {stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_ephemeral_path_filter_limits_listing() {
    let dir = ephemeral_fixture("ephemeral-filter");
    let out = hilo_cmd()
        .args(["workspace", "ephemeral", "node_modules"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo workspace ephemeral");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("node_modules/pkg/index.js"),
        "expected node_modules row, got: {stdout}"
    );
    assert!(
        !stdout.contains("target/artifact.bin"),
        "path filter must exclude target/, got: {stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_wipe_dry_run_lists_plan_without_deleting() {
    let dir = ephemeral_fixture("wipe-dry");
    let out = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo workspace wipe");
    assert!(
        out.status.success(),
        "workspace wipe exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("would remove\ttarget/artifact.bin"),
        "expected dry-run row, got: {stdout}"
    );
    assert!(
        stdout.contains("would free 96 bytes across 2 file(s)"),
        "expected freed-bytes summary, got: {stdout}"
    );
    // Nothing deleted on a dry run.
    assert!(
        dir.join("target/artifact.bin").exists(),
        "dry-run must not delete"
    );
    assert!(dir.join("src/main.rs").exists(), "src must survive");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_wipe_apply_deletes_only_ephemeral_and_reports_freed() {
    let dir = ephemeral_fixture("wipe-apply");
    let out = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral", "--apply"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo workspace wipe");
    assert!(
        out.status.success(),
        "workspace wipe --apply exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("removed\ttarget/artifact.bin"),
        "expected removed row, got: {stdout}"
    );
    assert!(
        stdout.contains("freed 96 bytes across 2 file(s)"),
        "expected freed summary, got: {stdout}"
    );
    assert!(
        !dir.join("target/artifact.bin").exists(),
        "ephemeral file must be deleted"
    );
    assert!(
        !dir.join("node_modules/pkg/index.js").exists(),
        "ephemeral file must be deleted"
    );
    assert!(
        dir.join("src/main.rs").exists(),
        "persistent src/main.rs must survive the wipe"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_wipe_respects_hiloephemeral_negation() {
    let dir = ephemeral_fixture("wipe-negation");
    fs::write(dir.join(".hiloephemeral"), "!target/keep.bin\n").expect("write .hiloephemeral");
    fs::write(dir.join("target/keep.bin"), vec![0u8; 8]).expect("write keep.bin");

    let out = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral", "--apply"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo workspace wipe");
    assert!(
        out.status.success(),
        "workspace wipe exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // target/keep.bin is re-included by the user rule: it survives; the
    // other ephemeral files are still removed.
    assert!(
        dir.join("target/keep.bin").exists(),
        "negated path must survive the wipe"
    );
    assert!(
        !dir.join("target/artifact.bin").exists(),
        "un-negated ephemeral file must be deleted"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn e2e_ephemeral_sync_wipe_and_regenerate_loop() {
    // Spec §15 E2E (LocalDriver as backend): init → persistent + ephemeral
    // files → `backend sync --push` transfers only persistent files → wipe
    // dry-run lists only ephemeral → --apply frees bytes → rebuild
    // regenerates the artifact (reclassified ephemeral) → `.vfs/graph/`
    // (ephemeral catalog) wiped → `graph clean && graph warm` rebuild it.
    let dir = unique_tempdir("e2e-eph");
    let workspace = dir.join("workspace");
    let backend_root = dir.join("backend-root");
    fs::create_dir_all(&workspace).expect("failed to create workspace");
    fs::create_dir_all(&backend_root).expect("failed to create backend root");

    // init first so .vfs/manifest.yaml exists (never ephemeral).
    let init_output = hilo_cmd()
        .arg("init")
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init_output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_output.stderr)
    );

    // Persistent file (src/main.rs) + ephemeral file (target/artifact.bin).
    // main.go/helper.go give `graph warm` real edges (proven pattern from
    // graph_warm_creates_graph_directory).
    fs::create_dir_all(workspace.join("src")).expect("failed to create src");
    fs::create_dir_all(workspace.join("target")).expect("failed to create target");
    fs::write(workspace.join("src/main.rs"), "fn main() {}\n").expect("failed to write main.rs");
    fs::write(
        workspace.join("src/main.go"),
        "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"hi\") }\n",
    )
    .expect("failed to write main.go");
    fs::write(
        workspace.join("src/helper.go"),
        "package main\nfunc Helper() string { return \"help\" }\n",
    )
    .expect("failed to write helper.go");
    fs::write(workspace.join("target/artifact.bin"), vec![0u8; 64])
        .expect("failed to write artifact.bin");

    write_mounts_yaml(
        &workspace,
        &format!(
            "- name: test\n  type: local\n  prefix: {}\n  mode: mirror\n",
            backend_root.display()
        ),
    );

    // (1) push: ephemeral target/artifact.bin must NOT go upstream.
    let pushed = hilo_cmd()
        .args(["backend", "sync", "--push"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo backend sync");
    assert!(
        pushed.status.success(),
        "sync --push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let pushed_stdout = String::from_utf8_lossy(&pushed.stdout);
    assert!(
        pushed_stdout.contains("skipped ephemeral"),
        "expected skipped-ephemeral counter: {pushed_stdout}"
    );
    assert!(
        backend_root.join("src/main.rs").exists(),
        "persistent src/main.rs must be upstream"
    );
    assert!(
        !backend_root.join("target/artifact.bin").exists(),
        "ephemeral target/artifact.bin must NOT be upstream"
    );

    // (2) wipe dry-run lists only ephemeral files.
    let dry = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo workspace wipe");
    assert!(
        dry.status.success(),
        "wipe dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_stdout.contains("would remove\ttarget/artifact.bin"),
        "dry-run must list target/artifact.bin: {dry_stdout}"
    );
    assert!(
        !dry_stdout.contains("would remove\tsrc/main.rs"),
        "persistent src/main.rs must not be listed: {dry_stdout}"
    );

    // (3) wipe --apply removes only ephemeral, reports freed bytes, and
    // never touches .vfs/manifest.yaml (workspace truth).
    let applied = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral", "--apply"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo workspace wipe --apply");
    assert!(
        applied.status.success(),
        "wipe --apply failed: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied_stdout = String::from_utf8_lossy(&applied.stdout);
    assert!(
        applied_stdout.contains("removed\ttarget/artifact.bin"),
        "expected removed row: {applied_stdout}"
    );
    assert!(
        applied_stdout.contains("freed 64 bytes across 1 file(s)"),
        "expected freed summary: {applied_stdout}"
    );
    assert!(
        !workspace.join("target/artifact.bin").exists(),
        "ephemeral file must be deleted"
    );
    assert!(
        workspace.join("src/main.rs").exists(),
        "persistent file must survive"
    );
    assert!(
        workspace.join(".vfs/manifest.yaml").exists(),
        ".vfs/manifest.yaml must never be ephemeral"
    );

    // (4) regenerable: a rebuilt artifact is classified ephemeral again.
    fs::write(workspace.join("target/artifact.bin"), vec![0u8; 64])
        .expect("failed to rebuild artifact.bin");
    let relist = hilo_cmd()
        .args(["workspace", "ephemeral"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo workspace ephemeral");
    assert!(
        relist.status.success(),
        "workspace ephemeral failed: {}",
        String::from_utf8_lossy(&relist.stderr)
    );
    assert!(
        String::from_utf8_lossy(&relist.stdout).contains("target/artifact.bin\t64\t"),
        "regenerated artifact must be listed ephemeral again"
    );

    // (5) graph rebuild path: .vfs/graph/ is in the ephemeral catalog;
    // wiping it and re-warming must still work.
    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    assert!(
        workspace.join(".vfs/graph/edges.jsonl").exists(),
        "graph warm must produce edges.jsonl"
    );
    let wipe_graph = hilo_cmd()
        .args(["workspace", "wipe", "--ephemeral", "--apply"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn wipe after warm");
    assert!(
        wipe_graph.status.success(),
        "wipe after warm failed: {}",
        String::from_utf8_lossy(&wipe_graph.stderr)
    );
    assert!(
        !workspace.join(".vfs/graph/edges.jsonl").exists(),
        "wiped .vfs/graph/edges.jsonl must be gone"
    );
    let clean = hilo_cmd()
        .args(["graph", "clean"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo graph clean");
    assert!(
        clean.status.success(),
        "graph clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let rewarm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo graph warm after clean");
    assert!(
        rewarm.status.success(),
        "graph warm after clean failed: {}",
        String::from_utf8_lossy(&rewarm.stderr)
    );
    assert!(
        workspace.join(".vfs/graph/edges.jsonl").exists(),
        "graph must rebuild after wipe"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── backend mount/sync/setup (§9) ───────────────────────

fn write_mounts_yaml(workspace: &std::path::Path, yaml: &str) {
    let dir = workspace.join(".vfs").join("backends");
    fs::create_dir_all(&dir).expect("failed to create .vfs/backends");
    fs::write(dir.join("mounts.yaml"), yaml).expect("failed to write mounts.yaml");
}

#[test]
fn backend_mount_new_surface_writes_mounts_yaml() {
    let dir = unique_tempdir("backend-mount");
    let output = hilo_cmd()
        .args([
            "backend",
            "mount",
            "--type",
            "s3",
            "--bucket",
            "my-bucket",
            "--prefix",
            "workspace/",
            "--at",
            "/mnt/vfs/ws",
            "--tool",
            "native",
            "--mode",
            "mirror",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend mount");

    assert!(
        output.status.success(),
        "mount exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("mounted s3 s3://my-bucket/workspace/ at /mnt/vfs/ws"),
        "unexpected stdout: {stdout}"
    );

    let mounts = dir.join(".vfs").join("backends").join("mounts.yaml");
    assert!(mounts.exists(), "mounts.yaml was not written");
    let yaml = fs::read_to_string(&mounts).expect("failed to read mounts.yaml");
    assert!(yaml.contains("name: ws"), "mount name missing: {yaml}");
    assert!(yaml.contains("type: s3"), "type missing: {yaml}");
    assert!(yaml.contains("bucket: my-bucket"), "bucket missing: {yaml}");
    assert!(yaml.contains("at: /mnt/vfs/ws"), "at missing: {yaml}");
    assert!(yaml.contains("tool: native"), "tool missing: {yaml}");

    // Second mount with the same name must be rejected (exit 2, InvalidConfig).
    let dup = hilo_cmd()
        .args([
            "backend",
            "mount",
            "--type",
            "s3",
            "--bucket",
            "other",
            "--at",
            "/mnt/vfs/ws",
            "--tool",
            "native",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn duplicate mount");
    assert_eq!(dup.status.code(), Some(2), "duplicate mount must exit 2");
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-9: the PLAIN documented form (`--type s3 --bucket B --at P`,
/// no spec §9 flags) must register the mount. It used to fall into the
/// legacy placeholder arm, which printed success and wrote nothing.
#[test]
fn backend_mount_plain_form_registers_mount() {
    let dir = unique_tempdir("backend-mount-plain");
    init_project(&dir);
    let output = hilo_cmd()
        .args([
            "backend",
            "mount",
            "--type",
            "s3",
            "--bucket",
            "red-bucket",
            "--at",
            "/s3data",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend mount");

    assert!(
        output.status.success(),
        "plain-form mount exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mounts = dir.join(".vfs").join("backends").join("mounts.yaml");
    assert!(
        mounts.exists(),
        "mounts.yaml was not written by the plain form"
    );
    let yaml = fs::read_to_string(&mounts).expect("failed to read mounts.yaml");
    assert!(yaml.contains("name: s3data"), "name missing: {yaml}");
    assert!(yaml.contains("type: s3"), "type missing: {yaml}");
    assert!(
        yaml.contains("bucket: red-bucket"),
        "bucket missing: {yaml}"
    );
    assert!(yaml.contains("at: /s3data"), "at missing: {yaml}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backend_mount_missing_tool_exits_4() {
    let dir = unique_tempdir("backend-mount-tool");
    let output = hilo_cmd()
        .args([
            "backend",
            "mount",
            "--type",
            "gdrive",
            "--remote",
            "test:path",
            "--at",
            "/mnt/vfs/gd",
            "--tool",
            "gdrive",
        ])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend mount");

    // gdrive CLI is not installed in CI; ToolMissing must exit 4 (§12).
    assert_eq!(
        output.status.code(),
        Some(4),
        "expected exit 4, got {:?}; stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("required tool not found"),
        "expected ToolMissing message, got: {stderr}"
    );
    // Nothing may be written on failure.
    assert!(
        !dir.join(".vfs").exists(),
        "mounts.yaml must not be written on failed mount"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-19: the legacy `git` mount door must fail honestly. It used to
/// print success while cloning into ~/.hilo/worktrees — persisted nowhere the
/// §9 surface (`list`/`sync`) could see.
#[test]
fn backend_mount_git_type_rejected() {
    let dir = unique_tempdir("backend-mount-git");
    init_project(&dir);
    let output = run_hilo_with_retry(
        hilo_cmd()
            .args([
                "backend",
                "mount",
                "--type",
                "git",
                "--url",
                "file:///tmp/hilo-test-never-cloned.git",
                "--at",
                "code",
            ])
            .current_dir(&dir),
    );

    assert_eq!(
        output.status.code(),
        Some(2),
        "git mount must exit 2 (InvalidConfig), got {:?}",
        output.status.code()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown backend type"),
        "expected unknown-backend-type message, got: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("mounted"),
        "rejected mount must print nothing on stdout, got: {stdout}"
    );
    assert!(
        !dir.join(".vfs/backends/mounts.yaml").exists(),
        "mounts.yaml must not be written for a rejected type"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-19: same honesty contract for the removed `local` mount type.
#[test]
fn backend_mount_local_type_rejected() {
    let dir = unique_tempdir("backend-mount-local");
    init_project(&dir);
    let output = run_hilo_with_retry(
        hilo_cmd()
            .args(["backend", "mount", "--type", "local", "--at", "code"])
            .current_dir(&dir),
    );

    assert_eq!(
        output.status.code(),
        Some(2),
        "local mount must exit 2 (InvalidConfig), got {:?}",
        output.status.code()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown backend type"),
        "expected unknown-backend-type message, got: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("mounted"),
        "rejected mount must print nothing on stdout, got: {stdout}"
    );
    assert!(
        !dir.join(".vfs/backends/mounts.yaml").exists(),
        "mounts.yaml must not be written for a rejected type"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backend_sync_local_pushes_pulls_and_filters() {
    let dir = unique_tempdir("backend-sync");
    let workspace = dir.join("workspace");
    let backend_root = dir.join("backend-root");
    fs::create_dir_all(&workspace).expect("failed to create workspace");
    fs::create_dir_all(&backend_root).expect("failed to create backend root");

    // Ignore *.tmp locally; never synced.
    fs::write(workspace.join(".hiloignore"), "*.tmp\n").expect("failed to write .hiloignore");
    fs::write(workspace.join("a.txt"), "hello\n").expect("failed to write a.txt");
    fs::write(workspace.join("x.tmp"), "local-only\n").expect("failed to write x.tmp");
    fs::create_dir_all(workspace.join("sub")).expect("failed to create sub");
    fs::write(workspace.join("sub/c.txt"), "nested\n").expect("failed to write sub/c.txt");

    write_mounts_yaml(
        &workspace,
        &format!(
            "- name: test\n  type: local\n  prefix: {}\n  mode: mirror\n",
            backend_root.display()
        ),
    );

    // Subtree filter: only sub/ is pushed.
    let filtered = hilo_cmd()
        .args(["backend", "sync", "--push", "sub"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo backend sync");
    assert!(
        filtered.status.success(),
        "sync --push sub failed: {}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    assert!(
        backend_root.join("sub/c.txt").exists(),
        "sub/c.txt should be pushed"
    );
    assert!(
        !backend_root.join("a.txt").exists(),
        "a.txt must not be pushed by a subtree-limited sync"
    );

    // Full push: a.txt lands, x.tmp stays local-only (ignored).
    let pushed = hilo_cmd()
        .args(["backend", "sync", "--push"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn hilo backend sync");
    assert!(
        pushed.status.success(),
        "sync --push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let stdout = String::from_utf8_lossy(&pushed.stdout);
    assert!(
        stdout.contains("skipped ignored"),
        "expected skipped-ignored counter: {stdout}"
    );
    assert!(
        fs::read_to_string(backend_root.join("a.txt")).expect("read a.txt") == "hello\n",
        "a.txt content mismatch"
    );
    assert!(
        !backend_root.join("x.tmp").exists(),
        "ignored x.tmp must never be pushed"
    );

    // Idempotent: a second --both sync transfers nothing (equal mtimes after
    // mtime alignment → the spec's no-ping-pong tie-break).
    let again = hilo_cmd()
        .args(["backend", "sync"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn second sync");
    assert!(
        again.status.success(),
        "second sync failed: {}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("0 to transfer"),
        "expected no-op second sync: {}",
        String::from_utf8_lossy(&again.stdout)
    );

    // Remote newer → pull updates the local copy. Bump the remote mtime a
    // full second past the aligned local mtime: the planner compares
    // whole-second mtimes, and an equal second is now a documented NO-OP
    // (DF-WARPFS-69) — only a strictly newer remote pulls.
    std::thread::sleep(Duration::from_millis(1100));
    let remote_newer = SystemTime::now() + Duration::from_secs(2);
    let f = fs::File::options()
        .write(true)
        .open(backend_root.join("a.txt"))
        .expect("open remote a.txt");
    f.set_modified(remote_newer).expect("set remote mtime");
    drop(f);
    fs::write(backend_root.join("a.txt"), "from-remote\n").expect("failed to update remote");
    let pulled = hilo_cmd()
        .args(["backend", "sync", "--pull"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn pull sync");
    assert!(
        pulled.status.success(),
        "sync --pull failed: {}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    assert!(
        fs::read_to_string(workspace.join("a.txt")).expect("read a.txt") == "from-remote\n",
        "pull did not update local copy"
    );

    // DF-WARPFS-68: a Pull with one remote-only file must pull exactly that
    // file, not local-only files that exist only in the workspace.
    fs::write(backend_root.join("remote-only.txt"), "remote-only\n")
        .expect("failed to create remote-only file");
    let remote_only_pull = hilo_cmd()
        .args(["backend", "sync", "--pull"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn remote-only pull sync");
    assert!(
        remote_only_pull.status.success(),
        "remote-only pull failed: {}",
        String::from_utf8_lossy(&remote_only_pull.stderr)
    );
    let remote_only_stdout = String::from_utf8_lossy(&remote_only_pull.stdout);
    assert!(
        remote_only_stdout.contains("0 pushed, 1 pulled"),
        "Pull summary must separate directions: {remote_only_stdout}"
    );
    assert!(
        workspace.join("remote-only.txt").exists(),
        "remote-only file should be pulled"
    );
    assert!(
        workspace.join("x.tmp").exists(),
        "local-only ignored file must remain untouched"
    );
    // ch:trace row=DF-WARPFS-68 spec=none:board-row wave=none:serial test=hilo-cli/tests/cli.rs::backend_sync_local_pushes_pulls_and_filters doc=none:no-doc-change prompt=none:worker-brief evidence=hilo-cli/tests/cli.rs witness=none:worker-local verdict=none:foreman-judge commit=none:self-referential-hash memory=none:not-written

    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-124 (staleness contract, plain-fs arm): a `local` backend's
/// listing IS the store's current state, so its sync output — including a
/// `--pull` that transfers nothing — must stay annotation-free. The
/// positive arm (an S3-family backend behind a real dir-cache prints the
/// note) is the live battery in scripts/df-warpfs-124-staleness-battery.sh;
/// the driver/plan unit arms live in hilo-backends (s3driver_declares_
/// cache_bound_listing_freshness, plan_carries_listing_freshness_verdict_
/// and_note_text).
#[test]
fn backend_sync_local_backend_prints_no_staleness_note() {
    let dir = unique_tempdir("backend-sync-freshness");
    let workspace = dir.join("workspace");
    let backend_root = dir.join("backend-root");
    fs::create_dir_all(&workspace).expect("failed to create workspace");
    fs::create_dir_all(&backend_root).expect("failed to create backend root");
    fs::write(workspace.join("a.txt"), "local\n").expect("failed to write a.txt");
    write_mounts_yaml(
        &workspace,
        &format!(
            "- name: plainfs\n  type: local\n  prefix: {}\n  mode: mirror\n",
            backend_root.display()
        ),
    );

    // --pull on a plain-fs backend: provably current listing, "0 to
    // transfer" must NOT come with a cache-bound staleness note.
    let pull = hilo_cmd()
        .args(["backend", "sync", "--pull"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn pull sync");
    assert!(
        pull.status.success(),
        "local --pull failed: {}",
        String::from_utf8_lossy(&pull.stderr)
    );
    let stdout = String::from_utf8_lossy(&pull.stdout);
    assert!(
        stdout.contains("0 to transfer"),
        "expected no-op plan: {stdout}"
    );
    assert!(
        !stdout.contains("cache-bound"),
        "plain-fs backend must never print the staleness note: {stdout}"
    );
    assert!(
        !stdout.contains("TTL expiry"),
        "plain-fs backend must never print the staleness note: {stdout}"
    );

    // --both: same contract.
    let both = hilo_cmd()
        .args(["backend", "sync"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn both sync");
    assert!(both.status.success());
    let stdout = String::from_utf8_lossy(&both.stdout);
    assert!(
        !stdout.contains("cache-bound") && !stdout.contains("TTL expiry"),
        "plain-fs backend must never print the staleness note: {stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backend_sync_selector_targets_one_mount_and_rejects_unknown() {
    // DF-WARPFS-122: --backend <NAME> syncs only the named mount, so one
    // broken/unreachable mount does not poison a run meant for a healthy one;
    // an unknown name is a loud exit 2 naming the mounted set.
    let dir = unique_tempdir("backend-sync-selector");
    let workspace = dir.join("workspace");
    let backend_a = dir.join("backend-a");
    let backend_b = dir.join("backend-b");
    fs::create_dir_all(&workspace).expect("failed to create workspace");
    fs::create_dir_all(&backend_a).expect("failed to create backend-a");
    fs::create_dir_all(&backend_b).expect("failed to create backend-b");

    fs::write(workspace.join("a.txt"), "alpha\n").expect("failed to write a.txt");
    write_mounts_yaml(
        &workspace,
        &format!(
            "- name: mount-a\n  type: local\n  prefix: {}\n  mode: mirror\n- name: mount-b\n  type: local\n  prefix: {}\n  mode: mirror\n",
            backend_a.display(),
            backend_b.display()
        ),
    );

    // Selected sync touches ONLY the selected backend.
    let selected = hilo_cmd()
        .args(["backend", "sync", "--push", "--backend", "mount-b"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn selected sync");
    assert!(
        selected.status.success(),
        "sync --backend mount-b failed: {}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let stdout = String::from_utf8_lossy(&selected.stdout);
    assert!(
        stdout.contains("sync target mount-b:") && !stdout.contains("sync target mount-a:"),
        "selected sync must name only mount-b, got: {stdout}"
    );
    assert!(
        backend_b.join("a.txt").exists(),
        "mount-b should receive the push"
    );
    assert!(
        !backend_a.join("a.txt").exists(),
        "unselected mount-a must not receive the push"
    );

    // Unknown backend name: loud error, exit 2, nothing transferred.
    let unknown = hilo_cmd()
        .args(["backend", "sync", "--push", "--backend", "no-such-mount"])
        .current_dir(&workspace)
        .output()
        .expect("failed to spawn unknown-selector sync");
    assert_eq!(
        unknown.status.code(),
        Some(2),
        "unknown backend must exit 2, got {:?}",
        unknown.status.code()
    );
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        stderr.contains("no-such-mount")
            && stderr.contains("mount-a")
            && stderr.contains("mount-b"),
        "error must name the selector and the mounted set, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backend_sync_no_mounts_exits_2() {
    let dir = unique_tempdir("backend-sync-nomount");
    let output = hilo_cmd()
        .args(["backend", "sync"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend sync");
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2 without mounts, got {:?}",
        output.status.code()
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-67: the operator-facing sync summary distinguishes routine
/// LWW resolutions from genuine conflicts, and the conflicts ledger stays
/// empty for a clean push. Sequence: initial push (all keys new) → edit ONE
/// file locally, remote untouched elsewhere → incremental push. The
/// incremental run transfers only the edited file, reports it as
/// "1 resolved (LWW), 0 conflicts", and appends ZERO rows to
/// .vfs/sync/conflicts.jsonl — the exact phantom-conflict shape the dogfood
/// run measured ("3 transferred, 3 conflicts recorded" on a one-file edit).
#[test]
fn backend_sync_clean_incremental_push_reports_zero_conflicts() {
    let dir = unique_tempdir("backend-sync-conflicts");
    let workspace = dir.join("workspace");
    let backend_root = dir.join("backend-root");
    fs::create_dir_all(&workspace).expect("failed to create workspace");
    fs::create_dir_all(&backend_root).expect("failed to create backend root");

    fs::write(workspace.join("a.txt"), "one\n").expect("failed to write a.txt");
    fs::write(workspace.join("b.txt"), "two\n").expect("failed to write b.txt");
    write_mounts_yaml(
        &workspace,
        &format!(
            "- name: test\n  type: local\n  prefix: {}\n  mode: mirror\n",
            backend_root.display()
        ),
    );

    // (1) Initial push: every key is new — a transfer, not a resolution.
    let pushed = run_hilo_with_retry(
        hilo_cmd()
            .args(["backend", "sync", "--push"])
            .current_dir(&workspace),
    );
    assert!(
        pushed.status.success(),
        "initial sync --push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let stdout = String::from_utf8_lossy(&pushed.stdout);
    assert!(
        stdout.contains("2 transferred") && stdout.contains("0 conflicts"),
        "initial push must report transfers with zero conflicts: {stdout}"
    );
    assert!(
        !workspace.join(".vfs/sync/conflicts.jsonl").exists(),
        "a clean initial push must not create conflicts.jsonl"
    );

    // (2) Incremental push: edit ONLY a.txt. The planner compares whole-second
    // mtimes, so wait past one second (the proven pattern above in the
    // DF-WARPFS-69 test). b.txt stays aligned → no-op (DF-WARPFS-69 holds).
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(workspace.join("a.txt"), "one-edited\n").expect("failed to edit a.txt");

    let second = run_hilo_with_retry(
        hilo_cmd()
            .args(["backend", "sync", "--push"])
            .current_dir(&workspace),
    );
    assert!(
        second.status.success(),
        "incremental sync --push failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    // One-sided edit = ROUTINE resolution: counted in resolved (LWW), NOT a
    // conflict. This is the acceptance print for DF-WARPFS-67.
    assert!(
        stdout2.contains("1 transferred") && stdout2.contains("1 resolved (LWW)"),
        "incremental push must count the one-sided edit as a routine resolution: {stdout2}"
    );
    assert!(
        stdout2.contains("0 conflicts"),
        "incremental push with zero divergence must print 0 conflicts: {stdout2}"
    );
    assert_eq!(
        fs::read_to_string(backend_root.join("a.txt")).expect("read remote a.txt"),
        "one-edited\n",
        "the edited file must land on the backend"
    );
    // Zero rows appended — the ledger never existed for this clean session.
    assert!(
        !workspace.join(".vfs/sync/conflicts.jsonl").exists(),
        "a clean incremental push must append ZERO rows to conflicts.jsonl"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backend_setup_reports_detection_and_next_steps() {
    let dir = unique_tempdir("backend-setup");
    let s3 = hilo_cmd()
        .args(["backend", "setup", "--type", "s3"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend setup");
    assert!(
        s3.status.success(),
        "setup s3 failed: {}",
        String::from_utf8_lossy(&s3.stderr)
    );
    let stdout = String::from_utf8_lossy(&s3.stdout);
    assert!(stdout.contains("== s3 =="), "s3 header missing: {stdout}");
    assert!(
        stdout.contains("credentials:"),
        "credentials check missing: {stdout}"
    );
    assert!(
        stdout.contains("next steps:"),
        "next steps missing: {stdout}"
    );

    let gdrive = hilo_cmd()
        .args(["backend", "setup", "--type", "gdrive"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend setup");
    assert!(
        gdrive.status.success(),
        "setup gdrive failed: {}",
        String::from_utf8_lossy(&gdrive.stderr)
    );
    let stdout = String::from_utf8_lossy(&gdrive.stdout);
    assert!(stdout.contains("gdrive:"), "gdrive line missing: {stdout}");
    assert!(stdout.contains("rclone:"), "rclone line missing: {stdout}");

    // Unknown type is a usage error (exit 1).
    let bad = hilo_cmd()
        .args(["backend", "setup", "--type", "ftp"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo backend setup");
    assert!(!bad.status.success(), "unknown type must fail");
    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── closed stdout pipe (GAP-063) ───────────────────────

/// GAP-063: `hilo` panicked with exit 101 when its stdout pipe closed early
/// (`hilo graph stats | head`, `... | true`).
///
/// The Rust runtime installs `SIG_IGN` for `SIGPIPE` before `main` runs, so a
/// write into a closed pipe surfaces as `EPIPE` / "Broken pipe (os error 32)"
/// and the `std` print macros escalate that write error into a panic. The CLI
/// now restores the default `SIGPIPE` disposition at startup, so it is killed
/// silently by the kernel (signal 13) like every other Unix filter.
///
/// The fixture MUST produce more than one pipe buffer of stdout (64 KiB on
/// Linux) and the test asserts that: a fixture whose output fits in the buffer
/// finishes writing before the reader goes away, so it would pass against the
/// unfixed binary too — a phantom test.
#[cfg(unix)]
#[test]
fn graph_stats_does_not_panic_when_stdout_closes_early() {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    /// Linux default pipe capacity (bytes). Output must exceed this for the
    /// child to still be writing once the read end is gone.
    const PIPE_BUFFER_BYTES: usize = 64 * 1024;
    /// `SIGPIPE`, as reported by `ExitStatus::signal()`.
    const SIGPIPE: i32 = 13;
    /// Enough standalone modules, with long relative paths, that
    /// `graph stats --limit 0` prints roughly 90 KiB of orphans.
    const MODULE_COUNT: usize = 700;
    const LONG_NAME: &str = "this_is_a_deliberately_long_generated_module_file_name_for_the_broken_pipe_regression_test";

    let dir = unique_tempdir("closed-stdout-pipe");

    // Each module imports only the stdlib, so it is an orphan (no incoming
    // edges) and appears in the `--limit 0` orphan dump; the stdlib `fmt`
    // import is what gives the graph its edges at all (an edge-less graph
    // short-circuits to "Graph cache is empty" and prints nothing).
    for i in 0..MODULE_COUNT {
        let section = dir
            .join("src")
            .join("generated")
            .join("pkgs")
            .join(format!("section_{:02}", i % 10));
        fs::create_dir_all(&section).expect("failed to create fixture section dir");
        fs::write(
            section.join(format!("{LONG_NAME}_{i:05}.go")),
            format!("package orphan\n\nimport \"fmt\"\n\nfunc F{i}() {{ fmt.Println({i}) }}\n"),
        )
        .expect("failed to write fixture module");
    }
    fs::write(
        dir.join("src").join("hub.go"),
        "package main\n\nimport \"fmt\"\n\nfunc Hub() { fmt.Println(\"hub\") }\n",
    )
    .expect("failed to write hub.go");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let warm = hilo_cmd()
        .args(["graph", "warm"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph warm");
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    // 1. Prove the fixture really emits more than one pipe buffer, so the
    //    closed-pipe scenario below is genuine and not a phantom.
    let full = hilo_cmd()
        .args(["graph", "stats", "--limit", "0"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo graph stats");
    assert!(
        full.status.success(),
        "graph stats failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    let full_len = full.stdout.len();
    eprintln!("graph stats --limit 0 produced {full_len} bytes of stdout");
    assert!(
        full_len > PIPE_BUFFER_BYTES,
        "fixture must produce more than one {PIPE_BUFFER_BYTES}-byte pipe buffer of \
         stdout (got {full_len} bytes) or the child finishes writing before the \
         reader is dropped and this test cannot exercise a closed pipe"
    );

    // 2. Read one line, then drop the read end while the child is still
    //    writing; the child must not panic.
    let mut child = spawn_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "stats", "--limit", "0"])
            .current_dir(&dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );

    let stdout = child.stdout.take().expect("stdout was not piped");
    {
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        reader
            .read_line(&mut first_line)
            .expect("failed to read the first line of graph stats");
        assert!(
            first_line.contains("Total edges:"),
            "unexpected first line from graph stats: {first_line:?}"
        );
        // `reader` — and with it the only read end of the pipe — is dropped
        // here, while the child is still writing.
    }

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr was not piped")
        .read_to_string(&mut stderr)
        .expect("failed to read graph stats stderr");
    let status = child.wait().expect("failed to wait for graph stats");

    assert!(
        !stderr.contains("panicked"),
        "hilo must not panic when its stdout pipe closes early, stderr was:\n{stderr}"
    );
    assert!(
        !stderr.contains("Broken pipe"),
        "hilo must not report a broken-pipe error when its stdout pipe closes early, \
         stderr was:\n{stderr}"
    );
    assert_ne!(
        status.code(),
        Some(101),
        "hilo exited 101 (panic) when its stdout pipe closed early, stderr was:\n{stderr}"
    );
    assert!(
        status.code() == Some(0) || status.signal() == Some(SIGPIPE),
        "expected exit 0 or death by SIGPIPE ({SIGPIPE}), got code={:?} signal={:?}, \
         stderr was:\n{stderr}",
        status.code(),
        status.signal()
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────── spawn-retry helper (INT-GITREINS-004) ───────────────────

// ─────────────────────── plugin load/list (DF-WARPFS-22) ───────────────────────

/// DF-WARPFS-22: a text file masquerading as .wasm must be rejected and must
/// not be persisted. The old binary loaded it, printed fabricated metadata
/// (hooks: 1, edge_types: ["tested_by"]) and registered nothing anywhere.
#[test]
fn plugin_load_rejects_non_wasm_file() {
    let dir = unique_tempdir("plugin-load-text");
    init_project(&dir);
    let fake = dir.join("fake.wasm");
    fs::write(&fake, b"not wasm").expect("failed to write fake.wasm");

    let output = run_hilo_with_retry(
        hilo_cmd()
            .args(["plugin", "load", fake.to_str().expect("utf8 tempdir path")])
            .current_dir(&dir),
    );

    assert!(
        !output.status.success(),
        "text file must not load as a plugin"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("magic"),
        "rejection must name the missing wasm magic: {stderr}"
    );
    assert!(
        !dir.join(".vfs/plugins/fake.wasm").exists(),
        "a rejected load must not persist the file into .vfs/plugins"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-22: a valid-header module loads, persists into .vfs/plugins/,
/// and `hilo plugin list` sees it by name. No fabricated hook counts.
#[test]
fn plugin_load_valid_header_persists_and_lists() {
    let dir = unique_tempdir("plugin-load-valid");
    init_project(&dir);
    let good = dir.join("x.wasm");
    fs::write(&good, b"\0asm\x01\x00\x00\x00").expect("failed to write x.wasm");

    let output = run_hilo_with_retry(
        hilo_cmd()
            .args(["plugin", "load", good.to_str().expect("utf8 tempdir path")])
            .current_dir(&dir),
    );

    assert!(
        output.status.success(),
        "valid-header plugin failed to load: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("persisted to: .vfs/plugins/x.wasm"),
        "expected persistence line, got: {stdout}"
    );
    assert!(
        !stdout.contains("hooks: 1"),
        "loaded plugin must not fabricate hooks, got: {stdout}"
    );

    let persisted = dir.join(".vfs").join("plugins").join("x.wasm");
    assert!(
        persisted.exists(),
        "plugin was not persisted to .vfs/plugins/x.wasm"
    );

    let listing = run_hilo_with_retry(hilo_cmd().args(["plugin", "list"]).current_dir(&dir));
    assert!(
        listing.status.success(),
        "plugin list failed: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    let list_out = String::from_utf8_lossy(&listing.stdout);
    assert!(
        list_out.contains("x v?") && list_out.contains("0 hooks"),
        "plugin list must show x with unknown version and NO fabricated hooks, got: {list_out}"
    );
    assert!(
        !list_out.contains("1 hooks") && !list_out.contains("file_write"),
        "plugin list must not fabricate metadata for a bare module, got: {list_out}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-58 regression: `hilo plugin load <path-inside-.vfs/plugins>` used
/// to copy the file onto itself — std::fs::copy opened the destination with
/// O_TRUNC before reading, truncating the plugin to 0 bytes while the load
/// reported success (rc=0). After the fix the load must leave the plugin
/// byte-identical AND still listed by `hilo plugin list`.
#[test]
fn plugin_load_from_plugins_dir_does_not_truncate() {
    let dir = unique_tempdir("plugin-load-selfload");
    init_project(&dir);
    let plugins = dir.join(".vfs").join("plugins");
    fs::create_dir_all(&plugins).expect("create .vfs/plugins");

    // Minimal wasm-header file (the runtime validates the \0asm magic).
    let victim = plugins.join("victim.wasm");
    let payload = b"\0asm\x01\x00\x00\x00DF-WARPFS-58-regression-payload".to_vec();
    fs::write(&victim, &payload).expect("write victim.wasm");

    // Load from INSIDE .vfs/plugins — the exact path docs point at.
    let output = run_hilo_with_retry(
        hilo_cmd()
            .args(["plugin", "load", victim.to_str().expect("utf8 path")])
            .current_dir(&dir),
    );
    assert!(
        output.status.success(),
        "load must exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The file must be byte-identical, not 0 bytes.
    let after = fs::read(&victim).expect("read back plugin");
    assert!(
        after == payload,
        "loading from .vfs/plugins destroyed the plugin ({}B -> {}B)",
        payload.len(),
        after.len()
    );

    // And the plugin must still be discovered by plugin list.
    let listing = run_hilo_with_retry(hilo_cmd().args(["plugin", "list"]).current_dir(&dir));
    assert!(
        listing.status.success(),
        "plugin list failed: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    let list_out = String::from_utf8_lossy(&listing.stdout);
    assert!(
        list_out.contains("victim"),
        "plugin list lost the loaded plugin, got: {list_out}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-58 companion: the normal persist path (load from OUTSIDE
/// .vfs/plugins) must keep persisting an intact copy of the source bytes.
#[test]
fn plugin_load_from_outside_still_persists_intact_copy() {
    let dir = unique_tempdir("plugin-load-outside");
    init_project(&dir);
    let source = dir.join("fresh.wasm");
    let payload = b"\0asm\x01\x00\x00\x00outside-persist-payload".to_vec();
    fs::write(&source, &payload).expect("write fresh.wasm");

    let output = run_hilo_with_retry(
        hilo_cmd()
            .args(["plugin", "load", source.to_str().expect("utf8 path")])
            .current_dir(&dir),
    );
    assert!(
        output.status.success(),
        "load must exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let persisted =
        fs::read(dir.join(".vfs").join("plugins").join("fresh.wasm")).expect("persisted plugin");
    assert!(
        persisted == payload,
        "persisted copy diverges from the source bytes"
    );
    assert!(
        source.exists(),
        "loading from outside .vfs/plugins must not delete the source"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Unit-ish tests for the concurrent-relink casualty classifier. These run
/// entirely in-process (no binary spawn), so they pass even while a
/// concurrent `cargo build` holds `target/debug/hilo` mid-relink.
mod relink_classifier {
    use super::spawn_hit_relink;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    /// Build an `Output` with an exact synthetic `ExitStatus`:
    /// `Some(code)` becomes a normal exit with that code, `None` becomes a
    /// death by SIGILL (raw wait status 4).
    fn output(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Output {
        Output {
            status: match code {
                Some(c) => ExitStatus::from_raw(c << 8),
                None => ExitStatus::from_raw(4), // killed by SIGILL
            },
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    #[test]
    fn not_found_and_etxtbsy_spawn_errors_are_casualties() {
        let enoent = std::io::Error::from_raw_os_error(2);
        assert!(spawn_hit_relink(Some(&enoent), None));
        let etxtbsy = std::io::Error::from_raw_os_error(26);
        assert!(spawn_hit_relink(Some(&etxtbsy), None));
        let other = std::io::Error::from_raw_os_error(13);
        assert!(!spawn_hit_relink(Some(&other), None));
    }

    #[test]
    fn empty_instant_deaths_are_casualties() {
        // Signal death (no exit code) with silent output: dynamic-linker kill.
        assert!(spawn_hit_relink(None, Some(&output(None, b"", b""))));
        // 128+SIGILL / 128+SIGABRT reported by a wrapper shell.
        assert!(spawn_hit_relink(None, Some(&output(Some(132), b"", b""))));
        assert!(spawn_hit_relink(None, Some(&output(Some(134), b"", b""))));
    }

    #[test]
    fn normal_results_are_not_casualties() {
        // Genuine usage error: message printed, exit 1 — must NOT be retried.
        assert!(!spawn_hit_relink(
            None,
            Some(&output(Some(1), b"", b"usage error"))
        ));
        // Empty output but success.
        assert!(!spawn_hit_relink(None, Some(&output(Some(0), b"", b""))));
        // Non-empty output with an odd code: a real failure, not a relink.
        assert!(!spawn_hit_relink(
            None,
            Some(&output(Some(5), b"", b"boom"))
        ));
    }
}

/// Item 47: `hilo --version` must identify its own provenance. The build
/// stamp (git describe + build time) is baked by hilo-cli/build.rs and
/// printed as extra lines after the crate version.
#[test]
fn version_includes_build_provenance() {
    let out = run_hilo_with_retry(hilo_cmd().arg("--version"));
    assert!(out.status.success(), "--version must exit 0");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        !s.contains("unknown"),
        "build stamp fell back to 'unknown' inside a git checkout: {s}"
    );
    let lines: Vec<&str> = s.lines().collect();
    assert!(
        lines.len() >= 2 && lines[1].starts_with("build: "),
        "expected a 'build: <describe>' line after the version, got: {s}"
    );
    let third = lines.get(2).copied().unwrap_or("");
    assert!(
        third.starts_with("built: ") && third.ends_with('Z'),
        "expected a 'built: <iso8601Z>' line, got: {s}"
    );
}

// ─────────────── graph impact from a subdirectory (DF-WARPFS-55) ───────────────

/// AC2: `hilo graph impact <repo-relative-subject>` run from a SUBDIRECTORY
/// must return the same answer as the same command from the repo root —
/// same dependents, prefix-correct pkg node. Dogfood run 16 proved the old
/// behavior: from `<repo>/plugin`, the subject resolved against the
/// subdirectory (wrong node `pkg:terminal_jail.interruptor.parser`) or the
/// command created an empty graph db in the subdirectory and answered
/// "not in the graph". The test spawns the compiled binary with
/// `Command::current_dir`, so nothing here races parallel tests.
#[test]
fn graph_impact_from_subdirectory_matches_root_run() {
    let dir = unique_tempdir("impact-cwd");

    // Nested python packages, mirroring the dogfood corpus: plugin/ →
    // plugin/terminal_jail/. `runner` imports `parser`, so the warm-time
    // edge targets pkg:plugin.terminal_jail.parser and the blast radius is
    // only reachable through correct pkg-node expansion.
    fs::create_dir_all(dir.join("plugin/terminal_jail")).expect("failed to create package dirs");
    fs::write(dir.join("plugin/__init__.py"), "").expect("failed to write plugin/__init__.py");
    fs::write(dir.join("plugin/terminal_jail/__init__.py"), "")
        .expect("failed to write terminal_jail/__init__.py");
    fs::write(
        dir.join("plugin/terminal_jail/parser.py"),
        "def parse(): ...\n",
    )
    .expect("failed to write parser.py");
    fs::write(
        dir.join("plugin/terminal_jail/runner.py"),
        "from plugin.terminal_jail.parser import parse\n",
    )
    .expect("failed to write runner.py");

    init_project(&dir);
    let warm = run_hilo_with_retry(hilo_cmd().args(["graph", "warm"]).current_dir(&dir));
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    let subject = "plugin/terminal_jail/parser.py";

    // Baseline: the run from the repo root.
    let root_run = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "impact", "--format", "json", subject])
            .current_dir(&dir),
    );
    assert!(
        root_run.status.success(),
        "root-run impact failed: {}",
        String::from_utf8_lossy(&root_run.stderr)
    );
    let root_out = String::from_utf8_lossy(&root_run.stdout).into_owned();
    assert!(
        root_out.contains("plugin/terminal_jail/runner.py"),
        "root run must see the importer, got: {root_out}"
    );

    // The same command from the `plugin` subdirectory — the historical
    // failure site. Every observable must match the root run.
    let subdir_run = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "impact", "--format", "json", subject])
            .current_dir(dir.join("plugin")),
    );
    assert!(
        subdir_run.status.success(),
        "subdirectory impact must not error (the empty-graph-db regression): {}",
        String::from_utf8_lossy(&subdir_run.stderr)
    );
    let subdir_out = String::from_utf8_lossy(&subdir_run.stdout).into_owned();
    assert_eq!(
        root_out, subdir_out,
        "subdirectory run must return the identical dependents to the root run"
    );
    assert!(
        subdir_out.contains("pkg:plugin.terminal_jail.parser"),
        "the pkg node must carry the full plugin. prefix (no cwd-truncated node): {subdir_out}"
    );
    assert!(
        !subdir_out.contains("\"total\": 0"),
        "a silent zero-dependents answer is the defect: {subdir_out}"
    );

    // An absolute path under the project root resolves to the same node.
    let abs_subject = dir.join(subject).to_string_lossy().into_owned();
    let abs_run = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "impact", "--format", "json", &abs_subject])
            .current_dir(&dir),
    );
    assert!(
        abs_run.status.success(),
        "absolute-path impact failed: {}",
        String::from_utf8_lossy(&abs_run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&abs_run.stdout),
        root_out,
        "absolute and relative subjects must answer identically"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────── graph test-classes (COV-3) ───────────────────

/// COV-3: `hilo graph test-classes` reads the surface inventory and the
/// coverage links and reports per-class totals plus a per-surface class mix,
/// flagging a single-class surface as `class_gap`.
#[test]
fn graph_test_classes_reports_totals_and_flags_class_gap_surfaces() {
    let dir = unique_tempdir("test-classes");
    // The COV chain is self-hosted-only (DF-WARPFS-159); this fixture tests
    // the downstream taxonomy, so it must classify as self (GAP-112).
    plant_hilo_markers(&dir);
    let graph = dir.join(".vfs").join("graph");
    fs::create_dir_all(&graph).expect("failed to create .vfs/graph");
    fs::create_dir_all(dir.join("src")).expect("failed to create src");
    fs::create_dir_all(dir.join("tests")).expect("failed to create tests");

    // One in-source unit test and one out-of-source integration test.
    fs::write(
        dir.join("src/widget.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn spins() {}\n}\n",
    )
    .expect("failed to write unit test");
    fs::write(
        dir.join("tests/integration_bar.rs"),
        "#[test]\nfn bar() {}\n",
    )
    .expect("failed to write integration test");

    // COV-1 surface inventory: a linked surface and an orphan surface.
    let linked_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let orphan_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let surface = |id: &str, name: &str| {
        serde_json::json!({
            "surface_id": id,
            "kind": "cli_verb",
            "owner_file": "hilo-cli/src/cli.rs",
            "owner_symbol": name,
            "name": name,
            "public": true,
        })
        .to_string()
    };
    fs::write(
        graph.join("surfaces.jsonl"),
        format!(
            "{}\n{}\n",
            surface(linked_id, "graph warm"),
            surface(orphan_id, "graph stats")
        ),
    )
    .expect("failed to write surfaces.jsonl");

    // COV-2 link: the integration test reaches the linked surface.
    let link = serde_json::json!({
        "link_id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        "test_file": "tests/integration_bar.rs",
        "target": linked_id,
        "evidence_kind": "import",
        "confidence": 0.7,
        "direction": "test_to_target",
    })
    .to_string();
    fs::write(graph.join("coverage_links.jsonl"), format!("{link}\n"))
        .expect("failed to write coverage_links.jsonl");

    // Text mode: totals name every class, the gap is flagged, and the orphan
    // surface is reported as uncovered (never silently absent).
    let text = run_hilo_ok(&dir, &["graph", "test-classes"]);
    assert!(
        text.contains("TEST-CLASS TOTALS (8 class(es))"),
        "text must report all eight classes: {text}"
    );
    // Honest zero: a class with no tests prints 0 and still names itself.
    assert!(
        text.contains("chaos_fault"),
        "a zero class must name itself: {text}"
    );
    assert!(
        text.contains("CLASS-GAP") && text.contains("missing classes:"),
        "a single-class surface must be flagged with its missing classes: {text}"
    );
    assert!(
        text.contains("surfaces with no linked test (1)"),
        "the orphan surface must be reported: {text}"
    );

    // JSON mode: the locked shape.
    let json = run_hilo_ok(&dir, &["graph", "test-classes", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("unparseable report {json}: {e}"));
    assert_eq!(v["schema"].as_u64(), Some(1));
    let totals = v["totals"].as_array().expect("totals array");
    assert_eq!(totals.len(), 8, "every class has a totals row");
    let total_of = |class: &str| {
        totals
            .iter()
            .find(|t| t["class"].as_str() == Some(class))
            .unwrap_or_else(|| panic!("missing totals row for {class}"))
    };
    assert_eq!(total_of("unit")["files"].as_u64(), Some(1));
    assert_eq!(total_of("integration")["files"].as_u64(), Some(1));
    assert_eq!(
        total_of("chaos_fault")["files"].as_u64(),
        Some(0),
        "a class with no tests reports 0, not an absent key"
    );

    let surfaces = v["surfaces"].as_array().expect("surfaces array");
    let row = |id: &str| {
        surfaces
            .iter()
            .find(|s| s["surface_id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing surface row {id}"))
    };
    let linked = row(linked_id);
    assert_eq!(
        linked["classes"].as_array().unwrap(),
        &vec![serde_json::json!("integration")],
        "the linked surface is reached by integration only"
    );
    assert_eq!(linked["class_gap"].as_bool(), Some(true));
    assert_eq!(linked["missing_classes"].as_array().unwrap().len(), 7);

    let orphan = row(orphan_id);
    assert!(orphan["classes"].as_array().unwrap().is_empty());
    assert_eq!(orphan["class_gap"].as_bool(), Some(false));

    assert_eq!(
        v["class_gap_surfaces"].as_array().unwrap(),
        &vec![serde_json::json!(linked_id)]
    );
    assert_eq!(
        v["uncovered_surfaces"].as_array().unwrap(),
        &vec![serde_json::json!(orphan_id)]
    );

    let _ = fs::remove_dir_all(&dir);
}

/// COV-3: both inputs are named when missing — a bare empty report would be
/// indistinguishable from a repo that genuinely has no tests.
#[test]
fn graph_test_classes_names_the_missing_prerequisite() {
    let dir = unique_tempdir("test-classes-missing");
    // The COV chain is self-hosted-only (DF-WARPFS-159); this fixture tests
    // the missing-input naming BEHIND the scope gate, so it must classify as
    // self (GAP-112) — otherwise the scope refusal fires first.
    plant_hilo_markers(&dir);
    // No .vfs/graph at all: surfaces.jsonl is the first missing input.
    let out = run_hilo_with_retry(hilo_cmd().args(["graph", "test-classes"]).current_dir(&dir));
    assert!(!out.status.success(), "must fail without surfaces.jsonl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("hilo graph surfaces"),
        "the error must name the COV-1 command: {stderr}"
    );

    // With surfaces but no links, the error names the COV-2 command.
    let graph = dir.join(".vfs").join("graph");
    fs::create_dir_all(&graph).expect("failed to create .vfs/graph");
    fs::write(graph.join("surfaces.jsonl"), "").expect("failed to write surfaces.jsonl");
    let out = run_hilo_with_retry(hilo_cmd().args(["graph", "test-classes"]).current_dir(&dir));
    assert!(
        !out.status.success(),
        "must fail without coverage_links.jsonl"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("hilo graph coverage-links"),
        "the error must name the COV-2 command: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────── graph audit — symbol-level connection + test audit (COV-5) ───────────

/// Write the row's AC4 fixture: one declared entrypoint that names two of the
/// three public fns, a test file that names one of them, and one that no file
/// names at all.
fn audit_fixture(label: &str) -> PathBuf {
    let dir = unique_tempdir(label);
    let write = |rel: &str, body: &str| {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().expect("fixture path has a parent"))
            .expect("failed to create fixture dir");
        fs::write(&path, body).expect("failed to write fixture file");
    };
    write(
        "src/main.rs",
        "fn main() {\n    wired_one();\n    unlinked_one();\n}\n",
    );
    write("src/wired.rs", "pub fn wired_one() {}\n");
    write("src/unlinked.rs", "pub fn unlinked_one() {}\n");
    write("src/orphan.rs", "pub fn orphan_one() {}\n");
    write(
        "src/wired_test.rs",
        "#[test]\nfn t_wired() {\n    wired_one();\n}\n",
    );
    dir
}

/// COV-5 AC1/AC4: the JSON view keys `buckets` by exactly the three names, and
/// the fixture lands one symbol in each — the named list, not a score.
#[test]
fn graph_audit_json_partitions_the_named_list_into_three_buckets() {
    let dir = audit_fixture("audit-buckets");
    let out = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "audit", "--json"])
            .current_dir(&dir),
    );

    // The audit is a report, not a gate — a non-zero `unreachable` is a real
    // result, so the process must still exit 0 and print the document.
    assert!(
        out.status.success(),
        "graph audit must exit 0 on its own findings: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value =
        serde_json::from_str(&stdout).expect("graph audit --json must print JSON");

    let buckets = value["buckets"].as_object().expect("buckets object");
    let mut keys: Vec<&str> = buckets.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["ok", "unlinked", "unreachable"],
        "buckets: {stdout}"
    );

    assert_eq!(value["public_symbols"], 3, "fixture has 3 public fns");
    assert_eq!(value["buckets"]["unreachable"]["count"], 1);
    assert_eq!(value["buckets"]["unlinked"]["count"], 1);
    assert_eq!(value["buckets"]["ok"]["count"], 1);

    assert_eq!(
        value["buckets"]["unreachable"]["symbols"][0]["name"],
        "orphan_one"
    );
    assert_eq!(
        value["buckets"]["unlinked"]["symbols"][0]["name"],
        "unlinked_one"
    );
    assert_eq!(value["buckets"]["ok"]["symbols"][0]["name"], "wired_one");

    // AC3: every bucket carries the rule that produced it, empty or not.
    for key in ["ok", "unlinked", "unreachable"] {
        let rule = value["buckets"][key]["rule"].as_str().unwrap_or_default();
        assert!(!rule.is_empty(), "bucket {key} must name its rule");
    }
    assert!(
        value["entrypoints"]["files"]
            .as_array()
            .expect("entrypoint files array")
            .iter()
            .any(|f| f == "src/main.rs"),
        "the declared entrypoint must be named: {stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// COV-5 AC2/AC3: a language with no public-function extractor is named under
/// `unknown` and never counted as `ok`.
#[test]
fn graph_audit_names_unknown_languages_instead_of_collapsing_them_into_ok() {
    let dir = audit_fixture("audit-unknown");
    fs::write(dir.join("app.rb"), "def ruby_thing\nend\n").expect("failed to write ruby file");

    let out = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "audit", "--json"])
            .current_dir(&dir),
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("JSON audit report");

    assert_eq!(value["unknown"]["count"], 1);
    assert_eq!(value["unknown"]["languages"][0], "ruby");
    assert!(
        value["unknown"]["rule"]
            .as_str()
            .unwrap_or_default()
            .contains("NOT audited"),
        "the unknown class must explain itself: {stdout}"
    );
    // Not silently an `ok` row.
    for symbol in value["buckets"]["ok"]["symbols"]
        .as_array()
        .expect("ok symbols")
    {
        assert_ne!(symbol["file"], "app.rb");
    }

    let _ = fs::remove_dir_all(&dir);
}

/// COV-5 AC5: the own-repo run. Structural invariants only — the point is that
/// the buckets PARTITION the public surface of the real workspace with the real
/// entrypoint named, not that any particular count is frozen.
#[test]
fn graph_audit_own_repo_partitions_every_public_symbol() {
    let root = repo_root();
    let out = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "audit", "--json"])
            .current_dir(&root),
    );
    assert!(
        out.status.success(),
        "the own-repo audit must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value =
        serde_json::from_str(&stdout).expect("graph audit --json must print JSON");

    let public = value["public_symbols"].as_u64().expect("public_symbols");
    assert!(public > 0, "the workspace has public functions: {stdout}");

    let mut keys: Vec<&str> = value["buckets"]
        .as_object()
        .expect("buckets object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["ok", "unlinked", "unreachable"]);

    let mut total = 0u64;
    for key in ["ok", "unlinked", "unreachable"] {
        total += value["buckets"][key]["count"]
            .as_u64()
            .unwrap_or_else(|| panic!("bucket {key} must carry a count: {stdout}"));
    }
    assert_eq!(
        total, public,
        "the three buckets must partition the public surface (no double-count, nothing dropped)"
    );

    assert!(
        value["entrypoints"]["files"]
            .as_array()
            .expect("entrypoint files")
            .iter()
            .any(|f| f == "hilo-cli/src/main.rs"),
        "the workspace entrypoint must be declared: {stdout}"
    );
}

/// COV-5 AC3: the text view shows the counts and the rule per bucket, so a
/// human reading the non-JSON output still sees an explicit zero.
#[test]
fn graph_audit_text_view_reports_counts_and_rules() {
    let dir = audit_fixture("audit-text");
    let out = run_hilo_with_retry(hilo_cmd().args(["graph", "audit"]).current_dir(&dir));
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);

    for needle in [
        "entrypoints: 1 declared",
        "unreachable: 1",
        "unlinked: 1",
        "ok: 1",
        "rule:",
        "orphan_one",
        "src/orphan.rs:1",
    ] {
        assert!(
            stdout.contains(needle),
            "text view missing {needle:?}: {stdout}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

/// DF-WARPFS-141: MCP `vfs_graph_search` and `hilo graph search` must return
/// the SAME hit set on a corpus whose defining file has zero import edges.
///
/// The DF-WARPFS-116 fix fed warm's parse-cache zero-edge files into the
/// CLI's `extra_documents` only; the MCP tool kept an empty feed, so the
/// identical corpus + binary answered the CLI with a hit and MCP with
/// `{"results":[],"total":0}` (dogfood run 41). This drives BOTH surfaces —
/// the CLI directly and the real stdio MCP server through its actual
/// JSON-RPC protocol — over the same warmed corpus and asserts parity.
#[test]
fn mcp_graph_search_matches_cli_on_zero_edge_corpus() {
    use std::io::{BufRead as _, Write as _};
    use std::process::Stdio;

    let dir = unique_tempdir("df141-mcp-cli-parity");
    // Zero-edge files: math.py defines the probe symbol and nothing imports
    // it; constants.py is a constant module main.py imports (so math.py has
    // NO edge endpoint presence at all — the exact DF-WARPFS-116 shape).
    fs::write(
        dir.join("math.py"),
        "def zebra_quicksort(items):\n    return sorted(items)\n",
    )
    .expect("failed to write math.py");
    fs::write(dir.join("constants.py"), "TIMEOUT_GRACE_MS = 750\n")
        .expect("failed to write constants.py");
    fs::write(
        dir.join("main.py"),
        "from constants import TIMEOUT_GRACE_MS\n\nprint(TIMEOUT_GRACE_MS)\n",
    )
    .expect("failed to write main.py");

    init_project(&dir);
    let warm = run_hilo_with_retry(hilo_cmd().args(["graph", "warm"]).current_dir(&dir));
    assert!(
        warm.status.success(),
        "graph warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );

    // CLI arm: must find the zero-edge symbol (the DF-WARPFS-116 contract).
    let cli = run_hilo_with_retry(
        hilo_cmd()
            .args(["graph", "search", "zebra_quicksort"])
            .current_dir(&dir),
    );
    assert!(
        cli.status.success(),
        "graph search failed: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_stdout = String::from_utf8_lossy(&cli.stdout);
    let cli_files: Vec<String> = cli_stdout
        .lines()
        .filter(|l| {
            l.split_whitespace()
                .next()
                .is_some_and(|tok| tok.parse::<f64>().is_ok())
        })
        .map(|l| {
            l.split_whitespace()
                .nth(1)
                .expect("a scored search line carries a file path")
                .to_string()
        })
        .collect();
    assert!(
        cli_files.iter().any(|f| f == "math.py"),
        "CLI arm precondition (DF-WARPFS-116): the zero-edge symbol must be findable, stdout:\n{cli_stdout}"
    );

    // MCP arm: the REAL stdio server (the same process shape an MCP client
    // launches), driven through its actual stdin/stdout protocol. NOTE:
    // concat! joins literals verbatim — single braces, no format! escaping.
    let mut child = spawn_hilo_with_retry(
        hilo_cmd()
            .args(["serve", "--mcp"])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    {
        let stdin = child
            .stdin
            .as_mut()
            .expect("serve --mcp must have piped stdin");
        stdin
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"vfs_graph_search","arguments":{"query":"zebra_quicksort"}}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .expect("failed to write the MCP request");
        stdin.flush().expect("failed to flush the MCP request");
    }
    let mut response_line = String::new();
    {
        let stdout = child
            .stdout
            .as_mut()
            .expect("serve --mcp must have piped stdout");
        let mut reader = std::io::BufReader::new(stdout);
        for _ in 0..20 {
            response_line.clear();
            let n = reader
                .read_line(&mut response_line)
                .expect("failed to read the MCP response");
            if n == 0 {
                break; // server exited — diagnosed below
            }
            if serde_json::from_str::<serde_json::Value>(response_line.trim()).is_ok() {
                break;
            }
        }
    }
    let _ = child.kill();
    let mut mcp_stderr = String::new();
    if let Some(stderr) = child.stderr.as_mut() {
        let _ = std::io::Read::read_to_string(stderr, &mut mcp_stderr);
    }
    let _ = child.wait();

    let resp: serde_json::Value = serde_json::from_str(response_line.trim()).unwrap_or_else(|e| {
        panic!(
            "MCP arm produced no JSON-RPC response ({e}); last line: {response_line:?}; stderr: {mcp_stderr}"
        )
    });
    assert!(
        resp.get("error").is_none(),
        "vfs_graph_search must not error on the warmed parity corpus: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool result must carry content[0].text: {resp}"));
    let payload: serde_json::Value =
        serde_json::from_str(text).expect("vfs_graph_search payload should be valid JSON");
    let hits = payload["results"]
        .as_array()
        .expect("vfs_graph_search payload should carry a results array");
    let mcp_files: Vec<String> = hits
        .iter()
        .filter_map(|r| r["file_path"].as_str().map(|s| s.to_string()))
        .collect();
    assert!(
        mcp_files.iter().any(|f| f == "math.py"),
        "AC1: the zero-edge file must be returned by MCP (was the DF-WARPFS-141 defect shape \
         {{\"results\":[],\"total\":0}}): {payload}"
    );
    // AC2 parity: the two surfaces rank the identical corpus with the
    // identical index construction, so their hit FILE SETS must be equal.
    assert_eq!(
        cli_files, mcp_files,
        "CLI and MCP hit sets diverged on the identical corpus\nCLI stdout:\n{cli_stdout}\nMCP payload: {payload}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ─────────────────────── REV-WARPFS-8: graph gc ───────────────────────

/// `hilo graph gc` removes exact duplicates from an existing
/// edges.jsonl and is idempotent: the second pass removes nothing and
/// the file content is byte-identical afterwards.
#[test]
fn graph_gc_removes_duplicates_and_is_idempotent() {
    let dir = unique_tempdir("graph-gc-dedup");
    // The gc surface is pure inventory I/O — no parsing, no DuckDB.
    fs::create_dir_all(dir.join(".vfs/graph")).expect("failed to create .vfs/graph");
    let edges = dir.join(".vfs/graph/edges.jsonl");
    let row =
        r#"{"from":"a.py","to":"b.py","rel":"imports","provenance":"ast_exact","confidence":1.0}"#;
    let other =
        r#"{"from":"c.py","to":"d.py","rel":"imports","provenance":"ast_exact","confidence":1.0}"#;
    fs::write(&edges, format!("{row}\n{row}\n{other}\n{row}\n")).expect("failed to seed edges");

    let gc1 = hilo_cmd()
        .args(["graph", "gc"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn graph gc");
    assert!(
        gc1.status.success(),
        "first gc failed: {}",
        String::from_utf8_lossy(&gc1.stderr)
    );
    let out1 = String::from_utf8_lossy(&gc1.stdout);
    assert!(
        out1.contains("removed 2 duplicate row(s) (4 -> 2 rows)"),
        "first gc should report the removal: {out1}"
    );

    let contents = fs::read_to_string(&edges).expect("failed to read edges after gc");
    let mut lines: Vec<&str> = contents.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        vec![row, other],
        "gc must keep first occurrences: {contents}"
    );

    // Idempotence: second pass removes nothing, file byte-identical.
    let snapshot = contents.clone();
    let gc2 = hilo_cmd()
        .args(["graph", "gc"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn second graph gc");
    assert!(
        gc2.status.success(),
        "second gc failed: {}",
        String::from_utf8_lossy(&gc2.stderr)
    );
    let out2 = String::from_utf8_lossy(&gc2.stdout);
    assert!(
        out2.contains("0 duplicates removed"),
        "second gc should report a no-op: {out2}"
    );
    assert_eq!(
        fs::read_to_string(&edges).unwrap(),
        snapshot,
        "idempotent gc must not rewrite the file"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Three warm runs over the same corpus leave edges.jsonl with zero
/// duplicate rows — the REV-WARPFS-8 acceptance check.
#[test]
fn graph_warm_thrice_leaves_no_duplicate_edges() {
    let dir = unique_tempdir("warm-dedup-ac");
    fs::create_dir_all(dir.join("src")).expect("failed to create src");
    fs::write(dir.join("src/main.py"), "import helper\n").expect("failed to write main.py");
    fs::write(dir.join("src/helper.py"), "MAX = 1\n").expect("failed to write helper.py");

    let init = hilo_cmd()
        .arg("init")
        .current_dir(&dir)
        .output()
        .expect("failed to spawn hilo init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let edges = dir.join(".vfs/graph/edges.jsonl");
    for pass in 1..=3 {
        let warm = hilo_cmd()
            .args(["graph", "warm"])
            .current_dir(&dir)
            .output()
            .expect("failed to spawn graph warm");
        assert!(
            warm.status.success(),
            "warm pass {pass} failed: {}",
            String::from_utf8_lossy(&warm.stderr)
        );
        assert!(
            edges.exists(),
            "warm pass {pass} must materialize edges.jsonl"
        );
    }

    // The acceptance probe: sort | uniq -d must find nothing.
    let contents = fs::read_to_string(&edges).expect("failed to read edges.jsonl");
    let mut lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.sort_unstable();
    let dup_groups = lines.windows(2).filter(|w| w[0] == w[1]).count();
    assert_eq!(
        dup_groups, 0,
        "three warm runs must leave zero duplicate rows; file:\n{contents}"
    );
    assert!(
        !contents.is_empty(),
        "the corpus has imports, so the file must carry rows"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ───────────────── DF-WARPFS-181: built-in usage telemetry ─────────────────

/// The telemetry ledger of a fixture project, parsed as JSON values.
fn read_telemetry(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let path = dir.join(".vfs").join("graph").join("telemetry.jsonl");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad telemetry line: {e}: {l}")))
        .collect()
}

/// The small deterministic Rust corpus the telemetry fixture drives: two
/// modules with `ast_exact` import edges and a `lib_test.rs` whose
/// `tested_by`/`tests` edges are `heuristic` — exactly the guessed/exact_file
/// distinction the acceptance names.
fn build_telemetry_fixture(dir: &std::path::Path) {
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("failed to create src");
    fs::write(src.join("lib.rs"), "pub mod foo;\npub mod bar;\n").expect("failed to write lib.rs");
    fs::write(src.join("foo.rs"), "pub fn f() {}\n").expect("failed to write foo.rs");
    fs::write(src.join("bar.rs"), "pub fn b() {}\n").expect("failed to write bar.rs");
    fs::write(src.join("orphan.rs"), "pub fn o() {}\n").expect("failed to write orphan.rs");
    fs::write(
        src.join("lib_test.rs"),
        "use crate::bar;\n\n#[test]\nfn uses_bar() {\n    bar::b();\n}\n",
    )
    .expect("failed to write lib_test.rs");
    // GAP-043: the Rust parser only resolves intra-crate imports to concrete
    // file paths when the file lives under a Cargo package — without this
    // manifest `use crate::bar;` emits no edge at all and the fixture would
    // carry no exact_file rows (verified live).
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"probea\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("failed to write Cargo.toml");
    init_project(dir);
}

#[test]
fn df_warpfs_181_telemetry_fixture_twenty_invocations() {
    let dir = unique_tempdir("dfwarpfs181-fixture");
    build_telemetry_fixture(&dir);

    // 20 scripted invocations: 5 warm + 5 impact + 5 related + 5 audit.
    let scripted: &[(&[&str], bool)] = &[
        (&["graph", "warm"], true),
        (&["graph", "warm"], true),
        (&["graph", "warm"], true),
        (&["graph", "warm"], true),
        (&["graph", "warm"], true),
        (&["graph", "impact", "src/lib.rs"], true),
        (&["graph", "impact", "src/lib.rs", "--format", "json"], true),
        (&["graph", "impact", "src/bar.rs"], true),
        (&["graph", "impact", "src/orphan.rs"], true),
        // A bogus subject must error AND still record its invocation.
        (&["graph", "impact", "src/definitely_not_here.rs"], false),
        (&["graph", "related", "src/lib.rs"], true),
        (
            &["graph", "related", "src/lib.rs", "--direction", "reverse"],
            true,
        ),
        (&["graph", "related", "src/orphan.rs"], true),
        (
            &[
                "graph",
                "related",
                "src/lib_test.rs",
                "--direction",
                "reverse",
            ],
            true,
        ),
        // lib_test.rs's forward edges are the ast_exact import + tested_by
        // rows to bar.rs (the manifest-backed GAP-043 resolution).
        (&["graph", "related", "src/lib_test.rs"], true),
        (&["graph", "audit"], true),
        (&["graph", "audit", "--json"], true),
        (&["graph", "audit"], true),
        (&["graph", "audit", "--json"], true),
        (&["graph", "audit"], true),
    ];
    assert_eq!(scripted.len(), 20, "the fixture is 20 scripted invocations");

    let mut stdout_by_index: Vec<Option<String>> = Vec::new();
    for (args, expect_ok) in scripted {
        let output = run_hilo_with_retry(hilo_cmd().args(*args).current_dir(&dir));
        if *expect_ok {
            assert!(
                output.status.success(),
                "hilo {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            stdout_by_index.push(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
        } else {
            assert!(
                !output.status.success(),
                "bogus subject must error, not answer: {}",
                args.join(" ")
            );
            stdout_by_index.push(None);
        }
    }

    let records = read_telemetry(&dir);
    assert_eq!(
        records.len(),
        20,
        "each scripted invocation appends exactly one record"
    );

    // Every record carries every required field, populated.
    let mut per_verb: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record["version"], 1, "schema version: {record}");
        let verb = record["verb"].as_str().expect("verb must be a string");
        per_verb.entry(verb).and_modify(|n| *n += 1).or_insert(1);
        assert!(
            record["duration_ms"].is_u64(),
            "duration must be populated: {record}"
        );
        for class in ["exact_file", "package", "guessed", "unresolved"] {
            assert!(
                record["resolution_class"][class].is_u64(),
                "resolution class {class} must be populated: {record}"
            );
        }
        assert!(
            record["unresolved_count"].is_u64(),
            "unresolved count must be populated: {record}"
        );
        let freshness = record["freshness_state"]
            .as_str()
            .expect("freshness string");
        assert!(
            matches!(freshness, "fresh" | "stale" | "unknown"),
            "freshness state must be one of the three honest values: {record}"
        );
        let shape = record["answer_shape"]
            .as_str()
            .expect("answer shape string");
        assert!(
            !shape.is_empty(),
            "answer shape must be populated: {record}"
        );
        // Errors record honestly.
        if stdout_by_index[index].is_none() {
            assert_eq!(
                shape, "error",
                "a failed invocation records answer_shape=error: {record}"
            );
        }
    }
    assert_eq!(per_verb.get("graph.warm"), Some(&5));
    assert_eq!(per_verb.get("graph.impact"), Some(&5));
    assert_eq!(per_verb.get("graph.related"), Some(&5));
    assert_eq!(per_verb.get("graph.audit"), Some(&5));

    // Warm is the first record: the whole corpus's edges in one mix, so a
    // single record already carries BOTH classes.
    assert!(
        records[0]["resolution_class"]["exact_file"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "warm must consult exact_file edges (ast_exact imports): {}",
        records[0]
    );
    assert!(
        records[0]["resolution_class"]["guessed"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "warm must consult guessed edges (heuristic tested_by): {}",
        records[0]
    );

    // Guessed vs exact_file, per record:
    //  - impact src/lib.rs (index 5) reaches lib_test.rs through the
    //    heuristic tested_by edge → guessed rows.
    assert!(
        records[5]["resolution_class"]["guessed"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "impact on lib.rs must consult a guessed edge: {}",
        records[5]
    );
    //  - related src/lib_test.rs forward (index 14) reaches bar.rs through
    //    the manifest-backed ast_exact import + tested_by rows → exact_file
    //    rows. Same ledger, different records: the two classes are the
    //    distinguishable quantities the acceptance names.
    assert!(
        records[14]["resolution_class"]["exact_file"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "related on lib_test.rs must consult exact_file edges: {}",
        records[14]
    );

    // Answer shapes match what the verbs actually printed.
    assert_eq!(
        records[5]["answer_shape"],
        format!("dependents:{}", {
            let out = stdout_by_index[5].as_ref().unwrap();
            out.lines()
                .filter(|l| !l.is_empty() && !l.starts_with("note:"))
                .count()
        })
    );
    assert_eq!(records[6]["answer_shape"], "json");
    assert_eq!(records[12]["answer_shape"], "no_edges");
    assert_eq!(
        records[11]["answer_shape"],
        format!("edges:{}", {
            let out = stdout_by_index[11].as_ref().unwrap();
            // The reverse summary line ("N direct ... dependents") precedes rows.
            out.lines().filter(|l| l.contains("→")).count()
        })
    );
    assert_eq!(records[15]["answer_shape"], "text_report");
    assert_eq!(records[16]["answer_shape"], "json_report");

    let _ = fs::remove_dir_all(&dir);
}

/// GET a path from a loopback server, returning the raw HTTP response body.
fn http_get(addr: std::net::SocketAddr, path: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    Ok(raw)
}

#[test]
fn df_warpfs_181_metrics_parity_serve_http_18766() {
    let dir = unique_tempdir("dfwarpfs181-metrics");
    build_telemetry_fixture(&dir);

    // A small scripted drive so the ledger is non-trivial but stable.
    for args in [
        &["graph", "warm"][..],
        &["graph", "impact", "src/lib.rs"],
        &["graph", "impact", "src/lib.rs", "--format", "json"],
        &["graph", "related", "src/lib.rs"],
        &["graph", "audit"],
    ] {
        let output = run_hilo_with_retry(hilo_cmd().args(args).current_dir(&dir));
        assert!(
            output.status.success(),
            "hilo {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Expected counters, computed straight from the JSONL the verbs wrote.
    let records = read_telemetry(&dir);
    assert_eq!(records.len(), 5, "five invocations, five records");
    let mut expected: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    for record in &records {
        let verb = record["verb"].as_str().unwrap().to_string();
        let entry = expected.entry(verb).or_insert_with(|| {
            serde_json::json!({
                "calls": 0, "total_duration_ms": 0, "unresolved_total": 0,
                "stale_answers": 0,
                "resolution_class": {"exact_file": 0, "package": 0, "guessed": 0, "unresolved": 0},
            })
        });
        entry["calls"] = serde_json::json!(entry["calls"].as_u64().unwrap_or(0) + 1);
        entry["total_duration_ms"] = serde_json::json!(
            entry["total_duration_ms"].as_u64().unwrap_or(0)
                + record["duration_ms"].as_u64().unwrap_or(0)
        );
        entry["unresolved_total"] = serde_json::json!(
            entry["unresolved_total"].as_u64().unwrap_or(0)
                + record["unresolved_count"].as_u64().unwrap_or(0)
        );
        if record["freshness_state"] == "stale" {
            entry["stale_answers"] =
                serde_json::json!(entry["stale_answers"].as_u64().unwrap_or(0) + 1);
        }
        for class in ["exact_file", "package", "guessed", "unresolved"] {
            entry["resolution_class"][class] = serde_json::json!(
                entry["resolution_class"][class].as_u64().unwrap_or(0)
                    + record["resolution_class"][class].as_u64().unwrap_or(0)
            );
        }
    }

    // Start the real server on the acceptance-pinned port and read /metrics.
    let port: u16 = 18766;
    let mut child = hilo_cmd()
        .args(["serve", "--http", "--port", "18766"])
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn hilo serve --http");

    let mut body = None;
    let mut last_err = None;
    // The readiness contract: serve fails fast on a bind error, so give the
    // listener a bounded poll before declaring failure.
    for _ in 0..100 {
        match std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_secs(1),
        ) {
            Ok(_) => {
                if let Ok(raw) = http_get(
                    std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                    "/metrics",
                ) {
                    let b = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                    if serde_json::from_str::<serde_json::Value>(&b).is_ok() {
                        body = Some(b);
                        break;
                    }
                }
                last_err = Some("metrics body was not JSON".to_string());
            }
            Err(e) => {
                last_err = Some(e.to_string());
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    let kill = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };

    let body = match body {
        Some(body) => body,
        None => {
            kill(&mut child);
            panic!(
                "GET /metrics on :18766 never succeeded: {:?} (is the port already taken?)",
                last_err
            );
        }
    };
    let metrics: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("metrics body is not JSON: {e}: {body}"));
    kill(&mut child);

    let served = &metrics["graph_telemetry"]["verbs"];
    for (verb, expected_entry) in &expected {
        for (field, want) in [
            ("calls", expected_entry["calls"].clone()),
            (
                "total_duration_ms",
                expected_entry["total_duration_ms"].clone(),
            ),
            (
                "unresolved_total",
                expected_entry["unresolved_total"].clone(),
            ),
            ("stale_answers", expected_entry["stale_answers"].clone()),
        ] {
            assert_eq!(
                served[verb.as_str()][field], want,
                "metrics {verb}.{field} must match the JSONL: served={served} expected={expected_entry}"
            );
        }
        for class in ["exact_file", "package", "guessed", "unresolved"] {
            assert_eq!(
                served[verb.as_str()]["resolution_class"][class],
                expected_entry["resolution_class"][class],
                "metrics {verb}.{class} must match the JSONL: {served}"
            );
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn df_warpfs_181_readonly_telemetry_preserves_exit_and_stdout() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_tempdir("dfwarpfs181-readonly");
    build_telemetry_fixture(&dir);
    let ledger = dir.join(".vfs").join("graph").join("telemetry.jsonl");
    let set_ro = |ro: bool| {
        let mut perms = fs::metadata(&ledger).unwrap().permissions();
        perms.set_mode(if ro { 0o444 } else { 0o644 });
        fs::set_permissions(&ledger, perms).unwrap();
    };

    // warm: one full warm to build the cache, then a cached-warm baseline.
    run_hilo_ok(&dir, &["graph", "warm"]);
    let warm_base = run_hilo_ok(&dir, &["graph", "warm"]);
    let impact_base = run_hilo_ok(&dir, &["graph", "impact", "src/lib.rs"]);
    let related_base = run_hilo_ok(&dir, &["graph", "related", "src/lib.rs"]);
    let audit_base = run_hilo_ok(&dir, &["graph", "audit"]);

    // Make the ledger read-only: from here every append is refused.
    set_ro(true);
    let before = fs::read_to_string(&ledger).unwrap();

    let warm_ro = run_hilo_ok(&dir, &["graph", "warm"]);
    let impact_ro = run_hilo_ok(&dir, &["graph", "impact", "src/lib.rs"]);
    let related_ro = run_hilo_ok(&dir, &["graph", "related", "src/lib.rs"]);
    let audit_ro = run_hilo_ok(&dir, &["graph", "audit"]);

    let after = fs::read_to_string(&ledger).unwrap();
    // Restore before cleanup so tempdir removal cannot wedge.
    set_ro(false);

    assert_eq!(warm_ro, warm_base, "warm stdout must be unchanged");
    assert_eq!(impact_ro, impact_base, "impact stdout must be unchanged");
    assert_eq!(related_ro, related_base, "related stdout must be unchanged");
    assert_eq!(audit_ro, audit_base, "audit stdout must be unchanged");
    assert_eq!(
        after, before,
        "a refused telemetry append must write nothing"
    );
    assert_eq!(
        fs::read_to_string(&ledger).unwrap().lines().count(),
        5,
        "exactly the four baseline records + the first warm remain"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ───────────────── DF-WARPFS-182: hilo value report ─────────────────

/// Seed a telemetry ledger with the acceptance's four signal classes plus
/// deterministic usage records, all timestamped `now` so they fall inside
/// every `--window`. The numbers are chosen so every expected figure the
/// acceptance names is a clean, assertable value:
///
/// - graph.impact: 3 calls, durations {20,60,40} → median 40ms; one stale
///   answer → 33%; consulted rows {exact 6, guessed 4, unresolved 2} →
///   guessed-or-unresolved share 6/12 = 50%; one parity check that
///   MISMATCHED → parity-verified rate 0%.
/// - graph.warm: zero usage records, one retraction (an edge warm had
///   served in an earlier answer and now removed).
/// - graph.related: 1 call, 10ms, all exact, no signals.
fn seed_value_ledger(dir: &std::path::Path) {
    let graph = dir.join(".vfs").join("graph");
    fs::create_dir_all(&graph).expect("failed to create the graph dir");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock moved backwards")
        .as_millis() as u64;
    let usage = |verb: &str,
                 duration_ms: u64,
                 freshness: &str,
                 mix: serde_json::Value,
                 unresolved: u64,
                 shape: &str| {
        serde_json::json!({
            "version": 1,
            "verb": verb,
            "duration_ms": duration_ms,
            "resolution_class": mix,
            "unresolved_count": unresolved,
            "freshness_state": freshness,
            "answer_shape": shape,
            "ts_ms": now_ms,
        })
    };
    let exact4 = serde_json::json!({"exact_file": 4, "package": 0, "guessed": 0, "unresolved": 0});
    let lines = vec![
        usage(
            "graph.impact",
            20,
            "fresh",
            exact4.clone(),
            0,
            "dependents:2",
        ),
        // The stale answer: served while the DF-WARPFS-168 guard said stale.
        usage(
            "graph.impact",
            60,
            "stale",
            serde_json::json!({"exact_file": 0, "package": 0, "guessed": 4, "unresolved": 0}),
            0,
            "dependents:1",
        ),
        // An answer that consulted unresolved edges.
        usage(
            "graph.impact",
            40,
            "fresh",
            serde_json::json!({"exact_file": 2, "package": 0, "guessed": 0, "unresolved": 2}),
            2,
            "dependents:3",
        ),
        usage("graph.related", 10, "fresh", exact4, 0, "edges:1"),
        // The retraction: warm removed an edge it had served earlier.
        serde_json::json!({
            "type": "retraction",
            "verb": "graph.warm",
            "ts_ms": now_ms,
            "edges": ["src/a.rs -> src/b.rs"],
        }),
        // The parity feed: a worker's grep verification MISMATCHED.
        serde_json::json!({
            "type": "parity",
            "verb": "graph.impact",
            "ts_ms": now_ms,
            "verifier": "worker-grep",
            "expected": "dependents:2",
            "actual": "dependents:3",
            "match": false,
        }),
    ];
    let body: String = lines
        .into_iter()
        .map(|l| serde_json::to_string(&l).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(graph.join("telemetry.jsonl"), body + "\n")
        .expect("failed to seed the telemetry ledger");
}

/// AC1: seeded ledger → the report prints the exact calls, median duration,
/// stale share, guessed/unresolved share, parity-verified rate, retractions,
/// and a verdict for the 7-day window.
#[test]
fn df_warpfs_182_value_report_seeded_ledger_numbers_and_verdict() {
    let dir = unique_tempdir("dfwarpfs182-report");
    init_project(&dir);
    seed_value_ledger(&dir);

    let out = run_hilo_ok(&dir, &["value", "report"]);

    // Verdict: retraction rate 1/4 = 25% > 10% → damage-suspect.
    assert!(
        out.contains("verdict: damage-suspect"),
        "retraction rate 25% > 10% must read damage-suspect:\n{out}"
    );

    let impact = out
        .lines()
        .find(|l| l.starts_with("graph.impact"))
        .expect("impact row in report");
    assert!(impact.contains("calls=3"), "{impact}");
    assert!(impact.contains("median=40ms"), "{impact}");
    assert!(impact.contains("stale=33%"), "{impact}");
    assert!(impact.contains("guessed_or_unresolved=50%"), "{impact}");
    assert!(impact.contains("parity=0%"), "{impact}");
    assert!(impact.contains("retractions=0"), "{impact}");

    let warm = out
        .lines()
        .find(|l| l.starts_with("graph.warm"))
        .expect("warm row in report");
    assert!(warm.contains("calls=0"), "{warm}");
    assert!(warm.contains("retractions=1"), "{warm}");

    let related = out
        .lines()
        .find(|l| l.starts_with("graph.related"))
        .expect("related row in report");
    assert!(related.contains("calls=1"), "{related}");
    assert!(related.contains("median=10ms"), "{related}");

    // The verdict must be self-describing: thresholds printed in the footer.
    assert!(out.contains("retraction rate > 10%"), "{out}");
    assert!(out.contains("stale share > 50%"), "{out}");

    let _ = fs::remove_dir_all(&dir);
}

/// AC2: an empty ledger → the explicit no-data verdict (NOT zeros as
/// success), with the command still exiting 0.
#[test]
fn df_warpfs_182_value_report_empty_ledger_no_data_verdict() {
    let dir = unique_tempdir("dfwarpfs182-empty");
    init_project(&dir);
    // No telemetry.jsonl at all: the ledger was never written.

    let out = run_hilo_ok(&dir, &["value", "report"]);

    assert!(out.contains("verdict: no-data"), "{out}");
    assert!(
        !out.contains("verdict: value-positive") && !out.contains("verdict: neutral"),
        "an empty ledger must not read as success: {out}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// AC3: the report reads ONLY the telemetry ledger (and its retraction and
/// parity records) — with session logs present the answer is identical to
/// the answer with them absent.
#[test]
fn df_warpfs_182_value_report_reads_only_the_ledger() {
    let dir = unique_tempdir("dfwarpfs182-only-ledger");
    init_project(&dir);
    seed_value_ledger(&dir);

    // Decoy session logs, shaped like the scrapes the pre-telemetry workflow
    // used: if the report reads them, removing them changes the answer.
    let sessions = dir.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join("session-1.jsonl"),
        "{\"role\":\"assistant\",\"content\":\"hilo graph impact answered dependents:2\"}\n",
    )
    .unwrap();
    fs::write(
        dir.join(".claude-history"),
        "grep-verified dependents:2 match=true\n",
    )
    .unwrap();

    let with_decoys = run_hilo_ok(&dir, &["value", "report"]);
    fs::remove_dir_all(&sessions).unwrap();
    fs::remove_file(dir.join(".claude-history")).unwrap();
    let without_decoys = run_hilo_ok(&dir, &["value", "report"]);

    assert_eq!(
        with_decoys, without_decoys,
        "the report must read ONLY the telemetry ledger"
    );
    assert!(!with_decoys.is_empty(), "the report must not be empty");
    assert!(
        with_decoys.contains("verdict: damage-suspect"),
        "{with_decoys}"
    );

    let _ = fs::remove_dir_all(&dir);
}
