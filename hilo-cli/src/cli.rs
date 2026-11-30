//! The `hilo` command-line interface definition.
//!
//! The clap derive types live in the library (not the binary) so the surface
//! enumeration can introspect them via [`Cli::command()`] (clap's
//! `CommandFactory`) and derive `cli_verb` / `cli_flag` surfaces from the
//! actual registered command tree — never from a hand-written list (COV-1).
//!
//! The binary (`src/main.rs`) is a thin wrapper that restores the default
//! `SIGPIPE` disposition and calls [`run`].

use std::path::PathBuf;

use anyhow::Context as _;
use clap::{Parser, Subcommand};

use crate::commands::plugin::PluginCommand;
use crate::commands::{
    audit, backend, classify, coverage_links, graph, ignore, init, meta, mount, parity, plugin,
    rollup, sandbox, serve, surfaces, telemetry, test_classes, value, wiring, workspace,
};
use crate::sync_direction;

/// Hilo command-line interface.
/// Provenance for `hilo --version` (item 47): the crate number alone made an
/// 11-day-old artifact indistinguishable from a HEAD build, so a fleet could
/// test the wrong binary. The extra lines are baked by hilo-cli/build.rs
/// (git describe + UTC build time; "unknown" outside a git checkout).
#[derive(Parser)]
#[command(name = "hilo", about = "Hilo CLI", version)]
#[command(
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        "\nbuild: ",
        env!("HILO_BUILD_DESCRIBE"),
        "\nbuilt: ",
        env!("HILO_BUILD_TIME_UTC")
    )
)]
pub struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a Hilo project in the current directory.
    Init(InitArgs),
    Meta(MetaArgs),
    /// Dependency-graph discovery, statistics, and impact analysis.
    #[command(subcommand)]
    Graph(GraphCommand),
    /// Run a Hilo server: MCP stdio transport (--mcp) and/or an HTTP
    /// transport serving GET /health and GET /metrics (--http). Exposes
    /// 20 vfs_* tools — see README.
    Serve(ServeArgs),
    /// Manage virtual backends (S3, gdrive, onedrive, dropbox, external).
    #[command(subcommand)]
    Backend(backend::BackendCommand),
    /// Mount a Hilo virtual filesystem via FUSE.
    Mount(MountArgs),
    /// Inspect and verify the manifest bubblewrap sandbox (spec §14.3).
    #[command(subcommand)]
    Sandbox(sandbox::SandboxCommand),
    /// Manage multi-repo workspace mounts.
    #[command(subcommand)]
    Workspace(WorkspaceCommand),
    /// Auto-classify files with role/status metadata (entrypoint, test, library, etc.).
    Classify(ClassifyArgs),
    /// Check whether a path is ignored by the workspace ignore file.
    #[command(subcommand)]
    Ignore(ignore::IgnoreCommand),
    /// Load and manage wasm plugins.
    #[command(subcommand)]
    Plugin(PluginCommand),
    /// Answer "is hilo providing value, or chasing damage?" from the
    /// project's telemetry ledger (DF-WARPFS-182).
    #[command(subcommand)]
    Value(value::ValueCommand),
    /// Record an external verifier's parity check in the telemetry ledger —
    /// the WRITE half of the value verdict's parity signal (DF-WARPFS-185).
    #[command(subcommand)]
    Parity(parity::ParityCommand),
}

#[derive(clap::Args)]
struct MountArgs {
    /// Directory to mount the filesystem at.
    mount_point: String,
    /// Backing source directory to serve (default: the current directory).
    /// DF-WARPFS-144: without this, `<mount_point>` was only the FUSE
    /// mountpoint while the served tree was always the process CWD.
    source: Option<String>,
    /// Enable trigger engine (file watchers).
    #[arg(long)]
    triggers: bool,
    /// Allow other users to access the mount.
    #[arg(long)]
    allow_other: bool,
    /// Run in the background: detach from the terminal and return immediately.
    #[arg(long)]
    daemon: bool,
    /// Daemon log file: the daemonized mount's stderr (trigger engine
    /// eprintln!s + tracing) is appended here. Defaults to
    /// `$HOME/.vfs/logs/mount-daemon.log` — outside the mounted tree
    /// (DF-WARPFS-134, DF-WARPFS-63).
    #[arg(long, value_name = "PATH")]
    log_file: Option<String>,
}

#[derive(clap::Args)]
struct InitArgs {
    /// Allow HOME (or its canonical equivalent) as the project root.
    /// Without this flag `hilo init` refuses to create `.vfs/` inside HOME.
    #[arg(long)]
    allow_home: bool,

    /// Do not install git hooks.
    ///
    /// Normal `hilo init` appends a marked `### HILO` block to
    /// `.git/hooks/post-commit` and `.git/hooks/post-merge` (existing hook
    /// content is preserved). With this flag nothing under `.git/hooks/` is
    /// created or modified, so hook setup can stay owned by other tooling.
    #[arg(long)]
    no_hooks: bool,
}

/// List or set Hilo extended attributes on a file.
///
/// The `<path>` positional comes FIRST (`hilo meta <path> --set x --value
/// y`); `apply` rides as an OPTIONAL subcommand so `hilo meta <path>` keeps
/// parsing exactly as before. `apply` restores annotations from the
/// git-tracked sidecar (`.vfs/annotations.jsonl`) after a fresh clone.
///
/// `<path>` is Option so `hilo meta apply` can omit it; the dispatcher
/// enforces its presence for the list/set modes (a bare `hilo meta` fails
/// with a usage error, exactly as before).
#[derive(clap::Args)]
struct MetaArgs {
    /// The file whose Hilo metadata to inspect or set.
    ///
    /// Optional at the clap level only so `hilo meta apply` can omit it.
    path: Option<String>,

    /// Set a Hilo extended attribute (e.g. `user.vfs.feature`).
    #[arg(long)]
    set: Option<String>,

    /// Value for --set. Accepts literal `\n` for multiline values.
    #[arg(long, requires = "set")]
    value: Option<String>,

    /// Restore annotations from the sidecar instead of touching `<path>`.
    #[command(subcommand)]
    apply: Option<MetaApplyArgs>,
}

/// Subcommand payload for `hilo meta apply` (enum — `Subcommand` derive).
#[derive(Subcommand)]
enum MetaApplyArgs {
    /// Restore annotations from .vfs/annotations.jsonl as xattrs.
    ///
    /// Idempotent: a record is applied only when its xattr is currently
    /// missing, so a local xattr is never clobbered. After a fresh clone
    /// (xattrs do not travel through git) this restores every annotation
    /// recorded by `hilo meta --set`.
    Apply {
        /// Print what would be applied without writing any xattr.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum GraphCommand {
    /// Pre-compute the dependency graph by parsing all source files.
    ///
    /// Optional batch warmup for CI or power users. Queries (`related`,
    /// `impact`) are JIT — they auto-parse files on first access and do
    /// NOT require `warm` first.
    ///
    /// Discovery prunes dependency, cache, vendor, and hidden paths by
    /// default. Override a pruning decision with `graph.include_paths` in
    /// `.vfs/manifest.yaml` or `manifest.yaml`. `.hiloignore` controls backend
    /// sync and does not override graph discovery.
    ///
    /// Every warm also RECONCILES removals (DF-WARPFS-170): a row whose file
    /// no longer exists — or which its source file no longer emits — is pruned
    /// from `edges.jsonl` and from the DuckDB cache, so a dependency you
    /// removed stops being reported as a live dependent. `--changed` and
    /// `--language` warms still prune deleted files, but not rows for removed
    /// imports (those passes derive only the files they re-parse).
    ///
    /// Requires a Hilo project root: run `hilo init` first if this directory
    /// has no manifest. Without one, warm exits non-zero naming that command
    /// instead of leaving a partial `.vfs/graph/` behind.
    #[clap(alias = "discover")]
    Warm(WarmArgs),
    /// Print summary statistics from the dependency graph.
    Stats(StatsArgs),
    /// Query graph edges for a specific file (auto-parses on first access).
    Related(RelatedArgs),
    /// Find all files that transitively depend on a given file (impact analysis).
    Impact(ImpactArgs),
    /// Multi-resolution harmonic context output for a natural-language task.
    Understand(UnderstandArgs),
    /// Deterministic semantic code search (TF-IDF + BM25).
    Search(SearchArgs),
    /// Per-module statistics and test coverage.
    Module(ModuleArgs),
    /// List source files with no test coverage.
    ///
    /// Default (`--granularity file`) is the historical FILE-level answer:
    /// a source file is listed when no `tested_by` edge targets it (directly
    /// or through its `pkg:`/`local:` node).
    ///
    /// The predicate is "no test file IMPORTS this file": the list is derived
    /// from graph import/test edges only. A module that is exercised solely by
    /// an integration or CLI test which SPAWNS the `hilo` binary — rather than
    /// importing the module — emits no `tested_by` edge, so it is listed here
    /// even though a test does exercise it at runtime. Read "untested" as
    /// "no importing test", not "no test at all" (DF-WARPFS-160).
    ///
    /// `--granularity function` answers the GAP-121 question instead: which
    /// public FUNCTIONS have no test that names them. A file whose sibling
    /// test file exists but exercises only some of its functions is listed
    /// here with the uncovered function names — the fact a file-level
    /// `tested_by ... conf=1.00` edge structurally cannot express.
    Untested(UntestedArgs),
    /// List public functions with no static call path from an entrypoint.
    ///
    /// GAP-121: file reachability is almost always true in Go/TS because a
    /// package import makes every file in it "reachable". This asks the
    /// SYMBOL question instead: which declared functions does nothing on a
    /// path from `--from` name.
    Reachable(ReachableArgs),
    /// List all rules defined in the manifest.
    RuleList,
    /// Execute a named rule query against the dependency graph.
    RuleCheck(RuleCheckArgs),
    /// Delete the cached dependency graph (edges.jsonl + DuckDB cache) so
    /// the next `graph warm` re-parses every source file from scratch.
    Clean,
    /// Remove exact-duplicate rows from `.vfs/graph/edges.jsonl`
    /// (REV-WARPFS-8). Rows are identified by `(from, to, rel, provenance)`
    /// — the same identity dedup-on-append uses — and the FIRST occurrence
    /// of each identity is kept, preserving row order. The rewrite is
    /// atomic (temp file + rename) and runs under the shared edges lock,
    /// so it is safe against a running `hilo mount --triggers` append or
    /// another `graph warm`. Idempotent: a second pass on a clean file
    /// removes nothing. After removing rows, run `hilo graph warm` to
    /// rebuild the DuckDB query cache from the compacted file (DuckDB has
    /// no unique constraint, so previously-inserted duplicates persist in
    /// the cache until then; queries dedupe by pair in the meantime).
    Gc,
    /// Enumerate the codebase's externally-visible contract surfaces — CLI
    /// verbs/flags, MCP tools, FFI exports, FUSE ops, config keys, and public
    /// API items — and write them to `.vfs/graph/surfaces.jsonl` (COV-1).
    Surfaces(SurfacesArgs),
    /// Derive evidenced test→surface coverage links (COV-2): one row per
    /// (test_file, target) with evidence kind, confidence, and direction,
    /// written to `.vfs/graph/coverage_links.jsonl`. `--unlinked` lists
    /// surfaces with no link at all, each with a cause.
    CoverageLinks(CoverageLinksArgs),
    /// Report the test-class taxonomy (COV-3): totals per class and, per
    /// surface, the set of test classes that reach it (joined through the
    /// COV-2 coverage links). A surface reached by a single class is flagged
    /// `class_gap` with the missing classes named — the signal that a surface
    /// has forty unit tests and zero integration/e2e/conformance coverage.
    ///
    /// Requires `.vfs/graph/surfaces.jsonl` (run `hilo graph surfaces`) and
    /// `.vfs/graph/coverage_links.jsonl` (run `hilo graph coverage-links`).
    TestClasses(TestClassesArgs),
    /// Group surfaces into features/components and roll coverage + class mix
    /// up to the group level (COV-4), so "is the workspace-mount feature
    /// covered?" is one query rather than a per-ask re-derivation.
    ///
    /// A surface's group is chosen by one documented precedence — explicit
    /// `user.vfs.feature` / `user.vfs.component` xattr, then the crate
    /// boundary (nearest project manifest), then the module path prefix — and
    /// the chosen source is recorded on the surface's own row, so an
    /// annotated group is always distinguishable from a structural fallback.
    /// An un-annotated repo still groups (the fallback is stated in the
    /// output), so the report is never empty.
    ///
    /// Requires `.vfs/graph/surfaces.jsonl` (run `hilo graph surfaces`,
    /// COV-1). `.vfs/graph/coverage_links.jsonl` (COV-2) supplies the
    /// coverage counts and the class mix; without it every surface reports
    /// uncovered, with that absence named in the report.
    ///
    /// `--group <name>` answers for one group and lists its gaps.
    Rollup(RollupArgs),
    /// GAP-112/GAP-113: the wiring report. Detects silent-fallback wiring
    /// (interfaces consumed from non-test code whose ONLY satisfiers are
    /// test-role types — the TRBL-084 shape) as `pass` / `finding` /
    /// `unsupported`, and emits the aggregate per-module wiring report:
    /// public surfaces, inbound/outbound connection counts, deltas against a
    /// stored baseline, untested surfaces, and a module classification
    /// (entrypoint/service/lib/test/dead). (feat(graph): COV-4 surface grouping + rollup)
    Wiring(WiringArgs),
    /// COV-5: the symbol-level connection + test audit. Answers, per public
    /// function/surface, whether it is reachable from a declared entrypoint
    /// and whether it carries a test link, and partitions the NAMED list into
    /// three buckets — `unreachable`, `unlinked`, `ok` — each with a count and
    /// the rule that produced it. Languages without a public-function
    /// extractor are named as `unknown` rather than collapsed into `ok`.
    Audit(AuditArgs),
}

#[derive(clap::Args)]
struct AuditArgs {
    /// Print the report as JSON (locked shape — see README "graph audit").
    #[arg(long)]
    json: bool,

    /// Optional project root to audit (defaults to the current directory).
    path: Option<String>,
}

#[derive(clap::Args)]
struct WiringArgs {
    /// Print the report as JSON (versioned field set — see docs/cli-reference.md
    /// "wiring", schema `hilo.graph.wiring/2`).
    #[arg(long)]
    json: bool,

    /// Optional project root to scan (defaults to the current directory).
    path: Option<String>,

    /// Compare the current module snapshots against a stored baseline file
    /// and report the added/removed surfaces and edges per module.
    #[arg(long, value_name = "FILE")]
    baseline: Option<String>,

    /// Write the CURRENT module snapshots to FILE as a baseline, for a later
    /// `--baseline FILE` comparison.
    #[arg(long, value_name = "FILE")]
    write_baseline: Option<String>,
}

#[derive(clap::Args)]
struct TestClassesArgs {
    /// Print the report as JSON (locked shape) instead of text.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RollupArgs {
    /// Grouping dimension: `feature` (explicit xattr annotation first, then
    /// the crate boundary, then the module path prefix — the documented
    /// precedence), `crate`, or `module`.
    ///
    /// Explicit `user.vfs.*` annotations take precedence in every mode; the
    /// flag biases which structural fallback is used when a surface carries
    /// none.
    #[arg(long, default_value = "feature", value_name = "DIMENSION")]
    by: String,

    /// Print the report as JSON (locked shape) instead of text.
    #[arg(long)]
    json: bool,

    /// Restrict the report to one group (by name) and answer with that
    /// group's own gap list: its uncovered surfaces and its class-gap
    /// surfaces. An unknown name is a loud error.
    #[arg(long, value_name = "NAME")]
    group: Option<String>,
}

#[derive(clap::Args)]
struct CoverageLinksArgs {
    /// Print the report as JSON (locked shape) instead of text.
    #[arg(long)]
    json: bool,

    /// Restrict output to one surface (by surface_id or name) — answers
    /// "what tests cover this surface".
    #[arg(long)]
    surface: Option<String>,

    /// Show only the unlinked set (surfaces with no link at all).
    #[arg(long)]
    unlinked: bool,
}

#[derive(clap::Args)]
/// Pre-compute the dependency graph for all discovered source files.
///
/// Discovery prunes dependency, cache, vendor, and hidden paths by default.
/// To override a pruning decision, set `graph.include_paths` in
/// `.vfs/manifest.yaml` or `manifest.yaml`. `.hiloignore` controls backend
/// sync and does not override graph discovery.
///
/// Requires a Hilo project (`.vfs/manifest.yaml`, or a root-level
/// `manifest.yaml`): run `hilo init` in a directory without one.
struct WarmArgs {
    /// Detect cross-repo imports using the workspace manifest.
    /// When set, import paths that resolve to files in another workspace
    /// repo are flagged as `external:repo-name:path` edges.
    #[arg(long)]
    workspace: bool,

    /// Only parse files of a specific language (e.g. "rust", "python", "go").
    /// When omitted, all supported languages are scanned.
    #[arg(long)]
    language: Option<String>,

    /// Only parse files changed since the last `graph warm` (mtime-based).
    /// Used by the post-commit hook for incremental updates.
    #[arg(long)]
    changed: bool,

    /// Allow HOME (or its canonical equivalent) as the project root.
    /// Without this flag `graph warm` refuses to walk the home directory.
    #[arg(long)]
    allow_home: bool,
}

/// `graph untested` flags (GAP-121).
#[derive(clap::Args)]
struct UntestedArgs {
    /// Coverage granularity: `file` (default, the historical behaviour) or
    /// `function` (list files whose public functions have no test
    /// reference, with the uncovered function names).
    #[arg(long, value_parser = ["file", "function"])]
    granularity: Option<String>,

    /// Print the result as JSON (locked shape; adds `granularity` and the
    /// coverage rule to the document).
    #[arg(long)]
    json: bool,
}

/// `graph reachable` flags (GAP-121).
#[derive(clap::Args)]
struct ReachableArgs {
    /// The entrypoint file (repo-relative or absolute) the call path must
    /// start from. Only symbols this file can statically reach are reported
    /// reachable.
    #[arg(long = "from")]
    from: String,

    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RelatedArgs {
    /// The file whose graph edges to query.
    path: String,

    /// Filter edges by relation type (e.g., "imports", "calls").
    #[arg(long)]
    relation: Option<String>,

    /// Query direction: "forward" (outgoing edges, default) or "reverse"
    /// (incoming edges, e.g. "imported_by", "tested_by").
    #[arg(long)]
    direction: Option<String>,
}

#[derive(clap::Args)]
struct ImpactArgs {
    /// The file whose transitive dependents to find.
    path: String,

    /// Maximum depth of transitive traversal (default: 10).
    ///
    /// Depth counts HOPS between graph nodes, and dependency chains pass
    /// through the `pkg:<crate>` pseudo-node: the parser emits edges that
    /// target `pkg:<crate>` (and, for named imports, `pkg:<crate>::<item>`)
    /// rather than file→file edges, so a file-form query reaches that file's
    /// real importers as `file → pkg:<crate> → importer` — two hops.
    ///
    /// `--max-depth 1` therefore reports only edges that target the queried
    /// file itself (or a `local:` node resolving to it). For sources whose
    /// imports resolve to `pkg:` nodes — Rust, Java — that is usually ZERO
    /// rows even when the file has many importers, so use `--max-depth 2` or
    /// more for a file-form query. Rows reached through a crate node print
    /// `scope=crate` and `via pkg:<crate>`; true file-level rows print
    /// `scope=file`.
    ///
    /// A crate's pkg FAMILY is matched too (GAP-048): member nodes
    /// `pkg:<crate>::<item>` and underscore-sibling crates
    /// `pkg:<crate>_<sibling>` (e.g. `serde_derive` for `serde`). Because
    /// its public surface re-exports them, the reported count can exceed the
    /// number of direct importers of the queried file — see
    /// docs/cli-reference.md (`hilo graph impact`, Family expansion) for the
    /// tradeoff.
    #[arg(long, default_value = "10")]
    max_depth: u32,

    /// Output format: "text" (default) or "json".
    #[arg(long)]
    format: Option<String>,

    /// Include external cross-repo edges in impact traversal.
    /// When set, `external:repo-name:path` edges are also followed.
    #[arg(long)]
    external: bool,
}

#[derive(clap::Args)]
struct RuleCheckArgs {
    /// Name of the rule to execute (e.g., "stale-files").
    name: String,
}

#[derive(clap::Args)]
struct UnderstandArgs {
    /// Natural-language description of what you need to understand.
    task: String,
    /// Token budget override (default: 6000).
    #[arg(long)]
    budget: Option<usize>,
    /// Print only one tier: map, signatures, detail, or all (default).
    ///
    /// The engine always computes all three tiers; this narrows what is
    /// printed, so `--tier detail` is exactly the DETAIL section of the
    /// harmonic answer.
    #[arg(long)]
    tier: Option<String>,
}

#[derive(clap::Args)]
struct SearchArgs {
    /// Semantic search query.
    query: String,
    /// Max results to return (default: 20).
    #[arg(long)]
    limit: Option<usize>,
    /// Skip symbol indexing (faster, but exact symbol names may not match
    /// their defining file). Default: symbols indexed (GAP-077).
    #[arg(long)]
    no_symbols: bool,
}

#[derive(clap::Args)]
struct ModuleArgs {
    /// Directory prefix for the module (e.g. "hilo-graph/src").
    prefix: String,
}

#[derive(clap::Args)]
struct SurfacesArgs {
    /// Print the inventory as JSON (locked shape) instead of text.
    #[arg(long)]
    json: bool,

    /// Restrict enumeration to one surface kind
    /// (cli_verb | cli_flag | mcp_tool | ffi_export | fuse_op | config_key |
    /// public_api_item). Without it, all kinds are enumerated.
    #[arg(long)]
    kind: Option<String>,
}

#[derive(clap::Args)]
struct ServeArgs {
    /// Run as an MCP server (stdio JSON-RPC transport).
    ///
    /// Requires a Hilo project: run `hilo init` in the directory first.
    /// Without a manifest the server exits non-zero, naming that command,
    /// rather than serving tools that can only answer from an empty graph.
    #[arg(long)]
    mcp: bool,

    /// Run the HTTP transport on 0.0.0.0 using the port from the manifest
    /// (interfaces.mcp.port, default 8766). Serves GET /health and GET
    /// /metrics — the MCP transport is stdio-only (--mcp). Combinable
    /// with --mcp; at least one mode is required.
    #[arg(long)]
    http: bool,

    /// TCP port for the HTTP transport (default: 8766, or
    /// interfaces.mcp.port from the manifest when one is set). Overrides
    /// the manifest — use it when the default port is already taken on
    /// the host. Requires --http.
    #[arg(long, value_name = "PORT", requires = "http")]
    port: Option<u16>,
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Mount all repos and backends from the manifest.
    Mount(WorkspaceMountArgs),
    /// Unmount a workspace.
    Unmount(WorkspaceUnmountArgs),
    /// Two-way sync a local directory against an S3 prefix.
    ///
    /// Non-ignored files are mirrored in both directions; files matched by
    /// the ignore file (git-ignore style, ".vfsignore") stay local-only and
    /// are never transferred.
    Sync(WorkspaceSyncArgs),
    /// List ephemeral (rebuildable/redownloadable) files in the workspace.
    Ephemeral(WorkspaceEphemeralArgs),
    /// Plan or apply a wipe of ephemeral files.
    Wipe(WorkspaceWipeArgs),
}

#[derive(clap::Args)]
struct WorkspaceMountArgs {
    /// Path to the manifest YAML. Accepts BOTH accepted schemas: the project
    /// manifest `hilo init` writes (.vfs/manifest.yaml — repos mount at their
    /// `at` path) and the workspace manifest (repos/backends/mounts).
    #[arg(long, default_value = ".vfs/manifest.yaml")]
    manifest: String,
    /// Directory to mount the workspace at. Omit it to use the project
    /// schema's interfaces.fuse.mount_point.
    mount_point: Option<String>,
    /// Allow other users to access the mount (multi-user setups only).
    ///
    /// Off by default: requesting it needs `user_allow_other` in
    /// /etc/fuse.conf, which stock Debian/Ubuntu images ship commented out.
    /// A single-user workspace mount never needs it (DF-WARPFS-52).
    #[arg(long)]
    allow_other: bool,
    /// Run in the background: detach from the terminal and return immediately.
    #[arg(long)]
    daemon: bool,
}

#[derive(clap::Args)]
struct WorkspaceUnmountArgs {
    /// Directory to unmount.
    mount_point: String,
}

#[derive(clap::Args)]
struct WorkspaceSyncArgs {
    /// S3 bucket name.
    #[arg(long)]
    bucket: String,
    /// S3 key prefix within the bucket (default: bucket root).
    #[arg(long, default_value = "")]
    prefix: String,
    /// Local directory to sync.
    #[arg(long)]
    at: String,
    /// Ignore file (git-ignore style). Defaults to <at>/.hiloignore.
    #[arg(long)]
    ignore: Option<String>,
    /// AWS region (default: us-east-1).
    #[arg(long, default_value = "us-east-1")]
    region: String,
    /// Explicit S3-compatible endpoint URL (MinIO et al.). Beats the
    /// AWS_ENDPOINT_URL environment variable; when omitted, the resolved
    /// endpoint is disclosed on the run header (DF-WARPFS-12).
    #[arg(long)]
    endpoint: Option<String>,
    /// Push local changes only — never download (remote-only files are
    /// skipped and reported).
    #[arg(long, conflicts_with_all = ["pull", "both"])]
    push: bool,
    /// Pull remote changes only — never upload (local-only files are
    /// skipped and reported).
    #[arg(long, conflicts_with_all = ["push", "both"])]
    pull: bool,
    /// Two-way sync (default)
    #[arg(long, conflicts_with_all = ["push", "pull"])]
    both: bool,
    /// Print the sync plan without transferring any files.
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Args)]
struct WorkspaceEphemeralArgs {
    /// Subtrees to list (default: the whole workspace root).
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

#[derive(clap::Args)]
struct WorkspaceWipeArgs {
    /// Wipe ephemeral files (required — the only wipe mode).
    #[arg(long, required = true)]
    ephemeral: bool,
    /// Actually delete ephemeral files (default: dry-run plan only).
    #[arg(long)]
    apply: bool,
}

#[derive(clap::Args)]
struct StatsArgs {
    /// Max list entries to print (orphans). 0 = unlimited. Default 25.
    #[arg(long, default_value_t = 25)]
    limit: usize,
}

#[derive(clap::Args)]
struct ClassifyArgs {
    /// Dry run — print classifications without writing xattrs.
    #[arg(long)]
    dry_run: bool,
    /// Verbose output — show every file classification.
    #[arg(short, long)]
    verbose: bool,
    /// Enable feature inference — set user.vfs.feature xattrs from directory structure.
    #[arg(long)]
    features: bool,
    /// Max per-file lines to print in dry-run/verbose mode. 0 = unlimited. Default 50.
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

/// Parse the process arguments and dispatch to the matching command handler.
///
/// The binary (`src/main.rs`) owns process-level concerns (SIGPIPE restore)
/// and calls this; everything else lives here so the command tree is
/// introspectable for surface enumeration.
pub fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init(args) => init::run(args.allow_home, args.no_hooks),
        Commands::Meta(args) => match args.apply {
            Some(MetaApplyArgs::Apply { dry_run }) => meta::run_apply(dry_run),
            None => {
                let Some(path) = args.path.as_deref() else {
                    anyhow::bail!(
                        "hilo meta requires a file path — usage: hilo meta <path> [--set <attr> --value <value>]"
                    );
                };
                meta::run(path, args.set.as_deref(), args.value.as_deref())
            }
        },
        // DF-WARPFS-181: the four graph verbs run telemetrized — each
        // invocation appends one honest record to the project's
        // `.vfs/graph/telemetry.jsonl` (best-effort; a telemetry failure
        // never changes the verb's exit code or its stdout).
        Commands::Graph(GraphCommand::Warm(args)) => {
            let cwd =
                std::env::current_dir().context("failed to determine the current directory")?;
            telemetry::run_telemetrized(&cwd, "graph.warm", || {
                graph::run_warm(args.workspace, args.language, args.changed, args.allow_home)
            })
        }
        Commands::Graph(GraphCommand::Stats(args)) => graph::run_stats(args.limit),
        Commands::Graph(GraphCommand::Related(args)) => {
            let root = telemetry::query_root();
            telemetry::run_telemetrized(&root, "graph.related", || {
                graph::run_related(
                    &args.path,
                    args.relation.as_deref(),
                    args.direction.as_deref(),
                )
            })
        }
        Commands::Graph(GraphCommand::Impact(args)) => {
            let root = telemetry::query_root();
            telemetry::run_telemetrized(&root, "graph.impact", || {
                graph::run_impact(
                    &args.path,
                    args.max_depth,
                    args.format.as_deref(),
                    args.external,
                )
            })
        }
        Commands::Graph(GraphCommand::Understand(args)) => {
            graph::run_understand(&args.task, args.budget, args.tier.as_deref())
        }
        Commands::Graph(GraphCommand::Search(args)) => {
            graph::run_search(&args.query, args.limit, args.no_symbols)
        }
        Commands::Graph(GraphCommand::Module(args)) => graph::run_module(&args.prefix),
        Commands::Graph(GraphCommand::Untested(args)) => {
            graph::run_untested(args.granularity.as_deref(), args.json)
        }
        Commands::Graph(GraphCommand::Reachable(args)) => {
            graph::run_reachable(&args.from, args.json)
        }
        Commands::Graph(GraphCommand::RuleList) => graph::run_rule_list(),
        Commands::Graph(GraphCommand::RuleCheck(args)) => graph::run_rule_check(&args.name),
        Commands::Graph(GraphCommand::Clean) => graph::run_clean(),
        Commands::Graph(GraphCommand::Gc) => graph::run_gc(),
        Commands::Graph(GraphCommand::Surfaces(args)) => {
            surfaces::run(args.json, args.kind.as_deref())
        }
        Commands::Graph(GraphCommand::CoverageLinks(args)) => {
            coverage_links::run(args.json, args.surface.as_deref(), args.unlinked)
        }
        Commands::Graph(GraphCommand::Wiring(args)) => wiring::run_wiring(
            args.json,
            args.path.clone(),
            args.baseline.clone(),
            args.write_baseline.clone(),
        ),
        Commands::Graph(GraphCommand::TestClasses(args)) => test_classes::run(args.json),
        Commands::Graph(GraphCommand::Rollup(args)) => {
            rollup::run(args.json, &args.by, args.group.as_deref())
        }
        Commands::Graph(GraphCommand::Audit(args)) => {
            // The audited root is where this invocation's telemetry belongs.
            let cwd =
                std::env::current_dir().context("failed to determine the current directory")?;
            let root = match args.path.as_deref() {
                Some(p) => std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)),
                None => cwd,
            };
            telemetry::run_telemetrized(&root, "graph.audit", || {
                audit::run(args.json, args.path.clone())
            })
        }
        Commands::Serve(args) => serve::run(args.http, args.mcp, args.port),
        Commands::Backend(backend::BackendCommand::Mount(args)) => backend::run_mount(&args),
        Commands::Backend(backend::BackendCommand::List) => backend::run_list(),
        Commands::Backend(backend::BackendCommand::Sync(args)) => backend::run_sync(&args),
        Commands::Backend(backend::BackendCommand::Setup(args)) => backend::run_setup(&args),
        Commands::Mount(args) => mount::run_mount(
            &args.mount_point,
            args.triggers,
            args.allow_other,
            args.daemon,
            args.log_file.as_deref(),
            args.source.as_deref(),
        ),
        Commands::Sandbox(sandbox::SandboxCommand::Check(args)) => {
            sandbox::run_sandbox_check(args.source.as_deref())
        }
        Commands::Sandbox(sandbox::SandboxCommand::Exec(args)) => sandbox::run_sandbox_exec(&args),
        Commands::Workspace(WorkspaceCommand::Mount(args)) => workspace::run_workspace_mount(
            &args.manifest,
            args.mount_point.as_deref(),
            args.allow_other,
            args.daemon,
        ),
        Commands::Workspace(WorkspaceCommand::Unmount(args)) => {
            workspace::run_workspace_unmount(&args.mount_point)
        }
        Commands::Workspace(WorkspaceCommand::Sync(args)) => workspace::run_workspace_sync(
            &args.bucket,
            &args.prefix,
            &args.at,
            args.ignore.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            sync_direction(args.push, args.pull, args.both),
            args.dry_run,
        ),
        Commands::Workspace(WorkspaceCommand::Ephemeral(args)) => {
            workspace::run_workspace_ephemeral(&args.paths)
        }
        Commands::Workspace(WorkspaceCommand::Wipe(args)) => {
            workspace::run_workspace_wipe(args.apply)
        }
        Commands::Classify(args) => {
            classify::run_classify(args.dry_run, args.verbose, args.features, args.limit)
        }
        Commands::Ignore(ignore::IgnoreCommand::Check(args)) => ignore::run_ignore_check(args),
        Commands::Plugin(PluginCommand::Load(args)) => plugin::run_plugin_load(&args.wasm_path),
        Commands::Plugin(PluginCommand::List) => plugin::run_plugin_list(),
        // DF-WARPFS-182: the value report is a pure READER of the telemetry
        // ledger — it deliberately appends nothing, so a report invocation
        // never pollutes the data it reports on.
        Commands::Value(value::ValueCommand::Report { window }) => value::run_report(&window),
        // DF-WARPFS-185: the parity record verb is an EXPLICIT ledger writer
        // (the write half of the value report's parity signal); a refused
        // append fails the invocation loudly instead of vanishing.
        Commands::Parity(parity::ParityCommand::Record {
            expected,
            actual,
            verifier,
            subject,
            json,
        }) => parity::run_record(&expected, &actual, &verifier, subject.as_deref(), json),
    }
}
