//! `hilo graph warm`, `hilo graph stats`, `hilo graph related`, and `hilo graph impact`.
//!
//! Queries (`related`, `impact`, `stats`) are JIT — they auto-parse files on
//! first access. `warm` is an optional batch pre-parse for CI / power users.
//!
//! The COV subcommands live in their own modules, beside this one: surface
//! enumeration (COV-1) in [`crate::commands::surfaces`], evidenced test→surface
//! links (COV-2) in [`crate::commands::coverage_links`], the test-class
//! taxonomy / per-surface class mix (COV-3) in
//! [`crate::commands::test_classes`], and surface grouping + rollup (COV-4) in
//! [`crate::commands::rollup`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use hilo_graph::edges;
use hilo_graph::resolution::{SYMBOL_CACHE_FILE, SYMBOL_CACHE_VERSION};
use hilo_graph::semantic::pseudo_node_kind;
use hilo_graph::{GraphDB, ImpactResult, ImportRecovery, Language, ParseMiss, Parser};
use hilo_metadata::inventory::{self, Edge};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::guard;

/// PERF-005: `go/pkg/mod` (the Go module cache) is pruned as a path suffix —
/// its parents (`go`, `go/pkg`) are ordinary source directories that must
/// remain walkable so an explicit `include_paths` entry can reopen a single
/// vendored module.
const GO_PKG_MOD: &str = "go/pkg/mod";

/// Walk the current directory for source files in all supported languages,
/// parse their imports, and write the resulting edges to both
/// Pre-compute the full graph — parse ALL source files (optional warmup).
///
/// This is the same batch-parse that was previously called
/// `hilo graph warm`.  It remains useful for CI pipelines or users who
/// want every file cached before running queries.  Day-to-day, queries are
/// JIT (lazy) and do **not** require `warm` first.
///
/// When `language` is `Some`, only files of that language are parsed
/// (e.g. `--language rust`).  Otherwise all supported languages are scanned.
/// PERF-002: per-file parse cache — relpath -> {mtime_nanos, size, edges}.
/// Lets a no-change `graph warm` skip ALL tree-sitter parsing.
type ParseCache = std::collections::HashMap<String, serde_json::Value>;

fn parse_cache_path(cwd: &Path) -> PathBuf {
    cwd.join(".vfs").join("graph").join(".parse_cache.json")
}

fn load_parse_cache(cwd: &Path) -> ParseCache {
    std::fs::read_to_string(parse_cache_path(cwd))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_parse_cache(cwd: &Path, cache: &ParseCache) -> Result<()> {
    let p = parse_cache_path(cwd);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let json = serde_json::to_string(cache).context("failed to serialize parse cache")?;
    std::fs::write(&p, json).context("failed to write parse cache")?;
    Ok(())
}

fn file_fingerprint(p: &Path) -> Option<(u128, u64)> {
    let m = std::fs::metadata(p).ok()?;
    let nanos = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((nanos, m.len()))
}

/// DF-WARPFS-183: does a parse-cache entry's recorded blake3 still match the
/// file's bytes? Entries written before the incremental warm existed carry
/// no `h` and confirm nothing — the honest answer is "unknown", which means
/// re-parse; the entry re-stamps its hash on the next write.
fn cache_hash_confirms(entry: &serde_json::Value, file: &Path) -> bool {
    let Some(stored) = entry.get("h").and_then(|v| v.as_str()) else {
        return false;
    };
    hilo_graph::content_hash::file_blake3_hex(file)
        .map(|actual| actual == stored)
        .unwrap_or(false)
}

/// DF-WARPFS-183: the files whose cached parse must be re-derived because
/// the source-file LIST changed (a file appeared or disappeared). This is
/// the warm-side re-resolution the row asks for, bounded to what the change
/// can actually affect — re-parsing is the only mechanism warm has to
/// re-resolve an edge, so the set is every file whose edges could change:
///
/// * owners of a cached edge whose `to` is a node form an ADDED file
///   satisfies (PkgResolver) — the import can now resolve to the new file;
/// * owners of guessed/unresolved edges (lexical / unresolved rows a
///   re-derivation may upgrade or retire);
/// * for Rust adds, every cached file in the same crate: Rust import
///   emission depends on target existence, so a
///   `use crate::missing::…` whose module file was absent is SKIPPED at
///   parse time and leaves no cached trace — only a crate-scoped
///   re-derivation can discover the edge once the module exists.
///
/// `exact_file` edges from untouched files are never in this set: a list
/// change cannot alter an edge whose endpoints both exist, so their rows
/// stay byte-identical across the warm.
fn re_resolution_owners(
    cwd: &Path,
    cache: &ParseCache,
    dirty: &hilo_graph::dirty::GitDirtySet,
) -> std::collections::HashSet<String> {
    use hilo_graph::telemetry::{classify_endpoint, ResolutionClass};

    let mut owners = std::collections::HashSet::new();
    if !dirty.list_changed() {
        return owners;
    }
    let mut resolver = hilo_graph::resolution::PkgResolver::new();
    let root = hilo_graph::resolution::AnchoredRoot::new(cwd.to_path_buf());
    let mut added_forms = std::collections::HashSet::new();
    for added in &dirty.added {
        if let Some(form) = resolver.pkg_node_at(&root, added) {
            added_forms.insert(form);
        }
    }
    let added_rust_crates: std::collections::HashSet<String> = dirty
        .added
        .iter()
        .filter(|p| p.ends_with(".rs"))
        .filter_map(|p| hilo_graph::resolution::crate_name_for_file(&cwd.join(p)))
        .collect();

    for (owner, entry) in cache.iter() {
        let Some(edges) = entry.get("edges").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut matched = false;
        for e in edges {
            let Some(obj) = e.as_object() else {
                continue;
            };
            if obj.get("from").and_then(|v| v.as_str()) != Some(owner.as_str()) {
                continue;
            }
            let to = obj.get("to").and_then(|v| v.as_str()).unwrap_or("");
            if added_forms.contains(to) {
                matched = true;
                break;
            }
            let prov = obj
                .get("provenance")
                .and_then(|v| v.as_str())
                .unwrap_or("ast_exact");
            if matches!(
                classify_endpoint(prov, to),
                ResolutionClass::Guessed | ResolutionClass::Unresolved
            ) {
                matched = true;
                break;
            }
        }
        if matched {
            owners.insert(owner.clone());
            continue;
        }
        if !added_rust_crates.is_empty()
            && owner.ends_with(".rs")
            && hilo_graph::resolution::crate_name_for_file(&cwd.join(owner))
                .map(|c| added_rust_crates.contains(&c))
                .unwrap_or(false)
        {
            owners.insert(owner.clone());
        }
    }
    owners
}

/// Per-file search-index vocabulary persisted beside the parse fingerprint
/// (DF-WARPFS-76): the definition names and documentation tokens `hilo graph
/// search` and MCP `vfs_graph_search` index, extracted ONCE during warm
/// instead of on every query.
///
/// Exactly the two calls the search-side default extractors make
/// (`hilo_graph::signal::extract_symbol_names_for_index` and
/// `hilo_graph::semantic::extract_doc_tokens`), on the same bytes, so a warm
/// entry yields the vocabulary the query would have derived itself. Files
/// over the extractor's size cap get empty channels — the same documents the
/// default extractors refuse to index.
fn parse_cache_terms(rel: &str, source: &str) -> (Vec<String>, Vec<String>) {
    if source.len() as u64 > MAX_SYMBOL_SOURCE_BYTES {
        return (Vec::new(), Vec::new());
    }
    (
        hilo_graph::signal::extract_symbol_names_for_index(rel, source),
        hilo_graph::semantic::extract_doc_tokens(rel, source),
    )
}

// PERF-009: one-shot `graph search` and `graph understand` processes share
// source-defined symbols through a persisted cache. This cache is
// deliberately separate from `.parse_cache.json`: warm's cache stores import
// edges plus (DF-WARPFS-76) the index vocabulary a query wants, while this
// one is the QUERY-side view — path → symbols + doc tokens for every corpus
// document, root-scoped and versioned.
//
// DF-WARPFS-76 validation: reusing it used to cost a content hash of every
// source file per query (the whole corpus read on every `graph search`).
// The cache now records each file's `{mtime nanos, size}` — the identity
// warm's parse cache has trusted since PERF-002 — and a load reuses the
// persisted maps when EVERY path still matches, opening no file at all.
// Any mismatch (or a cache from an older version) falls back to the
// content scan, which is what actually proves the new bytes.
//
// DF-WARPFS-165: the schema version and file name are NOT defined here —
// they are the write/read contract with `hilo_graph::resolution`, which
// reads this same file back for bare-symbol subject resolution. They are
// imported from that crate so the writer and the reader can never drift
// apart again (DF-WARPFS-76 bumped a local copy to 3 while the reader still
// demanded 2, and every `graph impact <symbol>` reported "not in the graph").
const MAX_SYMBOL_SOURCE_BYTES: u64 = 1_000_000;
static SYMBOL_CACHE_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

/// Per-file search-index vocabulary: path → terms (symbol names, or
/// documentation tokens).
type SymbolMap = BTreeMap<String, Vec<String>>;

/// How a symbol-cache entry saw one source file, so a later load can decide
/// whether the persisted vocabulary is still the one a rescan would derive.
///
/// `Fingerprint` is `(mtime nanos, size)` — the same identity warm's parse
/// cache uses to skip a re-parse. `Volatile` records a file that changed
/// while it was being scanned: its own terms may pair one revision's bytes
/// with another revision's metadata, so it must never satisfy the fast path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SymbolFileStat {
    Fingerprint { m: u64, s: u64 },
    Unreadable,
    Volatile,
}

/// One full pass over the symbol sources: the corpus fingerprint, the two
/// vocabulary maps, and the per-file stat identity that lets the NEXT load
/// skip the pass entirely.
#[derive(Debug)]
struct SymbolScan {
    fingerprint: String,
    symbols: SymbolMap,
    index_doc: SymbolMap,
    files: BTreeMap<String, SymbolFileStat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSymbolCache {
    version: u32,
    root: String,
    fingerprint: String,
    symbols: SymbolMap,
    /// GAP-116: per-file documentation vocabulary, indexed beside the
    /// symbols so `graph search` can match an intent prompt against the prose
    /// that describes a behaviour without re-reading the corpus per query.
    #[serde(default)]
    index_doc: SymbolMap,
    /// DF-WARPFS-76: per-file stat identity from the scan that produced
    /// `symbols`/`index_doc`. Empty (or absent, in a pre-v3 cache) means the
    /// fast path is unavailable and the next load rescans.
    #[serde(default)]
    files: BTreeMap<String, SymbolFileStat>,
}

#[derive(Debug)]
struct SymbolCacheLoad {
    symbols: SymbolMap,
    index_doc: SymbolMap,
    #[cfg(test)]
    rebuilt: bool,
}

fn symbol_cache_path(root: &Path) -> PathBuf {
    root.join(".vfs").join("graph").join(SYMBOL_CACHE_FILE)
}

/// Graph documents that can carry source-defined symbols, sorted so both the
/// fingerprint and serialized cache are deterministic.
///
/// `cache_keys` is warm's parse-cache key set, already loaded by the caller
/// (DF-WARPFS-76: the CLI asks the same cache for the zero-edge corpus, so one
/// read serves both questions).
fn symbol_source_paths(graph: &GraphDB, cache_keys: &[String]) -> Result<Vec<String>> {
    let mut paths = symbol_edge_endpoint_paths(graph)?;

    // DF-WARPFS-116: the graph DB stores only edge ENDPOINTS, so a
    // discovered source file with zero import edges (a `math.py` nothing
    // imports) is invisible here — and was missing from the symbol cache
    // AND the search corpus. Warm's parse cache keys EVERY discovered file,
    // so its zero-edge keys (files on disk with a known language extension,
    // absent from the endpoint set) join the corpus.
    for key in cache_keys {
        if !paths.contains(key)
            && !hilo_graph::is_pruned_corpus_path(key)
            && Language::from_path(std::path::Path::new(key)).is_some()
            && std::path::Path::new(key).exists()
        {
            paths.push(key.clone());
        }
    }
    paths.sort();
    Ok(paths)
}

fn symbol_edge_endpoint_paths(graph: &GraphDB) -> Result<Vec<String>> {
    let (froms, tos) = graph
        .distinct_files()
        .context("failed to list graph files for symbol cache")?;
    let mut paths: BTreeSet<String> = froms.into_iter().chain(tos).collect();
    paths.retain(|path| {
        if path.starts_with("pkg:")
            || path.starts_with("local:")
            || path.starts_with("sys:")
            || path.starts_with("std:")
            || path.starts_with("external:")
        {
            return false;
        }
        // PERF-014: persisted build output (`target/`, `target-local/`,
        // `node_modules/`) is not a source document. `graph.db` keeps every
        // edge endpoint it ever saw, so a repo that compiled even once
        // carries thousands of generated paths; scanning them for symbols
        // read each one off disk on every cold build and made `graph search`
        // ~18x slower than the same search over real sources.
        !hilo_graph::is_pruned_corpus_path(path) && Language::from_path(Path::new(path)).is_some()
    });
    Ok(paths.into_iter().collect())
}

/// Scan every graph source path and hash its bytes. When `extract` is true,
/// parse symbols from the exact bytes folded into the fingerprint; this keeps
/// a concurrent edit from pairing one revision's key with another revision's
/// symbols. Missing/unopenable files get a deterministic empty-symbol marker,
/// so a formerly readable file can never reuse its old symbols.
///
/// DF-WARPFS-76: the scan also records each file's `(mtime nanos, size)` as it
/// read it, so the NEXT load can prove "nothing changed" with `stat` alone
/// instead of re-reading every source. A file that moves under the read is
/// recorded `Volatile` and can never satisfy that fast path.
fn scan_symbol_sources(
    root: &Path,
    root_id: &str,
    paths: &[String],
    extract: bool,
) -> Result<SymbolScan> {
    let mut corpus = Sha256::new();
    hash_field(&mut corpus, &SYMBOL_CACHE_VERSION.to_le_bytes());
    hash_field(&mut corpus, root_id.as_bytes());
    let mut symbols = BTreeMap::new();
    let mut index_doc = BTreeMap::new();
    let mut files: BTreeMap<String, SymbolFileStat> = BTreeMap::new();

    for rel in paths {
        hash_field(&mut corpus, rel.as_bytes());
        let full = root.join(rel);
        match std::fs::File::open(&full) {
            Ok(mut file) => {
                hash_field(&mut corpus, b"file");
                let opened_at = file.metadata().ok();
                let collect_source = extract
                    && opened_at
                        .as_ref()
                        .map(|m| m.len() <= MAX_SYMBOL_SOURCE_BYTES)
                        .unwrap_or(false);
                let mut source = collect_source.then(Vec::new);
                let mut file_hash = Sha256::new();
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = file.read(&mut buf).with_context(|| {
                        format!("failed to fingerprint symbol source {}", full.display())
                    })?;
                    if n == 0 {
                        break;
                    }
                    file_hash.update(&buf[..n]);
                    if let Some(bytes) = source.as_mut() {
                        if bytes.len() + n <= MAX_SYMBOL_SOURCE_BYTES as usize {
                            bytes.extend_from_slice(&buf[..n]);
                        } else {
                            source = None;
                        }
                    }
                }
                hash_field(&mut corpus, &file_hash.finalize());

                // The identity recorded for the fast path is the one the file
                // had when it was opened AND when the read finished: if those
                // disagree the terms just extracted may belong to neither
                // revision, so the entry is marked unusable instead.
                files.insert(rel.clone(), symbol_file_stat(&full, opened_at));

                let text = source.and_then(|bytes| String::from_utf8(bytes).ok());
                let names = text
                    .as_deref()
                    .map(|source| hilo_graph::signal::extract_symbol_names_for_index(rel, source))
                    .unwrap_or_default();
                // GAP-116: the documentation vocabulary of the same source,
                // read once here so `graph search` never re-reads the corpus
                // per query.
                let docs = text
                    .as_deref()
                    .map(|source| hilo_graph::semantic::extract_doc_tokens(rel, source))
                    .unwrap_or_default();
                if extract {
                    symbols.insert(rel.clone(), names);
                    index_doc.insert(rel.clone(), docs);
                }
            }
            Err(error) => {
                hash_field(&mut corpus, b"unreadable");
                hash_field(&mut corpus, format!("{:?}", error.kind()).as_bytes());
                files.insert(rel.clone(), SymbolFileStat::Unreadable);
                if extract {
                    symbols.insert(rel.clone(), Vec::new());
                    index_doc.insert(rel.clone(), Vec::new());
                }
            }
        }
    }

    Ok(SymbolScan {
        fingerprint: format!("{:x}", corpus.finalize()),
        symbols,
        index_doc,
        files,
    })
}

/// Stat identity of one source file for the symbol cache: the `(mtime nanos,
/// size)` warm's parse cache keys on, taken before and after the read so a
/// file that moved mid-scan is recorded `Volatile` (and can never be reused
/// without a rescan).
fn symbol_file_stat(full: &Path, opened_at: Option<std::fs::Metadata>) -> SymbolFileStat {
    let Some(before) = opened_at.as_ref().and_then(metadata_nanos_and_len) else {
        return SymbolFileStat::Volatile;
    };
    let Some(after) = std::fs::metadata(full)
        .ok()
        .as_ref()
        .and_then(metadata_nanos_and_len)
    else {
        return SymbolFileStat::Volatile;
    };
    if before != after {
        return SymbolFileStat::Volatile;
    }
    SymbolFileStat::Fingerprint {
        m: before.0,
        s: before.1,
    }
}

fn metadata_nanos_and_len(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    let nanos = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((nanos, meta.len()))
}

fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// True when the persisted vocabulary still describes the corpus: the same
/// document set in the same order, and every file's recorded stat identity
/// still matching the live file. Costs one `stat` per document and opens
/// nothing — the DF-WARPFS-76 fast path.
fn symbol_cache_is_current(cached: &PersistedSymbolCache, root: &Path, paths: &[String]) -> bool {
    if cached.symbols.keys().ne(paths.iter()) || cached.index_doc.keys().ne(paths.iter()) {
        return false;
    }
    if cached.files.len() != paths.len() {
        return false;
    }
    paths.iter().all(|rel| {
        let live = file_fingerprint(&root.join(rel)).map(|(nanos, size)| (nanos as u64, size));
        match (cached.files.get(rel), live) {
            (Some(SymbolFileStat::Fingerprint { m, s }), Some((lm, ls))) => *m == lm && *s == ls,
            (Some(SymbolFileStat::Unreadable), None) => true,
            _ => false,
        }
    })
}

fn load_or_build_symbol_cache(root: &Path, graph: &GraphDB) -> Result<SymbolCacheLoad> {
    let cache_keys = hilo_graph::parse_cache_keys(root);
    load_or_build_symbol_cache_from_keys(root, graph, &cache_keys)
}

/// [`load_or_build_symbol_cache`] with warm's parse-cache keys already in
/// hand — the CLI's `graph search` reads them once for the zero-edge corpus
/// (DF-WARPFS-76) and passes them here instead of re-reading the cache.
fn load_or_build_symbol_cache_from_keys(
    root: &Path,
    graph: &GraphDB,
    cache_keys: &[String],
) -> Result<SymbolCacheLoad> {
    let root_id = root
        .canonicalize()
        .with_context(|| format!("failed to resolve graph root {}", root.display()))?
        .to_string_lossy()
        .into_owned();
    let paths = symbol_source_paths(graph, cache_keys)?;
    let cache_path = symbol_cache_path(root);

    let cached = std::fs::read(&cache_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<PersistedSymbolCache>(&raw).ok());
    if let Some(cached) = cached {
        if cached.version == SYMBOL_CACHE_VERSION && cached.root == root_id {
            // DF-WARPFS-76 fast path: nothing has been touched since the scan
            // that wrote this cache, so the persisted vocabulary IS what a
            // rescan would derive. No source file is opened.
            if symbol_cache_is_current(&cached, root, &paths) {
                return Ok(SymbolCacheLoad {
                    symbols: cached.symbols,
                    index_doc: cached.index_doc,
                    #[cfg(test)]
                    rebuilt: false,
                });
            }
            let scan = scan_symbol_sources(root, &root_id, &paths, false)?;
            if scan.fingerprint == cached.fingerprint {
                return Ok(SymbolCacheLoad {
                    symbols: cached.symbols,
                    index_doc: cached.index_doc,
                    #[cfg(test)]
                    rebuilt: false,
                });
            }
        }
    }

    let scan = scan_symbol_sources(root, &root_id, &paths, true)?;
    let cache = PersistedSymbolCache {
        version: SYMBOL_CACHE_VERSION,
        root: root_id,
        fingerprint: scan.fingerprint,
        symbols: scan.symbols,
        index_doc: scan.index_doc,
        files: scan.files,
    };
    write_symbol_cache_atomic(&cache_path, &cache)?;
    Ok(SymbolCacheLoad {
        symbols: cache.symbols,
        index_doc: cache.index_doc,
        #[cfg(test)]
        rebuilt: true,
    })
}

/// DF-WARPFS-183: delta refresh of the persisted symbol cache for an
/// incremental warm. The full-write path used to pay a WHOLE-corpus rescan
/// (tree-sitter vocabulary extraction over every source file) whenever a
/// single file was re-parsed — the difference between a ~3s and a ~5.5s
/// warm. Instead:
///
/// 1. one hash-only pass over the source paths refreshes the corpus
///    fingerprint AND the per-file stat identities (no extraction, no
///    tree-sitter);
/// 2. a path whose stat identity moved since the persisted scan gets its
///    vocabulary refreshed — from its parse-cache entry when that entry's
///    recorded stat still matches the live file (warm derived the exact
///    vocabulary for those bytes this run), otherwise by extracting from the
///    file's own bytes alone;
/// 3. removed paths drop out of the vocabulary maps.
///
/// Falls back to the full scan whenever the persisted cache is unusable
/// (wrong version/root, unparsable, or its document set no longer matches
/// the graph's source paths).
fn load_or_build_symbol_cache_delta(
    root: &Path,
    graph: &GraphDB,
    parse_cache: &ParseCache,
) -> Result<SymbolCacheLoad> {
    let root_id = root
        .canonicalize()
        .with_context(|| format!("failed to resolve graph root {}", root.display()))?
        .to_string_lossy()
        .into_owned();
    let cache_keys = hilo_graph::parse_cache_keys(root);
    let paths = symbol_source_paths(graph, &cache_keys)?;
    let cache_path = symbol_cache_path(root);

    let cached = std::fs::read(&cache_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<PersistedSymbolCache>(&raw).ok());
    let usable = matches!(&cached, Some(c)
        if c.version == SYMBOL_CACHE_VERSION
            && c.root == root_id
            && c.symbols.keys().eq(paths.iter())
            && c.index_doc.keys().eq(paths.iter()));
    let (mut cache, hash_scan) = match (cached, usable) {
        (Some(cache), true) => {
            let hash_scan = scan_symbol_sources(root, &root_id, &paths, false)?;
            (cache, hash_scan)
        }
        _ => {
            let scan = scan_symbol_sources(root, &root_id, &paths, true)?;
            let cache = PersistedSymbolCache {
                version: SYMBOL_CACHE_VERSION,
                root: root_id,
                fingerprint: scan.fingerprint,
                symbols: scan.symbols,
                index_doc: scan.index_doc,
                files: scan.files,
            };
            write_symbol_cache_atomic(&cache_path, &cache)?;
            return Ok(SymbolCacheLoad {
                symbols: cache.symbols,
                index_doc: cache.index_doc,
                #[cfg(test)]
                rebuilt: true,
            });
        }
    };

    // Stat identities come from the hash-only scan (recorded around each
    // read, so a file moved mid-scan is marked Volatile, never reused).
    let stale: Vec<String> = paths
        .iter()
        .filter(
            |rel| match (cache.files.get(*rel), hash_scan.files.get(*rel)) {
                (
                    Some(SymbolFileStat::Fingerprint { m, s }),
                    Some(SymbolFileStat::Fingerprint { m: lm, s: ls }),
                ) => m != lm || s != ls,
                (Some(SymbolFileStat::Unreadable), Some(SymbolFileStat::Unreadable)) => false,
                (Some(SymbolFileStat::Volatile), _) | (_, Some(SymbolFileStat::Volatile)) => true,
                _ => true,
            },
        )
        .cloned()
        .collect();
    for rel in &stale {
        let full = root.join(rel);
        // Vocabulary from the parse cache ONLY when the entry's recorded
        // stat still matches the live file — then the entry provably
        // describes the current bytes. A re-parsed file always satisfies
        // this (its entry was just written); a hash-confirmed touch does
        // too; anything else is extracted from the file directly.
        let live = file_fingerprint(&full).map(|(n, s)| (n as u64, s));
        let entry = parse_cache.get(rel);
        let entry_stat = entry.and_then(|e| {
            let m = e.get("m").and_then(|v| v.as_u64())?;
            let s = e.get("s").and_then(|v| v.as_u64())?;
            Some((m, s))
        });
        let (names, docs) = match (entry, entry_stat, live) {
            (Some(e), Some((m, s)), Some((lm, ls)))
                if m == lm && s == ls && e.get("symbols").is_some() && e.get("doc").is_some() =>
            {
                let names =
                    serde_json::from_value::<Vec<String>>(e["symbols"].clone()).unwrap_or_default();
                let docs =
                    serde_json::from_value::<Vec<String>>(e["doc"].clone()).unwrap_or_default();
                (names, docs)
            }
            _ => match std::fs::read_to_string(&full) {
                Ok(source) => (
                    hilo_graph::signal::extract_symbol_names_for_index(rel, &source),
                    hilo_graph::semantic::extract_doc_tokens(rel, &source),
                ),
                Err(_) => (Vec::new(), Vec::new()),
            },
        };
        cache.symbols.insert(rel.clone(), names);
        cache.index_doc.insert(rel.clone(), docs);
    }
    // Removed paths (deleted files) leave the vocabulary maps entirely.
    let live_paths: std::collections::HashSet<&String> = paths.iter().collect();
    let removed: Vec<String> = cache
        .files
        .keys()
        .filter(|k| !live_paths.contains(*k))
        .cloned()
        .collect();
    for rel in removed {
        cache.symbols.remove(&rel);
        cache.index_doc.remove(&rel);
    }
    cache.files = hash_scan.files;
    cache.fingerprint = hash_scan.fingerprint;
    write_symbol_cache_atomic(&cache_path, &cache)?;
    Ok(SymbolCacheLoad {
        symbols: cache.symbols,
        index_doc: cache.index_doc,
        #[cfg(test)]
        rebuilt: false,
    })
}

fn write_symbol_cache_atomic(path: &Path, cache: &PersistedSymbolCache) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("symbol cache path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create symbol cache directory {}",
            parent.display()
        )
    })?;
    let payload = serde_json::to_vec(cache).context("failed to serialize symbol cache")?;

    for _ in 0..16 {
        let id = SYMBOL_CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".{SYMBOL_CACHE_FILE}.tmp.{}.{}",
            std::process::id(),
            id
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create symbol cache temp file {}", temp.display())
                })
            }
        };
        let write_result = (|| -> Result<()> {
            file.write_all(&payload)
                .context("failed to write symbol cache temp file")?;
            file.sync_all()
                .context("failed to sync symbol cache temp file")?;
            drop(file);
            std::fs::rename(&temp, path).with_context(|| {
                format!(
                    "failed to atomically replace symbol cache {}",
                    path.display()
                )
            })?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        return write_result;
    }

    anyhow::bail!("failed to reserve a temporary symbol cache file")
}

/// GAP-065: per-file warm outcome so every discovered source file is
/// accounted for exactly once in the end-of-warm coverage summary.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileOutcome {
    /// Parsed fine and produced at least one edge.
    Contributes,
    /// DF-WARPFS-85: produced edges, but only after the file's syntax tree
    /// failed (Kotlin build templates). Counted as a contributor, named in the
    /// summary so a repaired parse is never silent.
    ContributesRecovered { path: String, detail: String },
    /// Zero edges from an `__init__.py` — a package facade, expected.
    PackageFacade,
    /// Zero edges from any other file — no imports found.
    NoImports,
    /// DF-WARPFS-85: zero edges AND the syntax tree carried errors, so the
    /// file could not declare what it imports. Named with its reason instead
    /// of being folded into "no imports".
    ParseMiss { path: String, reason: String },
    /// `fs::read_to_string` failed (permissions, I/O, non-UTF8).
    UnreadableSource { path: String },
    /// The extension is not a supported source language.
    UnsupportedExtension { path: String },
}

impl FileOutcome {
    /// Classify a parsed file by its edges, its parse diagnostics and its name.
    /// Cache hits run through the same classifier, so an `__init__.py` served
    /// from `.parse_cache.json` still counts as a facade and a cached
    /// parse-miss still lands in the parse-miss bucket.
    fn classify(file: &Path, rel: &str, edges: &[Edge], parsed: Option<&ParseDiag>) -> Self {
        let miss = parsed.and_then(|diag| diag.parse_miss);
        if !edges.is_empty() {
            return match (miss, parsed.and_then(|diag| diag.recovery)) {
                (Some(miss), Some(recovery)) => Self::ContributesRecovered {
                    path: rel.to_string(),
                    detail: format!("{} ({} recovery)", miss.as_str(), recovery.as_str()),
                },
                _ => Self::Contributes,
            };
        }
        if let Some(miss) = miss {
            // A file we could not parse is not a file that imports nothing:
            // name it, so a Kotlin template's dropped imports are visible.
            return Self::ParseMiss {
                path: rel.to_string(),
                reason: miss.as_str().to_string(),
            };
        }
        if file.file_name().and_then(|n| n.to_str()) == Some("__init__.py") {
            return Self::PackageFacade;
        }
        Self::NoImports
    }
}

/// DF-WARPFS-85: the parse diagnostics of one file, as recorded in the parse
/// cache so a warm served entirely from cache reports the same coverage
/// buckets as the warm that parsed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ParseDiag {
    parse_miss: Option<ParseMiss>,
    recovery: Option<ImportRecovery>,
}

impl ParseDiag {
    /// Rebuild the diagnostics from a `.parse_cache.json` entry. An entry
    /// without the `parse` field predates DF-WARPFS-85 and carries no
    /// diagnostics (`None`), which the warm loop treats as "re-parse me".
    fn from_cache_entry(entry: &serde_json::Value) -> Option<Self> {
        let parse = entry.get("parse")?;
        Some(ParseDiag {
            parse_miss: parse
                .get("miss")
                .and_then(|v| v.as_str())
                .and_then(parse_miss_from_tag),
            recovery: parse
                .get("recovery")
                .and_then(|v| v.as_str())
                .and_then(import_recovery_from_tag),
        })
    }

    /// Serialize into the `parse` field of a `.parse_cache.json` entry.
    fn cache_value(self) -> serde_json::Value {
        serde_json::json!({
            "miss": self.parse_miss.map(|miss| miss.as_str()),
            "recovery": self.recovery.map(|recovery| recovery.as_str()),
        })
    }
}

/// Inverse of [`ParseMiss::as_str`] for cache reads.
fn parse_miss_from_tag(tag: &str) -> Option<ParseMiss> {
    match tag {
        "syntax errors" => Some(ParseMiss::SyntaxErrors),
        "no parse tree" => Some(ParseMiss::NoTree),
        _ => None,
    }
}

/// Inverse of [`ImportRecovery::as_str`] for cache reads.
fn import_recovery_from_tag(tag: &str) -> Option<ImportRecovery> {
    match tag {
        "direct" => Some(ImportRecovery::Direct),
        "repaired template" => Some(ImportRecovery::RepairedTemplate),
        "lexical scan" => Some(ImportRecovery::LexicalScan),
        _ => None,
    }
}

/// Maximum number of unreadable/unsupported paths printed in full before the
/// summary truncates to `... and N more`.
const COVERAGE_PATH_LIST_CAP: usize = 20;

/// End-of-warm accounting (GAP-065): classifies every discovered source file
/// into exactly one outcome.  The printed verdict line closes the arithmetic
/// `verdict files = contributes + facades + no_imports + parse_miss +
/// unreadable + unsupported`, so a deliberate zero-edge file is
/// distinguishable from a file we failed to read or parse.
#[derive(Debug, Default)]
struct CoverageReport {
    contributes: usize,
    facades: usize,
    no_imports: usize,
    /// DF-WARPFS-85: zero-edge files whose syntax tree carried errors.
    parse_misses: Vec<String>,
    /// DF-WARPFS-85: contributors whose edges were recovered from a file the
    /// grammar could not parse directly. Counted in `contributes`; listed so
    /// the repair is visible without disturbing the arithmetic.
    recovered: Vec<String>,
    unreadable: Vec<String>,
    unsupported: Vec<String>,
}

impl CoverageReport {
    fn record(&mut self, outcome: FileOutcome) {
        match outcome {
            FileOutcome::Contributes => self.contributes += 1,
            FileOutcome::ContributesRecovered { path, detail } => {
                self.contributes += 1;
                self.recovered.push(format!("{path} — {detail}"));
            }
            FileOutcome::PackageFacade => self.facades += 1,
            FileOutcome::NoImports => self.no_imports += 1,
            FileOutcome::ParseMiss { path, reason } => {
                self.parse_misses.push(format!("{path} — {reason}"))
            }
            FileOutcome::UnreadableSource { path } => self.unreadable.push(path),
            FileOutcome::UnsupportedExtension { path } => self.unsupported.push(path),
        }
    }

    /// Build the summary block: the verdict line (whose arithmetic closes
    /// against the discovered-file count) plus the capped path lists.
    fn render(&self) -> String {
        let unreadable_n = self.unreadable.len();
        let unsupported_n = self.unsupported.len();
        let parse_miss_n = self.parse_misses.len();
        let verdict = self.contributes
            + self.facades
            + self.no_imports
            + parse_miss_n
            + unreadable_n
            + unsupported_n;
        let mut lines = vec![format!(
            "Coverage: {verdict} files = {} contribute edges + {} package facades (__init__.py) + {} no imports + {parse_miss_n} parse-miss + {unreadable_n} unreadable + {unsupported_n} unsupported extension",
            self.contributes, self.facades, self.no_imports
        )];
        for (label, paths) in [
            ("unreadable source", &self.unreadable),
            ("unsupported extension", &self.unsupported),
            ("parse-miss", &self.parse_misses),
            ("parse recovered", &self.recovered),
        ] {
            lines.extend(coverage_path_lines(label, paths));
        }
        lines.join("\n")
    }

    fn print(&self) {
        println!("{}", self.render());
    }
}

/// Render one failure category's path list: up to [`COVERAGE_PATH_LIST_CAP`]
/// full paths, then an ellipsis line.
fn coverage_path_lines(label: &str, paths: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = paths
        .iter()
        .take(COVERAGE_PATH_LIST_CAP)
        .map(|path| format!("  {label}: {path}"))
        .collect();
    if paths.len() > COVERAGE_PATH_LIST_CAP {
        lines.push(format!(
            "  ... and {} more {label}",
            paths.len() - COVERAGE_PATH_LIST_CAP
        ));
    }
    lines
}

/// DF-WARPFS-43: end-of-warm coverage ledger, persisted next to the graph
/// cache so `graph stats` can reconcile its edge-derived file census against
/// the same accounting warm prints. The census underlies `Total files` and
/// counts DISTINCT edge sources; the ledger counts every discovered file —
/// zero-edge files (no imports, facades) never appear in the census, and an
/// append-only `edges.jsonl` keeps superseded sources in it. Persisting the
/// ledger lets stats surface that difference with both definitions instead
/// of reporting two headline numbers that silently disagree.
const COVERAGE_LEDGER: &str = "coverage.json";

/// Serialize the end-of-warm accounting to `.vfs/graph/coverage.json`
/// (DF-WARPFS-43). Best-effort: a write failure is a warning, never a warm
/// failure — stats degrades to the pre-ledger output (no census line).
///
/// Written on every warm that processes files, including the full-cache-hit
/// fast path, so the ledger is refreshed in lockstep with the printed
/// `Coverage:` verdict on every run.
fn write_coverage_ledger(
    cwd: &Path,
    report: &CoverageReport,
    discovered: usize,
    sources: usize,
    changed: bool,
) {
    let path = cwd.join(".vfs").join("graph").join(COVERAGE_LEDGER);
    // `--changed` only observes the files newer than `.last_warm`; its
    // CoverageReport is therefore incremental, while this ledger is a
    // corpus-wide accounting consumed by `graph stats`. Keep the last full
    // ledger rather than replacing it with a one-file snapshot. A missing or
    // malformed prior ledger falls back to the historical write behavior.
    if changed {
        if let Ok(existing) = std::fs::read_to_string(&path) {
            if serde_json::from_str::<serde_json::Value>(&existing).is_ok() {
                return;
            }
        }
    }
    let doc = serde_json::json!({
        "schema": 1,
        "discovered_files": discovered,
        "contributes": report.contributes,
        "package_facades": report.facades,
        "no_imports": report.no_imports,
        // DF-WARPFS-85: zero-edge files whose syntax tree carried errors, and
        // contributors whose edges needed a recovery pass. The former is part
        // of the zero-edge total; the latter is already inside `contributes`.
        "parse_miss": report.parse_misses.len(),
        "parse_recovered": report.recovered.len(),
        "unreadable": report.unreadable.len(),
        "unsupported_extension": report.unsupported.len(),
        "unique_edge_sources": sources,
    });
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("warning: failed to create {}: {e}", parent.display());
            return;
        }
    }
    match serde_json::to_string_pretty(&doc) {
        Ok(body) => {
            if let Err(e) = std::fs::write(&path, body + "\n") {
                eprintln!("warning: failed to write {}: {e}", path.display());
            }
        }
        Err(e) => eprintln!("warning: failed to serialize coverage ledger: {e}"),
    }
}

pub fn run_warm(
    workspace: bool,
    language: Option<String>,
    changed: bool,
    allow_home: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    run_warm_in(
        &cwd,
        workspace,
        language,
        changed,
        allow_home,
        None,
        &|_| load_manifest(),
    )
}

/// Injectable core of [`run_warm`] (PERF-005): the walk root and HOME are
/// parameters and manifest loading goes through `load_manifest_fn`, so
/// command-level refusal/override and manifest-driven re-include behavior
/// are testable in a temp dir without touching the real HOME or the process
/// working directory. `load_manifest_fn` receives the walk root (production
/// passes a closure that ignores it and reads from the process cwd).
pub fn run_warm_in(
    root: &Path,
    workspace: bool,
    language: Option<String>,
    changed: bool,
    allow_home: bool,
    home: Option<PathBuf>,
    load_manifest_fn: &dyn Fn(&Path) -> Result<hilo_core::manifest::Manifest>,
) -> Result<()> {
    let cwd = root;

    // PERF-005: never treat HOME as a project root without an explicit
    // opt-in — warm would otherwise parse (and later JIT-parse) the entire
    // home directory including dependency and cache trees.
    guard::ensure_not_home_with(cwd, allow_home, home)?;

    // GAP-086: warm requires a Hilo project root. Discovery used to run in
    // any directory and leave a partial `.vfs/graph/` behind (parse cache,
    // edges.jsonl, DuckDB cache) with no manifest and none of the standard
    // `.vfs/` layout — a tree that looks initialized but is not. Refuse
    // instead, naming the fix; `hilo init` creates the full layout.
    guard::ensure_project_root(cwd)?;

    // PERF-005: explicit per-path re-include overrides from the manifest
    // (`graph.include_paths`). No manifest (or no field) = empty list, i.e.
    // pure default behavior.
    let include_paths: Vec<String> = match load_manifest_fn(cwd) {
        Ok(m) => m.graph.include_paths,
        Err(_) => Vec::new(),
    };

    // DF-WARPFS-83: detect git-aware staleness BEFORE the parse cache can
    // short-circuit a rebuild. When HEAD moved since the last completed warm
    // (the classic pull case), the parse cache is valid-by-mtime and wrong
    // in content: pull preserves file mtimes, so an incremental `--changed`
    // warm after a pull would skip exactly the files the pull rewrote. A
    // full warm heals and re-stamps the ledger. Not-a-git-repo, git
    // absence, unborn HEAD, and a missing/corrupt ledger all resolve to
    // "not stale" — the check never wedges a warm, and files touched after
    // the pull keep the normal `--changed` behavior via their fresh mtimes.
    //
    // DF-WARPFS-183: the incremental plan. `--changed` keeps its legacy
    // mtime-cutoff semantics untouched. Every other warm is incremental:
    //
    // * built-at HEAD == current HEAD (the ledger matches): the dirty set
    //   is ONE `git status --porcelain` call. Tracked modifications are
    //   re-parsed outright; adds/untracked and every (mtime, size) stat
    //   miss are confirmed with blake3 before a re-parse, so a touch-only
    //   change never re-parses.
    // * built-at HEAD != current HEAD (commit / pull / rebase moved it):
    //   the dirty set is the UNION of the worktree status and the
    //   `git diff --name-status` between the built-at sha and HEAD. This
    //   is the same correctness guarantee a full rebuild would give
    //   (every file whose content can differ from what warm last saw is
    //   enumerated) without punishing an ordinary post-commit warm with a
    //   full re-parse of the corpus.
    // * no readable built-at sha (non-git dir, never stamped, corrupt
    //   ledger, sha garbage-collected): no force set at all — every
    //   (mtime, size) stat miss is blake3-confirmed, which is exactly the
    //   owner's hash-first fallback and still re-parses every real edit.
    let git_dirty: Option<hilo_graph::dirty::GitDirtySet> = if changed {
        None
    } else {
        let graph_dir = cwd.join(".vfs").join("graph");
        let built_at = hilo_graph::freshness::FreshnessState::load(&graph_dir).last_warm_head;
        match built_at.as_deref() {
            None => None,
            Some(built_sha) => match hilo_graph::freshness::git_head(cwd) {
                None => None,
                Some(head) if head == built_sha => hilo_graph::dirty::git_dirty_set(cwd),
                Some(head) => {
                    eprintln!(
                        "warning: git HEAD moved since the last warm ({built_sha} -> {head}); reconciling the committed diff instead of a full rebuild"
                    );
                    match hilo_graph::dirty::git_commit_dirty_set(cwd, built_sha, &head) {
                        Some(committed) => {
                            let mut union =
                                hilo_graph::dirty::git_dirty_set(cwd).unwrap_or_default();
                            union.merge(committed);
                            Some(union)
                        }
                        // The built-at sha is unreadable (gc/shallow clone):
                        // no force set — the blake3 confirm pass still
                        // catches every real content change.
                        None => None,
                    }
                }
            },
        }
    };
    if let Some(dirty) = git_dirty.as_ref() {
        if !dirty.is_empty() {
            eprintln!(
                "  incremental: {} modified, {} added, {} deleted (git dirty set)",
                dirty.modified.len(),
                dirty.added.len(),
                dirty.deleted.len()
            );
        }
    }

    // Workspace warms are scoped to manifest-declared mounted members.
    let mut source_files = Vec::new();
    let mut exclusions = ExclusionReport::default();
    let workspace_manifest = if workspace {
        load_workspace_manifest_at(cwd).ok()
    } else {
        None
    };
    if let Some(ws) = workspace_manifest.as_ref() {
        let mut roots = HashSet::new();
        for mount in &ws.mounts {
            let path = Path::new(&mount.at);
            let path = if path.is_absolute() {
                path.strip_prefix("/").unwrap_or(path)
            } else {
                path
            };
            let member_root = cwd.join(path);
            if !member_root.is_dir() || !roots.insert(member_root.clone()) {
                continue;
            }
            let member_includes = load_manifest_at(&member_root)
                .map(|manifest| manifest.graph.include_paths)
                .unwrap_or_default();
            collect_source_files(
                &member_root,
                path,
                None,
                &member_includes,
                &mut source_files,
                &mut exclusions,
            )
            .with_context(|| {
                format!("failed to walk workspace member {}", member_root.display())
            })?;
        }
    } else {
        collect_source_files(
            cwd,
            Path::new(""),
            None,
            &include_paths,
            &mut source_files,
            &mut exclusions,
        )
        .context("failed to walk directory tree for source files")?;
    }

    // When --changed is set, filter to files modified since the last warm.
    // The timestamp is stored in `.vfs/graph/.last_warm`.
    if changed {
        let warm_marker = cwd.join(".vfs").join("graph").join(".last_warm");
        if let Some(cutoff) = read_last_warm_mtime(&warm_marker) {
            let before = source_files.len();
            source_files.retain(|f| {
                std::fs::metadata(f)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|mtime| mtime > cutoff)
                    .unwrap_or(true) // keep files we can't stat
            });
            eprintln!(
                "  --changed: {}/{} files modified since last warm",
                source_files.len(),
                before
            );
        } else {
            // No marker — parse everything (first warm).
            eprintln!("  --changed: no previous warm marker, parsing all files");
        }
    }

    // DF-WARPFS-183: per-language sharding of the re-parse work this warm
    // owes, reported on the same summary surface warm already uses. The
    // shards share the ONE parse cache and the ONE freshness ledger — no
    // new store — so every language's plan is visible without extra state.
    if let Some(dirty) = git_dirty.as_ref() {
        if !dirty.modified.is_empty() {
            let mut by_lang: std::collections::BTreeMap<String, usize> = Default::default();
            for rel in &dirty.modified {
                let lang = match Language::from_path(Path::new(rel)) {
                    Some(l) => format!("{l:?}"),
                    None => "other".to_string(),
                };
                *by_lang.entry(lang).or_default() += 1;
            }
            let shards = by_lang
                .iter()
                .map(|(lang, n)| format!("{lang}={n}"))
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!(
                "  incremental: {} re-parse shard(s): {shards}",
                dirty.modified.len()
            );
        }
    }

    // Optional language filter (e.g. --language rust).
    if let Some(ref lang_str) = language {
        let ext = match lang_str.as_str() {
            "go" => "go",
            "python" | "py" => "py",
            "typescript" | "ts" => "ts",
            "rust" | "rs" => "rs",
            "javascript" | "js" => "js",
            "java" => "java",
            "c" => "c",
            "cpp" | "c++" | "cxx" => "cpp",
            "ruby" | "rb" => "rb",
            "csharp" | "cs" | "c#" => "cs",
            "kotlin" | "kt" => "kt",
            "php" => "php",
            "swift" => "swift",
            "elixir" | "ex" | "exs" => "ex",
            "haskell" | "hs" => "hs",
            "erlang" | "erl" => "erl",
            "scala" => "scala",
            "zig" => "zig",
            "lua" => "lua",
            "dart" => "dart",
            "clojure" | "clj" => "clj",
            "ocaml" | "ml" => "ml",
            "r" => "r",
            "julia" | "jl" => "jl",
            "elm" => "elm",
            "nim" => "nim",
            // GAP-120: Terraform/HCL is fully wired in hilo-graph (GAP-119) but
            // this convenience filter had no mapping. Canonical ext is "tf"
            // (hilo-graph/src/parser.rs:84 maps "tf" | "hcl").
            "terraform" | "tf" | "hcl" => "tf",
            other => anyhow::bail!("unknown language: {other}"),
        };
        source_files.retain(|f| f.extension().and_then(|e| e.to_str()) == Some(ext));
    }

    if source_files.is_empty() {
        // DF-WARPFS-183: an empty walk with pending git DELETIONS means the
        // graph's source files were removed (deletions are never discovered
        // by the walk). Fall through so the prune pass below can retire
        // their rows instead of leaving stale edges behind an
        // empty-looking warm. A genuinely sourceless tree keeps the early
        // return.
        let deletions_pending = git_dirty
            .as_ref()
            .map(|d| !d.deleted.is_empty())
            .unwrap_or(false);
        if !deletions_pending {
            println!(
                "No supported source files found. Supported extensions: {}",
                Language::all_extensions().join(", ")
            );
            exclusions.print();
            // GAP-065: vacuously closes the arithmetic (0 files discovered).
            CoverageReport::default().print();
            // DF-WARPFS-181: every warm exit answers with the same summary shape.
            crate::commands::telemetry::note_answer("summary");
            return Ok(());
        }
        eprintln!("  incremental: no source files remain — reconciling the inventory");
    }

    // Count languages for summary output.
    let mut langs_seen: HashSet<Language> = HashSet::new();
    for file in &source_files {
        if let Some(lang) = Language::from_path(file) {
            langs_seen.insert(lang);
        }
    }

    let total_files = source_files.len();
    let progress = AtomicUsize::new(0);

    // PERF-002: load per-file parse cache (mtime+size keyed).
    let cache = load_parse_cache(cwd);
    // DF-WARPFS-183: file list changed → the owners a re-derivation could
    // change (see `re_resolution_owners`). Computed once, before the parse
    // loop; its members are re-parsed even when their stat fingerprint
    // still matches the cache.
    let re_resolve: HashSet<String> = match git_dirty.as_ref() {
        Some(dirty) => re_resolution_owners(cwd, &cache, dirty),
        None => HashSet::new(),
    };
    if !re_resolve.is_empty() {
        eprintln!(
            "  incremental: re-resolving {} file(s) whose edges a file-list change can upgrade",
            re_resolve.len()
        );
    }
    let cached_files = AtomicUsize::new(0);
    let new_entries: std::sync::Mutex<ParseCache> = std::sync::Mutex::new(ParseCache::new());

    // Parallel parse: create a fresh parser per file since tree_sitter::Parser
    // is not Send.  Each closure runs on a rayon thread, reads the file, and
    // returns the parsed edges (or an empty vec on skip/error).
    // GAP-065: per-file outcomes, order-aligned with `source_files`
    // (`par_iter().map().collect()` preserves input order).
    let parse_results: Vec<Result<(Vec<Edge>, FileOutcome)>> = source_files
        .par_iter()
        .map(|file| {
            let lang = match Language::from_path(file) {
                Some(l) => l,
                None => {
                    let rel = file
                        .strip_prefix(cwd)
                        .unwrap_or(file)
                        .to_string_lossy()
                        .into_owned();
                    return Ok((Vec::new(), FileOutcome::UnsupportedExtension { path: rel }));
                }
            };

            let rel = file
                .strip_prefix(cwd)
                .unwrap_or(file)
                .to_string_lossy()
                .into_owned();

            let count = progress.fetch_add(1, Ordering::Relaxed) + 1;
            if count.is_multiple_of(100) || count == total_files {
                eprintln!("  parsing {count}/{total_files} files...");
            }

            // PERF-002: cache hit (same mtime+size) -> reuse edges, skip parse.
            // DF-WARPFS-183: the hit test is now three-tier. A file the git
            // dirty set (or the re-resolution set) marks is re-parsed even
            // when its (mtime, size) still matches the cache (a pull
            // preserves both). A file whose stat matches is a hit. A stat
            // MISS is confirmed with blake3 before re-parsing, so a
            // touch-only change — and an untracked file warm already saw —
            // stays skipped while a real content edit re-parses. The legacy
            // `--changed` mode keeps its pure stat semantics.
            if let Some((nanos, size)) = file_fingerprint(file) {
                if let Some(entry) = cache.get(&rel) {
                    let stat_match = entry.get("m").and_then(|v| v.as_u64()) == Some(nanos as u64)
                        && entry.get("s").and_then(|v| v.as_u64()) == Some(size);
                    let forced = git_dirty
                        .as_ref()
                        .map(|d| d.modified.contains(&rel) || re_resolve.contains(&rel))
                        .unwrap_or(false);
                    let entry_match = if forced {
                        false
                    } else if stat_match {
                        true
                    } else if !changed {
                        // (mtime, size) moved: hash-first directive —
                        // blake3 confirms the bytes before a re-parse.
                        cache_hash_confirms(entry, file)
                    } else {
                        false
                    };
                    if entry_match {
                        if let Some(arr) = entry.get("edges").and_then(|v| v.as_array()) {
                            let edges: Vec<Edge> = arr
                                .iter()
                                .filter_map(|e| serde_json::from_value(e.clone()).ok())
                                .collect();
                            // DF-WARPFS-85: an entry written before the parse
                            // cache carried parse diagnostics cannot tell a
                            // parse miss from a clean zero-edge file. Zero-edge
                            // files are therefore re-parsed ONCE (below); a
                            // diagnosed entry — clean or not — stays a pure
                            // stat hit, as does any contributor.
                            let diag = ParseDiag::from_cache_entry(entry);
                            if diag.is_some() || !edges.is_empty() {
                                // DF-WARPFS-76: an entry written before the parse
                                // cache carried search vocabulary (symbols + doc
                                // tokens) is enriched on THIS warm — the only
                                // writer that may touch the cache — so every later
                                // query reads nothing at all. Entries that already
                                // carry both channels stay a pure stat hit.
                                if entry.get("symbols").is_none() || entry.get("doc").is_none() {
                                    // Oversized blobs are indexable-but-empty by
                                    // contract (both extractors refuse them), so
                                    // they are recorded as empty rather than
                                    // retried on every warm. A file that cannot be
                                    // read right now is left UNrecorded: the entry
                                    // stays a miss, so the next query re-derives
                                    // and the next warm tries again.
                                    let size = file_fingerprint(file).map(|(_, s)| s).unwrap_or(0);
                                    // DF-WARPFS-183: keep the source around so
                                    // the entry can carry the blake3 of the
                                    // exact bytes its edges were derived from.
                                    let source = if size > MAX_SYMBOL_SOURCE_BYTES {
                                        None
                                    } else {
                                        std::fs::read_to_string(file).ok()
                                    };
                                    let terms = match source.as_deref() {
                                        Some(source) => Some(parse_cache_terms(&rel, source)),
                                        None if size > MAX_SYMBOL_SOURCE_BYTES => {
                                            Some((Vec::new(), Vec::new()))
                                        }
                                        None => None,
                                    };
                                    if let Some((symbols, doc)) = terms {
                                        let mut enriched = serde_json::json!({
                                            "m": file_fingerprint(file).map(|(n, _)| n as u64).unwrap_or(0),
                                            "s": file_fingerprint(file).map(|(_, s)| s).unwrap_or(0),
                                            // DF-WARPFS-183: blake3 of the bytes
                                            // behind this entry, so a later
                                            // stat miss can be confirmed
                                            // instead of re-parsed.
                                            "h": source.as_ref().map(|s| {
                                                hilo_graph::content_hash::bytes_blake3_hex(
                                                    s.as_bytes(),
                                                )
                                            }),
                                            "edges": edges,
                                            "symbols": symbols,
                                            "doc": doc,
                                        });
                                        // Never invent a `parse` verdict for an
                                        // entry that was written before the
                                        // diagnostics existed.
                                        if let Some(diag) = diag {
                                            enriched["parse"] = diag.cache_value();
                                        }
                                        new_entries.lock().unwrap().insert(rel.clone(), enriched);
                                    }
                                }
                                cached_files.fetch_add(1, Ordering::Relaxed);
                                // GAP-065: classify cache hits with the same
                                // rules as fresh parses (a cached __init__.py
                                // is still a facade, a cached parse-miss is
                                // still a parse-miss).
                                let outcome =
                                    FileOutcome::classify(file, &rel, &edges, diag.as_ref());
                                return Ok((edges, outcome));
                            }
                        }
                    }
                }
            }

            let source = match std::fs::read_to_string(file) {
                Ok(s) => s,
                Err(err) => {
                    // GAP-065: an unreadable file (permissions, I/O,
                    // non-UTF8) is no longer silently scored as a zero-edge
                    // file — it is named in the coverage summary.
                    eprintln!("  unreadable source file, classifying as failed: {rel} ({err})");
                    let outcome = FileOutcome::UnreadableSource { path: rel };
                    return Ok((Vec::new(), outcome));
                }
            };

            let mut parser = Parser::for_language(lang)
                .with_context(|| format!("failed to initialize {:?} parser", lang))?;

            // Parse with the ABSOLUTE path: rust/python import resolution
            // walks up from the given path (Cargo.toml / package __init__)
            // and must anchor at the warm root, not the process cwd — warm
            // with cwd != root used to resolve against the wrong tree and
            // silently yield 0 edges (found by the INV-001 regression test).
            let abs = file.canonicalize().unwrap_or_else(|_| file.clone());
            // DF-WARPFS-85: the detailed parse also tells us when the file
            // could not be parsed, so a file whose imports we could not read
            // is reported as a parse-miss instead of a clean zero-edge file.
            let parsed = parser
                .parse_imports_detailed(&abs.to_string_lossy(), &source)
                .with_context(|| format!("failed to parse {rel}"))?;
            let diag = ParseDiag {
                parse_miss: parsed.parse_miss,
                recovery: parsed.recovery,
            };
            let mut edges = parsed.edges;
            // Edge endpoints are graph-stable REL paths; the absolute parse
            // path leaks into from/to, so strip the root back off.
            for e in edges.iter_mut() {
                if let Ok(stripped) = Path::new(&e.from).strip_prefix(cwd) {
                    e.from = stripped.to_string_lossy().into_owned();
                }
                if let Ok(stripped) = Path::new(&e.to).strip_prefix(cwd) {
                    e.to = stripped.to_string_lossy().into_owned();
                }
            }

            // record fingerprint + serialized edges for next run
            // DF-WARPFS-76: also persist the file's search-index vocabulary
            // (definition names + doc tokens) so a query never re-reads or
            // re-parses it. Warm already holds the source in memory here.
            let (symbols, doc) = parse_cache_terms(&rel, &source);
            let entry = serde_json::json!({
                "m": file_fingerprint(file).map(|(n, _)| n as u64).unwrap_or(0),
                "s": file_fingerprint(file).map(|(_, s)| s).unwrap_or(0),
                // DF-WARPFS-183: blake3 of the exact bytes these edges were
                // derived from — the confirm key for the incremental warm.
                "h": hilo_graph::content_hash::bytes_blake3_hex(source.as_bytes()),
                "edges": edges,
                "symbols": symbols,
                "doc": doc,
                "parse": diag.cache_value(),
            });
            new_entries.lock().unwrap().insert(rel.clone(), entry);
            let outcome = FileOutcome::classify(file, &rel, &edges, Some(&diag));
            Ok((edges, outcome))
        })
        .collect();

    // PERF-002: persist updated cache entries (fresh parses only).
    // DF-WARPFS-183: a DELETED file's entry must also leave the cache in the
    // same pass — even when nothing was re-parsed this warm — so the cache
    // never outlives the tree it describes.
    {
        let mut new_entries = new_entries.lock().unwrap();
        let live: std::collections::HashSet<String> = source_files
            .iter()
            .map(|f| {
                f.strip_prefix(cwd)
                    .unwrap_or(f)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let cache_shrank = cache.keys().any(|k| !live.contains(k));
        if !new_entries.is_empty() || cache_shrank {
            let mut merged = cache.clone();
            for (k, v) in new_entries.drain() {
                merged.insert(k, v);
            }
            // drop entries for files no longer present
            merged.retain(|k, _| live.contains(k));
            save_parse_cache(cwd, &merged)?;
        }
    }
    let cached_n = cached_files.load(Ordering::Relaxed);
    if cached_n > 0 {
        eprintln!("  parse cache: {cached_n}/{total_files} files skipped (unchanged)");
    }

    // Flatten results, propagating the first error.
    let mut all_edges: Vec<Edge> = Vec::new();
    let mut unique_sources: HashSet<String> = HashSet::new();
    // GAP-065: end-of-warm accounting — every discovered file lands in
    // exactly one outcome bucket.
    let mut coverage = CoverageReport::default();
    for result in parse_results {
        let (edges, outcome) = result?;
        coverage.record(outcome);
        for e in &edges {
            unique_sources.insert(e.from.clone());
        }
        all_edges.extend(edges);
    }

    let t_assoc = std::time::Instant::now();
    // Infer `tested_by` and `tests` edges from filename conventions.
    let test_edges = discover_test_associations(&source_files, cwd);
    all_edges.extend(test_edges);
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] test associations: {:?}", t_assoc.elapsed());
    }

    let t_service = std::time::Instant::now();
    // GAP-081: infer `service_call` edges from Go gRPC client/server call
    // sites — the service dependency dimension an import-only graph cannot
    // see. Same merge point as the associations above, so the edges flow
    // through the shared dedupe/append and the DuckDB reconcile.
    let service_edges = discover_service_calls(&source_files, cwd);
    all_edges.extend(service_edges.iter().cloned());
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] service calls: {:?}", t_service.elapsed());
    }

    let t_contract = std::time::Instant::now();
    // GAP-081 phase 2a: `service_contract` edges from the same callers to the
    // `.proto` that declares the service — the contract dimension that keeps
    // callers of an OUT-OF-REPO provider (C#, Node.js, Java, Python services)
    // visible, where phase 1's Go-provider resolution has nothing to point at.
    let contract_edges = discover_service_contracts(&source_files, cwd, &include_paths);
    all_edges.extend(contract_edges.iter().cloned());
    let t_conf = std::time::Instant::now();
    // GAP-112: `implements` (type -> interface) + `consumes` (file ->
    // interface) edges from the conformance extractors. Heuristic
    // provenance — the wiring detector and `graph stats` conformance line
    // consume these.
    let conformance_edges = discover_conformance_edges(&source_files, cwd);
    all_edges.extend(conformance_edges.iter().cloned());
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] conformance edges: {:?}", t_conf.elapsed());
    }
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] service contracts: {:?}", t_contract.elapsed());
    }

    // Process graph extensions from manifest — manually declared edge patterns
    // like docs/**/*.md → src/**/*.go with relation "documented_by".
    if let Ok(manifest) = load_manifest() {
        let extension_edges =
            generate_extension_edges(&manifest.graph.extensions, &source_files, cwd);
        if !extension_edges.is_empty() {
            println!(
                "Generated {} edge(s) from {} manifest extension(s)",
                extension_edges.len(),
                manifest.graph.extensions.len()
            );
        }
        all_edges.extend(extension_edges);
    }

    // Detect cross-repo external edges when --workspace is set.
    if workspace {
        if let Some(ws) = workspace_manifest.as_ref() {
            let pairs: Vec<(String, String)> = ws
                .mounts
                .iter()
                .map(|m| (m.source.clone(), m.at.clone()))
                .collect();
            let repo_mounts = edges::build_repo_mounts(&pairs);

            let mut external_count = 0;
            for edge in all_edges.iter_mut() {
                if edge.to.starts_with("local:") {
                    if let Some(target) = resolve_workspace_local_target(cwd, &edge.from, &edge.to)
                    {
                        edge.to = target;
                    }
                }
                if let Some((repo, path)) = edges::find_external_repo(&edge.to, &repo_mounts) {
                    edge.to = edges::format_external_edge(&repo, &path);
                    external_count += 1;
                }
            }

            if external_count > 0 {
                println!("Flagged {external_count} cross-repo edge(s) as external:repo:path");
            }
        }
    }

    let t_jsonl = std::time::Instant::now();
    // Persist edges to the JSONL inventory file.
    let edges_jsonl = cwd.join(".vfs").join("graph").join("edges.jsonl");

    // DF-WARPFS-170, half 1: never PERSIST a dangling edge. Import resolvers
    // are structural — a Rust `mod lib;` whose `src/lib.rs` was deleted still
    // resolves `use crate::lib::…` to `src/lib.rs`, and the parse cache
    // re-emits that edge on every warm. Without this filter the prune below
    // would delete the row and this pass would append it back, flipping
    // edges.jsonl on every run.
    let (all_edges, dangling_dropped) = hilo_graph::prune::drop_dangling_edges(cwd, all_edges);
    if dangling_dropped > 0 {
        println!("Dropped {dangling_dropped} edge(s) whose file endpoint no longer exists");
    }

    // DF-WARPFS-62: duplicate rows are reconciled by the WRITER, not by a
    // separate manual pass. `append_edges_deduped` heals on every append, but
    // a warm that finds a full parse cache returns before that call — so the
    // classic polluted inventory (written by a pre-REV-WARPFS-8 binary, a
    // stale `hilo` on PATH, or the union of two branch inventories at a
    // merge) would keep its duplicates through every "graph unchanged" run.
    // Compact here, BEFORE the fast-path decision, and force the slow path
    // when rows were removed so the DuckDB reconcile checkpoint is
    // re-recorded against the compacted file instead of a vanished size.
    let (gc_before, gc_after, gc_removed) = hilo_metadata::inventory::gc_edges(&edges_jsonl)
        .context("failed to compact duplicate rows in edges.jsonl")?;
    let healed = gc_removed > 0;
    if healed {
        println!(
            "Compacted {gc_removed} duplicate edge row(s) in edges.jsonl ({gc_before} -> {gc_after} rows)"
        );
    }

    // DF-WARPFS-170, half 2: reconcile the append-only inventory with the tree
    // BEFORE deciding whether the graph changed. `edges.jsonl` never forgets a
    // row on its own, so a DELETED file — or an import deleted from a file that
    // is still there — keeps answering `impact`, `related`, `stats`, and
    // `untested` as a live dependent, forever. Two rules, both idempotent
    // (see [`hilo_graph::prune`]):
    //   * a FILE endpoint that no longer exists under the root is stale;
    //   * a row whose source file this pass re-derived, but whose edge the
    //     re-derivation no longer emits, is stale — only when this pass
    //     covered the corpus COMPLETELY (`--changed` and `--language` derive a
    //     subset, where "absent from the derived set" cannot be told apart
    //     from "not looked at").
    let derived_sources: Option<std::collections::HashSet<String>> =
        if changed || language.is_some() {
            None
        } else {
            Some(
                source_files
                    .iter()
                    .filter_map(|f| f.strip_prefix(cwd).ok())
                    .map(|rel| rel.to_string_lossy().into_owned())
                    .collect(),
            )
        };
    let prune =
        hilo_graph::prune::prune_inventory(cwd, &edges_jsonl, &all_edges, derived_sources.as_ref())
            .context("failed to reconcile edges.jsonl with the tree")?;
    if !prune.is_empty() {
        println!(
            "Pruned {} stale edge(s) from edges.jsonl: {} missing path, {} superseded ({} rows -> {})",
            prune.removed_count(),
            prune.missing_path,
            prune.superseded,
            prune.rows_before,
            prune.rows_after
        );
        // DF-WARPFS-182: every pruned edge is a RETRACTION — warm served it
        // in an earlier answer and the tree just proved it wrong. Record it
        // in the same ledger the value report aggregates. Best-effort with
        // run_telemetrized's own error posture: a telemetry failure never
        // changes warm's exit code or stdout (only HILO_TELEMETRY_DEBUG
        // surfaces it on stderr).
        let removed: Vec<String> = prune
            .removed
            .iter()
            .map(|edge| format!("{} -> {}", edge.from, edge.to))
            .collect();
        if let Err(err) = hilo_graph::telemetry::append_retraction(cwd, "graph.warm", &removed) {
            if std::env::var_os("HILO_TELEMETRY_DEBUG").is_some() {
                eprintln!("warning: telemetry append failed: {err}");
            }
        }
    }

    // DF-WARPFS-181: classify the edges this warm would serve, and record
    // the sources it could not resolve (parse-miss or unreadable) as the
    // invocation's unresolved count. Inserted AFTER the prune so dropped
    // rows are never counted as consulted.
    for edge in &all_edges {
        crate::commands::telemetry::note_edge(edge);
    }
    crate::commands::telemetry::note_unresolved(
        coverage.parse_misses.len() + coverage.unreadable.len(),
    );
    // PERF-002 fast path: full cache hit => edges identical => skip the
    // jsonl rewrite AND the DuckDB insert entirely (row-point INSERTs are
    // DuckDB's anti-pattern; the only zero-cost insert is no insert).
    //
    // GAP-081 trap: "edges identical" only holds once the derived
    // `service_call` AND `service_contract` edges this pass computes are
    // ALREADY present in edges.jsonl. A corpus warmed before either pass
    // existed has a valid parse cache and none of those lines, so taking the
    // fast path there would strand the dimension forever (the cache would
    // never invalidate). Fall through to the append + DuckDB open while ANY
    // computed derived edge is absent; a re-warm of a corpus that already
    // carries them still skips.
    let derived_edges: [&[Edge]; 3] = [&service_edges, &contract_edges, &conformance_edges];
    let full_cache_hit = cached_n == total_files && total_files > 0;
    // DF-WARPFS-61/64: "all cached, graph unchanged" is only safe when the
    // DuckDB cache provably still agrees with the inventory. A lost or
    // emptied graph.db (trigger cold-start window, db deleted by hand)
    // keeps the parse cache and checkpoint fingerprint intact while holding
    // zero rows — taking the fast path there would strand the empty db
    // forever with warm exiting 0 ("healed" by nothing). When verification
    // fails, fall through: the db write below rebuilds the cache from the
    // freshly-parsed edges, and GraphDB::open's reconcile covers the rest.
    let db_verified = hilo_graph::cache_matches_edges(
        &cwd.join(".vfs")
            .join("graph")
            .join("graph.db")
            .to_string_lossy(),
    );
    if full_cache_hit && !db_verified {
        eprintln!("  cache verification failed (graph.db missing or emptied) — rebuilding the DuckDB cache");
    }
    if full_cache_hit
        && db_verified
        && prune.is_empty()
        && !healed
        && count_new_service_edges(&edges_jsonl, &derived_edges) == 0
    {
        if std::env::var("HILO_WARM_TIMING").is_ok() {
            eprintln!("  [timing] full cache hit — skipping jsonl+db write");
        }
        // Keep the graph's exact-symbol owner index available even when warm
        // has nothing new to parse. Impact resolves bare symbols from this
        // persisted index and must not re-scan source files on query.
        let symbol_graph_path = cwd.join(".vfs").join("graph").join("graph.db");
        let symbol_graph =
            GraphDB::open_read_only(symbol_graph_path.to_str().unwrap_or(".vfs/graph/graph.db"))
                .context("failed to open graph for symbol index")?;
        load_or_build_symbol_cache(cwd, &symbol_graph)
            .context("failed to refresh graph symbol index")?;
        let n = all_edges.len();
        let m = unique_sources.len();
        let langs = langs_seen.len();
        println!("Discovered {n} edges across {m} files ({langs} languages) [all cached, graph unchanged]");
        exclusions.print();
        coverage.print();
        // DF-WARPFS-181: same summary shape on the fast-path exit.
        crate::commands::telemetry::note_answer("summary");
        // DF-WARPFS-43: refresh the ledger on the fast path too — stats
        // reconciles against it and must never read a stale accounting.
        // DF-WARPFS-83: stamp the freshness ledger on the fast path too, so
        // "all cached, graph unchanged" still answers for the current HEAD.
        if let Err(e) = hilo_graph::freshness::stamp_after_warm(cwd) {
            eprintln!("warning: failed to write graph freshness state: {e}");
        }
        write_coverage_ledger(cwd, &coverage, total_files, unique_sources.len(), changed);
        let _ = t_jsonl; // timing span unused on this path
        return Ok(());
    }
    inventory::append_edges_deduped(&edges_jsonl, &all_edges)
        .context("failed to write edges.jsonl")?;
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] jsonl dedup write: {:?}", t_jsonl.elapsed());
    }

    // Populate the DuckDB graph database.
    let t_db = std::time::Instant::now();
    let graph_db = cwd.join(".vfs").join("graph").join("graph.db");
    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    // DF-WARPFS-33: warm is the writer — it keeps the read-write open
    // (schema create, cache populate, stamp write).
    let graph = GraphDB::open(graph_db_str).context("failed to open DuckDB graph database")?;
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!(
            "  [timing] GraphDB::open (incl reconcile): {:?}",
            t_db.elapsed()
        );
    }
    let t_ins = std::time::Instant::now();
    // PERF-002 delta insert: only edges from re-parsed files (+ assoc and
    // manifest-extension edges, which are cheap to reinsert with OR IGNORE).
    let reparsed: std::collections::HashSet<String> = {
        let ne = new_entries.lock().unwrap();
        ne.keys().cloned().collect()
    };
    let delta: Vec<Edge> = all_edges
        .iter()
        .filter(|e| reparsed.contains(&e.from) || e.provenance == "heuristic")
        .cloned()
        .collect();
    let db_edges = if cached_n > 0 && delta.len() < all_edges.len() / 4 {
        // small delta beats 7k+ row-point inserts
        graph
            .insert_edges(&delta)
            .context("failed to insert edge delta into DuckDB")?;
        eprintln!(
            "  delta insert: {} new/changed-file edges (skipped {} unchanged)",
            delta.len(),
            all_edges.len() - delta.len()
        );
        delta.len()
    } else {
        graph
            .insert_edges(&all_edges)
            .context("failed to insert edges into DuckDB")?;
        all_edges.len()
    };
    if std::env::var("HILO_WARM_TIMING").is_ok() {
        eprintln!("  [timing] insert_edges: {:?}", t_ins.elapsed());
    }

    // DF-WARPFS-170: the pruned rows must leave the DuckDB cache too. The
    // cache is insert-only (`INSERT OR IGNORE` — a replay never deletes), so
    // pruning `edges.jsonl` alone would leave `impact`, `related`, `stats`,
    // and `untested` answering from the stale rows until the db was destroyed
    // by hand. `prune_cache` deletes the exact pruned identities and then
    // re-records the reconcile checkpoint from the post-write state, so the
    // next open still trusts the cache instead of replaying the corpus.
    // Deliberately AFTER the insert above: the checkpoint's row claim must
    // describe the db as this warm leaves it.
    if !prune.is_empty() {
        let deleted = hilo_graph::prune::prune_cache(&graph, &prune)
            .context("failed to apply the edge prune to the DuckDB cache")?;
        eprintln!("  cache prune: {deleted} stale row(s) removed from graph.db");
    }

    let n = all_edges.len();
    let _ = db_edges;
    let m = unique_sources.len();
    let langs = langs_seen.len();
    println!("Discovered {n} edges across {m} files ({langs} languages)");
    exclusions.print();
    coverage.print();
    // DF-WARPFS-181: same summary shape on the full-write exit.
    crate::commands::telemetry::note_answer("summary");
    // DF-WARPFS-43: persist the accounting stats reconciles against.
    write_coverage_ledger(cwd, &coverage, total_files, unique_sources.len(), changed);

    // DF-WARPFS-83: stamp the freshness ledger — what this completed warm
    // observed — so staleness checks answer against the graph as it is NOW.
    // Update the last-warm marker so --changed knows the cutoff.
    let warm_marker = cwd.join(".vfs").join("graph").join(".last_warm");
    if let Err(e) = write_last_warm_marker(&warm_marker) {
        eprintln!("warning: failed to write warm marker: {e}");
    }
    if let Err(e) = hilo_graph::freshness::stamp_after_warm(cwd) {
        eprintln!("warning: failed to write graph freshness state: {e}");
    }

    // Persist source-defined symbols alongside the graph. This is deliberately
    // a warm/search concern; impact only reads the resulting index.
    // DF-WARPFS-183: the incremental warm refreshes the symbol cache as a
    // delta — one hash-only fingerprint pass plus per-changed-path vocabulary
    // refresh from the parse cache — instead of rescanning the whole corpus.
    let fresh_cache = load_parse_cache(cwd);
    load_or_build_symbol_cache_delta(cwd, &graph, &fresh_cache)
        .context("failed to build graph symbol index")?;

    Ok(())
}

/// Read the modification time of the `.last_warm` marker file.
/// Returns `None` if the file doesn't exist (first warm run).
fn read_last_warm_mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// Write the `.last_warm` marker file (touch — just needs to exist with
/// current mtime).
fn write_last_warm_marker(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, "").with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Query all edges for a file path, optionally filtered by relation type and
/// direction.
///
/// - Default (no `--direction` or `--direction forward`): outgoing edges
///   (WHERE "from" = ?).
/// - `--direction reverse`: incoming edges (WHERE "to" = ?), e.g.
///   `imported_by`, `tested_by`.
///
/// JIT: on first access the file is parsed on-the-fly and cached in DuckDB —
/// no `hilo graph warm` pre-requisite needed.
pub fn run_related(path: &str, relation: Option<&str>, direction: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let (project_root, graph_db) = resolve_graph_query_root(&cwd);

    // Ensure the .vfs/graph directory exists (create on first use).
    if let Some(parent) = graph_db.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    let dir = direction
        .map(hilo_graph::Direction::parse)
        .unwrap_or(hilo_graph::Direction::Forward);

    // DF-WARPFS-133: normalize the subject to repo-relative form before
    // lookup, so an absolute path (the natural form when browsing the FUSE
    // mount or referencing a file absolutely) resolves to the same node as
    // its repo-relative spelling — and an absolute path outside the project
    // root errors instead of silently answering "No outgoing edges".
    let path = normalize_subject(&project_root, path)?;

    // Same-HEAD working-tree source additions are invisible to the graph cache:
    // `related_or_parse` only JIT-parses a subject missing from the graph. Warn
    // before that cache hit so the caller cannot mistake an older source set
    // for the current graph. The freshness check is fail-open outside Git or
    // with a missing/corrupt ledger.
    if let Some(reason) = hilo_graph::freshness::check_query_staleness(&project_root) {
        eprintln!("warning: graph is out of date — {reason}");
    }

    // JIT: parse on cache miss, query on cache hit.
    let edges = graph
        .related_or_parse(&path, relation, dir)
        .context("failed to query related edges")?;

    // DF-WARPFS-181: record the resolution class of every row this answer
    // consulted. A reverse query leans on each row's `from` endpoint (its
    // `to` is the queried subject itself); a forward query leans on `to`.
    let reverse = matches!(dir, hilo_graph::Direction::Reverse);
    for edge in &edges {
        let endpoint = if reverse {
            edge.from.as_str()
        } else {
            edge.to.as_str()
        };
        crate::commands::telemetry::note_edge_class(
            hilo_graph::telemetry::classify_endpoint(&edge.provenance, endpoint),
            1,
        );
    }

    if edges.is_empty() {
        let label = match dir {
            hilo_graph::Direction::Forward => "outgoing",
            hilo_graph::Direction::Reverse => "incoming",
        };
        if let Some(rel) = relation {
            println!("No {rel} ({label}) edges found for '{path}'.");
        } else {
            println!("No {label} edges for '{path}'.");
        }
        crate::commands::telemetry::note_answer("no_edges");
        return Ok(());
    }

    // GAP-083: a reverse query on a FILE also matches dependents of the file's
    // crate `pkg:<name>` node (GAP-034). Those rows are crate-level, not
    // file-level, and without a summary "0 files import this" is
    // indistinguishable from "31 files import this file's crate". File rows
    // keep their existing rendering byte-for-byte; crate rows are re-labelled.
    let reverse_file_query = matches!(dir, hilo_graph::Direction::Reverse)
        && !path.starts_with("pkg:")
        && !path.starts_with("sys:");
    if reverse_file_query {
        let file_level = edges.iter().filter(|e| !e.to.starts_with("pkg:")).count();
        let mut pkgs: Vec<&str> = edges
            .iter()
            .filter(|e| e.to.starts_with("pkg:"))
            .map(|e| e.to.as_str())
            .collect();
        pkgs.sort_unstable();
        pkgs.dedup();
        let via = if pkgs.is_empty() {
            String::new()
        } else {
            format!(" via {}", pkgs.join(", "))
        };
        println!(
            "{file_level} direct (file-level) dependents; {crate_level} crate-level dependents{via}",
            crate_level = edges.len() - file_level
        );
    }

    for edge in &edges {
        // GAP-045: pkg:* targets are external-package pseudo-nodes, not
        // resolvable file paths — label them so agents don't try to pass
        // them to meta/impact (GAP-038 covered stats/search only).
        // GAP-083: in a reverse query on a file, a row pointing at the file's
        // `pkg:<crate>` node is CRATE-level (GAP-034 resolution), not an
        // external package — the `[external package]` label hid that and made
        // the row read as a file-level dependent.
        let label = if reverse_file_query && edge.to.starts_with("pkg:") {
            format!(" [crate-level {}]", edge.to)
        } else if edge.from.starts_with("pkg:") || edge.to.starts_with("pkg:") {
            " [external package]".to_string()
        } else {
            String::new()
        };
        // GAP-121: the granularity is printed beside the confidence on EVERY
        // row, so `conf=1.00` can never be read as symbol-level proof. A
        // `tested_by` row is `granularity=file` unless the endpoint names one
        // definition (`sym:` node) — "a test file exists" is a file claim.
        println!(
            "{}  →  {}  ({})  [{} conf={:.2} granularity={}]{}{}",
            edge.from,
            edge.to,
            edge.rel,
            edge.provenance,
            edge.confidence,
            edge.granularity,
            file_level_caveat(edge),
            label
        );
    }

    // DF-WARPFS-181: the answer's own shape — how many rows it printed.
    crate::commands::telemetry::note_answer(format!("edges:{}", edges.len()));

    Ok(())
}

/// The honesty caveat printed after a file-level coverage edge (GAP-121).
///
/// A `tested_by`/`tests` row at `granularity=file` with `confidence=1.0` says
/// only "a test FILE exists that targets this file". Printing that unchanged
/// next to `conf=1.00` is exactly the false green GAP-121 reported, so the row
/// carries its own scope.
fn file_level_caveat(edge: &Edge) -> &'static str {
    if matches!(edge.rel.as_str(), "tested_by" | "tests") && !edge.is_symbol_granularity() {
        " (file-level: proves a test file targets this file, NOT that any function is exercised)"
    } else {
        ""
    }
}

/// Compute transitive impact: find all files that depend on `path`, directly
/// or transitively, up to `max_depth` hops.
///
/// When `format` is `"json"`, prints the result as pretty-printed JSON.
/// Otherwise prints each dependent file in human-readable text.
///
/// When `external` is `true`, also follows `external:repo:path` cross-repo edges.
///
/// Queries require a completed `hilo graph warm` so an answer never represents
/// only the first file parsed on demand.
pub fn run_impact(path: &str, max_depth: u32, format: Option<&str>, external: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;

    // DF-WARPFS-55: `graph impact` answers for a REPO-RELATIVE subject, so
    // running from a subdirectory must find the project root the graph lives
    // in instead of creating/opening a fresh, empty `.vfs/graph/graph.db`
    // there. Discovery walks up to the nearest graph db — the same upward
    // rule `hilo init`-ed projects imply. A root-run still resolves exactly
    // as before (the walk stops immediately at the CWD's own db). When NO
    // graph exists upward (an unwarmed directory), keep the historical
    // fresh-empty-db path so the GAP-039 loud "not in the graph" error is
    // still what a bogus subject produces.
    let (project_root, graph_db) = resolve_graph_query_root(&cwd);
    require_completed_warm(&project_root)?;

    // Ensure the .vfs/graph directory exists (create on first use): the
    // fresh-empty-db path for an unwarmed, uninitialized directory must keep
    // producing the GAP-039 loud "not in the graph" error for a bogus subject
    // instead of failing at open with a missing-directory IO error.
    if let Some(parent) = graph_db.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    // DF-WARPFS-55: normalize the subject to repo-relative form before any
    // check, so `hilo graph impact terminal_jail/parser.py` run from
    // `<repo>/plugin` queries the same node as the same command from the
    // repo root — never a wrong-package prefix. Absolute paths under the
    // project root are accepted and made relative; symbol nodes pass through.
    // DF-WARPFS-133: an absolute path OUTSIDE the root now errors here
    // instead of silently answering "No dependents found".
    let path = normalize_subject(&project_root, path)?;

    // DF-WARPFS-168: the same guard `graph related` carries — a same-HEAD
    // tracked or untracked source addition is invisible to the cached graph,
    // so `graph impact` would answer from an older source set at exit 0 with
    // no signal. Warn (fail-open outside Git / with a corrupt ledger) before
    // the cache hit so a wiring/blast-radius check cannot be mistaken for the
    // current tree.
    if let Some(reason) = hilo_graph::freshness::check_query_staleness(&project_root) {
        eprintln!("warning: graph is out of date — {reason}");
    }
    // A bare subject that is neither a real file nor an existing graph node is
    // eligible for exact symbol-owner resolution. Existing path/pkg/sys forms
    // stay on their historical path unchanged; ambiguity is returned by the
    // graph layer instead of silently selecting one owner.
    let path = if path.starts_with("pkg:")
        || path.starts_with("sys:")
        || path.starts_with("std:")
        || path.starts_with("external:")
        || graph.file_in_graph(&path)?
        || project_root.join(&path).exists()
    {
        path
    } else {
        graph.resolve_symbol(&path)?.unwrap_or(path)
    };

    let results = if external {
        // GAP-039: same node-existence check for the external path —
        // unknown paths must fail loudly, not look like zero dependents.
        if !graph.file_in_graph(&path)? && !Path::new(&path).exists() {
            anyhow::bail!(
                "'{path}' is not in the graph (no such file and no matching graph node). {}",
                hilo_graph::graph::UNRESOLVABLE_TARGET_HINT
            );
        }
        // For external: parse start file first, then use cross-repo BFS.
        graph.ensure_parsed(&path)?;
        let dependents =
            hilo_graph::impact::compute_impact_with_external(graph.conn(), &path, max_depth, true)
                .context("failed to compute impact with external edges")?;
        // GAP-117: the review set wraps the same dependent rows — the subject
        // plus the bounded forward/reverse neighbourhood (tests, helpers,
        // build targets) — so the external and default answers agree on shape.
        hilo_graph::impact::expand_review_set(graph.conn(), &path, dependents)
            .context("failed to expand impact review set")?
    } else {
        // JIT: parse start file on cache miss, then BFS over cache. GAP-117:
        // `review_or_parse` returns the full review set — the queried file
        // itself first, then its dependents, then the forward/reverse
        // neighbourhood — never a bare "no dependents" for a real subject.
        graph
            .review_or_parse(&path, max_depth)
            .context("failed to compute impact")?
    };

    // DF-WARPFS-181: record the resolution class of every consulted row. The
    // subject row is the query's anchor, not a consulted edge — skipped. A
    // row without its own provenance is unproven, therefore guessed.
    for file in &results {
        if file.scope == hilo_graph::impact::SCOPE_SELF {
            continue;
        }
        crate::commands::telemetry::note_edge_class(
            hilo_graph::telemetry::classify_endpoint(
                file.provenance.as_deref().unwrap_or(""),
                &file.path,
            ),
            1,
        );
    }

    match format {
        Some("json") => {
            let result = ImpactResult {
                subject: path.clone(),
                total: results.len(),
                files: results,
            };
            let json = hilo_graph::serde_json::to_string_pretty(&result)
                .context("failed to serialize impact results as JSON")?;
            println!("{json}");
            // DF-WARPFS-181: the JSON document is its own answer shape.
            crate::commands::telemetry::note_answer("json");
        }
        _ => {
            if results.is_empty() {
                println!("No dependents found for '{path}'.");
                crate::commands::telemetry::note_answer("no_dependents");
            } else {
                for file in &results {
                    let prov = file.provenance.as_deref().unwrap_or("ast_exact");
                    let conf = file.confidence.unwrap_or(1.0);
                    // GAP-083: every row states its scope, so a crate-level
                    // match can never be read as a file-level dependent.
                    let via = file
                        .via
                        .as_deref()
                        .map(|v| format!(", via {v}"))
                        .unwrap_or_default();
                    if file.scope == hilo_graph::impact::SCOPE_SELF {
                        // GAP-117: the subject row — the file the query is
                        // about, an anchor rather than an incoming edge.
                        println!("{}  (subject, scope={})", file.path, file.scope);
                        continue;
                    }
                    println!(
                        "{}  ←  {}  (depth: {}, scope={}{})  [{} conf={:.2}]",
                        file.path, file.relation, file.depth, file.scope, via, prov, conf
                    );
                }
                // GAP-117: a review set that is only the subject row is a
                // real, self-describing answer — say so explicitly instead of
                // printing nothing after the subject.
                if results.len() == 1 {
                    println!(
                        "note: no dependents, dependencies, tests or build targets were found for '{path}'; the file itself is the only review row."
                    );
                } else if let Some(note) = crate_scope_note(&results, &path) {
                    // REV-WARPFS-2: a file-form query reaches its real
                    // importers through the crate's `pkg:` node, and GAP-048
                    // family expansion folds in sibling pkg members — so the
                    // row count can exceed the direct importers of the file.
                    // Say so once, derived from the rows just printed so the
                    // note can never contradict them.
                    println!("{note}");
                }
                // DF-WARPFS-181: the answer's own shape — how many rows it
                // printed (the subject row included, same as the output).
                crate::commands::telemetry::note_answer(format!("dependents:{}", results.len()));
            }
        }
    }

    Ok(())
}

/// REV-WARPFS-2: the one-line `note:` printed after an impact result set that
/// contains crate-scoped rows, or `None` when there is nothing to explain.
///
/// A file's imports resolve to `pkg:<crate>` pseudo-nodes rather than
/// file→file edges, so a file query reaches the file's real importers one
/// extra hop away (`file → pkg:<crate> → importer`), and GAP-048 family
/// expansion additionally matches the crate's sibling pkg members
/// (`pkg:<crate>::<item>`, `pkg:<crate>_<sibling>`). Both make the row count
/// exceed the number of direct importers, which a bare count cannot show.
///
/// The counts come from the result rows themselves (not a second query), so
/// the note always agrees with what was printed — including on the streaming
/// path, where the DuckDB cache may have skipped replay.
fn crate_scope_note(results: &[hilo_graph::ImpactFile], path: &str) -> Option<String> {
    let crate_rows = results
        .iter()
        .filter(|f| f.scope == hilo_graph::impact::SCOPE_CRATE)
        .count();
    if crate_rows == 0 {
        return None;
    }
    let mut via: Vec<&str> = results.iter().filter_map(|f| f.via.as_deref()).collect();
    via.sort_unstable();
    via.dedup();
    let via = if via.is_empty() {
        String::new()
    } else {
        format!(" (via {})", via.join(", "))
    };
    Some(format!(
        "note: {crate_rows} of {} rows are crate-scoped{via}: matched through the crate's pkg: node, not '{path}' itself. Family expansion (GAP-048) also folds in sibling pkg members (pkg:<crate>::<item>, pkg:<crate>_<sibling>), so this total can exceed the direct importers of the file.",
        results.len()
    ))
}

/// Count non-empty lines in `.vfs/graph/edges.jsonl` (the raw edge records
/// before DuckDB dedup) together with the number of DISTINCT edge identities
/// among them. `None` when the file doesn't exist (JIT-only graph).
///
/// DF-WARPFS-62: the two numbers used to be one, and a gap between them was
/// explained away as DuckDB collapsing multi-provenance rows. That
/// explanation is wrong — the unique index covers `provenance` too — so a
/// raw/distinct gap means the INVENTORY carries duplicate rows. Returning
/// both lets `stats` name that instead of hiding it.
fn raw_edges_jsonl_count(cwd: &std::path::Path) -> Option<(usize, usize)> {
    let path = cwd.join(".vfs").join("graph").join("edges.jsonl");
    let content = std::fs::read_to_string(path).ok()?;
    let mut rows = 0usize;
    let mut identities: std::collections::HashSet<hilo_metadata::inventory::EdgeKey> =
        std::collections::HashSet::new();
    let mut malformed = 0usize;
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        match serde_json::from_str::<Edge>(line) {
            Ok(edge) => {
                identities.insert(hilo_metadata::inventory::edge_key(&edge));
            }
            // An unparseable row has no identity to collide on, so it is
            // always its own row (it is preserved, never counted as a dup).
            Err(_) => malformed += 1,
        }
    }
    Some((rows, identities.len() + malformed))
}

/// DF-WARPFS-62: say why `raw` exceeds the distinct count, and what fixes
/// it. `None` when the inventory is clean.
fn duplicate_rows_note(raw: usize, distinct: usize) -> Option<String> {
    if raw <= distinct {
        return None;
    }
    Some(format!(
        "note: {} duplicate row(s) in edges.jsonl ({} unique identities across {} rows) — \
         `hilo graph gc` (or the next `hilo graph warm`) compacts them",
        raw - distinct,
        distinct,
        raw
    ))
}

/// Resolve the project root and graph cache for all graph query commands.
///
/// A manifest is a project boundary, not merely a file that may be parsed. The
/// nearest manifest ancestor therefore wins before cache discovery: an inner
/// project with a cold or corrupt cache must not fall through to a usable cache
/// belonging to an outer project. If there is no inner boundary, a subdirectory
/// keeps the historical behavior of resolving to its containing project.
/// `pub(crate)`: the telemetry wrapper resolves the same project root the
/// query verbs answer for, so its record lands in that project's ledger
/// (DF-WARPFS-181).
pub(crate) fn resolve_graph_query_root(cwd: &Path) -> (PathBuf, PathBuf) {
    let project_root = cwd
        .ancestors()
        .find(|dir| guard::manifest_path(dir).is_some())
        .map(Path::to_path_buf);

    let root = project_root.unwrap_or_else(|| {
        // Preserve the pre-boundary behavior for uninitialized directories:
        // an existing cache or edges inventory still identifies the query root.
        cwd.ancestors()
            .find(|dir| {
                dir.join(".vfs").join("graph").join("graph.db").exists()
                    || dir.join(".vfs").join("graph").join("edges.jsonl").exists()
            })
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.to_path_buf())
    });

    (
        root.clone(),
        root.join(".vfs").join("graph").join("graph.db"),
    )
}

/// DF-WARPFS-55 / DF-WARPFS-133: normalize an impact/related subject to
/// repo-relative form.
///
/// Symbol nodes (`pkg:`/`sys:`/`file:`/`std:`/`external:`) pass through
/// untouched. A path relative to the process CWD is re-expressed relative to
/// the project root when it resolves there; an absolute path under the
/// project root is stripped to its relative form. An absolute path OUTSIDE
/// the project root is an error — the graph answers for repo-relative paths
/// only, and silently returning empty for an absolute path the caller copied
/// from a FUSE mount or an absolute reference is a wrong answer presented as
/// a valid one (DF-WARPFS-133).
///
/// Leading `./`, `..` components and trailing slashes are normalized away
/// before the root comparison: canonicalization handles them when the path
/// exists on disk, a lexical normalization handles them when it does not.
fn normalize_subject(project_root: &Path, path: &str) -> Result<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    normalize_subject_at(project_root, &cwd, path)
}

/// Testable core of [`normalize_subject`], with an explicit `cwd` so unit
/// tests do not depend on the process working directory.
fn normalize_subject_at(project_root: &Path, cwd: &Path, path: &str) -> Result<String> {
    if path.starts_with("pkg:")
        || path.starts_with("sys:")
        || path.starts_with("std:")
        || path.starts_with("external:")
        || path.starts_with("file:")
    {
        return Ok(path.to_string());
    }
    // Trim trailing slashes so a directory-style reference to a file
    // (`src/lib.rs/`) does not fail canonicalization with ENOTDIR. A bare
    // root ("/") is preserved.
    let trimmed = path.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
    let requested = Path::new(trimmed);

    if requested.is_absolute() {
        // An absolute subject is resolved against the project root. When it
        // exists, canonicalize resolves symlinks and `.`/`..`; when it does
        // not (a not-yet-existing file the caller still names absolutely),
        // collapse those components lexically so the root comparison — and
        // any later "not in the graph" error — name the resolved relative
        // path, not the raw absolute spelling.
        let resolved =
            std::fs::canonicalize(requested).unwrap_or_else(|_| normalize_lexically(requested));
        match resolved.strip_prefix(project_root) {
            Ok(rel) => Ok(rel.to_string_lossy().replace('\\', "/")),
            Err(_) => anyhow::bail!(
                "'{trimmed}' is outside the project root '{}'; graph related/impact answer for repo-relative paths inside this root",
                project_root.display()
            ),
        }
    } else {
        // Relative subject: preserve DF-WARPFS-55 semantics — resolve against
        // the CWD when the file exists there, else pass through unchanged so
        // the graph layer can try it against the project root. Rewriting an
        // unresolvable path would double-prefix it (`plugin/plugin/...`) and
        // hide the real subject.
        let absolute = cwd.join(requested);
        let Ok(resolved) = std::fs::canonicalize(&absolute) else {
            return Ok(path.to_string());
        };
        if let Ok(rel) = resolved.strip_prefix(project_root) {
            return Ok(rel.to_string_lossy().replace('\\', "/"));
        }
        Ok(path.to_string())
    }
}

/// Collapse `.` and `..` components (and an empty trailing component) without
/// touching the filesystem. Used for subjects that cannot be canonicalized
/// because they do not exist on disk; a `..` never pops above the path root.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// PERF-001 companion: a missing `graph.db` is no longer a hard error when a
/// sibling `edges.jsonl` exists — `GraphDB::open` reconciles the full jsonl
/// into a fresh DB (cheap since PERF-001: single prepared-statement
/// transaction) and stamps it, so the next command opens instantly.
/// Returns the DB path to open, or None when there is truly no data.
fn require_completed_warm(cwd: &std::path::Path) -> Result<()> {
    let graph_dir = cwd.join(".vfs").join("graph");
    let state_path = graph_dir.join(hilo_graph::freshness::FRESHNESS_STATE_FILE);

    // Preserve the useful empty/uninitialized query behavior: commands such as
    // `graph stats` can explain an empty cache, and path-error commands can
    // report the offending subject, when there is no Hilo project at all.
    // Once `hilo init` has established a project manifest, however, graph
    // answers must come from a completed warm.
    if !state_path.is_file() {
        let has_project_manifest = cwd.join(".vfs").join("manifest.yaml").is_file()
            || cwd.join("hilo.yaml").is_file()
            || cwd.join("hilo.yml").is_file();
        if has_project_manifest {
            anyhow::bail!(
                "No complete graph warm found. Run `hilo graph warm` first (project root: {}).",
                cwd.display()
            );
        }
        return Ok(());
    }

    // A warm in a temporary/non-Git project legitimately has no HEAD to
    // record, so the state file is the completion marker; do not reject it
    // merely because last_warm_head is None. Git-backed projects are still
    // checked for staleness below.
    if let Some(reason) = hilo_graph::freshness::check_staleness(cwd) {
        anyhow::bail!("Graph is stale: {reason}");
    }
    Ok(())
}

fn resolve_graph_db_path(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let graph_db = cwd.join(".vfs").join("graph").join("graph.db");
    if graph_db.exists() {
        return Some(graph_db);
    }
    let jsonl = cwd.join(".vfs").join("graph").join("edges.jsonl");
    if jsonl.exists() {
        return Some(graph_db); // open() will rebuild from edges.jsonl
    }
    None
}

/// Print summary statistics from the dependency graph.
///
/// An empty cache is a valid state (not an error) — the graph starts
/// empty after `hilo init` and is populated lazily as files are queried
/// or eagerly via `hilo graph warm`.
pub fn run_stats(limit: usize) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let (project_root, graph_db) = resolve_graph_query_root(&cwd);
    require_completed_warm(&project_root)?;
    if !graph_db.exists()
        && !project_root
            .join(".vfs")
            .join("graph")
            .join("edges.jsonl")
            .exists()
    {
        println!("Graph cache is empty. Query a file or run `hilo graph warm` to populate.");
        return Ok(());
    }

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;
    let stats = graph
        .stats()
        .context("failed to compute graph statistics")?;

    if stats.total_edges == 0 {
        println!("Graph cache is empty. No edges parsed yet.");
        return Ok(());
    }

    // GAP-038: always surface the raw edges.jsonl line count next to the
    // distinct count, and DF-WARPFS-62: when the two disagree, say it is
    // DUPLICATE ROWS in the inventory (never "DuckDB deduped something" — the
    // unique index covers provenance, so distinct rows and distinct
    // identities agree on any clean file).
    match raw_edges_jsonl_count(&project_root) {
        Some((raw, distinct_rows)) => {
            println!(
                "Total edges: {} distinct / {} raw (edges.jsonl)",
                stats.total_edges, raw
            );
            if let Some(note) = duplicate_rows_note(raw, distinct_rows) {
                println!("  {note}");
            }
        }
        None => println!("Total edges: {}", stats.total_edges),
    }
    // DF-WARPFS-72: two different counts, both labelled. `Total files with
    // edges` is the distinct edge-source census the graph can answer queries
    // over; `Total files discovered` is warm's on-disk discovery census. A
    // file with no imports is discovered but never becomes an edge source, so
    // an unlabelled single "Total files" line read as "the project has N
    // files" and understated the project by exactly its zero-edge files.
    match stats.discovered_files {
        Some(discovered) => println!("Total files discovered: {discovered}"),
        // DF-WARPFS-72: never fabricate the discovery census. Without a warm
        // ledger the cheap query path knows only the edge census, so say the
        // number is unknown and name the command that produces it.
        None => println!(
            "Total files discovered: unknown (no coverage ledger yet — run `hilo graph warm` to build the discovery census)"
        ),
    }
    println!("Total files with edges: {}", stats.total_files);
    // DF-WARPFS-43: reconcile the edge-derived census against warm's own
    // end-of-warm accounting. The census (and Total files with edges above)
    // counts DISTINCT edge sources in the graph; warm's Coverage line counts
    // every discovered file. Zero-edge files never enter the census, so the
    // two numbers disagree by design on most trees — surface both definitions
    // and the delta instead of two headline numbers that look contradictory.
    // DF-WARPFS-170: warm prunes sources whose file is gone, so a census that
    // is still ahead of the ledger now means the graph predates the last warm
    // (or was never warmed), not that the inventory is permanently stale.
    // DF-WARPFS-72: read the ledger from the RESOLVED project root — the same
    // root `stats.discovered_files` derives from the graph db path — so the
    // headline number and this reconcile block can never read two different
    // ledgers when the command runs from a subdirectory.
    if let Ok(ledger_body) = std::fs::read_to_string(
        project_root
            .join(".vfs")
            .join("graph")
            .join(COVERAGE_LEDGER),
    ) {
        if let Ok(ledger) = serde_json::from_str::<serde_json::Value>(&ledger_body) {
            let discovered = ledger.get("discovered_files").and_then(|v| v.as_u64());
            let contributes = ledger.get("contributes").and_then(|v| v.as_u64());
            let no_imports = ledger.get("no_imports").and_then(|v| v.as_u64());
            let facades = ledger.get("package_facades").and_then(|v| v.as_u64());
            // DF-WARPFS-85: a ledger written before the parse-miss bucket has
            // no such key — its zero-edge files were all "no imports". Absent
            // reads as 0, which keeps old ledgers printing the old line.
            let parse_miss = ledger
                .get("parse_miss")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if let (Some(discovered), Some(contributes), Some(no_imports), Some(facades)) =
                (discovered, contributes, no_imports, facades)
            {
                let census = stats.total_files.max(0) as u64;
                let zero_edge = no_imports + facades + parse_miss;
                // Only name the parse-miss bucket once there is one, so a
                // corpus that parses cleanly keeps its established line.
                let parse_miss_clause = if parse_miss > 0 {
                    format!(" + {parse_miss} parse-miss")
                } else {
                    String::new()
                };
                if census > contributes {
                    // Census ahead of warm's accounting: the graph still holds
                    // edge sources the latest warm no longer saw as
                    // contributors — the graph predates the last warm (or was
                    // never warmed). DF-WARPFS-170 prunes sources whose file is
                    // gone, so after a full warm a residual delta is a
                    // cache-age problem, not a permanently stale inventory.
                    println!(
                        "File census: {census} files with edges (distinct edge sources) — warm last counted {discovered} discovered files = {contributes} contribute + {zero_edge} zero-edge ({no_imports} no imports + {facades} package facades{parse_miss_clause}); {census} > {contributes} means the graph predates the last warm — `hilo graph warm` prunes sources whose file is gone (DF-WARPFS-170)"
                    );
                } else if census < contributes {
                    // Ledger ahead of the graph db (e.g. a warm whose db
                    // write failed): the census is missing rows the latest
                    // warm counted as contributors.
                    println!(
                        "File census: {census} files with edges (distinct edge sources) — warm last counted {discovered} discovered files = {contributes} contribute + {zero_edge} zero-edge ({no_imports} no imports + {facades} package facades{parse_miss_clause}); the census is missing contributors (stale or truncated graph cache — run `hilo graph warm`)"
                    );
                } else {
                    println!(
                        "File census: {census} files with edges (distinct edge sources) — warm last counted {discovered} discovered files = {contributes} contribute + {zero_edge} zero-edge ({no_imports} no imports + {facades} package facades{parse_miss_clause})"
                    );
                }
            }
        }
    }
    // GAP-097: the component roster — what subsystems make up this system.
    // Capped by the same --limit rule as orphans (0 = unlimited).
    if !stats.components.is_empty() {
        println!("Components ({} total):", stats.components.len());
        let shown = if limit == 0 {
            stats.components.len()
        } else {
            limit.min(stats.components.len())
        };
        for comp in &stats.components[..shown] {
            println!(
                "  {}: {} files, {} edges",
                comp.name, comp.files, comp.edges
            );
        }
        let remaining = stats.components.len() - shown;
        if remaining > 0 {
            println!("  ... {remaining} more components (use --limit 0 to show all)");
        }
    }
    if let Some(ref mc) = stats.most_connected {
        println!("Most connected: {mc}");
    }
    // GAP-112: conformance line — the implements/consumes families at a
    // glance. Absent families print 0 only when other edge data exists,
    // so an empty graph stays the "cache is empty" case above.
    {
        let impl_n = stats.edge_types.get("implements").copied().unwrap_or(0);
        let cons_n = stats.edge_types.get("consumes").copied().unwrap_or(0);
        if impl_n > 0 || cons_n > 0 {
            println!("Conformance: {impl_n} implements, {cons_n} consumes (heuristic extraction — see `hilo graph wiring`)");
        }
    }
    println!("Edge types:");
    // BTree ordering: stats.edge_types is a HashMap, whose iteration order is
    // randomized per process — unsorted print made `graph stats` output
    // non-deterministic across identical runs (broke before/after diffing).
    let mut edge_types_sorted: Vec<_> = stats.edge_types.iter().collect();
    edge_types_sorted.sort();
    for (rel, count) in edge_types_sorted {
        println!("  {rel}: {count}");
    }
    if !stats.orphans.is_empty() {
        println!("Orphans (no incoming edges):");
        // GAP-080: monorepos can have thousands of orphans — cap the list,
        // summarize the remainder, honor --limit 0 as unlimited.
        let shown = if limit == 0 {
            stats.orphans.len()
        } else {
            limit.min(stats.orphans.len())
        };
        for orphan in &stats.orphans[..shown] {
            println!("  {orphan}");
        }
        let remaining = stats.orphans.len() - shown;
        if remaining > 0 {
            println!("  ... {remaining} more orphans (use --limit 0 to show all)");
        }
    }
    println!("Top dependencies:");
    for (dep, count) in &stats.top_dependencies {
        println!("  {dep}: {count}");
    }

    Ok(())
}

/// Infer `tested_by` and `tests` edges from common filename conventions across
/// all 9 supported languages.
///
/// - `*_test.go` -> tested_by -> `*.go` (and reverse: `*.go` -> tests -> `*_test.go`)
/// - `test_*.py` -> tested_by -> `*.py`
/// - `*.test.ts` -> tested_by -> `*.ts`
/// - `*.spec.ts` -> tested_by -> `*.ts`
/// - `*_test.rs` -> tested_by -> `*.rs`
/// - `*Test.java` -> tested_by -> `*.java`
/// - `test_*.c` -> tested_by -> `*.c`
/// - `*_test.cpp` -> tested_by -> `*.cpp`
/// - `*_test.rb` -> tested_by -> `*.rb`
fn discover_test_associations(source_files: &[PathBuf], cwd: &Path) -> Vec<Edge> {
    let mut edges = Vec::new();
    let stem_set: HashSet<String> = source_files
        .iter()
        .map(|p| {
            let rel = p.strip_prefix(cwd).unwrap_or(p);
            rel.to_string_lossy().into_owned()
        })
        .collect();

    for file in source_files {
        let rel = file.strip_prefix(cwd).unwrap_or(file);
        let file_name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let file_str = rel.to_string_lossy();

        // Check if this is a test file -> generate tested_by edge
        if let Some(source_stem) = test_to_source(file_name) {
            let parent = rel.parent().unwrap_or(Path::new(""));
            let source_path = parent.join(&source_stem);
            let source_str = source_path.to_string_lossy().into_owned();
            if stem_set.contains(&source_str) || file_name == source_stem {
                edges.push(Edge {
                    from: file_str.clone().into_owned(),
                    to: source_str,
                    rel: "tested_by".to_string(),
                    provenance: "heuristic".to_string(),
                    confidence: 0.8,
                    granularity: "file".to_string(),
                });
            }
        }

        // Check if this is a source file that has a corresponding test file -> tests edge
        for test_stem in source_to_test_patterns(file_name) {
            let parent = rel.parent().unwrap_or(Path::new(""));
            let test_path = parent.join(&test_stem);
            let test_str = test_path.to_string_lossy().into_owned();
            if stem_set.contains(&test_str) {
                edges.push(Edge {
                    from: file_str.to_string(),
                    to: test_str,
                    rel: "tests".to_string(),
                    provenance: "heuristic".to_string(),
                    confidence: 0.8,
                    granularity: "file".to_string(),
                });
            }
        }
    }

    edges
}

// ──────────────────────── GAP-081: service_call edges ────────────────────────

/// Relation emitted by [`discover_service_calls`].
///
/// Additive: nothing enumerates `rel` values, and traversal/impact filter on
/// `from`/`to` only, so consumers pick the new dimension up for free.
const SERVICE_CALL_REL: &str = "service_call";

/// Provenance stamp for the gRPC call-site pass.
///
/// Deliberately a fixed string — `(from, to, rel, provenance)` is the dedupe
/// key used by `inventory::append_edges_deduped`, so a stable provenance makes
/// the pass idempotent across re-warms for free.
const SERVICE_CALL_PROVENANCE: &str = "grpc_ast";

/// Relation emitted by [`discover_service_contracts`] (GAP-081 phase 2a).
///
/// A distinct claim from `service_call`: it says "this file calls a service
/// whose contract is declared here", and asserts nothing about any in-repo
/// file serving it.
const SERVICE_CONTRACT_REL: &str = "service_contract";

/// Provenance stamp for the proto-contract pass (GAP-081 phase 2a).
///
/// Fixed for the same reason as [`SERVICE_CALL_PROVENANCE`] —
/// `(from, to, rel, provenance)` is the dedupe key of
/// `inventory::append_edges_deduped`, so a stable stamp makes the pass
/// idempotent across re-warms. It is also the discriminator a consumer uses to
/// tell a contract-only link (`grpc_proto`) apart from a resolved in-repo
/// provider link (`grpc_ast`).
const SERVICE_CONTRACT_PROVENANCE: &str = "grpc_proto";

/// Header markers of protoc-gen-go output (`protoc-gen-go` and
/// `protoc-gen-go-grpc` both start their banner this way).
const GO_GENERATED_MARKER: &str = "Code generated by protoc-gen-go";
const GO_DO_NOT_EDIT_MARKER: &str = "DO NOT EDIT";

/// How many leading lines are searched for the generated marker — the banner
/// sits in the file header, but after a license block, so line 1 is not enough.
const GO_GENERATED_HEAD_LINES: usize = 60;

/// True when `text` looks like protoc-gen-go generated code.
///
/// This is the discriminator that makes provider resolution correct: every
/// `*/genproto/*_grpc.pb.go` in a repo declares `New<X>ServiceClient` AND
/// `Register<X>ServiceServer` for EVERY service in the project (not only the
/// one its directory serves), so counting generated files would attach each
/// caller to every service's stub file instead of the file that serves it.
fn is_generated_go(text: &str) -> bool {
    text.lines()
        .take(GO_GENERATED_HEAD_LINES)
        .any(|line| line.contains(GO_GENERATED_MARKER) || line.contains(GO_DO_NOT_EDIT_MARKER))
}

/// Header markers of a generated protobuf/gRPC stub in ANY language
/// (GAP-081 phase 2b/2c). Case-sensitive, searched in the file head.
///
/// `<auto-generated>` is the canonical C#/VB.NET codegen banner: protoc's C#
/// output (`*.cs`, and therefore a vendored `*Grpc.cs`) carries it and does
/// NOT necessarily carry `DO NOT EDIT`. `classify.rs` already keys on the bare
/// `auto-generated` substring for the same reason — the angle brackets are
/// what makes this check specific to a banner and not to prose that happens to
/// mention the phrase.
const STUB_GENERATED_MARKERS: [&str; 6] = [
    "Code generated by protoc-gen-go",
    "DO NOT EDIT",
    "Generated by the protocol buffer compiler",
    "Generated by the gRPC Python protocol compiler plugin",
    "@generated",
    "<auto-generated>",
];

/// How many leading lines are searched for a generated-stub banner — same
/// reasoning as [`GO_GENERATED_HEAD_LINES`]: in most checked-in stubs the
/// banner follows a license block, so line 1 alone is not enough.
const STUB_GENERATED_HEAD_LINES: usize = 60;

/// File-name suffixes of generated stubs, one per protoc/gRPC codegen plugin.
///
/// The NAME is the second, independent discriminator: a vendored
/// `*_pb2_grpc.py` whose banner was stripped (or reworded) is still generated
/// code. `*.pb.go` is in the table for completeness — `.go` files never reach
/// [`is_generated_stub`] ([`is_generated_go`] governs them) — so that row is
/// pinned by a unit test rather than exercised by the scan.
const STUB_GENERATED_NAME_SUFFIXES: [&str; 8] = [
    "_pb2_grpc.py",
    "_pb2.py",
    "_grpc_pb.js",
    "_pb.js",
    "ServiceClientPb.ts",
    "ServiceClientPb.js",
    "Grpc.java",
    ".pb.go",
];

/// True when `rel` looks like a generated protobuf/gRPC stub.
///
/// Either discriminator is sufficient: the banner catches a generated file
/// under a name this table does not know, the file name catches a vendored
/// stub whose banner was stripped. Both are real cases, which is why the check
/// is an `or` and not an `and`.
fn is_generated_stub(rel: &Path, text: &str) -> bool {
    let named = rel
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            STUB_GENERATED_NAME_SUFFIXES
                .iter()
                .any(|suffix| name.ends_with(suffix))
        })
        .unwrap_or(false);
    named
        || text.lines().take(STUB_GENERATED_HEAD_LINES).any(|line| {
            STUB_GENERATED_MARKERS
                .iter()
                .any(|marker| line.contains(marker))
        })
}

/// GAP-081 phase 2b: the generated-stub anchor form a non-Go language spells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StubAnchorForm {
    /// Python: `demo_pb2_grpc.EmailServiceStub(channel)`.
    PythonStub,
    /// Java/Kotlin: `AdServiceGrpc.newBlockingStub(channel)` — also `.newStub(`
    /// and `.newFutureStub(`.
    JavaGrpcFactory,
    /// C#/TS/JS: `new CartServiceClient(channel)` — the C# constructor form,
    /// which TypeScript/JavaScript spellings of the gRPC-web generated client
    /// also use (`.ts`, `.tsx`, `.js`, `.jsx`, and since phase 2c the ESM/CJS
    /// module flavours `.mjs`, `.cjs`).
    NewServiceClient,
}

/// Which anchor forms apply to a scanned extension — `&[]` for an extension
/// outside the phase 2b language set.
///
/// The form/language pairing is load-bearing, not cosmetic. The Java field
/// declaration `hipstershop.AdServiceGrpc.AdServiceBlockingStub blockingStub;`
/// matches NO form (each form requires the factory/constructor call — the
/// declaration is not a call site), and `new AdServiceClient(host, port)` —
/// the call site of a Java wrapper class that is not a stub — matches
/// [`StubAnchorForm::NewServiceClient`] only, so registering that form for
/// `.java` would count wrapper constructors as callers of `AdService`.
///
/// GAP-081 phase 2c: `.mjs`/`.cjs` take the C#/TS/JS form because they are
/// JavaScript — the same `new <Name>ServiceClient(` gRPC-web call site its
/// `.js` twin spells. The pairing is unchanged; only the extension set grew,
/// in lockstep with `Language::from_extension`, which now admits those files
/// to discovery at all (before, this table could not be reached for them
/// because the file was never in `source_files`).
fn stub_anchor_forms(ext: &str) -> &'static [StubAnchorForm] {
    match ext {
        "py" => &[StubAnchorForm::PythonStub],
        "java" | "kt" => &[StubAnchorForm::JavaGrpcFactory],
        "cs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => &[StubAnchorForm::NewServiceClient],
        _ => &[],
    }
}

/// Whole-line comment prefixes of the phase 2b languages — `#` (Python),
/// `//` (all of them), `/*` and the `*` continuation of a C-family block
/// comment.
///
/// A commented-out call site is not a call site: excluding it is the same
/// false-attribution guard as the generated-file predicate and the Go `func `
/// skip. Only whole lines are tested, so a trailing comment after real code
/// cannot hide an anchor.
const NON_GO_COMMENT_PREFIXES: [&str; 4] = ["#", "//", "/*", "*"];

fn is_non_go_comment(line: &str) -> bool {
    let trimmed = line.trim_start();
    NON_GO_COMMENT_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// The compiled phase 2b anchor regexes.
///
/// Every capture group 1 is the FULL service name as spelled in the call:
/// `([A-Za-z][A-Za-z0-9]*Service)` plus the form's own suffix. That is
/// deliberately NOT the Go shape — the Go forms capture a stem that EXCLUDES
/// `Service` and append it (`New<Stem>ServiceClient(` -> `<Stem>Service`),
/// while `<Name>ServiceStub(` already ends in `Service`. Reusing the Go shape
/// for these forms yields `RecommendationServiceService`, which matches no
/// declared service and silently turns the whole pass into a no-op on exactly
/// the polyglot repos it exists for.
struct NonGoAnchorRes {
    /// `<Name>ServiceStub(`
    python_stub: Regex,
    /// `<Name>ServiceGrpc.new(Blocking|Future)?Stub(`
    java_factory: Regex,
    /// `new <Name>ServiceClient(`
    new_client: Regex,
}

impl NonGoAnchorRes {
    fn new() -> Self {
        Self {
            python_stub: Regex::new(r"([A-Za-z][A-Za-z0-9]*Service)Stub\(")
                .expect("static python stub-anchor regex must compile"),
            java_factory: Regex::new(
                r"([A-Za-z][A-Za-z0-9]*Service)Grpc\.new(?:Blocking|Future)?Stub\(",
            )
            .expect("static java stub-anchor regex must compile"),
            new_client: Regex::new(r"\bnew\s+([A-Za-z][A-Za-z0-9]*Service)Client\(")
                .expect("static C#/TS/JS stub-anchor regex must compile"),
        }
    }

    fn re(&self, form: StubAnchorForm) -> &Regex {
        match form {
            StubAnchorForm::PythonStub => &self.python_stub,
            StubAnchorForm::JavaGrpcFactory => &self.java_factory,
            StubAnchorForm::NewServiceClient => &self.new_client,
        }
    }
}

/// GAP-081: infer `service_call` edges from Go gRPC client/server call sites.
///
/// Import edges cannot see RPC: in a microservice repo the dependency between
/// two Go services is a proto contract plus a generated client stub, never an
/// import statement — the importing file imports the stub, which every service
/// in the repo ships a copy of. The consequence is that `graph impact` answers
/// "No dependents found" for a service entry point, i.e. the blast radius of a
/// service is empty by construction.
///
/// For every discovered, non-generated `.go` file:
/// - `New<Stem>ServiceClient(` marks a **caller** of `<Stem>Service`
/// - `Register<Stem>ServiceServer(` marks a **provider** of `<Stem>Service`
///
/// and each caller is linked to every provider of the same service:
/// `rel = "service_call"`, `provenance = "grpc_ast"`, `confidence = 1.0`,
/// paths repo-relative like every other edge in this file. One edge per
/// distinct (caller, provider) pair, emitted in sorted order so the output is
/// deterministic.
///
/// Only `source_files` (the discovered set) is scanned — this pass never walks
/// the tree itself, so the repo's exclusion rules and `include_paths` apply.
/// GAP-112: `implements` + `consumes` edges from the hilo-graph conformance
/// extractors. Edge shapes:
/// - `type:<T>` -[implements]-> `iface:<I>` (provenance ast_heuristic)
/// - `<file>` -[consumes]-> `iface:<I>`
/// - `<file>` -[conformance_of]-> `type:<T>` (so the type node resolves to a
///   file for impact/related traversal)
///
/// Go matching is directory-scoped (one directory = one package), matching
/// Go semantics; other languages match corpus-wide.
fn discover_conformance_edges(source_files: &[PathBuf], cwd: &Path) -> Vec<Edge> {
    let mut corpora: Vec<(hilo_graph::Language, String, String)> = Vec::new();
    for file in source_files {
        let Some(lang) = hilo_graph::Language::from_path(file) else {
            continue;
        };
        let rel = file
            .strip_prefix(cwd)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(src) = std::fs::read_to_string(file) else {
            continue;
        };
        corpora.push((lang, rel, src));
    }
    let sites = hilo_graph::extract_conformance(&corpora);
    let mut edges: Vec<Edge> = Vec::new();
    for site in &sites {
        match site.kind {
            hilo_graph::SiteKind::Implements => {
                let ty = site.type_name.clone().unwrap_or_default();
                edges.push(Edge {
                    from: format!("type:{ty}"),
                    to: format!("iface:{}", site.interface),
                    rel: hilo_graph::IMPLEMENTS_REL.to_string(),
                    provenance: hilo_graph::CONFORMANCE_PROVENANCE.to_string(),
                    confidence: hilo_graph::CONFORMANCE_CONFIDENCE,
                    granularity: "file".to_string(),
                });
                edges.push(Edge {
                    from: site.file.clone(),
                    to: format!("type:{ty}"),
                    rel: "conformance_of".to_string(),
                    provenance: hilo_graph::CONFORMANCE_PROVENANCE.to_string(),
                    confidence: hilo_graph::CONFORMANCE_CONFIDENCE,
                    granularity: "file".to_string(),
                });
            }
            hilo_graph::SiteKind::Consumes => {
                edges.push(Edge {
                    from: site.file.clone(),
                    to: format!("iface:{}", site.interface),
                    rel: hilo_graph::CONSUMES_REL.to_string(),
                    provenance: hilo_graph::CONFORMANCE_PROVENANCE.to_string(),
                    confidence: hilo_graph::CONFORMANCE_CONFIDENCE,
                    granularity: "file".to_string(),
                });
            }
        }
    }
    edges
}

fn discover_service_calls(source_files: &[PathBuf], cwd: &Path) -> Vec<Edge> {
    let sites = collect_service_call_sites(source_files, cwd);
    let callers = sites.callers;
    let providers = sites.providers;

    // Link every caller of a service to every provider of that same service.
    // The pair is the identity of the edge in this schema (the dedupe key is
    // from/to/rel/provenance), so the set is keyed on the pair: repeated call
    // sites of one service in one file, and two services served by the same
    // file, both collapse to a single edge.
    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (service, caller_files) in &callers {
        let Some(provider_files) = providers.get(service) else {
            continue;
        };
        for caller in caller_files {
            for provider in provider_files {
                // A file that serves and calls the same service is not a
                // dependent of itself.
                if caller != provider {
                    pairs.insert((caller.clone(), provider.clone()));
                }
            }
        }
    }

    pairs
        .into_iter()
        .map(|(from, to)| Edge {
            from,
            to,
            rel: SERVICE_CALL_REL.to_string(),
            provenance: SERVICE_CALL_PROVENANCE.to_string(),
            confidence: 1.0,
            granularity: "file".to_string(),
        })
        .collect()
}

/// GAP-081: the gRPC call sites one scan of `source_files` yields.
///
/// Both dimensions of GAP-081 are derived from this map — phase 1
/// ([`discover_service_calls`]) links a caller to the in-repo provider of the
/// same service, phase 2a ([`discover_service_contracts`]) links the same
/// caller to the `.proto` declaring that service — so the scan is written
/// once. Two independent walks would be two chances for the dimensions to
/// disagree about who calls what.
#[derive(Debug, Default)]
struct ServiceCallSites {
    /// service name (e.g. `CartService`) -> files that call it.
    callers: HashMap<String, HashSet<String>>,
    /// service name -> files that serve it.
    providers: HashMap<String, HashSet<String>>,
}

/// GAP-081: scan the discovered files for gRPC call-site anchors.
///
/// Two families, one walk, one map:
///
/// - **Go** (`grpc_ast`, phase 1): `New<Stem>ServiceClient(` marks a caller of
///   `<Stem>Service`, `Register<Stem>ServiceServer(` marks a provider of it.
///   Definitions are never call sites (see the skip below), and `protoc-gen-go`
///   output is excluded entirely — it declares both anchors for EVERY service
///   in the project, so counting it would attach every caller to every stub
///   file.
/// - **Non-Go** (phase 2b/2c): the generated-stub caller anchor of `py`,
///   `java`, `kt`, `cs`, `ts`, `tsx`, `js`, `jsx`, `mjs`, `cjs` — see
///   [`StubAnchorForm`] for the forms and [`stub_anchor_forms`] for which
///   language spells which form.
///
/// Non-Go anchors yield CALLERS ONLY, never providers. The file that serves a
/// non-Go service declares `<X>ServiceServicer` (Python) or a
/// `Register<X>ServiceServer` equivalent, and every such declaration in a repo
/// like microservices-demo lives in the generated stub file this scan excludes
/// — so a non-Go provider claim would have no evidence behind it. Only the Go
/// family emits providers.
///
/// Both families write into the SAME [`ServiceCallSites::callers`] map, which
/// is the point of that type: phase 1 ([`discover_service_calls`]) and the
/// contract pass ([`discover_service_contracts`]) become polyglot with no
/// further wiring, and cannot disagree about who calls what. Paths stay
/// repo-relative, the emitted provenance stamps stay fixed constants, and the
/// scan reads each file once — the two families are disjoint by extension, so
/// no path is ever read twice.
fn collect_service_call_sites(source_files: &[PathBuf], cwd: &Path) -> ServiceCallSites {
    // `[A-Za-z][A-Za-z0-9]*` keeps the stem an identifier: no leading digit,
    // no greedy match across a dotted selector.
    let caller_re = Regex::new(r"New([A-Za-z][A-Za-z0-9]*)ServiceClient\(")
        .expect("static caller regex must compile");
    let provider_re = Regex::new(r"Register([A-Za-z][A-Za-z0-9]*)ServiceServer\(")
        .expect("static provider regex must compile");
    let non_go = NonGoAnchorRes::new();

    let mut sites = ServiceCallSites::default();

    for file in source_files {
        let rel = file.strip_prefix(cwd).unwrap_or(file);
        let Some(ext) = rel.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let is_go = ext == "go";
        let forms = stub_anchor_forms(ext);
        if !is_go && forms.is_empty() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().into_owned();

        if !is_go {
            // A generated stub declares `<X>ServiceStub` for EVERY service in
            // the project, so counting it would make it a dependent of all of
            // them — the same false-positive class the Go skip above kills.
            if is_generated_stub(rel, &text) {
                continue;
            }
            for line in text.lines() {
                if is_non_go_comment(line) {
                    continue;
                }
                for form in forms {
                    for cap in non_go.re(*form).captures_iter(line) {
                        sites
                            .callers
                            .entry(cap[1].to_string())
                            .or_default()
                            .insert(rel_str.clone());
                    }
                }
            }
            continue;
        }

        if is_generated_go(&text) {
            continue;
        }
        for line in text.lines() {
            // A definition is never a call site — belt and braces with the
            // generated-file check above, so a hand-written (or unrecognised)
            // stub file cannot turn its own declarations into dependents.
            if line.trim_start().starts_with("func ") {
                continue;
            }
            for cap in caller_re.captures_iter(line) {
                let service = format!("{}Service", &cap[1]);
                sites
                    .callers
                    .entry(service)
                    .or_default()
                    .insert(rel_str.clone());
            }
            for cap in provider_re.captures_iter(line) {
                let service = format!("{}Service", &cap[1]);
                sites
                    .providers
                    .entry(service)
                    .or_default()
                    .insert(rel_str.clone());
            }
        }
    }

    sites
}

/// GAP-081: how many of the derived service-dimension edges are missing from
/// `edges_jsonl`.
///
/// `edge_sets` carries one slice per derived dimension — phase 1's
/// `service_call` edges and phase 2a's `service_contract` edges — and EVERY
/// dimension counts: the PERF-002 fast path may only be taken when the append
/// would write nothing for ANY of them (see the caller).
///
/// Uses the same `(from, to, rel, provenance)` identity as
/// `inventory::append_edges_deduped`, so "0 missing" means the append would
/// write nothing — the only condition under which the PERF-002 full-cache-hit
/// fast path is safe once these passes exist. A missing/unreadable file counts
/// every edge as new (there is nothing to trust).
fn count_new_service_edges(edges_jsonl: &Path, edge_sets: &[&[Edge]]) -> usize {
    let derived: Vec<&Edge> = edge_sets.iter().flat_map(|set| set.iter()).collect();
    if derived.is_empty() {
        return 0;
    }
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();
    if let Ok(contents) = std::fs::read_to_string(edges_jsonl) {
        for line in contents.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(edge) = serde_json::from_str::<Edge>(line) {
                seen.insert((edge.from, edge.to, edge.rel, edge.provenance));
            }
        }
    }
    derived
        .iter()
        .filter(|e| {
            !seen.contains(&(
                e.from.clone(),
                e.to.clone(),
                e.rel.clone(),
                e.provenance.clone(),
            ))
        })
        .count()
}

/// GAP-081 phase 2a: `service <Name>` declarations in the repo's `.proto`
/// files, keyed by service name (value = the declaring proto paths, repo
/// relative with `/` separators, like every other edge path here).
///
/// `.proto` is not one of the 26 AST languages, so a proto file is never part
/// of `source_files` (`collect_source_files` filters on
/// `Language::from_extension`); this walk is the only place they are found.
/// It therefore repeats that walk's rules rather than inventing its own: it
/// descends with the same `exclusion_category` / `entry_excluded` /
/// `is_included` / `is_include_ancestor` semantics, so the contract dimension
/// can never see a file the rest of the warm deliberately pruned — hidden
/// entries included, which is what keeps `.vfs`/`.git` (and therefore the
/// graph's own bookkeeping) out of the walk.
fn discover_proto_services(
    cwd: &Path,
    include_paths: &[String],
) -> BTreeMap<String, BTreeSet<String>> {
    // Matched per line (no multiline flag), so `^` is the line start: the
    // declaration must OPEN the line, modulo indentation. `[A-Za-z_]` first
    // keeps the name an identifier.
    let service_re = Regex::new(r"^\s*service\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
        .expect("static service-declaration regex must compile");

    let mut protos: Vec<PathBuf> = Vec::new();
    if collect_proto_files(cwd, Path::new(""), None, include_paths, &mut protos).is_err() {
        // An unreadable tree yields no contracts, never a failed warm: this
        // dimension is additive and must not be able to fail the pass.
        return BTreeMap::new();
    }
    protos.sort();

    let mut declared: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for proto in &protos {
        let Ok(text) = std::fs::read_to_string(proto) else {
            continue;
        };
        let rel = proto
            .strip_prefix(cwd)
            .unwrap_or(proto)
            .to_string_lossy()
            .replace('\\', "/");
        for line in text.lines() {
            // A commented-out declaration is not a declaration.
            if line.trim_start().starts_with("//") {
                continue;
            }
            if let Some(cap) = service_re.captures(line) {
                declared
                    .entry(cap[1].to_string())
                    .or_default()
                    .insert(rel.clone());
            }
        }
    }

    declared
}

/// GAP-081 phase 2a: collect `*.proto` files under `dir` with the SAME pruning
/// semantics as [`collect_source_files`] — same descend rule, same take rule,
/// same `include_paths` re-include, differing only in which extensions are
/// kept (`proto` instead of the 26 AST languages).
fn collect_proto_files(
    dir: &Path,
    rel: &Path,
    excluded_category: Option<&'static str>,
    include_paths: &[String],
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        let entry_rel = rel.join(&*name_str);
        let rel_str = entry_rel.to_string_lossy().replace('\\', "/");

        let ft = entry.file_type()?;
        if ft.is_dir() {
            let entry_category = exclusion_category(&rel_str, &name_str);
            let included = is_included(&rel_str, include_paths);
            // Descend when explicitly re-included, when on the path to a
            // re-included subtree, or when the default rules never matched.
            let descend = included
                || is_include_ancestor(&rel_str, include_paths)
                || (!entry_excluded(&rel_str, &name_str) && excluded_category.is_none());
            if !descend {
                continue;
            }
            let child_category = if included {
                None
            } else {
                excluded_category.or(entry_category)
            };
            collect_proto_files(&path, &entry_rel, child_category, include_paths, out)?;
        } else if ft.is_file() {
            if path.extension().and_then(|e| e.to_str()) != Some("proto") {
                continue;
            }
            let entry_category = exclusion_category(&rel_str, &name_str);
            let take = is_included(&rel_str, include_paths)
                || (entry_category.is_none() && excluded_category.is_none());
            if take {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// GAP-081 phase 2a: emit `service_contract` edges from RPC callers to the
/// `.proto` file that declares the service they call.
///
/// Why this dimension exists: a `service_call` edge (phase 1) needs a provider
/// file IN THIS REPO. In a polyglot microservice corpus that is the exception,
/// not the rule — microservices-demo's CartService is served by C#,
/// CurrencyService and PaymentService by Node.js, AdService by Java, and
/// RecommendationService / EmailService by Python — so phase 1 emits ZERO
/// edges for every caller of those services and `graph impact <service>` still
/// answers "No dependents found".
///
/// An import edge cannot express the relation either: the C# provider is not a
/// node in this repo. What both sides DO share, and what IS in the repo, is the
/// contract — the `.proto` file that declares `service X`, i.e. the head of the
/// generated stub both sides compile against. The caller is therefore recorded
/// as a dependent OF THE CONTRACT:
///
/// ```text
/// from = caller file, to = declaring .proto, rel = "service_contract",
/// provenance = "grpc_proto", confidence = 1.0
/// ```
///
/// which is what makes `hilo graph impact <proto file>` answer "who calls this
/// service" for a provider that lives outside the repo. `grpc_proto` is also
/// how a consumer tells a contract-only link apart from a resolved provider
/// link (`grpc_ast`); the two edges coexist when the provider IS in the repo,
/// because they make different claims.
///
/// The caller map is phase 1's, reused verbatim (same scan, same
/// `New<Stem>ServiceClient(` anchor — plus, since phase 2b, the generated-stub
/// anchors of the non-Go languages, which is what makes this dimension
/// polyglot: the C#/Java/Python/Node service in that corpus is served OUTSIDE
/// this repo, so its callers only ever had a contract to point at).
/// Only a service with at least one caller
/// yields edges — a declared service nobody calls is never given a fabricated
/// dependent. When several proto files declare the same service, EVERY
/// declaring file gets an edge: all of them really do declare it (checked-in
/// copies are the norm — `./protos/demo.proto` plus
/// `src/{currencyservice,paymentservice,adservice}/**/demo.proto`), and
/// inventing a "canonical copy" preference would pick a winner the repo does
/// not name. One edge per distinct (caller, proto) pair, emitted in sorted
/// order, like every other pass in this file.
fn discover_service_contracts(
    source_files: &[PathBuf],
    cwd: &Path,
    include_paths: &[String],
) -> Vec<Edge> {
    let sites = collect_service_call_sites(source_files, cwd);
    if sites.callers.is_empty() {
        return Vec::new();
    }
    let declared = discover_proto_services(cwd, include_paths);

    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (service, caller_files) in &sites.callers {
        let Some(proto_files) = declared.get(service) else {
            continue;
        };
        for caller in caller_files {
            for proto in proto_files {
                pairs.insert((caller.clone(), proto.clone()));
            }
        }
    }

    pairs
        .into_iter()
        .map(|(from, to)| Edge {
            from,
            to,
            rel: SERVICE_CONTRACT_REL.to_string(),
            provenance: SERVICE_CONTRACT_PROVENANCE.to_string(),
            confidence: 1.0,
            granularity: "file".to_string(),
        })
        .collect()
}

/// If `file_name` is a test file, return the source file stem it tests.
fn test_to_source(name: &str) -> Option<String> {
    if let Some(stem) = name.strip_suffix("_test.go") {
        Some(format!("{stem}.go"))
    } else if let Some(stem) = name.strip_suffix("_test.rs") {
        Some(format!("{stem}.rs"))
    } else if let Some(stem) = name.strip_suffix("_test.cpp") {
        Some(format!("{stem}.cpp"))
    } else if let Some(stem) = name.strip_suffix("_test.rb") {
        Some(format!("{stem}.rb"))
    } else if let Some(stem) = name.strip_suffix("Test.cs") {
        Some(format!("{stem}.cs"))
    } else if let Some(stem) = name.strip_suffix("Tests.cs") {
        Some(format!("{stem}.cs"))
    } else if let Some(stem) = name.strip_suffix("Test.kt") {
        Some(format!("{stem}.kt"))
    } else if let Some(stem) = name.strip_suffix("Tests.kt") {
        Some(format!("{stem}.kt"))
    } else if let Some(stem) = name.strip_suffix("Test.php") {
        Some(format!("{stem}.php"))
    } else if let Some(stem) = name.strip_suffix("Tests.php") {
        Some(format!("{stem}.php"))
    } else if let Some(stem) = name.strip_suffix("Test.swift") {
        Some(format!("{stem}.swift"))
    } else if let Some(stem) = name.strip_suffix("Tests.swift") {
        Some(format!("{stem}.swift"))
    } else if let Some(stem) = name.strip_suffix("_test.exs") {
        Some(format!("{stem}.ex"))
    } else if let Some(stem) = name.strip_suffix("Spec.hs") {
        Some(format!("{stem}.hs"))
    } else if let Some(stem) = name.strip_suffix("Test.hs") {
        Some(format!("{stem}.hs"))
    } else if let Some(stem) = name.strip_suffix("Tests.hs") {
        Some(format!("{stem}.hs"))
    } else if let Some(stem) = name.strip_suffix("_SUITE.erl") {
        Some(format!("{stem}.erl"))
    } else if let Some(stem) = name.strip_suffix("Test.scala") {
        Some(format!("{stem}.scala"))
    } else if let Some(stem) = name.strip_suffix("Tests.scala") {
        Some(format!("{stem}.scala"))
    } else if let Some(stem) = name.strip_suffix("Spec.scala") {
        Some(format!("{stem}.scala"))
    } else if let Some(stem) = name.strip_suffix("_test.zig") {
        Some(format!("{stem}.zig"))
    } else if let Some(stem) = name.strip_suffix("_test.lua") {
        Some(format!("{stem}.lua"))
    } else if let Some(stem) = name.strip_suffix("_test.dart") {
        Some(format!("{stem}.dart"))
    } else if let Some(stem) = name.strip_suffix("_test.clj") {
        Some(format!("{stem}.clj"))
    } else if let Some(stem) = name.strip_suffix("_test.cljs") {
        Some(format!("{stem}.cljs"))
    } else if let Some(stem) = name.strip_suffix("_test.ml") {
        Some(format!("{stem}.ml"))
    } else if let Some(stem) = name.strip_suffix("_test.mli") {
        Some(format!("{stem}.mli"))
    } else if let Some(stem) = name.strip_suffix("_test.jl") {
        Some(format!("{stem}.jl"))
    } else if let Some(stem) = name.strip_suffix("Test.elm") {
        Some(format!("{stem}.elm"))
    } else if let Some(stem) = name.strip_suffix("Tests.elm") {
        Some(format!("{stem}.elm"))
    } else if let Some(stem) = name.strip_suffix("_test.nim") {
        Some(format!("{stem}.nim"))
    } else if let Some(stem) = name.strip_prefix("test_") {
        if stem.ends_with(".py")
            || stem.ends_with(".c")
            || stem.ends_with(".clj")
            || stem.ends_with(".cljs")
            || stem.ends_with(".r")
            || stem.ends_with(".jl")
            || stem.ends_with(".nim")
        {
            Some(stem.to_string())
        } else {
            None
        }
    } else if let Some(stem) = name.strip_prefix("test-") {
        if stem.ends_with(".r") {
            Some(stem.to_string())
        } else {
            None
        }
    } else if let Some(stem) = name.strip_suffix(".test.ts") {
        Some(format!("{stem}.ts"))
    } else if let Some(stem) = name.strip_suffix(".spec.ts") {
        Some(format!("{stem}.ts"))
    } else {
        name.strip_suffix("Test.java")
            .map(|stem| format!("{stem}.java"))
    }
}

/// Return possible test file names for a given source file.
fn source_to_test_patterns(name: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    if let Some(stem) = name.strip_suffix(".go") {
        patterns.push(format!("{stem}_test.go"));
    } else if let Some(stem) = name.strip_suffix(".py") {
        patterns.push(format!("test_{stem}.py"));
    } else if let Some(stem) = name.strip_suffix(".ts") {
        patterns.push(format!("{stem}.test.ts"));
        patterns.push(format!("{stem}.spec.ts"));
    } else if let Some(stem) = name.strip_suffix(".rs") {
        patterns.push(format!("{stem}_test.rs"));
    } else if let Some(stem) = name.strip_suffix(".java") {
        patterns.push(format!("{stem}Test.java"));
    } else if let Some(stem) = name.strip_suffix(".c") {
        patterns.push(format!("test_{stem}.c"));
    } else if let Some(stem) = name.strip_suffix(".cpp") {
        patterns.push(format!("{stem}_test.cpp"));
    } else if let Some(stem) = name.strip_suffix(".rb") {
        patterns.push(format!("{stem}_test.rb"));
    } else if let Some(stem) = name.strip_suffix(".cs") {
        patterns.push(format!("{stem}Test.cs"));
        patterns.push(format!("{stem}Tests.cs"));
    } else if let Some(stem) = name.strip_suffix(".kt") {
        patterns.push(format!("{stem}Test.kt"));
        patterns.push(format!("{stem}Tests.kt"));
    } else if let Some(stem) = name.strip_suffix(".php") {
        patterns.push(format!("{stem}Test.php"));
        patterns.push(format!("{stem}Tests.php"));
    } else if let Some(stem) = name.strip_suffix(".swift") {
        patterns.push(format!("{stem}Test.swift"));
        patterns.push(format!("{stem}Tests.swift"));
    } else if let Some(stem) = name.strip_suffix(".ex") {
        patterns.push(format!("{stem}_test.exs"));
    } else if let Some(stem) = name.strip_suffix(".exs") {
        patterns.push(format!("{stem}_test.exs"));
    } else if let Some(stem) = name.strip_suffix(".hs") {
        patterns.push(format!("{stem}Spec.hs"));
        patterns.push(format!("{stem}Test.hs"));
    } else if let Some(stem) = name.strip_suffix(".lhs") {
        patterns.push(format!("{stem}Spec.lhs"));
    } else if let Some(stem) = name.strip_suffix(".erl") {
        patterns.push(format!("{stem}_SUITE.erl"));
    } else if let Some(stem) = name.strip_suffix(".scala") {
        patterns.push(format!("{stem}Test.scala"));
        patterns.push(format!("{stem}Spec.scala"));
    } else if let Some(stem) = name.strip_suffix(".sc") {
        patterns.push(format!("{stem}Test.sc"));
    } else if let Some(stem) = name.strip_suffix(".zig") {
        patterns.push(format!("{stem}_test.zig"));
    } else if let Some(stem) = name.strip_suffix(".lua") {
        patterns.push(format!("{stem}_test.lua"));
        patterns.push(format!("{stem}_spec.lua"));
    } else if let Some(stem) = name.strip_suffix(".dart") {
        patterns.push(format!("{stem}_test.dart"));
    } else if let Some(stem) = name.strip_suffix(".clj") {
        patterns.push(format!("{stem}_test.clj"));
        patterns.push(format!("test_{stem}.clj"));
    } else if let Some(stem) = name.strip_suffix(".cljs") {
        patterns.push(format!("{stem}_test.cljs"));
    } else if let Some(stem) = name.strip_suffix(".ml") {
        patterns.push(format!("{stem}_test.ml"));
    } else if let Some(stem) = name.strip_suffix(".mli") {
        patterns.push(format!("{stem}_test.mli"));
    } else if let Some(stem) = name.strip_suffix(".r") {
        patterns.push(format!("test_{stem}.r"));
        patterns.push(format!("test-{stem}.r"));
    } else if let Some(stem) = name.strip_suffix(".jl") {
        patterns.push(format!("{stem}_test.jl"));
        patterns.push(format!("test_{stem}.jl"));
    } else if let Some(stem) = name.strip_suffix(".elm") {
        patterns.push(format!("{stem}Test.elm"));
        patterns.push(format!("{stem}Tests.elm"));
    } else if let Some(stem) = name.strip_suffix(".nim") {
        patterns.push(format!("{stem}_test.nim"));
        patterns.push(format!("test_{stem}.nim"));
    }
    patterns
}

/// Stable, user-facing labels for discovery exclusion categories.
const EXCLUSION_CATEGORY_ORDER: &[&str] = &[
    "vendor",
    "go/pkg/mod",
    "node_modules",
    "virtualenv/cache",
    "dependency/cache",
    "hidden",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExclusionReport {
    counts: BTreeMap<&'static str, usize>,
}

impl ExclusionReport {
    fn record_file(&mut self, path: &Path, category: &'static str) {
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| Language::from_extension(extension).is_some())
        {
            *self.counts.entry(category).or_default() += 1;
        }
    }

    /// Count a pruned tree in one pass without following symlinks.
    ///
    /// A pruned tree was intentionally not part of the old walk's error
    /// surface, so unreadable descendants are best-effort for reporting and
    /// must not make an otherwise successful warm fail.
    fn count_tree(&mut self, dir: &Path, category: &'static str) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                self.count_tree(&path, category);
            } else if file_type.is_file() {
                self.record_file(&path, category);
            }
        }
    }

    fn print(&self) {
        let total: usize = self.counts.values().sum();
        if total == 0 {
            return;
        }

        let categories = EXCLUSION_CATEGORY_ORDER
            .iter()
            .filter_map(|category| {
                self.counts
                    .get(category)
                    .filter(|count| **count > 0)
                    .map(|count| format!("{category}: {count}"))
            })
            .collect::<Vec<_>>();
        println!(
            "Excluded {total} supported source files ({})",
            categories.join(", ")
        );
    }
}

/// Return the stable report category for a default-excluded entry.
fn exclusion_category(rel: &str, file_name: &str) -> Option<&'static str> {
    // Hidden takes precedence so paths such as `.venv` are reported as hidden,
    // rather than being silently folded into another pruning category.
    if file_name.starts_with('.') {
        return Some("hidden");
    }
    if rel == GO_PKG_MOD || rel.ends_with(&format!("/{GO_PKG_MOD}")) {
        return Some("go/pkg/mod");
    }
    match file_name {
        "vendor" => Some("vendor"),
        "node_modules" => Some("node_modules"),
        "venv" | "site-packages" => Some("virtualenv/cache"),
        name if guard::DEFAULT_PRUNE_DIRS.contains(&name) => Some("dependency/cache"),
        _ => None,
    }
}

/// Default-exclusion test for a discovery entry (PERF-005).
///
/// `rel` is the entry's path relative to the walk root with `/` separators.
/// An entry is default-excluded when it is hidden, its name matches the
/// prune list, or it is (or lives under) a `go/pkg/mod` module cache.
fn entry_excluded(rel: &str, file_name: &str) -> bool {
    exclusion_category(rel, file_name).is_some()
}

/// True when `rel` IS a manifest `include_paths` entry or lives inside one —
/// the entry and its whole subtree are open for discovery.
fn is_included(rel: &str, include_paths: &[String]) -> bool {
    include_paths.iter().any(|inc| {
        let inc = inc.trim_end_matches('/');
        rel == inc || rel.starts_with(&format!("{inc}/"))
    })
}

/// True when `rel` is an ANCESTOR of some `include_paths` entry — the walk
/// must pass through it, but its non-included siblings/children stay gated.
fn is_include_ancestor(rel: &str, include_paths: &[String]) -> bool {
    include_paths
        .iter()
        .any(|inc| inc.trim_end_matches('/').starts_with(&format!("{rel}/")))
}

pub(crate) fn collect_source_files(
    dir: &Path,
    rel: &Path,
    excluded_category: Option<&'static str>,
    include_paths: &[String],
    out: &mut Vec<PathBuf>,
    exclusions: &mut ExclusionReport,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        let entry_rel = rel.join(&*name_str);
        let rel_str = entry_rel.to_string_lossy().replace('\\', "/");

        let ft = entry.file_type()?;
        if ft.is_dir() {
            let entry_category = exclusion_category(&rel_str, &name_str);
            let included = is_included(&rel_str, include_paths);
            // Descend when explicitly re-included, when on the path to a
            // re-included subtree, or when the default rules never matched.
            let descend = included
                || is_include_ancestor(&rel_str, include_paths)
                || (!entry_excluded(&rel_str, &name_str) && excluded_category.is_none());
            if !descend {
                // The subtree is deliberately pruned. Count it here, rather
                // than walking it once for discovery and again for reporting.
                let category = excluded_category
                    .or(entry_category)
                    .unwrap_or("dependency/cache");
                exclusions.count_tree(&path, category);
                continue;
            }
            // Inside a re-included subtree everything is open; otherwise the
            // exclusion state carries down (so `vendor/other` stays out when
            // only `vendor/critical` was re-included).
            let child_category = if included {
                None
            } else {
                excluded_category.or(entry_category)
            };
            collect_source_files(
                &path,
                &entry_rel,
                child_category,
                include_paths,
                out,
                exclusions,
            )?;
        } else if ft.is_file() {
            let entry_category = exclusion_category(&rel_str, &name_str);
            let take = is_included(&rel_str, include_paths)
                || (entry_category.is_none() && excluded_category.is_none());
            if take {
                if Language::from_path(&path).is_some() {
                    out.push(path);
                }
            } else if let Some(category) = excluded_category.or(entry_category) {
                exclusions.record_file(&path, category);
            }
        }
    }
    Ok(())
}

/// Generate edges from graph extensions declared in the manifest.
///
/// Each extension has a pattern like `"docs/**/*.md → src/**/*.go"` and a
/// relation like `"documented_by"`.  The left-hand glob matches source files;
/// the right-hand glob matches target files.  Every matching (from, to) pair
/// produces an edge with the declared relation.
fn generate_extension_edges(
    extensions: &[hilo_core::manifest::GraphExtension],
    source_files: &[PathBuf],
    cwd: &Path,
) -> Vec<Edge> {
    let mut edges = Vec::new();

    for ext in extensions {
        // Parse the pattern "from_glob → to_glob".
        let parts: Vec<&str> = ext.pattern.splitn(2, "→").map(str::trim).collect();
        if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
            eprintln!(
                "[warn] graph extension '{}' has malformed pattern '{}' — skipping",
                ext.name, ext.pattern
            );
            continue;
        }
        let from_glob = parts[0];
        let to_glob = parts[1];

        // Match source files against the from-glob.
        let matched_from: Vec<PathBuf> = source_files
            .iter()
            .filter(|f| {
                let rel = f.strip_prefix(cwd).unwrap_or(f);
                glob_matches(from_glob, &rel.to_string_lossy())
            })
            .cloned()
            .collect();

        // Match source files against the to-glob.
        let matched_to: Vec<PathBuf> = source_files
            .iter()
            .filter(|f| {
                let rel = f.strip_prefix(cwd).unwrap_or(f);
                glob_matches(to_glob, &rel.to_string_lossy())
            })
            .cloned()
            .collect();

        // Generate a cross-product of edges.
        for from_file in &matched_from {
            for to_file in &matched_to {
                let from_rel = from_file
                    .strip_prefix(cwd)
                    .unwrap_or(from_file)
                    .to_string_lossy()
                    .into_owned();
                let to_rel = to_file
                    .strip_prefix(cwd)
                    .unwrap_or(to_file)
                    .to_string_lossy()
                    .into_owned();

                // Skip self-edges.
                if from_rel == to_rel {
                    continue;
                }

                edges.push(Edge {
                    from: from_rel,
                    to: to_rel,
                    rel: ext.relation.clone(),
                    provenance: "heuristic".to_string(),
                    confidence: 0.5,
                    granularity: "file".to_string(),
                });
            }
        }
    }

    edges
}

/// Check whether a path matches a glob pattern.  Falls back to simple
/// substring/suffix matching when glob::Pattern::new fails on complex patterns.
fn glob_matches(pattern: &str, path: &str) -> bool {
    match glob::Pattern::new(pattern) {
        Ok(p) => p.matches(path),
        Err(_) => {
            // Fallback: simple ** suffix matching
            if let Some(suffix) = pattern.strip_prefix("**/") {
                path.ends_with(suffix) || path.contains(suffix)
            } else {
                path.contains(pattern)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Rule engine — manifest-driven SQL queries against the graph
// ---------------------------------------------------------------------------

/// Load the manifest from the first available path.
///
/// The candidate list is shared with the project precondition
/// ([`guard::ensure_project_root`]) so a directory warm accepts can never
/// disagree with a directory the loader can read.
fn load_manifest_at(root: &Path) -> Result<hilo_core::manifest::Manifest> {
    for path in guard::MANIFEST_PATHS {
        let path = root.join(path);
        if path.exists() {
            return Ok(hilo_core::manifest::Manifest::from_file(
                &path.to_string_lossy(),
            )?);
        }
    }
    anyhow::bail!(
        "No manifest found. Create a manifest.yaml or .vfs/manifest.yaml file with `hilo init`."
    );
}

fn load_manifest() -> Result<hilo_core::manifest::Manifest> {
    load_manifest_at(Path::new("."))
}

fn resolve_workspace_local_target(root: &Path, from: &str, target: &str) -> Option<String> {
    let specifier = target.strip_prefix("local:")?;
    let source_parent = Path::new(from).parent()?;
    let candidate = root.join(source_parent).join(specifier);
    let candidates = if candidate.is_dir() {
        [
            "index.ts",
            "index.tsx",
            "index.js",
            "index.jsx",
            "index.rs",
            "__init__.py",
        ]
        .into_iter()
        .map(|name| candidate.join(name))
        .collect::<Vec<_>>()
    } else if candidate.extension().is_some() {
        vec![candidate]
    } else {
        ["ts", "tsx", "js", "jsx", "rs", "py"]
            .into_iter()
            .map(|ext| candidate.with_extension(ext))
            .collect()
    };
    candidates.into_iter().find_map(|path| {
        path.canonicalize()
            .ok()?
            .strip_prefix(root.canonicalize().ok()?)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
    })
}

fn load_workspace_manifest_at(root: &Path) -> Result<hilo_core::workspace::WorkspaceManifest> {
    for path in guard::MANIFEST_PATHS {
        let path = root.join(path);
        if path.exists() {
            return Ok(hilo_core::workspace::WorkspaceManifest::load(
                &path.to_string_lossy(),
            )?);
        }
    }
    anyhow::bail!("No workspace manifest found");
}

/// `hilo graph rule-list` — print all rules from the manifest.
pub fn run_rule_list() -> Result<()> {
    let manifest = load_manifest()?;

    if manifest.rules.is_empty() {
        println!("No rules defined in the manifest.");
        return Ok(());
    }

    println!("Rules defined in manifest:");
    for rule in &manifest.rules {
        println!("  {} — {}", rule.name, rule.description);
    }
    Ok(())
}

/// The harmonic tiers, in render order. `--tier` selects among these.
const HARMONIC_TIERS: [&str; 3] = ["MAP", "SIGNATURES", "DETAIL"];

/// Keep only the requested tier section(s) of a harmonic answer (DF-WARPFS-118).
///
/// `hilo graph understand` always renders all three tiers because they are one
/// answer — orientation, spine, exact lines. A caller that wants exactly one of
/// them (`--tier detail` for "show me the code, not the map") gets the same
/// bytes the tier had in the whole answer, never a re-render: the sections are
/// sliced out of the rendered text, so budget accounting and truncation stay
/// the ones the engine already applied.
///
/// Accepted: `map`, `signatures`, `detail`, `all` (default). Anything else is
/// an error naming the accepted set — a silently-ignored value would hand back
/// a full answer to a caller who asked for one tier.
fn select_tier_sections(text: &str, tier: Option<&str>) -> Result<String> {
    let Some(tier) = tier else {
        return Ok(text.to_string());
    };
    let wanted: &[&str] = match tier.to_ascii_lowercase().as_str() {
        "all" => &HARMONIC_TIERS,
        "map" => &["MAP"],
        "signature" | "signatures" => &["SIGNATURES"],
        "detail" => &["DETAIL"],
        other => anyhow::bail!(
            "unknown --tier {other:?}: accepted values are map, signatures, detail, all"
        ),
    };

    let mut out = String::new();
    for section in wanted {
        let header = format!("## {section}\n");
        let Some(start) = text.find(&header) else {
            continue;
        };
        let rest = &text[start..];
        // The section ends where the next tier header begins (or at EOF).
        let end = HARMONIC_TIERS
            .iter()
            .map(|other| format!("## {other}\n"))
            .filter(|other_header| other_header != &header)
            .filter_map(|other_header| rest[header.len()..].find(&other_header))
            .map(|index| index + header.len())
            .min()
            .unwrap_or(rest.len());
        out.push_str(&rest[..end]);
    }
    Ok(out)
}

/// `hilo graph understand <task>` — multi-resolution harmonic context output.
///
/// Runs the signal engine against the graph and prints the 3-tier harmonic
/// output (MAP → SIGNATURES → DETAIL). See `hilo-graph/src/signal.rs`.
///
/// `tier` narrows the printed output to one tier (`--tier detail`); the engine
/// always computes all three, so the slice is byte-identical to the section
/// the full answer carried.
pub fn run_understand(task: &str, budget: Option<usize>, tier: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let Some(graph_db) = resolve_graph_db_path(&cwd) else {
        anyhow::bail!("No graph data. Run `hilo graph warm` first.");
    };

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    let mut opts = hilo_graph::signal::SignalOpts::default();
    if let Some(b) = budget {
        opts.token_budget = b;
    }
    // REV-WARPFS-6: the manifest's `graph.map_exclude_paths` drives the MAP
    // fixture demotion (defaults: tests/fixtures, examples, vendor). The
    // manifest only overrides the default — absent or unreadable, the same
    // default list still applies.
    opts.map_exclude_paths = match load_manifest() {
        Ok(manifest) => manifest.graph.map_exclude_paths,
        Err(_) => hilo_graph::signal::MAP_EXCLUDE_PATHS_DEFAULT
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };

    let symbols = load_or_build_symbol_cache(&cwd, &graph)?.symbols;
    // DF-WARPFS-118: the symbol cache keys are warm's discovery census —
    // every file warm parsed, including zero-edge owners the edge universe
    // never stores. Handing them to anchor discovery lets the file that
    // DEFINES the task's symbols lead DETAIL instead of its `pkg:`-importing
    // consumers.
    opts.discovered_files = symbols.keys().cloned().collect();
    let cached_symbols = |path: &str| symbols.get(path).cloned().unwrap_or_default();
    let result =
        hilo_graph::signal::understand_with_symbols(&graph, task, &opts, Some(&cached_symbols))
            .context("failed to run signal engine")?;

    println!("{}", select_tier_sections(&result.text, tier)?);
    Ok(())
}

/// `hilo graph search <query>` — deterministic semantic code search.
///
/// Uses TF-IDF + BM25 + Reciprocal Rank Fusion over all graph nodes.
/// Zero external APIs, fully deterministic. See `hilo-graph/src/semantic.rs`.
pub fn run_search(query: &str, limit: Option<usize>, no_symbols: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let Some(graph_db) = resolve_graph_db_path(&cwd) else {
        anyhow::bail!("No graph data. Run `hilo graph warm` first.");
    };

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    let mut opts = hilo_graph::semantic::SearchOpts::default();
    if let Some(l) = limit {
        opts.limit = l;
    }
    // GAP-077: CLI search opts into symbol indexing by default so exact
    // symbol names ("url_for") find their defining file; --no-symbols
    // restores the cheap path-only index.
    opts.index_symbols = !no_symbols;

    // DF-WARPFS-116: discovered files with zero import edges are invisible
    // to the graph DB (edge endpoints only) — pass them from warm's parse
    // cache so a symbol defined in a file nothing imports is still findable.
    // DF-WARPFS-141: the filter lives in
    // `hilo_graph::zero_edge_documents` so the MCP surface consumes the
    // SAME implementation — the CLI-private copy here was byte-equivalent
    // but the MCP tool kept an empty `extra_documents`, so the identical
    // corpus answered the CLI with a hit and MCP with zero results.
    // DF-WARPFS-76: warm's key set is loaded ONCE and shared with the symbol
    // cache below — the two questions used to parse the same JSON twice.
    let parse_cache_keys = hilo_graph::parse_cache_keys(&cwd);
    opts.extra_documents = hilo_graph::zero_edge_documents_for(&cwd, &parse_cache_keys);

    let results = if no_symbols {
        hilo_graph::semantic::search(&graph, query, &opts)
    } else {
        let cache = load_or_build_symbol_cache_from_keys(&cwd, &graph, &parse_cache_keys)?;
        // GAP-116: index each file's documentation vocabulary beside its
        // symbols, so an intent prompt ("a property derived from other model
        // fields … serialization JSON Schema") can reach the file whose own
        // prose names that behaviour. Both maps come from the persisted
        // cache, so a query never re-reads the corpus.
        let cached_terms = |path: &str| {
            let mut terms = cache.symbols.get(path).cloned().unwrap_or_default();
            if let Some(docs) = cache.index_doc.get(path) {
                terms.extend(docs.iter().cloned());
            }
            terms
        };
        hilo_graph::semantic::search_with_symbols(&graph, query, &opts, Some(&cached_terms))
    }
    .context("failed to run semantic search")?;

    if results.is_empty() {
        println!("No results found for '{}'.", query);
        return Ok(());
    }

    for r in &results {
        // GAP-081-P3: provenance prints unmodified, so an edge-aware hit
        // renders its marker directly, e.g.
        // `0.0200  src/checkoutservice/main.go  [edge:service_call]`.
        // REV-WARPFS-12: the index also holds non-file nodes (`pkg:`, `type:`,
        // `iface:`, `sys:`), which used to print as if they were files an agent
        // could open. Label the kind explicitly so a node row is never mistaken
        // for a path.
        match pseudo_node_kind(&r.file_path) {
            Some(kind) => println!(
                "{:.4}  {}  [{}] [node:{}]",
                r.score, r.file_path, r.provenance, kind
            ),
            None => println!("{:.4}  {}  [{}]", r.score, r.file_path, r.provenance),
        }
        if !r.symbols.is_empty() {
            println!("         symbols: {}", r.symbols.join(", "));
        }
    }

    Ok(())
}

/// `hilo graph module <prefix>` — per-module statistics.
///
/// Returns file list, edge count, and test coverage for files under a
/// directory prefix (e.g. "hilo-graph/src"). See `GraphDB::module_files_at`.
///
/// GAP-085: an unknown prefix fails loudly, mirroring the GAP-039 contract in
/// [`run_impact`]. A prefix that is neither a directory on disk nor named by
/// the graph is almost always an agent typo, and the old success-shaped
/// `Files: 0` report was indistinguishable from a real but empty module — the
/// command now exits non-zero with an error naming the prefix. The
/// classification runs BEFORE the "No graph data" path, so a fresh, unwarmed
/// directory gets the honest error rather than a missing-graph message.
/// Tolerance: a prefix the warmed graph still names (e.g. the directory was
/// deleted after a `warm`) keeps reporting normally. A real directory with no
/// warmed coverage stays exit 0 but always states the situation explicitly —
/// never a bare `Files: 0` report.
pub fn run_module(module_name: &str) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    require_completed_warm(&cwd)?;

    // GAP-085: classify the prefix against the filesystem first — this must
    // not sit behind the graph-db resolution, or an unwarmed directory answers
    // a typo with "No graph data".
    let empty = classify_empty_module(&cwd, module_name);

    let Some(graph_db) = resolve_graph_db_path(&cwd) else {
        if empty == EmptyModule::UnknownPrefix {
            return Err(unknown_module_error(module_name));
        }
        anyhow::bail!("No graph data. Run `hilo graph warm` first.");
    };

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    let stats = graph
        .module_files_at(&cwd, module_name)
        .context("failed to query module stats")?;

    // GAP-085: an unknown prefix must never print a success-shaped empty
    // report. A prefix the graph still names is reported normally (tolerance
    // for a directory deleted after a warm).
    if stats.files.is_empty() && empty == EmptyModule::UnknownPrefix {
        return Err(unknown_module_error(module_name));
    }

    println!("Module: {}", stats.module);
    println!("Files:  {}", stats.files.len());
    println!("Edges:  {}", stats.edges_count);
    println!("Tests:  {:.1}%", stats.test_coverage_pct);

    if stats.files.is_empty() {
        // GAP-085: state-independent empty report — the directory exists but
        // nothing under it is in the graph yet, so this can never read as an
        // empty module.
        println!(
            "No files in the graph under '{module_name}' — the directory exists but no warmed graph entry covers it. Run `hilo graph warm`."
        );
        return Ok(());
    }

    println!("── Files ──");
    for f in &stats.files {
        println!("  {f}");
    }

    Ok(())
}

/// GAP-085: why `hilo graph module <prefix>` found no files in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyModule {
    /// The prefix is not a directory on disk and the graph cannot answer for
    /// it either — an unknown prefix, i.e. almost always a typo. Loud failure.
    UnknownPrefix,
    /// The directory exists but no warmed graph entry covers it. Honest empty
    /// report, exit 0.
    UncoveredDirectory,
}

/// GAP-085: classify an empty `hilo graph module` result WITHOUT touching the
/// graph, so the decision is unit-testable without DuckDB.
///
/// `root` is the resolution root the prefix is interpreted against (the
/// process cwd for the CLI).
fn classify_empty_module(root: &Path, module_name: &str) -> EmptyModule {
    if root.join(module_name).is_dir() {
        EmptyModule::UncoveredDirectory
    } else {
        EmptyModule::UnknownPrefix
    }
}

/// GAP-085: the loud failure for an unknown module prefix, naming the prefix.
fn unknown_module_error(module_name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "'{module_name}' is not in the graph (no such directory and no matching module prefix)"
    )
}

/// `hilo graph untested [--granularity file|function] [--json]` — source
/// files (or public FUNCTIONS) with no test coverage.
///
/// `file` (the default, and the historical behaviour) queries all files that
/// have `imports` edges but no `tested_by` edges — neither on the file itself
/// nor on the `pkg:` node it resolves to. See `GraphDB::untested_files_at`.
///
/// `function` (GAP-121) answers a different question from the same corpus:
/// which public functions does NO test file name. It deliberately does not
/// read `tested_by` at all — a file-level `tested_by ... conf=1.00` edge means
/// only "a test file exists", and treating that as function coverage is the
/// false positive this granularity exists to remove. Symbol facts are derived
/// from the sources, so this mode needs no warm and can never answer from a
/// stale cache.
pub fn run_untested(granularity: Option<&str>, json: bool) -> Result<()> {
    match granularity.unwrap_or("file") {
        "file" => run_untested_files(json),
        "function" => run_untested_functions(json),
        other => anyhow::bail!("unknown granularity '{other}' (expected `file` or `function`)"),
    }
}

/// DF-WARPFS-160: the predicate the file-level list is actually derived from.
///
/// The query reads graph edges only, so a module exercised exclusively by an
/// integration test that SPAWNS the CLI never appears as covered. Printed on
/// every non-empty report so a reader cannot mistake the list for "no test
/// exercises this file at runtime" (measured: 37 of 61 listed files on this
/// repo were exercised by CLI-spawning tests).
const UNTESTED_FILES_PREDICATE: &str = "predicate: no test file IMPORTS these files (import-edge derived; CLI/integration tests that spawn the binary are NOT counted — a listed file may still be exercised at runtime)";

/// DF-WARPFS-160: render the human-readable `graph untested` report.
///
/// Split out of [`run_untested_files`] so the wording — and specifically the
/// predicate that keeps the "untested" claim honest — is unit-testable without
/// a warmed graph (no DuckDB, no `.vfs/`).
///
/// The historical shapes are preserved: `N untested file(s):` followed by one
/// `  <path>` per file, and `All files have test coverage.` for the empty case.
/// The predicate line is the only addition (non-empty case, after the count
/// line, separated from the listing by a blank line so a path can never be
/// mistaken for the note).
fn format_untested_files(files: &[String]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if files.is_empty() {
        out.push_str("All files have test coverage.\n");
        return out;
    }

    let _ = writeln!(out, "{} untested file(s):", files.len());
    let _ = writeln!(out, "  {UNTESTED_FILES_PREDICATE}");
    out.push('\n');
    for f in files {
        let _ = writeln!(out, "  {f}");
    }
    out
}

/// The historical file-level answer. Output gains only the DF-WARPFS-160
/// predicate line; `--json` is additive.
fn run_untested_files(json: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    require_completed_warm(&cwd)?;
    let Some(graph_db) = resolve_graph_db_path(&cwd) else {
        anyhow::bail!("No graph data. Run `hilo graph warm` first.");
    };

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    let files = graph
        .untested_files_at(&cwd)
        .context("failed to query untested files")?;

    if json {
        let doc = serde_json::json!({
            "granularity": "file",
            "rule": "a source file is untested when it has `imports` edges and no `tested_by` edge targets it (directly, or via its resolved pkg:/local: node); test and bench files are excluded",
            "count": files.len(),
            "files": files,
            "confidence_note": "file-level only: an absent row means no test TARGETS this file; a present coverage fact at this granularity says nothing about individual functions — use --granularity function for that",
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    if files.is_empty() {
        println!("All files have test coverage.");
        return Ok(());
    }

    print!("{}", format_untested_files(&files));

    Ok(())
}

/// `graph untested --granularity function` — files whose public functions
/// carry no test reference, with the uncovered function names.
///
/// Reads the corpus (sources), not the edge cache: the fact being reported is
/// per-symbol and the graph stores no symbol rows today, so deriving it here
/// keeps the answer honest and impossible to answer from a stale `tested_by`
/// row. Files whose every public function is named by a test are NOT listed.
fn run_untested_functions(json: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let root = resolve_project_root_for_symbol_queries(&cwd);
    let corpus = hilo_graph::audit::collect_corpus(&root);
    if corpus.is_empty() {
        anyhow::bail!(
            "no source files found under {} — nothing to derive function coverage from",
            root.display()
        );
    }

    let coverage = hilo_graph::audit::function_coverage(&corpus);
    let unknown_languages = hilo_graph::audit::languages_without_extractor(&corpus);
    let partial: Vec<&hilo_graph::audit::FileCoverage> = coverage
        .iter()
        .filter(|fc| fc.is_partial_or_uncovered())
        .collect();
    let uncovered_symbols: usize = partial.iter().map(|fc| fc.uncovered.len()).sum();

    if json {
        let files: Vec<serde_json::Value> = partial
            .iter()
            .map(|fc| {
                serde_json::json!({
                    "file": fc.file,
                    "granularity": "symbol",
                    "total": fc.total,
                    "covered": fc.covered,
                    "uncovered": fc.uncovered,
                    "symbols": fc.symbols,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "granularity": "function",
            "root": root.to_string_lossy(),
            "rule": hilo_graph::audit::FUNCTION_COVERAGE_RULE,
            "scanned_files": corpus.len(),
            "files_with_uncovered": partial.len(),
            "uncovered_symbols": uncovered_symbols,
            "unknown_languages": unknown_languages,
            "files": files,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    if partial.is_empty() {
        println!("Every public function has a test reference (function granularity).");
        print_unknown_language_note(&unknown_languages);
        return Ok(());
    }

    println!(
        "{} file(s) with uncovered public function(s) at function granularity ({} function(s)):",
        partial.len(),
        uncovered_symbols
    );
    for fc in partial {
        println!("  {} ({}/{} covered)", fc.file, fc.covered, fc.total);
        for sym in &fc.uncovered {
            println!("    {}  {}:{}", sym.name, sym.file, sym.line);
        }
    }
    print_unknown_language_note(&unknown_languages);
    println!();
    println!("rule: {}", hilo_graph::audit::FUNCTION_COVERAGE_RULE);

    Ok(())
}

/// Say which languages were NOT modelled, so an empty or partial report can
/// never read as blanket coverage.
fn print_unknown_language_note(unknown: &[String]) {
    if unknown.is_empty() {
        return;
    }
    println!();
    println!(
        "note: no public-function extractor for {} — files in those languages are NOT \
         reported here and are neither proven covered nor proven uncovered",
        unknown.join(", ")
    );
}

/// `graph reachable --from <entrypoint>` — public functions with no static
/// call path from the named entrypoint.
///
/// GAP-121: the file-level answer ("is this file reachable?") is nearly always
/// yes in Go/TS because a package import makes every file in it reachable, so
/// the composition-root gap — a function nothing ever calls — is invisible.
/// This reports the SYMBOL answer, rooted at exactly the file named by
/// `--from`.
pub fn run_reachable(from: &str, json: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let root = resolve_project_root_for_symbol_queries(&cwd);

    // Accept an absolute path, or a path relative to the invocation CWD, and
    // normalise it to the repo-relative form the corpus uses.
    let requested = normalize_subject(&root, from)?;
    let corpus = hilo_graph::audit::collect_corpus(&root);
    if corpus.is_empty() {
        anyhow::bail!(
            "no source files found under {} — nothing to trace reachability through",
            root.display()
        );
    }

    let opts = hilo_graph::audit::AuditOptions {
        entry_override: Some(requested.clone()),
        ..Default::default()
    };
    let report = hilo_graph::audit::audit(&corpus, &root.to_string_lossy(), &opts);
    if let Some(missing) = &report.entry_override_missing {
        anyhow::bail!(
            "'{missing}' is not a source file in {} — no reachability can be rooted there (nothing is reported as unreachable from a file that does not exist)",
            root.display()
        );
    }

    let reachable: Vec<&hilo_graph::audit::SymbolAudit> =
        report.symbols.iter().filter(|s| s.reachable).collect();
    let unreachable: Vec<&hilo_graph::audit::SymbolAudit> =
        report.symbols.iter().filter(|s| !s.reachable).collect();

    if json {
        let row = |s: &hilo_graph::audit::SymbolAudit| {
            serde_json::json!({
                "name": s.name,
                "file": s.file,
                "line": s.line,
                "granularity": "symbol",
                "reachable": s.reachable,
                "referenced_by": s.referenced_by,
                "tested_by": s.tested_by,
            })
        };
        let doc = serde_json::json!({
            "entrypoint": requested,
            "granularity": "symbol",
            "rule": "a public function is reachable from the entrypoint when the entrypoint's file, or any file reachable from it by naming a public symbol or a module stem, names it (or its defining file IS the entrypoint)",
            "reachable": reachable.iter().map(|s| row(s)).collect::<Vec<_>>(),
            "unreachable": unreachable.iter().map(|s| row(s)).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    println!(
        "reachable from {requested}: {} public function(s) reachable, {} with no static path",
        reachable.len(),
        unreachable.len()
    );
    for s in &reachable {
        println!("  reachable    {}  {}:{}", s.name, s.file, s.line);
    }
    for s in &unreachable {
        println!("  unreachable  {}  {}:{}", s.name, s.file, s.line);
    }

    Ok(())
}

/// The project root symbol queries scan: the nearest ancestor holding `.vfs`
/// or `.git`, else the CWD itself.
///
/// Symbol facts come from sources, so an un-`init`-ed tree is answerable; the
/// walk only exists so a query run from a subdirectory reports repo-relative
/// paths consistent with the graph's.
fn resolve_project_root_for_symbol_queries(cwd: &std::path::Path) -> std::path::PathBuf {
    for ancestor in cwd.ancestors() {
        if ancestor.join(".vfs").is_dir() || ancestor.join(".git").exists() {
            return ancestor.to_path_buf();
        }
    }
    cwd.to_path_buf()
}

/// `hilo graph rule-check <name>` — execute a named rule against the graph.
pub fn run_rule_check(name: &str) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let Some(graph_db) = resolve_graph_db_path(&cwd) else {
        anyhow::bail!("No graph data. Run `hilo graph warm` first.");
    };

    let manifest = load_manifest()?;

    let query_rule = manifest
        .rules
        .iter()
        .find(|r| r.name == name)
        .ok_or_else(|| {
            let available: Vec<&str> = manifest.rules.iter().map(|r| r.name.as_str()).collect();
            anyhow::anyhow!(
                "Rule '{}' not found in manifest. Available: {}",
                name,
                available.join(", ")
            )
        })?;

    let rule = hilo_graph::Rule {
        name: query_rule.name.clone(),
        description: query_rule.description.clone(),
        query: query_rule.query.clone(),
    };

    let graph_db_str = graph_db.to_str().unwrap_or(".vfs/graph/graph.db");
    let graph =
        GraphDB::open_read_only(graph_db_str).context("failed to open DuckDB graph database")?;

    match hilo_graph::RuleEngine::check(graph.conn(), &rule) {
        Ok(result) => {
            if result.matches.is_empty() {
                println!("No matches for rule '{}'.", name);
            } else {
                println!("Rule '{}' — {} match(es):", name, result.total);
                for row in &result.matches {
                    println!("  {}", row.join(" | "));
                }
            }
            Ok(())
        }
        Err(err) => {
            // Return structured error — never panic.
            anyhow::bail!("Rule '{}' failed: {}", err.rule, err.error);
        }
    }
}

/// `hilo graph clean` — delete the cached dependency graph.
///
/// Removes `.vfs/graph/edges.jsonl`, `.vfs/graph/graph.db`, the
/// `.parse_cache.json` per-file parse cache, the `.symbols_cache.json`
/// semantic symbol cache, and the `.last_warm` marker so the next `warm` (or
/// JIT parse) rebuilds the graph from scratch. Use this after
/// crate renames or file moves leave stale edges in the cache (e.g.
/// `warpfs-*` entries after the rename to `hilo-*`).
pub fn run_clean() -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let removed = clean_graph_dir(&cwd)?;
    if removed == 0 {
        println!(
            "Graph cache already clean ({})",
            cwd.join(".vfs").join("graph").display()
        );
    } else {
        println!(
            "Graph cache cleaned ({removed} file(s) removed). Run `hilo graph warm` to rebuild."
        );
    }
    Ok(())
}

/// REV-WARPFS-8: `hilo graph gc` — remove exact-duplicate rows from
/// `.vfs/graph/edges.jsonl` in the current project.
///
/// The dedup mechanics live in [`hilo_metadata::inventory::gc_edges`] (same
/// `(from, to, rel, provenance)` identity as dedup-on-append, atomic
/// temp-file + rename swap under the advisory edges lock). This wrapper
/// owns the reporting: removed counts, the stale-cache rebuild hint, and
/// the not-a-project guard.
pub fn run_gc() -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine the current directory")?;
    let edges_jsonl = cwd.join(".vfs").join("graph").join("edges.jsonl");
    let (before, after, removed) = hilo_metadata::inventory::gc_edges(&edges_jsonl)
        .with_context(|| format!("failed to gc {}", edges_jsonl.display()))?;
    if !edges_jsonl.exists() {
        println!(
            "No edges inventory at {} — nothing to gc. Run `hilo graph warm` first.",
            edges_jsonl.display()
        );
        return Ok(());
    }
    if removed == 0 {
        println!("edges.jsonl already clean: {after} rows, 0 duplicates removed.");
        return Ok(());
    }
    println!("gc: removed {removed} duplicate row(s) ({before} -> {after} rows).");
    println!("Run `hilo graph warm` to rebuild the DuckDB cache from the compacted file.");
    Ok(())
}

/// Remove the graph cache files under `cwd/.vfs/graph/`; returns the number
/// of files removed. Missing files are not an error.
fn clean_graph_dir(cwd: &Path) -> Result<usize> {
    let graph_dir = cwd.join(".vfs").join("graph");
    let mut removed = 0;
    for name in [
        "edges.jsonl",
        "graph.db",
        ".parse_cache.json",
        SYMBOL_CACHE_FILE,
        ".last_warm",
        COVERAGE_LEDGER,
    ] {
        let path = graph_dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                println!("removed {}", path.display());
                removed += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(
                    anyhow::Error::new(e).context(format!("failed to remove {}", path.display()))
                )
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // REV-WARPFS-12: a search hit that is a graph node must be distinguishable
    // from a real file path, so an agent never tries to open `pkg:serde`.
    #[test]
    fn pseudo_node_kind_labels_nodes_not_paths() {
        assert_eq!(pseudo_node_kind("pkg:serde"), Some("pkg"));
        assert_eq!(pseudo_node_kind("type:Connection"), Some("type"));
        assert_eq!(pseudo_node_kind("iface:Store"), Some("iface"));
        assert_eq!(pseudo_node_kind("sys:metacall"), Some("sys"));
        assert_eq!(pseudo_node_kind("src/main.rs"), None);
        assert_eq!(pseudo_node_kind("hilo-cli/src/commands/graph.rs"), None);
        // A real file whose NAME merely starts with a kind word stays a file.
        assert_eq!(pseudo_node_kind("pkg_helpers.py"), None);
        assert_eq!(pseudo_node_kind("types/index.ts"), None);
    }
    use tempfile::TempDir;

    /// Block until the wall clock is at least one second past `mtime`, so a
    /// subsequent write is guaranteed to carry a strictly newer stat identity
    /// even on filesystems whose mtime resolution is a whole second. Bounded so
    /// a bizarre clock can never hang the suite.
    fn wait_past_mtime_tick(mtime: std::time::SystemTime) {
        const ONE_SEC: std::time::Duration = std::time::Duration::from_secs(1);
        for _ in 0..100 {
            match std::time::SystemTime::now().duration_since(mtime) {
                Ok(elapsed) if elapsed >= ONE_SEC => return,
                _ => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    }

    /// GAP-085: a prefix that is neither a directory on disk nor named by the
    /// graph is an unknown prefix — classifiable without DuckDB, so the
    /// command can fail loudly before it queries anything.
    #[test]
    fn classify_empty_module_unknown_prefix() {
        let dir = TempDir::new().unwrap();

        assert_eq!(
            classify_empty_module(dir.path(), "no/such/dir"),
            EmptyModule::UnknownPrefix
        );

        let err = unknown_module_error("no/such/dir");
        assert!(
            err.to_string().contains("no/such/dir"),
            "error must name the prefix, got: {err}"
        );
    }

    /// GAP-085: a real directory with no warmed graph entries is NOT an
    /// unknown prefix — the directory itself is not an error, it just has no
    /// coverage yet.
    #[test]
    fn classify_empty_module_uncovered_directory() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src").join("nested")).unwrap();

        assert_eq!(
            classify_empty_module(dir.path(), "src"),
            EmptyModule::UncoveredDirectory
        );
        assert_eq!(
            classify_empty_module(dir.path(), "src/nested"),
            EmptyModule::UncoveredDirectory
        );
        // The root itself is a directory too — never classified as unknown.
        assert_eq!(
            classify_empty_module(dir.path(), "."),
            EmptyModule::UncoveredDirectory
        );
    }

    // ── DF-WARPFS-133: absolute-path subject resolution ────────────────────

    /// An absolute path under the project root resolves to its repo-relative
    /// form — the exact shape an agent browsing the FUSE mount (or holding an
    /// absolute reference) passes. This is AC1.
    #[test]
    fn normalize_subject_absolute_path_inside_root_resolves() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src").join("lib.rs"), "fn main() {}\n").unwrap();

        let abs = root
            .join("src")
            .join("lib.rs")
            .to_string_lossy()
            .into_owned();
        let rel = normalize_subject_at(&root, &root, &abs).unwrap();
        assert_eq!(rel, "src/lib.rs");
    }

    /// A relative path still resolves exactly as before (AC2): when the CWD
    /// is the project root, a relative subject is a no-op; a relative subject
    /// that does not exist relative to the CWD passes through unchanged so
    /// the graph layer can try it against the root.
    #[test]
    fn normalize_subject_relative_path_unchanged() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src").join("lib.rs"), "fn main() {}\n").unwrap();

        // Existing file, CWD == root → resolves to the same relative form.
        assert_eq!(
            normalize_subject_at(&root, &root, "src/lib.rs").unwrap(),
            "src/lib.rs"
        );
        // Non-existent file → passes through unchanged (DF-WARPFS-55).
        assert_eq!(
            normalize_subject_at(&root, &root, "src/nonexistent.rs").unwrap(),
            "src/nonexistent.rs"
        );
    }

    /// An absolute path OUTSIDE the project root is an error, not a silent
    /// empty answer.
    #[test]
    fn normalize_subject_absolute_path_outside_root_errors() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        fs::write(outside_root.join("other.rs"), "fn main() {}\n").unwrap();

        let abs = outside_root.join("other.rs").to_string_lossy().into_owned();
        let err = normalize_subject_at(&root, &root, &abs).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("outside the project root"),
            "error should say the path is outside the root, got: {msg}"
        );
        assert!(
            msg.contains("other.rs"),
            "error should name the offending path, got: {msg}"
        );
    }

    /// A nonexistent absolute path under the root still resolves lexically,
    /// so a later "not in the graph" error names the resolved relative path.
    #[test]
    fn normalize_subject_nonexistent_absolute_inside_root_resolves_lexically() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        let abs = root
            .join("src")
            .join("missing.rs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            normalize_subject_at(&root, &root, &abs).unwrap(),
            "src/missing.rs"
        );
    }

    /// Leading `./`, `..` components and trailing slashes are normalized away.
    #[test]
    fn normalize_subject_normalizes_dot_components_and_trailing_slash() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src").join("lib.rs"), "fn main() {}\n").unwrap();

        // Trailing slash on a file path.
        let trailing = format!("{}/src/lib.rs/", root.display());
        assert_eq!(
            normalize_subject_at(&root, &root, &trailing).unwrap(),
            "src/lib.rs"
        );
        // `./` component inside an absolute path.
        let dot = format!("{}/src/./lib.rs", root.display());
        assert_eq!(
            normalize_subject_at(&root, &root, &dot).unwrap(),
            "src/lib.rs"
        );
        // `../` component inside an absolute path.
        let parent = format!("{}/src/../src/lib.rs", root.display());
        assert_eq!(
            normalize_subject_at(&root, &root, &parent).unwrap(),
            "src/lib.rs"
        );
    }

    // ch:trace row=DF-WARPFS-161 spec=none:board-acceptance wave=none:serial test=hilo-cli/src/commands/graph.rs::graph_query_root_prefers_nested_project_boundary doc=none:no-doc-change prompt=/home/kara/.hermes/scratch/warpfs-foreman-2026-10-31-13-15-07/DF-WARPFS-161-brief.txt evidence=hilo-cli/src/commands/graph.rs::graph_query_root_tests witness=none:local-test verdict=none:worker-pending commit=none:self-referential-hash memory=none:worker-no-write
    #[test]
    fn graph_query_root_prefers_nested_project_boundary() {
        let outer = TempDir::new().unwrap();
        let inner = outer.path().join("inner");
        let cwd = inner.join("src").join("nested");
        fs::create_dir_all(&cwd).unwrap();

        // The ancestor cache and malformed ancestor manifest must be ignored.
        fs::create_dir_all(outer.path().join(".vfs").join("graph")).unwrap();
        fs::write(
            outer.path().join(".vfs").join("manifest.yaml"),
            "not: [valid",
        )
        .unwrap();
        fs::write(
            outer.path().join(".vfs").join("graph").join("graph.db"),
            "outer cache",
        )
        .unwrap();
        fs::create_dir_all(inner.join(".vfs")).unwrap();
        fs::write(
            inner.join(".vfs").join("manifest.yaml"),
            "project:\n  name: inner\n",
        )
        .unwrap();

        let (cold_root, cold_db) = resolve_graph_query_root(&cwd);
        assert_eq!(cold_root, inner);
        assert_eq!(cold_db, inner.join(".vfs").join("graph").join("graph.db"));
        assert!(
            !cold_db.exists(),
            "cold inner project must not inherit outer cache"
        );

        fs::create_dir_all(inner.join(".vfs").join("graph")).unwrap();
        fs::write(
            inner.join(".vfs").join("graph").join("graph.db"),
            "inner cache",
        )
        .unwrap();
        let (warm_root, warm_db) = resolve_graph_query_root(&cwd);
        assert_eq!(warm_root, inner);
        assert_eq!(warm_db, inner.join(".vfs").join("graph").join("graph.db"));
    }

    #[test]
    fn graph_query_root_bare_subdirectory_uses_containing_project() {
        let project = TempDir::new().unwrap();
        let cwd = project.path().join("src").join("nested");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(project.path().join(".vfs")).unwrap();
        fs::write(
            project.path().join(".vfs").join("manifest.yaml"),
            "project:\n  name: project\n",
        )
        .unwrap();
        fs::create_dir_all(project.path().join(".vfs").join("graph")).unwrap();
        fs::write(
            project.path().join(".vfs").join("graph").join("graph.db"),
            "project cache",
        )
        .unwrap();

        let (root, db) = resolve_graph_query_root(&cwd);
        assert_eq!(root, project.path());
        assert_eq!(
            db,
            project.path().join(".vfs").join("graph").join("graph.db")
        );
    }

    // ch:trace row=DF-WARPFS-161 spec=none:board-acceptance wave=none:serial test=hilo-cli/src/commands/graph.rs::graph_query_root_garbage_ancestor_manifest_warm_error_names_project doc=none:no-doc-change prompt=/home/kara/.hermes/scratch/warpfs-foreman-2026-10-31-13-15-07/DF-WARPFS-161-brief.txt evidence=hilo-cli/src/commands/graph.rs::graph_query_root_tests witness=none:local-test verdict=none:worker-pending commit=none:self-referential-hash memory=none:worker-no-write
    #[test]
    fn graph_query_root_garbage_ancestor_manifest_warm_error_names_project() {
        // Acceptance DF-WARPFS-161: with a stray, unparseable ancestor
        // manifest present, a fresh nested tree must answer for its OWN
        // project — and when it is not yet warmed, the error must name the
        // cwd project plus the warm hint, never a path relative to the
        // foreign ancestor root.
        let outer = TempDir::new().unwrap();
        let inner = outer.path().join("inner");
        fs::create_dir_all(inner.join("src")).unwrap();
        fs::create_dir_all(outer.path().join(".vfs").join("graph")).unwrap();
        fs::write(
            outer.path().join(".vfs").join("manifest.yaml"),
            "\u{0}\u{1}not utf-8 \u{fffd}",
        )
        .unwrap();
        fs::write(
            outer.path().join(".vfs").join("graph").join("graph.db"),
            "outer cache",
        )
        .unwrap();
        fs::create_dir_all(inner.join(".vfs")).unwrap();
        fs::write(
            inner.join(".vfs").join("manifest.yaml"),
            "project:\n  name: inner\n",
        )
        .unwrap();

        let (root, _db) = resolve_graph_query_root(&inner.join("src"));
        assert_eq!(root, inner);

        let err = require_completed_warm(&root).unwrap_err().to_string();
        assert!(
            err.contains("hilo graph warm"),
            "warm error must carry the warm hint, got: {err}"
        );
        assert!(
            err.contains(&inner.display().to_string()),
            "warm error must name the cwd project root, got: {err}"
        );
    }

    // ch:trace row=QA-WARPFS-029 spec=none:test-only wave=none:serial test=hilo-cli/src/commands/graph.rs::graph_query_root_child_manifest_beats_stray_ancestor_inventory doc=none:no-doc-change witness=none:local-test verdict=none:worker-pending commit=none:self-referential-hash
    #[test]
    fn graph_query_root_child_manifest_beats_stray_ancestor_inventory() {
        // QA-WARPFS-029 class guard, the contract the CLI integration fixtures
        // rely on: a stray ANCESTOR `.vfs/graph/edges.jsonl` (the shape a host
        // leaves in `~/.vfs/`) is what a query adopts when nothing nearer
        // claims it — that leak is why a fixture must own its query root. A
        // project's own manifest is the boundary that outranks it, so a temp
        // project cannot borrow an ancestor's graph. Both arms are asserted so
        // the second one cannot pass vacuously.
        let outer = TempDir::new().unwrap();
        let child = outer.path().join("child");
        let cwd = child.join("src");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(outer.path().join(".vfs").join("graph")).unwrap();
        fs::write(
            outer.path().join(".vfs").join("graph").join("edges.jsonl"),
            "{\"from\":\"a.rs\",\"to\":\"pkg:x\",\"rel\":\"imports\"}\n",
        )
        .unwrap();

        let (leaked_root, leaked_db) = resolve_graph_query_root(&cwd);
        assert_eq!(
            leaked_root,
            outer.path(),
            "premise: with no nearer boundary the stray ancestor inventory IS the query root"
        );
        assert_eq!(
            leaked_db,
            outer.path().join(".vfs").join("graph").join("graph.db")
        );

        fs::create_dir_all(child.join(".vfs")).unwrap();
        fs::write(
            child.join(".vfs").join("manifest.yaml"),
            "project:\n  name: child\n",
        )
        .unwrap();

        let (root, db) = resolve_graph_query_root(&cwd);
        assert_eq!(
            root, child,
            "a project's own manifest must terminate the walk at the project"
        );
        assert_eq!(db, child.join(".vfs").join("graph").join("graph.db"));
    }

    #[test]
    fn normalize_subject_symbol_nodes_pass_through() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sym in [
            "pkg:serde",
            "sys:stdio.h",
            "std:fs",
            "external:other:src/lib.rs",
            "file:src/lib.rs",
        ] {
            assert_eq!(normalize_subject_at(&root, &root, sym).unwrap(), sym);
        }
    }

    #[test]
    fn clean_removes_graph_cache() {
        let dir = TempDir::new().unwrap();
        let graph_dir = dir.path().join(".vfs").join("graph");
        fs::create_dir_all(&graph_dir).unwrap();
        for name in [
            "edges.jsonl",
            "graph.db",
            ".parse_cache.json",
            SYMBOL_CACHE_FILE,
            ".last_warm",
            COVERAGE_LEDGER,
        ] {
            fs::write(graph_dir.join(name), "stale").unwrap();
        }

        let removed = clean_graph_dir(dir.path()).unwrap();
        assert_eq!(removed, 6);
        assert!(!graph_dir.join("edges.jsonl").exists());
        assert!(!graph_dir.join("graph.db").exists());
        assert!(!graph_dir.join(".parse_cache.json").exists());
        assert!(!graph_dir.join(SYMBOL_CACHE_FILE).exists());
        assert!(!graph_dir.join(".last_warm").exists());
        assert!(!graph_dir.join(COVERAGE_LEDGER).exists());

        // Second run: nothing to remove, not an error.
        let removed = clean_graph_dir(dir.path()).unwrap();
        assert_eq!(removed, 0);
    }

    #[test]
    fn symbol_cache_indexes_documentation_vocabulary() {
        let root = TempDir::new().unwrap();
        let graph_dir = root.path().join(".vfs").join("graph");
        let src_dir = root.path().join("src");
        fs::create_dir_all(&graph_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            src_dir.join("documented.rs"),
            "//! Routes an expired alarm through the EventEngine fast path.\npub fn f() {}\n",
        )
        .unwrap();
        fs::write(src_dir.join("silent.rs"), "pub fn g() {}\n").unwrap();

        let graph = GraphDB::open(graph_dir.join("graph.db").to_str().unwrap()).unwrap();
        graph
            .insert_edges(&[Edge::new("src/documented.rs", "src/silent.rs", "imports")])
            .unwrap();

        let load = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        let docs = load.index_doc.get("src/documented.rs").unwrap();
        assert!(
            docs.iter().any(|t| t == "expired") && docs.iter().any(|t| t == "engine"),
            "documentation vocabulary must be cached: {docs:?}"
        );
        assert!(
            load.index_doc.get("src/silent.rs").unwrap().is_empty(),
            "a file without comments contributes no documentation tokens"
        );
    }

    #[test]
    fn symbol_cache_serializes_and_invalidates_on_content_and_version() {
        let root = TempDir::new().unwrap();
        let graph_dir = root.path().join(".vfs").join("graph");
        let src_dir = root.path().join("src");
        fs::create_dir_all(&graph_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        let source_path = src_dir.join("plain.rs");
        let first_source = "pub fn CachedNeedle() {}\n";
        let second_source = "pub fn MutantNeedle() {}\n";
        assert_eq!(
            first_source.len(),
            second_source.len(),
            "fixture must prove content-derived invalidation at equal size"
        );
        fs::write(&source_path, first_source).unwrap();
        fs::write(src_dir.join("dep.rs"), "pub fn Dependency() {}\n").unwrap();

        let graph_path = graph_dir.join("graph.db");
        let graph = GraphDB::open(graph_path.to_str().unwrap()).unwrap();
        graph
            .insert_edges(&[Edge::new("src/plain.rs", "src/dep.rs", "imports")])
            .unwrap();

        let first = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(first.rebuilt, "first load must build the cache");
        assert_eq!(
            first.symbols.get("src/plain.rs").unwrap(),
            &vec!["CachedNeedle".to_string()]
        );

        let raw = fs::read(symbol_cache_path(root.path())).unwrap();
        let persisted: PersistedSymbolCache = serde_json::from_slice(&raw).unwrap();
        assert_eq!(persisted.version, SYMBOL_CACHE_VERSION);
        assert_eq!(
            persisted.root,
            root.path().canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(persisted.symbols, first.symbols);
        let first_fingerprint = persisted.fingerprint;

        let hit = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(!hit.rebuilt, "unchanged second load must reuse the cache");
        assert_eq!(hit.symbols, first.symbols);

        fs::write(&source_path, second_source).unwrap();
        let changed = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(changed.rebuilt, "same-size source edit must rebuild");
        assert_eq!(
            changed.symbols.get("src/plain.rs").unwrap(),
            &vec!["MutantNeedle".to_string()]
        );
        assert!(
            !changed
                .symbols
                .get("src/plain.rs")
                .unwrap()
                .iter()
                .any(|name| name == "CachedNeedle"),
            "stale symbols must not survive a content change"
        );
        let changed_raw = fs::read(symbol_cache_path(root.path())).unwrap();
        let mut changed_doc: PersistedSymbolCache = serde_json::from_slice(&changed_raw).unwrap();
        assert_ne!(changed_doc.fingerprint, first_fingerprint);

        changed_doc.version = 0;
        fs::write(
            symbol_cache_path(root.path()),
            serde_json::to_vec(&changed_doc).unwrap(),
        )
        .unwrap();
        let wrong_version = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(wrong_version.rebuilt, "wrong cache version must rebuild");
        let repaired: PersistedSymbolCache =
            serde_json::from_slice(&fs::read(symbol_cache_path(root.path())).unwrap()).unwrap();
        assert_eq!(repaired.version, SYMBOL_CACHE_VERSION);

        let temp_files = fs::read_dir(&graph_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".symbols_cache.json.tmp")
            })
            .count();
        assert_eq!(temp_files, 0, "atomic publish must leave no temp file");
    }

    /// Build a two-file project whose only edge makes both files corpus
    /// documents, returning the root and its graph.
    fn symbol_cache_two_file_fixture() -> (TempDir, GraphDB) {
        let root = TempDir::new().unwrap();
        let graph_dir = root.path().join(".vfs").join("graph");
        let src_dir = root.path().join("src");
        fs::create_dir_all(&graph_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("plain.rs"), "pub fn CachedNeedle() {}\n").unwrap();
        fs::write(src_dir.join("dep.rs"), "pub fn Dependency() {}\n").unwrap();
        let graph = GraphDB::open(graph_dir.join("graph.db").to_str().unwrap()).unwrap();
        graph
            .insert_edges(&[Edge::new("src/plain.rs", "src/dep.rs", "imports")])
            .unwrap();
        (root, graph)
    }

    /// PERF-014: persisted build-dir endpoints never join the symbol corpus.
    ///
    /// `graph.db` keeps every edge endpoint it ever saw, so a repo that
    /// compiled even once carries thousands of `target/` / `target-local/`
    /// paths. Building the symbol cache used to read every one of them off
    /// disk, which is most of why `graph search` was ~18x slower than the
    /// same search over real sources. The prune must be component-wise: a
    /// source whose NAME contains `target` (`src/targeting.rs`) stays.
    #[test]
    fn perf014_symbol_corpus_excludes_build_dir_paths() {
        let root = TempDir::new().unwrap();
        let graph_dir = root.path().join(".vfs").join("graph");
        fs::create_dir_all(&graph_dir).unwrap();
        let corpus = [
            "src/real.rs",
            "src/targeting.rs",
            "target-local/debug/build/x/out/generated.rs",
            "crates/a/target/debug/generated.rs",
            "web/node_modules/pkg/index.js",
        ];
        for rel in corpus {
            let full = root.path().join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, "pub fn Generated() {}\n").unwrap();
        }
        // A zero-edge file the parse cache knows about, inside and outside a
        // build tree.
        for rel in ["src/zero_edge.rs", "target-local/zero_edge.rs"] {
            let full = root.path().join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, "pub fn ZeroEdge() {}\n").unwrap();
        }
        let graph = GraphDB::open(graph_dir.join("graph.db").to_str().unwrap()).unwrap();
        graph
            .insert_edges(&[
                Edge::new("src/real.rs", "src/targeting.rs", "imports"),
                Edge::new(
                    "target-local/debug/build/x/out/generated.rs",
                    "pkg:serde",
                    "imports",
                ),
                Edge::new("crates/a/target/debug/generated.rs", "pkg:serde", "imports"),
                Edge::new("web/node_modules/pkg/index.js", "pkg:react", "imports"),
            ])
            .unwrap();

        let cache_keys = vec![
            "src/zero_edge.rs".to_string(),
            "target-local/zero_edge.rs".to_string(),
        ];
        let paths = {
            // `symbol_source_paths` judges cache-key existence against the
            // process CWD (warm writes repo-relative keys and the CLI runs at
            // the repo root). This fixture lives in a TempDir, so switch into
            // it for the call and restore on every exit path — the same
            // restore-on-every-path pattern the INV-001 suite uses above.
            let prev_cwd = std::env::current_dir().unwrap();
            std::env::set_current_dir(root.path()).unwrap();
            let res = symbol_source_paths(&graph, &cache_keys);
            std::env::set_current_dir(prev_cwd).unwrap();
            res.unwrap()
        };

        assert!(
            paths.contains(&"src/real.rs".to_string())
                && paths.contains(&"src/targeting.rs".to_string()),
            "real sources must stay in the symbol corpus: {paths:?}"
        );
        assert!(
            paths.contains(&"src/zero_edge.rs".to_string()),
            "a zero-edge source outside a build tree must stay: {paths:?}"
        );
        for pruned in [
            "target-local/debug/build/x/out/generated.rs",
            "crates/a/target/debug/generated.rs",
            "web/node_modules/pkg/index.js",
            "target-local/zero_edge.rs",
        ] {
            assert!(
                !paths.contains(&pruned.to_string()),
                "{pruned} must not be scanned for symbols: {paths:?}"
            );
        }

        // The proven effect, end to end: the persisted cache never records a
        // build-dir key either.
        let load = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(
            load.symbols
                .keys()
                .all(|p| !p.contains("target-local/") && !p.contains("node_modules/")),
            "persisted symbol cache must hold no build-dir key: {:?}",
            load.symbols.keys().collect::<Vec<_>>()
        );
    }

    /// DF-WARPFS-76: an unchanged corpus is validated by `stat` alone. The
    /// proof is that the sources are made UNREADABLE between the two loads
    /// while their stat identity survives — a load that re-scanned would
    /// classify both files as unreadable, change the corpus fingerprint and
    /// rebuild with EMPTY vocabulary. Symbols surviving asserts the fast
    /// path, not a lucky cache hit.
    #[cfg(unix)]
    #[test]
    fn symbol_cache_stat_fast_path_skips_the_rescan() {
        use std::os::unix::fs::PermissionsExt;

        let (root, graph) = symbol_cache_two_file_fixture();
        let first = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(first.rebuilt, "first load must build the cache");
        let paths = ["src/plain.rs", "src/dep.rs"];
        let set_mode = |mode: u32| {
            for rel in paths {
                let path = root.path().join(rel);
                let mut perms = fs::metadata(&path).unwrap().permissions();
                perms.set_mode(mode);
                fs::set_permissions(&path, perms).unwrap();
            }
        };

        set_mode(0o000);
        let cached = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        set_mode(0o644); // let TempDir cleanup recurse again

        assert!(
            !cached.rebuilt,
            "an unchanged corpus must be validated by stat, not by re-reading \
             every source"
        );
        assert_eq!(
            cached.symbols.get("src/plain.rs").unwrap(),
            &vec!["CachedNeedle".to_string()],
            "the persisted vocabulary must survive a stat-only load"
        );
        assert_eq!(cached.symbols, first.symbols);
    }

    /// The fast path may never hide a corpus membership change: a new edge
    /// endpoint is a new document, so the persisted maps cannot be reused.
    #[test]
    fn symbol_cache_rebuilds_when_corpus_membership_changes() {
        let (root, graph) = symbol_cache_two_file_fixture();
        let first = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(first.rebuilt);
        assert!(!first.symbols.contains_key("src/extra.rs"));

        fs::write(
            root.path().join("src/extra.rs"),
            "pub fn ExtraNeedle() {}\n",
        )
        .unwrap();
        graph
            .insert_edges(&[Edge::new("src/dep.rs", "src/extra.rs", "imports")])
            .unwrap();

        let second = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(
            second.rebuilt,
            "a document joining the corpus must invalidate the persisted maps"
        );
        assert_eq!(
            second.symbols.get("src/extra.rs").unwrap(),
            &vec!["ExtraNeedle".to_string()]
        );
    }

    /// A file that MOVES under the scan must never satisfy the fast path: its
    /// recorded identity is `Volatile`, so the next load rescans instead of
    /// trusting terms that may describe neither revision.
    #[test]
    fn symbol_cache_records_volatile_files_as_never_current() {
        let root = TempDir::new().unwrap();
        let src = root.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let path = src.join("plain.rs");
        fs::write(&path, "pub fn CachedNeedle() {}\n").unwrap();

        // Same size, newer mtime: exactly the rewrite the fast path must
        // refuse when the scan could not see one stable revision.
        let opened_at = fs::metadata(&path).unwrap();
        // Filesystems with coarse mtime resolution (1s granularity) can land the
        // rewrite inside the same tick as the original write, which leaves the
        // stat identity unchanged and makes this arm flake. Wait until the wall
        // clock has moved a full second past the opened file's mtime before
        // mutating, so the rewrite is guaranteed to be a strictly newer stat.
        wait_past_mtime_tick(opened_at.modified().unwrap());
        fs::write(&path, "pub fn MutantNeedle() {}\n").unwrap();
        let stat = symbol_file_stat(&path, Some(opened_at));
        assert_eq!(
            stat,
            SymbolFileStat::Volatile,
            "a stat identity that moved under the read must be marked volatile"
        );

        // And a stable file records the fingerprint warm's parse cache uses.
        let opened_at = fs::metadata(&path).unwrap();
        let stable = symbol_file_stat(&path, Some(opened_at));
        assert!(
            matches!(stable, SymbolFileStat::Fingerprint { .. }),
            "an untouched file must record a usable fingerprint, got {stable:?}"
        );
    }

    #[test]
    fn cached_symbols_drive_real_search_and_understand_calls() {
        let root = TempDir::new().unwrap();
        let graph_dir = root.path().join(".vfs").join("graph");
        let src_dir = root.path().join("src");
        fs::create_dir_all(&graph_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("plain.rs"), "pub fn ExactCacheNeedle() {}\n").unwrap();
        fs::write(src_dir.join("dep.rs"), "pub fn Dependency() {}\n").unwrap();

        let graph_path = graph_dir.join("graph.db");
        let graph = GraphDB::open(graph_path.to_str().unwrap()).unwrap();
        graph
            .insert_edges(&[Edge::new("src/plain.rs", "src/dep.rs", "imports")])
            .unwrap();

        let built = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(built.rebuilt);
        drop(built);
        let cached = load_or_build_symbol_cache(root.path(), &graph).unwrap();
        assert!(
            !cached.rebuilt,
            "second process-shaped load must hit disk cache"
        );
        let extract = |path: &str| cached.symbols.get(path).cloned().unwrap_or_default();

        // `root: None` is deliberate: the fixture is outside the process CWD,
        // so only the injected persisted symbols can satisfy this exact name.
        let search_opts = hilo_graph::semantic::SearchOpts {
            limit: 10,
            index_symbols: true,
            root: None,
            extra_documents: Vec::new(),
        };
        let search = hilo_graph::semantic::search_with_symbols(
            &graph,
            "ExactCacheNeedle",
            &search_opts,
            Some(&extract),
        )
        .unwrap();
        assert!(
            search
                .iter()
                .any(|result| result.file_path == "src/plain.rs"),
            "real semantic search must recall the defining file from cached symbols: {search:?}"
        );

        let understood = hilo_graph::signal::understand_with_symbols(
            &graph,
            "ExactCacheNeedle",
            &hilo_graph::signal::SignalOpts::default(),
            Some(&extract),
        )
        .unwrap();
        assert!(
            understood.anchors.iter().any(|path| path == "src/plain.rs"),
            "real understand fallback must anchor via cached symbols: {:?}",
            understood.anchors
        );
    }

    #[test]
    fn glob_matches_exact() {
        assert!(glob_matches("src/main.rs", "src/main.rs"));
        assert!(!glob_matches("src/main.rs", "src/lib.rs"));
    }

    #[test]
    fn glob_matches_wildcard() {
        assert!(glob_matches("src/**/*.rs", "src/auth/login.rs"));
        assert!(glob_matches("src/**/*.rs", "src/main.rs"));
        assert!(!glob_matches("src/**/*.rs", "tests/test_auth.rs"));
    }

    #[test]
    fn glob_matches_suffix() {
        assert!(glob_matches("*.md", "README.md"));
        assert!(glob_matches("*.md", "docs/guide.md"));
        assert!(!glob_matches("*.md", "src/main.rs"));
    }

    #[test]
    fn generate_extensions_empty() {
        let dir = TempDir::new().unwrap();
        let extensions: Vec<hilo_core::manifest::GraphExtension> = vec![];
        let source_files: Vec<PathBuf> = vec![];
        let edges = generate_extension_edges(&extensions, &source_files, dir.path());
        assert!(edges.is_empty());
    }

    #[test]
    fn generate_extensions_single_pattern() {
        let dir = TempDir::new().unwrap();
        // Create some dummy files
        let docs_dir = dir.path().join("docs");
        fs::create_dir_all(&docs_dir).unwrap();
        fs::write(docs_dir.join("guide.md"), "# Guide").unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("main.rs"), "fn main() {}").unwrap();

        let extensions = vec![hilo_core::manifest::GraphExtension {
            name: "docs".to_string(),
            pattern: "docs/**/*.md → src/**/*.rs".to_string(),
            relation: "documented_by".to_string(),
        }];

        let source_files = vec![docs_dir.join("guide.md"), src_dir.join("main.rs")];

        let edges = generate_extension_edges(&extensions, &source_files, dir.path());
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].from, "docs/guide.md");
        assert_eq!(edges[0].to, "src/main.rs");
        assert_eq!(edges[0].rel, "documented_by");
    }

    #[test]
    fn generate_extensions_no_match() {
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("main.rs"), "fn main() {}").unwrap();

        let extensions = vec![hilo_core::manifest::GraphExtension {
            name: "docs".to_string(),
            pattern: "docs/**/*.md → src/**/*.rs".to_string(),
            relation: "documented_by".to_string(),
        }];

        // No docs/ files exist — from-glob matches nothing
        let source_files = vec![src_dir.join("main.rs")];
        let edges = generate_extension_edges(&extensions, &source_files, dir.path());
        assert!(edges.is_empty());
    }

    #[test]
    fn generate_extensions_self_edge_skipped() {
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("lib.rs"), "pub fn x() {}").unwrap();

        // Pattern matches same file against itself — should skip
        let extensions = vec![hilo_core::manifest::GraphExtension {
            name: "self-ref".to_string(),
            pattern: "src/lib.rs → src/lib.rs".to_string(),
            relation: "tests".to_string(),
        }];

        let source_files = vec![src_dir.join("lib.rs")];
        let edges = generate_extension_edges(&extensions, &source_files, dir.path());
        assert!(edges.is_empty(), "self-edges should be skipped");
    }

    #[test]
    fn generate_extensions_multi_pattern() {
        let dir = TempDir::new().unwrap();
        let docs_dir = dir.path().join("docs");
        fs::create_dir_all(&docs_dir).unwrap();
        fs::write(docs_dir.join("api.md"), "# API").unwrap();
        fs::write(docs_dir.join("guide.md"), "# Guide").unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("main.rs"), "fn main() {}").unwrap();
        fs::write(src_dir.join("lib.rs"), "pub fn x() {}").unwrap();

        let extensions = vec![hilo_core::manifest::GraphExtension {
            name: "docs".to_string(),
            pattern: "docs/**/*.md → src/**/*.rs".to_string(),
            relation: "documented_by".to_string(),
        }];

        let source_files = vec![
            docs_dir.join("api.md"),
            docs_dir.join("guide.md"),
            src_dir.join("main.rs"),
            src_dir.join("lib.rs"),
        ];

        let edges = generate_extension_edges(&extensions, &source_files, dir.path());
        // 2 docs × 2 src = 4 edges
        assert_eq!(edges.len(), 4);
        // All should have the documented_by relation
        assert!(edges.iter().all(|e| e.rel == "documented_by"));
    }

    // ======================================================================
    // PERF-005: discovery exclusion contract
    // ======================================================================

    /// Every dependency/cache tree that must be pruned by default.
    const PRUNE_FIXTURE_DIRS: &[&str] = &[
        "go/pkg/mod",
        "vendor",
        "node_modules",
        "venv",
        ".venv",
        "site-packages",
        "target",
        ".cache",
        ".rustup",
        ".npm",
    ];

    /// Build the full exclusion fixture: a source file inside every pruned
    /// tree, plus control files in ordinary directories.
    fn build_prune_fixture(root: &Path) -> Vec<PathBuf> {
        use std::fs;
        let excluded_sources = [
            "go/pkg/mod/github.com/some/module@v1.0.0/lib.go",
            "vendor/github.com/dep/dep.go",
            "node_modules/pkg/index.js",
            "venv/lib/mod.py",
            ".venv/lib/mod.py",
            "site-packages/pkg/mod.py",
            "target/debug/build.rs",
            ".cache/toolgen/out.rs",
            ".rustup/toolchains/stable-x86_64/lib/rustlib.rs",
            ".npm/_cacache/entry.js",
        ];
        for rel in excluded_sources {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "fn placeholder() {}\n").unwrap();
        }
        let controls = ["src/main.rs", "src/lib.rs", "cmd/server/main.go"];
        for rel in controls {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "fn placeholder() {}\n").unwrap();
        }
        let mut all: Vec<PathBuf> = excluded_sources
            .iter()
            .chain(controls.iter())
            .map(|r| root.join(r))
            .collect();
        all.sort();
        all
    }

    fn rels_of(root: &Path, found: &[PathBuf]) -> Vec<String> {
        let mut v: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        v.sort();
        v
    }

    fn contains_component(rel: &str, name: &str) -> bool {
        rel.split('/').any(|c| c == name)
    }

    #[test]
    fn entry_excluded_covers_full_prune_contract() {
        // Full default-prune list, by name.
        for name in [
            "target",
            "node_modules",
            "vendor",
            "__pycache__",
            "venv",
            ".venv",
            "site-packages",
            ".cache",
            ".rustup",
            ".npm",
        ] {
            assert!(
                entry_excluded(name, name),
                "{name} must be excluded by default"
            );
        }
        // Hidden entries (dot dirs/files) stay excluded.
        assert!(entry_excluded(".hidden", ".hidden"));
        assert!(entry_excluded(".config/app.rs", ".config"));
        // Go module cache as a path suffix (directory level — children are
        // never visited because the walk prunes the dir first).
        assert!(entry_excluded("go/pkg/mod", GO_PKG_MOD));
        assert!(entry_excluded("tools/go/pkg/mod", "mod"));
        // Boundary: a sibling like `go/pkg/mod-alt` is NOT the module cache.
        assert!(!entry_excluded("go/pkg/mod-alt/x.go", "x.go"));
        // Ordinary entries stay included.
        assert!(!entry_excluded("src", "src"));
        assert!(!entry_excluded("src/main.rs", "main.rs"));
        assert!(!entry_excluded("cmd/server/main.go", "main.go"));
        // `go` and `go/pkg` themselves stay walkable (only `go/pkg/mod`).
        assert!(!entry_excluded("go", "go"));
        assert!(!entry_excluded("go/pkg", "pkg"));
    }

    #[test]
    fn include_boundary_checks_do_not_leak_between_prefixes() {
        let inc = vec!["vendor/critical".to_string()];
        assert!(is_included("vendor/critical", &inc));
        assert!(is_included("vendor/critical/a.rs", &inc));
        assert!(
            !is_included("vendor/critical2", &inc),
            "prefix must respect path boundaries"
        );
        assert!(!is_included("vendor/other", &inc));
        assert!(is_include_ancestor("vendor", &inc));
        assert!(
            !is_include_ancestor("vendor2", &inc),
            "prefix must respect path boundaries"
        );
        // Sibling inside an excluded parent stays gated by in_excluded_tree.
        let inc2 = vec!["go/pkg/mod/github.com/keep/keep@v1.0.0".to_string()];
        assert!(is_included("go/pkg/mod/github.com/keep/keep@v1.0.0", &inc2));
        assert!(!is_included("go/pkg/mod/github.com/other/x@v1.0.0", &inc2));
    }

    #[test]
    fn discovery_reports_supported_exclusions_by_category() {
        let dir = TempDir::new().unwrap();
        build_prune_fixture(dir.path());

        // A hidden source is reportable, while ordinary files are not.
        fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/secret.rs"), "fn secret() {}\n").unwrap();
        fs::write(dir.path().join("vendor/README.txt"), "documentation\n").unwrap();
        fs::write(dir.path().join("vendor/asset.bin"), [0_u8, 1, 2]).unwrap();

        let mut found = Vec::new();
        let mut exclusions = ExclusionReport::default();
        collect_source_files(
            dir.path(),
            Path::new(""),
            None,
            &[],
            &mut found,
            &mut exclusions,
        )
        .unwrap();

        assert_eq!(exclusions.counts.get("go/pkg/mod"), Some(&1));
        assert_eq!(exclusions.counts.get("vendor"), Some(&1));
        assert_eq!(exclusions.counts.get("node_modules"), Some(&1));
        assert_eq!(exclusions.counts.get("virtualenv/cache"), Some(&2));
        assert_eq!(exclusions.counts.get("dependency/cache"), Some(&1));
        assert_eq!(exclusions.counts.get("hidden"), Some(&5));
        assert_eq!(exclusions.counts.values().sum::<usize>(), 11);
        assert!(!exclusions.counts.contains_key("README.txt"));
        assert!(!exclusions.counts.contains_key("asset.bin"));
    }

    #[test]
    fn discovery_prunes_all_dependency_trees_by_default() {
        let dir = TempDir::new().unwrap();
        build_prune_fixture(dir.path());

        let mut found = Vec::new();
        let mut exclusions = ExclusionReport::default();
        collect_source_files(
            dir.path(),
            Path::new(""),
            None,
            &[],
            &mut found,
            &mut exclusions,
        )
        .unwrap();
        let found = rels_of(dir.path(), &found);

        assert!(
            found.contains(&"src/main.rs".to_string()),
            "control file missing: {found:?}"
        );
        assert!(
            found.contains(&"cmd/server/main.go".to_string()),
            "ordinary go/ paths must stay walkable: {found:?}"
        );
        for name in PRUNE_FIXTURE_DIRS {
            let leaked: Vec<&String> = found
                .iter()
                .filter(|r| contains_component(r, name.trim_start_matches("go/pkg/")))
                .collect();
            // `go/pkg/mod` is a suffix rule, checked separately below.
            if *name == "go/pkg/mod" {
                assert!(
                    !found.iter().any(|r| r.contains("go/pkg/mod")),
                    "go/pkg/mod leaked: {found:?}"
                );
                continue;
            }
            assert!(
                leaked.is_empty(),
                "{name} leaked into discovery: {leaked:?}"
            );
        }
        assert_eq!(
            found,
            vec!["cmd/server/main.go", "src/lib.rs", "src/main.rs"]
        );
    }

    /// DF-WARPFS-75: `.h` is a source extension, so discovery must collect
    /// headers instead of pruning them at the `Language::from_path` gate.
    /// Before the fix the fixture below discovered ONLY `src/rax.c` — the
    /// header never reached the parser, so no edge could be sourced at it.
    #[test]
    fn discovery_includes_c_headers() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/rax.h"), "int raxSize(void);\n").unwrap();
        fs::write(
            dir.path().join("src/rax.c"),
            "#include \"rax.h\"\nint raxSize(void) { return 0; }\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/hpp_lookalike.hpp"), "// c++ header\n").unwrap();

        let mut found = Vec::new();
        let mut exclusions = ExclusionReport::default();
        collect_source_files(
            dir.path(),
            Path::new(""),
            None,
            &[],
            &mut found,
            &mut exclusions,
        )
        .unwrap();
        let found = rels_of(dir.path(), &found);

        assert!(
            found.contains(&"src/rax.h".to_string()),
            "a C header must be discovered, not pruned: {found:?}"
        );
        assert!(
            found.contains(&"src/rax.c".to_string()),
            "C sources are unaffected: {found:?}"
        );
        assert!(
            found.contains(&"src/hpp_lookalike.hpp".to_string()),
            "the C++ header extension stays supported: {found:?}"
        );
    }

    #[test]
    fn discovery_include_override_reopens_one_path_only() {
        let dir = TempDir::new().unwrap();
        build_prune_fixture(dir.path());

        // Re-include exactly one vendored path; everything else stays out.
        let include_paths = vec!["vendor/critical".to_string()];
        let keep = dir.path().join("vendor/critical");
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("vendored.rs"), "fn vendored() {}\n").unwrap();
        std::fs::write(dir.path().join("vendor/other.rs"), "fn other() {}\n").unwrap();

        let mut found = Vec::new();
        let mut exclusions = ExclusionReport::default();
        collect_source_files(
            dir.path(),
            Path::new(""),
            None,
            &include_paths,
            &mut found,
            &mut exclusions,
        )
        .unwrap();
        let found = rels_of(dir.path(), &found);

        assert!(
            found.contains(&"vendor/critical/vendored.rs".to_string()),
            "explicitly re-included path must be discovered: {found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|r| r.starts_with("vendor/") && r != "vendor/critical/vendored.rs"),
            "no other vendored path may leak in: {found:?}"
        );
        assert!(
            !found.iter().any(|r| contains_component(r, "node_modules")),
            "unrelated excluded trees stay pruned: {found:?}"
        );
        assert_eq!(exclusions.counts.get("vendor"), Some(&2));
        assert_eq!(exclusions.counts.values().sum::<usize>(), 11);
        assert!(found.contains(&"src/main.rs".to_string()));
    }

    #[test]
    fn discovery_include_override_can_reopen_a_go_module() {
        let dir = TempDir::new().unwrap();
        build_prune_fixture(dir.path());

        let include_paths = vec!["go/pkg/mod/github.com/keep/keep@v1.0.0".to_string()];
        let keep = dir.path().join("go/pkg/mod/github.com/keep/keep@v1.0.0");
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("keep.go"), "package keep\n").unwrap();

        let mut found = Vec::new();
        let mut exclusions = ExclusionReport::default();
        collect_source_files(
            dir.path(),
            Path::new(""),
            None,
            &include_paths,
            &mut found,
            &mut exclusions,
        )
        .unwrap();
        let found = rels_of(dir.path(), &found);

        assert!(
            found.contains(&"go/pkg/mod/github.com/keep/keep@v1.0.0/keep.go".to_string()),
            "re-included module must be discovered: {found:?}"
        );
        assert!(
            found
                .iter()
                .filter(|r| r.contains("go/pkg/mod"))
                .all(|r| r.starts_with("go/pkg/mod/github.com/keep/keep@v1.0.0/")),
            "only the re-included module may leak: {found:?}"
        );
        assert_eq!(exclusions.counts.get("go/pkg/mod"), Some(&1));
        assert_eq!(exclusions.counts.values().sum::<usize>(), 10);
    }

    // ======================================================================
    // PERF-005: command-level HOME guard (injectable root + HOME)
    // ======================================================================

    fn no_manifest(_root: &Path) -> Result<hilo_core::manifest::Manifest> {
        anyhow::bail!("no manifest in fixture")
    }

    /// GAP-086: warm requires a project root, so every fixture that expects
    /// warm to proceed must look like a project. Writes the manifest `hilo
    /// init` produces (`.vfs/manifest.yaml`) and lets the code under test
    /// create the rest of the `.vfs/` layout.
    fn write_fixture_manifest(root: &Path) {
        std::fs::create_dir_all(root.join(".vfs")).unwrap();
        std::fs::write(
            root.join(".vfs").join("manifest.yaml"),
            "version: 2\nproject:\n  name: fixture\n",
        )
        .unwrap();
    }

    /// Warm a fixture project that already has a manifest on disk.
    fn warm_project_fixture(
        root: &Path,
        home: &Path,
        load_manifest_fn: &dyn Fn(&Path) -> Result<hilo_core::manifest::Manifest>,
    ) -> Result<()> {
        write_fixture_manifest(root);
        run_warm_in(
            root,
            false,
            None,
            false,
            false,
            Some(home.to_path_buf()),
            load_manifest_fn,
        )
    }

    fn manifest_with_include(paths: &[&str]) -> hilo_core::manifest::Manifest {
        let mut yaml = String::from("project:\n  name: fixture\ngraph:\n  include_paths:\n");
        for p in paths {
            yaml.push_str(&format!("    - {p}\n"));
        }
        hilo_core::manifest::Manifest::parse(&yaml).unwrap()
    }

    /// Parse-cache keys are exactly the rel paths warm discovered and
    /// parsed — the most direct observable for "was this file seen?".
    fn warm_cache_keys(root: &Path) -> Vec<String> {
        let cache_path = root.join(".vfs").join("graph").join(".parse_cache.json");
        let raw = std::fs::read_to_string(&cache_path)
            .unwrap_or_else(|_| panic!("parse cache must exist at {}", cache_path.display()));
        let cache: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap();
        let mut keys: Vec<String> = cache.into_keys().collect();
        keys.sort();
        keys
    }

    /// The persisted edge rows warm appended to `.vfs/graph/edges.jsonl` —
    /// the graph's own record of what it learned, independent of the DuckDB
    /// cache under test.
    fn warmed_edges(root: &Path) -> Vec<Edge> {
        let path = root.join(".vfs").join("graph").join("edges.jsonl");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("edges.jsonl must exist at {}", path.display()));
        raw.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<Edge>(line)
                    .unwrap_or_else(|e| panic!("unparsable edge row {line:?}: {e}"))
            })
            .collect()
    }

    #[test]
    fn warm_refuses_home_root() {
        let home = TempDir::new().unwrap();
        let err = run_warm_in(
            home.path(),
            false,
            None,
            false,
            false,
            Some(home.path().to_path_buf()),
            &no_manifest,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--allow-home"),
            "error must name the flag: {msg}"
        );
        assert!(
            !home.path().join(".vfs").exists(),
            "refused warm must not create state"
        );
    }

    #[test]
    fn warm_allow_home_overrides() {
        let home = TempDir::new().unwrap();
        std::fs::write(home.path().join("keep.rs"), "fn keep() {}\n").unwrap();
        write_fixture_manifest(home.path());

        run_warm_in(
            home.path(),
            false,
            None,
            false,
            true, // --allow-home
            Some(home.path().to_path_buf()),
            &no_manifest,
        )
        .unwrap();
        assert_eq!(warm_cache_keys(home.path()), vec!["keep.rs".to_string()]);
    }

    /// DF-WARPFS-75: a C header is a DOCUMENT — it carries its own
    /// `#include` directives and every one of them is a real edge, so a
    /// header's blast radius is no longer under-counted and transitive C
    /// impact is answerable.
    ///
    /// Fixture (grep truth: `rax.h` is included by exactly 4 files):
    ///   rax.h      ← rax.c, server.h, ebuckets.h, stream.h
    ///   server.h   ← stream.h
    ///   main.c     → stream.h  (reaches server.h ONLY through a header)
    ///
    /// Pre-fix every assertion below held a header as a TARGET only: warm
    /// parsed `rax.c`/`main.c` and pruned the three headers at discovery, so
    /// `local:rax.h` had one dependent (a .c control) and `main.c` was
    /// invisible from `server.h`.
    #[test]
    fn warm_emits_include_edges_sourced_at_c_headers() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        let src = project.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("rax.h"), "int raxSize(void);\n").unwrap();
        fs::write(
            src.join("rax.c"),
            "#include \"rax.h\"\nint raxSize(void) { return 0; }\n",
        )
        .unwrap();
        fs::write(
            src.join("server.h"),
            "#include \"rax.h\"\nvoid serverRun(void);\n",
        )
        .unwrap();
        fs::write(src.join("ebuckets.h"), "#include \"rax.h\"\n").unwrap();
        fs::write(
            src.join("stream.h"),
            "#include \"server.h\"\n#include \"rax.h\"\n",
        )
        .unwrap();
        fs::write(
            src.join("main.c"),
            "#include \"stream.h\"\nint main(void) { return 0; }\n",
        )
        .unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        // (a) discovery handed every header to the parser.
        let keys = warm_cache_keys(project.path());
        for expected in [
            "src/rax.h",
            "src/server.h",
            "src/stream.h",
            "src/ebuckets.h",
            "src/rax.c",
            "src/main.c",
        ] {
            assert!(
                keys.contains(&expected.to_string()),
                "`{expected}` was never parsed: {keys:?}"
            );
        }

        // (b) edges.jsonl carries header SOURCES, not just header targets.
        let edges = warmed_edges(project.path());
        let header_sources: BTreeSet<&str> = edges
            .iter()
            .filter(|e| e.from.ends_with(".h"))
            .map(|e| e.from.as_str())
            .collect();
        assert!(
            !header_sources.is_empty(),
            "no edge is sourced at a header (the defect): {edges:?}"
        );
        for (from, to) in [
            ("src/server.h", "local:rax.h"),
            ("src/stream.h", "local:server.h"),
            ("src/ebuckets.h", "local:rax.h"),
        ] {
            assert!(
                edges.iter().any(|e| e.from == from && e.to == to),
                "missing header-sourced edge {from} -> {to}: {edges:?}"
            );
        }
        // The `.c` control is untouched — it was already exact.
        assert!(
            edges
                .iter()
                .any(|e| e.from == "src/rax.c" && e.to == "local:rax.h"),
            "the .c->header control edge must survive: {edges:?}"
        );

        let db = GraphDB::open(
            project
                .path()
                .join(".vfs/graph/graph.db")
                .to_str()
                .expect("utf8 graph path"),
        )
        .unwrap();

        // (c) acceptance 1: `impact local:rax.h` lists every grep-truth
        // includer, headers included — 4 dependents, not 1.
        let direct = hilo_graph::impact::compute_impact(db.conn(), "local:rax.h", 1).unwrap();
        let direct_paths: BTreeSet<String> = direct
            .iter()
            .filter(|row| row.depth == 1)
            .map(|row| row.path.clone())
            .collect();
        let truth: BTreeSet<String> = [
            "src/rax.c",
            "src/server.h",
            "src/stream.h",
            "src/ebuckets.h",
        ]
        .iter()
        .map(|p| p.to_string())
        .collect();
        assert_eq!(
            direct_paths, truth,
            "the depth-1 dependent set must equal the grep-truth includers: {direct:?}"
        );

        // (d) acceptance 2: a transitive `server.h` query reaches the `.c`
        // file that touches `server.h` only through another header.
        let transitive =
            hilo_graph::impact::compute_impact(db.conn(), "local:server.h", 4).unwrap();
        let depth1: BTreeSet<&str> = transitive
            .iter()
            .filter(|row| row.depth == 1)
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(
            depth1,
            BTreeSet::from(["src/stream.h"]),
            "stream.h is server.h's only direct includer: {transitive:?}"
        );
        let reached: BTreeSet<&str> = transitive.iter().map(|row| row.path.as_str()).collect();
        assert!(
            reached.contains("src/main.c"),
            "main.c reaches server.h only via stream.h and must be reported: {transitive:?}"
        );
    }

    /// DF-WARPFS-61/64: warm must NOT take the "all cached, graph unchanged"
    /// fast path when graph.db is missing or emptied — it must rebuild the
    /// db from the parse cache and exit with a populated, verifiable cache.
    #[test]
    fn warm_rebuilds_db_when_cache_is_lost_despite_full_parse_cache() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(project.path().join("b.rs"), "fn b() { a(); }\n").unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        let graph_db = project.path().join(".vfs/graph/graph.db");
        assert!(graph_db.exists(), "first warm must create the db");

        // The cache is lost; the parse cache + checkpoint survive.
        std::fs::remove_file(&graph_db).unwrap();

        // Second warm: full parse-cache hit, but the db write MUST happen.
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        assert!(
            graph_db.exists(),
            "warm must rebuild a lost db instead of exiting 'graph unchanged'"
        );
        let verified = hilo_graph::cache_matches_edges(graph_db.to_str().unwrap());
        assert!(
            verified,
            "the rebuilt db must pass cache verification (stamped row claim met)"
        );
    }

    /// DF-WARPFS-79: a ZERO-BYTE graph.db (disk-full crash, killed copy)
    /// must heal via `hilo graph warm` exactly like a deleted one — no
    /// manual `rm` required, and the rebuilt db must verify.
    #[test]
    fn warm_heals_zero_byte_db() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(project.path().join("b.rs"), "fn b() { a(); }\n").unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        let graph_db = project.path().join(".vfs/graph/graph.db");
        assert!(graph_db.exists(), "first warm must create the db");

        // The cache is emptied to zero bytes; the parse cache + checkpoint survive.
        std::fs::write(&graph_db, b"").unwrap();
        assert_eq!(std::fs::metadata(&graph_db).unwrap().len(), 0);

        // Second warm: full parse-cache hit, but the db write MUST happen.
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        assert!(
            std::fs::metadata(&graph_db).unwrap().len() > 0,
            "warm must rebuild a zero-byte db instead of exiting 'graph unchanged'"
        );
        let verified = hilo_graph::cache_matches_edges(graph_db.to_str().unwrap());
        assert!(
            verified,
            "the healed db must pass cache verification (stamped row claim met)"
        );
    }

    #[test]
    fn warm_normal_project_remains_green() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("lib.rs"), "fn lib() {}\n").unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        assert_eq!(warm_cache_keys(project.path()), vec!["lib.rs".to_string()]);
    }

    #[test]
    fn warm_manifest_include_paths_reach_discovery() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("vendor/critical")).unwrap();
        std::fs::create_dir_all(project.path().join("node_modules")).unwrap();
        std::fs::write(project.path().join("lib.rs"), "fn lib() {}\n").unwrap();
        std::fs::write(
            project.path().join("vendor/critical/vendored.rs"),
            "fn vendored() {}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("node_modules/index.js"),
            "const x = 1;\n",
        )
        .unwrap();

        let manifest = manifest_with_include(&["vendor/critical"]);
        let loader = move |_root: &Path| Ok(manifest.clone());

        warm_project_fixture(project.path(), home.path(), &loader).unwrap();

        let keys = warm_cache_keys(project.path());
        assert!(
            keys.contains(&"vendor/critical/vendored.rs".to_string()),
            "manifest re-include must reach discovery: {keys:?}"
        );
        assert!(
            !keys.contains(&"node_modules/index.js".to_string()),
            "non-included excluded trees stay out: {keys:?}"
        );
        assert!(
            keys.contains(&"lib.rs".to_string()),
            "control file: {keys:?}"
        );
    }

    // ======================================================================
    // DF-WARPFS-183: incremental warm — git-native dirty set, blake3
    // content-confirm, commit-diff reconciliation, re-resolution, prune
    // ======================================================================

    /// A git-tracked Rust crate fixture: Cargo.toml + src/lib.rs declaring
    /// two modules (one backed, one deliberately missing) + src/user.rs
    /// whose imports reference both. Returns (root, head-sha).
    fn git_rust_fixture() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        write_fixture_manifest(dir.path());
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "mod helper;\nmod missing;\n").unwrap();
        std::fs::write(dir.path().join("src/helper.rs"), "pub fn helper_fn() {}\n").unwrap();
        std::fs::write(
            dir.path().join("src/user.rs"),
            "use crate::helper::helper_fn;\nuse crate::missing::missing_fn;\npub fn call() {\n    helper_fn();\n}\n",
        )
        .unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .expect("git must be available for incremental-warm tests");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "--quiet"]);
        run(&["config", "user.email", "hilo-test@example.invalid"]);
        run(&["config", "user.name", "Hilo Test"]);
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "fixture"]);
        let head = run(&["rev-parse", "HEAD"]);
        (dir, head)
    }

    fn warm_incremental_fixture(root: &Path, home: &Path) {
        let no_ctx = |_root: &Path| {
            Ok(
                hilo_core::manifest::Manifest::parse("version: 2\nproject:\n  name: fixture\n")
                    .unwrap(),
            )
        };
        run_warm_in(
            root,
            false,
            None,
            false,
            false,
            Some(home.to_path_buf()),
            &no_ctx,
        )
        .unwrap();
    }

    /// One cache entry as (mtime, size, blake3-hash) triple.
    fn cache_entry(root: &Path, rel: &str) -> (u64, u64, Option<String>) {
        let raw =
            std::fs::read_to_string(root.join(".vfs").join("graph").join(".parse_cache.json"))
                .unwrap_or_else(|e| panic!("parse cache must exist: {e}"));
        let cache: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap();
        let e = cache
            .get(rel)
            .unwrap_or_else(|| panic!("cache entry for {rel} must exist"));
        (
            e.get("m").and_then(|v| v.as_u64()).unwrap_or(0),
            e.get("s").and_then(|v| v.as_u64()).unwrap_or(0),
            e.get("h").and_then(|v| v.as_str()).map(str::to_string),
        )
    }

    fn cache_has_key(root: &Path, rel: &str) -> bool {
        let raw =
            std::fs::read_to_string(root.join(".vfs").join("graph").join(".parse_cache.json"))
                .unwrap_or_default();
        let cache: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap();
        cache.contains_key(rel)
    }

    fn edges_jsonl_rows(root: &Path) -> Vec<String> {
        let raw = std::fs::read_to_string(root.join(".vfs").join("graph").join("edges.jsonl"))
            .unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    fn edges_jsonl_contains(root: &Path, needle: &str) -> bool {
        edges_jsonl_rows(root)
            .iter()
            .any(|row| row.contains(needle))
    }

    #[test]
    fn warm_git_touch_only_change_is_not_reparsed_but_content_edit_is() {
        let home = TempDir::new().unwrap();
        let (project, _head) = git_rust_fixture();
        // Drop the fixture's src/ shape: this test only needs two plain
        // files, and the crate fixture is reused for the re-resolution
        // test below.
        let dir = tempfile::tempdir().unwrap();
        write_fixture_manifest(dir.path());
        std::fs::write(dir.path().join("lib.rs"), "fn lib_fn() {}\n").unwrap();
        std::fs::write(dir.path().join("helper.rs"), "fn helper_fn() {}\n").unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "--quiet"]);
        run(&["config", "user.email", "hilo-test@example.invalid"]);
        run(&["config", "user.name", "Hilo Test"]);
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "seed"]);
        run(&["rev-parse", "HEAD"]);

        warm_incremental_fixture(dir.path(), home.path());
        let (m1, _s1, h1) = cache_entry(dir.path(), "lib.rs");
        assert!(h1.is_some(), "warm must record the blake3 confirm key");

        // RED arm A (skip): touch — IDENTICAL bytes, moved mtime.
        let before = std::fs::read(dir.path().join("lib.rs")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(dir.path().join("lib.rs"), &before).unwrap();
        warm_incremental_fixture(dir.path(), home.path());
        let (m2, _s2, h2) = cache_entry(dir.path(), "lib.rs");
        assert_eq!(h1, h2, "touch-only must not change the recorded hash");
        assert_eq!(
            m1, m2,
            "touch-only must NOT re-parse: the cache entry (mtime) must be untouched"
        );

        // RED arm B (re-parse): a real content edit.
        std::fs::write(dir.path().join("lib.rs"), "fn lib_fn() { changed }\n").unwrap();
        warm_incremental_fixture(dir.path(), home.path());
        let (m3, _s3, h3) = cache_entry(dir.path(), "lib.rs");
        assert_ne!(m2, m3, "a content edit MUST re-parse");
        assert_ne!(h2, h3, "a content edit must re-stamp the blake3 key");
        let _ = (project, run(&["status", "--porcelain"]));
    }

    #[test]
    fn warm_non_git_touch_only_change_is_not_reparsed_but_content_edit_is() {
        // The hash-first fallback: no git at all — (mtime, size) stat pass,
        // blake3 confirms the candidates.
        let home = TempDir::new().unwrap();
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        write_fixture_manifest(dir.path());
        std::fs::write(dir.path().join("lib.rs"), "fn lib_fn() {}\n").unwrap();
        assert!(
            hilo_graph::freshness::git_head(dir.path()).is_none(),
            "fixture premise: this tempdir must sit outside any git repo"
        );

        warm_incremental_fixture(dir.path(), home.path());
        let (m1, _s1, h1) = cache_entry(dir.path(), "lib.rs");
        assert!(h1.is_some());

        // Touch-only: identical bytes, moved mtime — blake3 keeps it skipped.
        let before = std::fs::read(dir.path().join("lib.rs")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(dir.path().join("lib.rs"), &before).unwrap();
        warm_incremental_fixture(dir.path(), home.path());
        let (m2, _s2, h2) = cache_entry(dir.path(), "lib.rs");
        assert_eq!(h1, h2);
        assert_eq!(m1, m2, "touch-only must NOT re-parse without git either");

        // Content edit: same size even — only the bytes differ.
        std::fs::write(dir.path().join("lib.rs"), "fn lib_f() {}\n").unwrap();
        warm_incremental_fixture(dir.path(), home.path());
        let (m3, _s3, h3) = cache_entry(dir.path(), "lib.rs");
        assert_ne!(m2, m3, "a content edit MUST re-parse");
        assert_ne!(h2, h3);
    }

    #[test]
    fn warm_commit_after_warm_reparses_via_commit_diff_even_with_restored_mtime() {
        // The pull simulation: content changes, then the mtime is restored
        // to what the cache recorded — stat says "unchanged", git status
        // says clean (everything is committed), but the built-at HEAD
        // moved. Only the commit-diff leg of the dirty set can catch it.
        let home = TempDir::new().unwrap();
        let (dir, _head) = git_rust_fixture();
        warm_incremental_fixture(dir.path(), home.path());
        let (_m1, _s1, h1) = cache_entry(dir.path(), "src/user.rs");
        let mtime1 = std::fs::metadata(dir.path().join("src/user.rs"))
            .unwrap()
            .modified()
            .unwrap();

        // Edit + commit (HEAD moves; git status comes back clean).
        std::fs::write(
            dir.path().join("src/user.rs"),
            "use crate::helper::helper_fn;\npub fn call() {\n    helper_fn();\n}\n",
        )
        .unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["add", "-A"]);
        run(&["commit", "--quiet", "-m", "drop missing import"]);
        // Restore the mtime the cache recorded: the stat pass now lies.
        let f = std::fs::File::options()
            .append(true)
            .open(dir.path().join("src/user.rs"))
            .unwrap();
        f.set_modified(mtime1).unwrap();
        drop(f);

        warm_incremental_fixture(dir.path(), home.path());
        let (_m2, _s2, h2) = cache_entry(dir.path(), "src/user.rs");
        assert_ne!(
            h1, h2,
            "a committed content change must re-parse even when (mtime, size) matches: the commit diff is the only witness"
        );
    }

    #[test]
    fn warm_added_module_upgrades_the_skipped_import() {
        // AC (d): src/missing.rs is declared (`mod missing;`) but absent, so
        // warm 1 SKIPS the `use crate::missing::…` edge entirely (Rust
        // emission depends on target existence). Adding the file must
        // re-derive its owner and emit the exact edge.
        let home = TempDir::new().unwrap();
        let (dir, _head) = git_rust_fixture();
        warm_incremental_fixture(dir.path(), home.path());
        assert!(
            !edges_jsonl_contains(dir.path(), "src/missing.rs"),
            "premise: the missing module emits no edge yet"
        );
        let before = edges_jsonl_rows(dir.path());
        let helper_rows_before: Vec<&String> = before
            .iter()
            .filter(|r| r.contains("src/helper.rs"))
            .collect();
        assert!(
            !helper_rows_before.is_empty(),
            "premise: warm 1 emitted the exact user.rs->helper.rs edge"
        );

        // Add the missing module as an UNTRACKED file (git dirty set: added).
        std::fs::write(
            dir.path().join("src/missing.rs"),
            "pub fn missing_fn() {}\n",
        )
        .unwrap();
        warm_incremental_fixture(dir.path(), home.path());

        let after = edges_jsonl_rows(dir.path());
        assert!(
            after.iter().any(|r| r.contains("\"from\":\"src/user.rs\"")
                && r.contains("\"to\":\"src/missing.rs\"")),
            "the added module must satisfy the previously skipped import: {after:?}"
        );
        // The exact rows that existed before survive byte-identically.
        for row in &helper_rows_before {
            assert!(
                after.contains(row),
                "untouched exact rows must stay byte-identical: {row}"
            );
        }
    }

    #[test]
    fn warm_deleted_file_prunes_its_edges() {
        // AC (c): delete a source file → its rows leave edges.jsonl and the
        // parse cache in the SAME pass, with no stale leftovers.
        let home = TempDir::new().unwrap();
        let (dir, _head) = git_rust_fixture();
        warm_incremental_fixture(dir.path(), home.path());
        assert!(edges_jsonl_contains(dir.path(), "\"from\":\"src/user.rs\""));

        std::fs::remove_file(dir.path().join("src/user.rs")).unwrap();
        warm_incremental_fixture(dir.path(), home.path());

        assert!(
            !edges_jsonl_contains(dir.path(), "\"from\":\"src/user.rs\""),
            "the deleted file's rows must be pruned from edges.jsonl: {:?}",
            edges_jsonl_rows(dir.path())
        );
        assert!(
            !cache_has_key(dir.path(), "src/user.rs"),
            "the deleted file's parse-cache entry must be dropped"
        );
    }

    #[test]
    fn warm_edit_refreshes_symbol_cache_as_delta() {
        // DF-WARPFS-183: a one-file edit must update the persisted symbol
        // index for THAT file without losing any other path's vocabulary —
        // the delta refresh reads the corpus once hash-only and takes the
        // changed vocabulary from the parse cache.
        let home = TempDir::new().unwrap();
        let (dir, _head) = git_rust_fixture();
        warm_incremental_fixture(dir.path(), home.path());
        let sym_path = dir
            .path()
            .join(".vfs")
            .join("graph")
            .join(".symbols_cache.json");
        let raw = std::fs::read_to_string(&sym_path).unwrap();
        let cache: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let before_symbols = cache["symbols"].as_object().unwrap().clone();
        assert!(before_symbols.contains_key("src/user.rs"));

        // A real content edit introducing a brand-new symbol.
        let mut src = std::fs::read_to_string(dir.path().join("src/user.rs")).unwrap();
        src.push_str("pub fn brand_new_probe_183() {}\n");
        std::fs::write(dir.path().join("src/user.rs"), src).unwrap();
        warm_incremental_fixture(dir.path(), home.path());

        let raw = std::fs::read_to_string(&sym_path).unwrap();
        let cache: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let after_symbols = cache["symbols"].as_object().unwrap().clone();
        assert_eq!(
            before_symbols.keys().collect::<Vec<_>>(),
            after_symbols.keys().collect::<Vec<_>>(),
            "the document set must be unchanged by a one-file edit"
        );
        let user_terms = serde_json::to_string(&after_symbols["src/user.rs"]).unwrap();
        assert!(
            user_terms.contains("brand_new_probe_183"),
            "the edited file's vocabulary must be refreshed: {user_terms}"
        );
        // Untouched files keep their vocabulary.
        assert_eq!(
            before_symbols["src/helper.rs"],
            after_symbols["src/helper.rs"]
        );
    }

    // ======================================================================
    // GAP-086: warm requires a project root (manifest precondition)
    // ======================================================================

    #[test]
    fn warm_without_manifest_refuses_and_creates_no_state() {
        let home = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn lib() {}\n").unwrap();

        let err = run_warm_in(
            dir.path(),
            false,
            None,
            false,
            false,
            Some(home.path().to_path_buf()),
            &no_manifest,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hilo init"), "error must name the fix: {msg}");
        assert!(
            !dir.path().join(".vfs").exists(),
            "a refused warm must not scatter .vfs state into a non-project tree"
        );
    }

    #[test]
    fn warm_allow_home_does_not_bypass_the_project_gate() {
        // --allow-home overrides the HOME refusal only; a directory that is
        // not a project is still refused, with the same actionable error.
        let home = TempDir::new().unwrap();
        std::fs::write(home.path().join("keep.rs"), "fn keep() {}\n").unwrap();

        let err = run_warm_in(
            home.path(),
            false,
            None,
            false,
            true, // --allow-home
            Some(home.path().to_path_buf()),
            &no_manifest,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hilo init"), "error must name the fix: {msg}");
        assert!(
            !msg.contains("--allow-home"),
            "the project gate, not the HOME gate, must be the failure here: {msg}"
        );
        assert!(!home.path().join(".vfs").exists());
    }

    #[test]
    fn warm_accepts_root_level_manifest_project() {
        // A root-level `manifest.yaml` (no `.vfs/` yet) is a valid project —
        // it is the older layout the CLI's manifest lookup still honors.
        let home = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn lib() {}\n").unwrap();
        std::fs::write(
            dir.path().join("manifest.yaml"),
            "version: 2\nproject:\n  name: legacy\n",
        )
        .unwrap();

        run_warm_in(
            dir.path(),
            false,
            None,
            false,
            false,
            Some(home.path().to_path_buf()),
            &no_manifest,
        )
        .unwrap();
        assert_eq!(warm_cache_keys(dir.path()), vec!["lib.rs".to_string()]);
    }

    // ======================================================================
    // INV-001: the tracked `.vfs/graph/edges.jsonl` inventory contract
    // ======================================================================

    /// Sorted non-empty JSONL lines of the fixture's edge inventory (order is
    /// not part of the contract — warm parses in parallel).
    fn edges_jsonl_lines(root: &Path) -> Vec<String> {
        let path = root.join(".vfs").join("graph").join("edges.jsonl");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("edges.jsonl must exist at {}", path.display()));
        let mut lines: Vec<String> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect();
        lines.sort();
        lines
    }

    /// INV-001 contract, pinned against the real warm path:
    ///
    /// 1. A warm that parses anything writes the discovered, deduplicated
    ///    edges into `.vfs/graph/edges.jsonl` — the tracked inventory, not a
    ///    throwaway cache.
    /// 2. A fully-cached warm (nothing re-parsed, no missing derived edges)
    ///    leaves the inventory untouched.
    /// 3. A warm with a parse-cache miss appends to whatever is already in
    ///    the inventory: pre-existing (e.g. hand-maintained) lines survive
    ///    verbatim, newly discovered edges are added once, and no line is
    ///    ever duplicated — the append-only dedup by
    ///    `(from, to, rel, provenance)` is what keeps a committed inventory
    ///    drift-free across repeated warms.
    #[test]
    fn warm_refreshes_tracked_edges_jsonl_append_only_and_rewarm_adds_no_duplicates() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        // A minimal Cargo package so warm discovers a real `imports` edge:
        // rust import resolution (RustModuleCtx) only builds inside a
        // package root with src/main.rs collecting `mod` declarations —
        // bare files at a temp root yield "no imports" (verified live),
        // which made this test's step (1) unsatisfiable as first written.
        std::fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn lib() {}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("src").join("main.rs"),
            "mod lib;\nuse crate::lib::lib;\nfn main() { lib(); }\n",
        )
        .unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        // (0) INV-001: the tracked inventory exists after a parsing warm,
        // even if this fixture yielded zero edges.
        assert!(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join("edges.jsonl")
                .exists(),
            "a parsing warm must materialize the tracked edges.jsonl inventory"
        );

        // (1) The tracked inventory now carries the warm-discovered edges.
        let after_first = edges_jsonl_lines(project.path());
        assert!(
            after_first
                .iter()
                .any(|l| l.contains("\"rel\":\"imports\"")),
            "first warm must persist discovered edges into the tracked inventory: {after_first:?}"
        );

        // (2) A fully-cached re-warm must not touch the inventory.
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        assert_eq!(
            edges_jsonl_lines(project.path()),
            after_first,
            "a fully-cached warm must leave the tracked inventory unchanged"
        );

        // (3a) A parse-cache miss re-parses and appends — pre-existing lines
        // survive verbatim and nothing duplicates. Seed the inventory with a
        // single hand-written sentinel line (the drifted/hand-maintained
        // shape), wipe only the parse cache, and warm again.
        let edges = project
            .path()
            .join(".vfs")
            .join("graph")
            .join("edges.jsonl");
        let sentinel = serde_json::to_string(&Edge {
            // DF-WARPFS-170: the sentinel's `from` is a real file and its
            // provenance is `manual`, i.e. a tag warm never writes — the
            // reconcile pass judges only rows it could have authored and
            // leaves this one alone. (A row naming a file that does not exist
            // is pruned whatever its provenance: that is the deleted-file
            // rule, pinned by `warm_prunes_edges_for_deleted_files`.)
            from: "src/main.rs".to_string(),
            to: "sys:manual".to_string(),
            rel: "imports".to_string(),
            provenance: "manual".to_string(),
            confidence: 1.0,
            granularity: "file".to_string(),
        })
        .unwrap();
        std::fs::write(&edges, format!("{sentinel}\n")).unwrap();
        std::fs::remove_file(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join(".parse_cache.json"),
        )
        .unwrap();

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        let mut expected = after_first.clone();
        expected.push(sentinel);
        expected.sort();
        assert_eq!(
            edges_jsonl_lines(project.path()),
            expected,
            "cache-miss warm must re-append the discovered edges next to the \
             surviving sentinel line, exactly once each"
        );

        // (3b) And it stays idempotent: another cache-miss warm must add no
        // duplicate lines to the tracked inventory.
        std::fs::remove_file(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join(".parse_cache.json"),
        )
        .unwrap();
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        assert_eq!(
            edges_jsonl_lines(project.path()),
            expected,
            "repeated cache-miss warms must not duplicate tracked inventory lines"
        );

        // The rebuildable cache artifacts warm leaves behind are the
        // gitignored companions of the tracked inventory (never committed).
        assert!(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join(".parse_cache.json")
                .exists(),
            "parse cache is a warm cache artifact"
        );
        assert!(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join(".last_warm")
                .exists(),
            "last-warm marker is a warm cache artifact"
        );
    }

    /// DF-WARPFS-62 acceptance: the tracked inventory can arrive ALREADY
    /// duplicated — written by a pre-REV-WARPFS-8 binary, by a stale `hilo` on
    /// PATH, or unioned at a git merge of two branch inventories. Dedup on
    /// append cannot fix that (it only inspects what it ADDS), so re-warm must
    /// COMPACT. The hard case is the fully-cached warm, which returns before
    /// the append ever runs: pre-fix it reported "graph unchanged" and left
    /// the duplicates in the tracked file forever.
    #[test]
    fn warm_compacts_pre_duplicated_edges_jsonl_even_when_fully_cached() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        write_importing_fixture(project.path());

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        let clean = edges_jsonl_lines(project.path());
        assert!(
            !clean.is_empty(),
            "fixture must produce edges, otherwise the premise is vacuous"
        );

        // The x3 accumulation shape: every row three times over.
        let edges = project
            .path()
            .join(".vfs")
            .join("graph")
            .join("edges.jsonl");
        let mut polluted = String::new();
        for _ in 0..3 {
            for line in &clean {
                polluted.push_str(line);
                polluted.push('\n');
            }
        }
        std::fs::write(&edges, polluted).unwrap();
        assert_eq!(
            edges_jsonl_lines(project.path()).len(),
            clean.len() * 3,
            "premise: the inventory is duplicated"
        );

        // Fully-cached re-warm (the parse cache is intact): this is the path
        // that used to short-circuit to "graph unchanged" with the file
        // untouched.
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        let healed = edges_jsonl_lines(project.path());
        assert_eq!(
            healed, clean,
            "re-warm must compact the duplicates back to the unique edge set"
        );
        assert!(
            healed.windows(2).all(|w| w[0] != w[1]),
            "`sort edges.jsonl | uniq -d` must be empty: {healed:?}"
        );

        // `graph stats` reports distinct / raw from these two counts, so with
        // the file healed the two numbers agree with each other and with the
        // line count.
        assert_eq!(
            raw_edges_jsonl_count(project.path()),
            Some((healed.len(), healed.len())),
            "stats must see distinct == raw == line count after the heal"
        );

        // Idempotent: a second warm changes nothing.
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        assert_eq!(
            edges_jsonl_lines(project.path()),
            healed,
            "the healed inventory must be stable across re-warms"
        );
    }

    /// DF-WARPFS-62: the duplicate note is what keeps `Total edges: X
    /// distinct / Y raw` from reading as an unexplained delta — it fires only
    /// when the inventory really carries duplicate rows.
    #[test]
    fn duplicate_rows_note_fires_only_on_a_duplicate_gap() {
        assert_eq!(duplicate_rows_note(4, 4), None, "clean file says nothing");
        assert_eq!(duplicate_rows_note(3, 4), None, "defensive: raw < distinct");

        let note = duplicate_rows_note(10, 7).expect("a gap must be explained");
        assert!(note.contains("3 duplicate row(s)"), "{note}");
        assert!(note.contains("hilo graph gc"), "{note}");
    }

    // ======================================================================
    // GAP-065: warm coverage accounting
    // ======================================================================

    /// A minimal Cargo package with a real dependency edge:
    /// `src/main.rs` imports `crate::lib`, and `src/lib.rs` imports `std`, so
    /// both files are edge SOURCES (which is what `graph stats` counts) and
    /// main.rs has a blast radius into lib.rs.
    fn write_importing_fixture(root: &Path) {
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("lib.rs"),
            "use std::fmt;\npub fn lib() { let _ = std::mem::size_of::<fmt::Error>(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src").join("main.rs"),
            // The `std` import is load-bearing for the acceptance test: it
            // keeps main.rs an edge SOURCE after the file it imports is
            // deleted, so `Total files` drops by exactly the deleted file
            // instead of by two.
            "mod lib;\nuse crate::lib::lib;\nuse std::collections::HashMap;\n\
             fn main() { lib(); let _: Option<HashMap<u8, u8>> = None; }\n",
        )
        .unwrap();
    }

    /// Open the warmed DuckDB cache read-only, the way the query commands do.
    fn read_only_graph(root: &Path) -> GraphDB {
        let db = root.join(".vfs").join("graph").join("graph.db");
        GraphDB::open_read_only(db.to_str().unwrap()).expect("warmed graph.db must open read-only")
    }

    fn edge_mentions(edges: &[Edge], needle: &str) -> Vec<Edge> {
        edges
            .iter()
            .filter(|e| e.from.contains(needle) || e.to.contains(needle))
            .cloned()
            .collect()
    }

    /// DF-WARPFS-170 acceptance: a file DELETED from a warmed corpus stops
    /// being reported — the rows naming it leave `edges.jsonl`, the DuckDB
    /// cache answers from the pruned graph (`stats`, `related`, `impact`), and
    /// re-warming an already-reconciled corpus changes nothing.
    #[test]
    fn warm_prunes_edges_for_deleted_files() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        write_importing_fixture(project.path());

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        let before = warmed_edges(project.path());
        assert!(
            before
                .iter()
                .any(|e| e.from == "src/main.rs" && e.to == "src/lib.rs"),
            "the fixture must warm an import edge to the file about to be deleted: {before:?}"
        );
        let files_before = {
            let graph = read_only_graph(project.path());
            graph.stats().unwrap().total_files
        };
        assert!(
            files_before >= 2,
            "both fixture files must be edge sources before the delete, got {files_before}"
        );

        // Delete the file that has a dependent, then warm.
        std::fs::remove_file(project.path().join("src").join("lib.rs")).unwrap();
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        let after = warmed_edges(project.path());
        assert!(
            edge_mentions(&after, "src/lib.rs").is_empty(),
            "no row may mention the deleted file after a warm: {:?}",
            edge_mentions(&after, "src/lib.rs")
        );

        let graph = read_only_graph(project.path());
        let files_after = graph.stats().unwrap().total_files;
        assert_eq!(
            files_after,
            files_before - 1,
            "Total files must drop by exactly the deleted file (was {files_before})"
        );

        // `related` on the parent no longer lists the deleted file.
        let forward = graph
            .related_or_parse("src/main.rs", None, hilo_graph::Direction::Forward)
            .expect("the parent still exists and is indexable");
        assert!(
            forward.iter().all(|e| e.to != "src/lib.rs"),
            "related must not report the deleted dependency: {forward:?}"
        );

        // `impact` from the parent must not list it either — the deleted file
        // is neither a dependent nor silently back in the blast radius.
        let impact = graph
            .impact_or_parse("src/main.rs", 2)
            .expect("impact on an existing file must answer");
        assert!(
            impact.iter().all(|f| !f.path.contains("src/lib.rs")),
            "impact must not list the deleted file: {:?}",
            impact.iter().map(|f| &f.path).collect::<Vec<_>>()
        );

        // `related` on the deleted file itself refuses loudly instead of
        // answering "no edges" (GAP-059 contract, now reachable because the
        // prune removed the stale node as well as the stale rows). The path is
        // ABSOLUTE on purpose: the GAP-059 check also stats the path, and a
        // repo-relative "src/lib.rs" would resolve against the test process's
        // own working directory (the crate dir) instead of the fixture.
        let deleted_path = project.path().join("src").join("lib.rs");
        let deleted_abs = deleted_path.to_str().unwrap();
        let err = graph
            .related_or_parse(deleted_abs, None, hilo_graph::Direction::Forward)
            .expect_err("a deleted, un-graphed file must not answer silently");
        assert!(
            err.to_string().contains("not in the graph"),
            "the refusal must name the reason, got: {err}"
        );
        drop(graph);

        // Idempotence: a second warm over the reconciled corpus rewrites
        // nothing — same bytes, same mtime, same row set.
        let bytes = std::fs::read(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join("edges.jsonl"),
        )
        .unwrap();
        let mtime = std::fs::metadata(
            project
                .path()
                .join(".vfs")
                .join("graph")
                .join("edges.jsonl"),
        )
        .unwrap()
        .modified()
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        assert_eq!(
            std::fs::read(
                project
                    .path()
                    .join(".vfs")
                    .join("graph")
                    .join("edges.jsonl")
            )
            .unwrap(),
            bytes,
            "a second warm must not change the reconciled inventory"
        );
        assert_eq!(
            std::fs::metadata(
                project
                    .path()
                    .join(".vfs")
                    .join("graph")
                    .join("edges.jsonl")
            )
            .unwrap()
            .modified()
            .unwrap(),
            mtime,
            "an idempotent prune must not touch edges.jsonl at all"
        );
    }

    /// DF-WARPFS-170, the half an append-only inventory can never fix: the
    /// file still exists, the IMPORT was deleted. Re-warming must drop the
    /// phantom edge instead of reporting a removed dependency forever.
    #[test]
    fn warm_prunes_removed_imports_on_rederive() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        write_importing_fixture(project.path());

        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();
        let before = warmed_edges(project.path());
        assert!(
            before
                .iter()
                .any(|e| e.from == "src/main.rs" && e.to == "src/lib.rs"),
            "fixture must warm the edge that is about to be removed: {before:?}"
        );

        // Delete the import (and the mod declaration) — the FILE stays.
        std::fs::write(project.path().join("src").join("main.rs"), "fn main() {}\n").unwrap();
        warm_project_fixture(project.path(), home.path(), &no_manifest).unwrap();

        let after = warmed_edges(project.path());
        assert!(
            after.iter().all(|e| e.from != "src/main.rs"),
            "rows the re-parse no longer emits must be pruned: {:?}",
            after
                .iter()
                .filter(|e| e.from == "src/main.rs")
                .collect::<Vec<_>>()
        );
        assert!(
            after.iter().any(|e| e.from == "src/lib.rs"),
            "an unrelated file's rows must survive the prune: {after:?}"
        );

        let graph = read_only_graph(project.path());
        let forward = graph
            .related_or_parse("src/main.rs", None, hilo_graph::Direction::Forward)
            .expect("the edited file still exists");
        assert!(
            forward.is_empty(),
            "the removed import must not survive as a phantom row: {forward:?}"
        );
    }

    // ======================================================================
    // GAP-065: warm coverage accounting (continued)
    // ======================================================================

    fn edge_of(from: &str) -> Edge {
        Edge {
            from: from.to_string(),
            to: "sys:target".to_string(),
            rel: "imports".to_string(),
            provenance: "ast_exact".to_string(),
            confidence: 1.0,
            granularity: "file".to_string(),
        }
    }

    /// a905c0b regression: warm with root != process cwd must anchor rust
    /// import resolution at the WARM ROOT. Pre-fix, parse_imports received
    /// repo-relative paths and RustModuleCtx::build walked up from the
    /// process cwd — the fixture's `use crate::lib::lib` resolved against
    /// the CRATE's own module tree and the warm silently yielded 0 edges.
    #[test]
    fn warm_from_foreign_cwd_resolves_imports_at_warm_root() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src").join("lib.rs"),
            "pub fn lib() {}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("src").join("main.rs"),
            "mod lib;\nuse crate::lib::lib;\nfn main() { lib(); }\n",
        )
        .unwrap();

        // The pre-fix condition: process cwd is somewhere else entirely.
        // (Parallel tests share the process cwd, so this test must restore
        // it on every exit path; rust test harness runs tests on threads
        // but the INV-001 suite here is the only cwd-touching pair and
        // both restore before returning.)
        let prev_cwd = std::env::current_dir().unwrap();
        let foreign = TempDir::new().unwrap();
        std::env::set_current_dir(foreign.path()).unwrap();
        let result = warm_project_fixture(project.path(), home.path(), &no_manifest);
        std::env::set_current_dir(prev_cwd).unwrap();
        result.unwrap();

        let lines = edges_jsonl_lines(project.path());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("\"rel\":\"imports\"")
                    && l.contains("\"from\":\"src/main.rs\"")
                    && l.contains("\"to\":\"src/lib.rs\"")),
            "warm with cwd != root must still resolve crate-local imports at the warm root: {lines:?}"
        );
    }

    #[test]
    fn coverage_classifier_distinguishes_contributes_facade_and_no_imports() {
        let contributing = Path::new("pkg/app.py");
        let facade = Path::new("pkg/__init__.py");
        let plain = Path::new("pkg/constants.py");

        assert_eq!(
            FileOutcome::classify(
                contributing,
                "pkg/app.py",
                &[edge_of("pkg/app.py")],
                Some(&ParseDiag::default())
            ),
            FileOutcome::Contributes
        );
        // Zero edges + facade name => package facade (never "no imports").
        assert_eq!(
            FileOutcome::classify(facade, "pkg/__init__.py", &[], Some(&ParseDiag::default())),
            FileOutcome::PackageFacade
        );
        // Zero edges + ordinary name => no imports found.
        assert_eq!(
            FileOutcome::classify(plain, "pkg/constants.py", &[], Some(&ParseDiag::default())),
            FileOutcome::NoImports
        );
        // Zero edges + a parse diagnostic => parse-miss, named with reason.
        assert_eq!(
            FileOutcome::classify(
                plain,
                "pkg/constants.py",
                &[],
                Some(&ParseDiag {
                    parse_miss: Some(ParseMiss::SyntaxErrors),
                    recovery: None,
                })
            ),
            FileOutcome::ParseMiss {
                path: "pkg/constants.py".to_string(),
                reason: "syntax errors".to_string(),
            }
        );
    }

    /// DF-WARPFS-85: a contributor whose syntax tree was broken is still a
    /// contributor — and it is named, so a recovered parse never passes for a
    /// clean one.
    #[test]
    fn coverage_classifier_marks_recovered_contributor() {
        let recovered = FileOutcome::classify(
            Path::new("src/test/resources/Cities.kt"),
            "src/test/resources/Cities.kt",
            &[edge_of("src/test/resources/Cities.kt")],
            Some(&ParseDiag {
                parse_miss: Some(ParseMiss::SyntaxErrors),
                recovery: Some(ImportRecovery::RepairedTemplate),
            }),
        );
        assert_eq!(
            recovered,
            FileOutcome::ContributesRecovered {
                path: "src/test/resources/Cities.kt".to_string(),
                detail: "syntax errors (repaired template recovery)".to_string(),
            }
        );

        let mut report = CoverageReport::default();
        report.record(FileOutcome::Contributes);
        report.record(recovered);
        let rendered = report.render();
        assert!(
            rendered.starts_with("Coverage: 2 files = 2 contribute edges"),
            "recovered files count as contributors: {rendered}"
        );
        assert!(
            rendered.contains("  parse recovered: src/test/resources/Cities.kt — syntax errors"),
            "the repair must be named: {rendered}"
        );
    }

    /// The parse-miss bucket is part of the verdict arithmetic and its files
    /// are named with the reason.
    #[test]
    fn coverage_report_parse_miss_bucket_closes_and_names_files() {
        let mut report = CoverageReport::default();
        report.record(FileOutcome::Contributes);
        report.record(FileOutcome::NoImports);
        report.record(FileOutcome::ParseMiss {
            path: "src/test/resources/Broken.kt".to_string(),
            reason: "syntax errors".to_string(),
        });
        let rendered = report.render();
        let verdict = rendered.lines().next().unwrap();
        assert_eq!(
            verdict,
            "Coverage: 3 files = 1 contribute edges + 0 package facades (__init__.py) \
             + 1 no imports + 1 parse-miss + 0 unreadable + 0 unsupported extension"
        );
        assert!(
            rendered.contains("  parse-miss: src/test/resources/Broken.kt — syntax errors"),
            "parse-miss files must be named with their reason: {rendered}"
        );
    }

    #[test]
    fn coverage_report_render_closes_arithmetic_and_caps_paths() {
        // Zero report: the verdict line still closes (0 = 0+0+0+0+0+0).
        let empty = CoverageReport::default();
        assert_eq!(
            empty.render(),
            "Coverage: 0 files = 0 contribute edges + 0 package facades (__init__.py) \
             + 0 no imports + 0 parse-miss + 0 unreadable + 0 unsupported extension"
        );

        let mut report = CoverageReport::default();
        report.record(FileOutcome::Contributes);
        report.record(FileOutcome::PackageFacade);
        report.record(FileOutcome::NoImports);
        for i in 0..(COVERAGE_PATH_LIST_CAP + 3) {
            report.record(FileOutcome::UnreadableSource {
                path: format!("src/locked{i}.py"),
            });
        }
        report.record(FileOutcome::UnsupportedExtension {
            path: "Makefile".to_string(),
        });

        let rendered = report.render();
        let verdict = rendered.lines().next().unwrap();
        assert_eq!(
            verdict,
            "Coverage: 27 files = 1 contribute edges + 1 package facades (__init__.py) \
             + 1 no imports + 0 parse-miss + 23 unreadable + 1 unsupported extension"
        );
        let named: Vec<&str> = rendered
            .lines()
            .filter(|line| line.starts_with("  unreadable source: "))
            .collect();
        assert_eq!(
            named.len(),
            COVERAGE_PATH_LIST_CAP,
            "path list must cap at the limit: {rendered}"
        );
        assert!(
            rendered.contains("  ... and 3 more unreadable source"),
            "cap overflow must be reported: {rendered}"
        );
        assert!(
            rendered.contains("  unsupported extension: Makefile"),
            "unsupported files must be named: {rendered}"
        );
    }

    // ======================================================================
    // GAP-081: service_call edges from Go gRPC call sites
    // ======================================================================

    /// Every `service_call` edge in a warmed fixture as sorted (from, to).
    fn service_call_pairs(root: &Path) -> Vec<(String, String)> {
        let edges = root.join(".vfs").join("graph").join("edges.jsonl");
        let raw = std::fs::read_to_string(&edges)
            .unwrap_or_else(|_| panic!("edges.jsonl must exist at {}", edges.display()));
        let mut pairs: Vec<(String, String)> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Edge>(l).ok())
            .filter(|e| e.rel == "service_call")
            .map(|e| (e.from, e.to))
            .collect();
        pairs.sort();
        pairs
    }

    /// GAP-081 fixture — the four shapes that decide the edge set:
    /// - `src/foo/server.go` registers `FooService` (the only provider);
    /// - `src/foo/client_wrapper.go` only DEFINES the client constructor
    ///   (`func NewFooServiceClient(`), so it must never be a caller;
    /// - `src/client1|2/main.go` construct a `FooService` client (the callers),
    ///   plus a `BarService` client with no provider anywhere (dead service —
    ///   must emit nothing);
    /// - `src/bar/genproto/demo_grpc.pb.go` is the protoc-gen-go decoy: it
    ///   carries both anchor forms (definitions AND an indented registration
    ///   inside a helper body), which is exactly how every real
    ///   `*/genproto/*_grpc.pb.go` declares every service in the project.
    fn write_grpc_fixture(root: &Path) {
        fs::create_dir_all(root.join("src/foo")).unwrap();
        fs::write(
            root.join("src/foo/server.go"),
            "package main\n\nfunc serve(s grpc.ServiceRegistrar, svc FooServiceServer) {\n\t\
             pb.RegisterFooServiceServer(s, svc)\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/foo/client_wrapper.go"),
            "package main\n\nfunc NewFooServiceClient(cc grpc.ClientConnInterface) FooServiceClient {\n\t\
             return &fooServiceClient{cc}\n}\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("src/bar/genproto")).unwrap();
        fs::write(
            root.join("src/bar/genproto/demo_grpc.pb.go"),
            "// Code generated by protoc-gen-go-grpc. DO NOT EDIT.\n\npackage genproto\n\n\
             func NewFooServiceClient(cc grpc.ClientConnInterface) FooServiceClient {\n\t\
             return &fooServiceClient{cc}\n}\n\n\
             func RegisterFooServiceServer(s grpc.ServiceRegistrar, srv FooServiceServer) {\n\t\
             RegisterFooServiceServer(s, srv)\n}\n",
        )
        .unwrap();

        for dir in ["src/client1", "src/client2"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(
                root.join(dir).join("main.go"),
                "package main\n\nfunc dial(conn grpc.ClientConnInterface) {\n\t\
                 cl := pb.NewFooServiceClient(conn)\n\t\
                 _ = pb.NewBarServiceClient(conn)\n\t_ = cl\n}\n",
            )
            .unwrap();
        }
    }

    fn warm_fixture(root: &Path, home: &Path) {
        // GAP-086: warm requires a project root; these fixtures are projects.
        write_fixture_manifest(root);
        run_warm_in(
            root,
            false,
            None,
            false,
            false,
            Some(home.to_path_buf()),
            &no_manifest,
        )
        .unwrap();
    }

    fn expected_foo_service_pairs() -> Vec<(String, String)> {
        vec![
            (
                "src/client1/main.go".to_string(),
                "src/foo/server.go".to_string(),
            ),
            (
                "src/client2/main.go".to_string(),
                "src/foo/server.go".to_string(),
            ),
        ]
    }

    /// Falsification: drop the generated-file exclusion and this assertion must
    /// fail with the decoy (`src/bar/genproto/demo_grpc.pb.go`) among the
    /// endpoints; drop the `func ` definition skip and it must fail with
    /// `src/foo/client_wrapper.go` as an extra caller.
    #[test]
    fn warm_emits_service_call_edges_from_go_grpc_call_sites() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        warm_fixture(root.path(), home.path());

        let pairs = service_call_pairs(root.path());
        assert_eq!(
            pairs,
            expected_foo_service_pairs(),
            "exactly the two caller->provider service_call edges are expected \
             (no decoy endpoint, no definition-line caller, no edge for the \
             provider-less BarService)"
        );

        let raw = std::fs::read_to_string(root.path().join(".vfs/graph/edges.jsonl")).unwrap();
        let decoy_lines: Vec<&str> = raw
            .lines()
            .filter(|l| l.contains("service_call") && l.contains("genproto"))
            .collect();
        assert!(
            decoy_lines.is_empty(),
            "generated decoys must never be service_call endpoints: {decoy_lines:?}"
        );
    }

    /// PERF-002 trap: a corpus warmed before this pass has a FULL parse cache
    /// and an edges.jsonl without `service_call` lines. The fast path must not
    /// skip the append in that state, and a re-warm that already carries the
    /// lines must stay idempotent.
    #[test]
    fn warm_adds_service_call_edges_when_parse_cache_is_full() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_call_pairs(root.path()),
            expected_foo_service_pairs()
        );

        // Simulate the pre-change corpus: strip the service_call lines, keep
        // the parse cache (still complete — no file changed).
        let edges = root.path().join(".vfs").join("graph").join("edges.jsonl");
        let kept: String = std::fs::read_to_string(&edges)
            .unwrap()
            .lines()
            .filter(|l| !l.contains("\"service_call\""))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&edges, kept).unwrap();
        assert!(
            service_call_pairs(root.path()).is_empty(),
            "precondition: the stripped corpus carries no service_call edge"
        );

        // Full cache hit + missing service edges => must fall through.
        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_call_pairs(root.path()),
            expected_foo_service_pairs(),
            "a full parse cache must not strand the service_call dimension"
        );

        // Third warm: everything present => still exactly the same two edges.
        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_call_pairs(root.path()),
            expected_foo_service_pairs()
        );
    }

    // ======================================================================
    // GAP-081 phase 2a: service_contract edges from proto service declarations
    // ======================================================================

    /// Every `service_contract` edge in a warmed fixture as sorted (from, to).
    fn service_contract_pairs(root: &Path) -> Vec<(String, String)> {
        let edges = root.join(".vfs").join("graph").join("edges.jsonl");
        let raw = std::fs::read_to_string(&edges)
            .unwrap_or_else(|_| panic!("edges.jsonl must exist at {}", edges.display()));
        let mut pairs: Vec<(String, String)> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Edge>(l).ok())
            .filter(|e| e.rel == "service_contract")
            .map(|e| (e.from, e.to))
            .collect();
        pairs.sort();
        pairs
    }

    /// Write a `.proto` file (creating parents) under the fixture root.
    fn write_proto(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
    }

    /// The two contract edges implied by the phase-1 Go fixture: both callers
    /// of `FooService` point at the proto that declares it. `BarService` has
    /// callers but no declaration anywhere, so it can never produce one.
    fn expected_foo_contract_pairs(proto: &str) -> Vec<(String, String)> {
        vec![
            ("src/client1/main.go".to_string(), proto.to_string()),
            ("src/client2/main.go".to_string(), proto.to_string()),
        ]
    }

    /// Falsification: drop the `//` comment skip and the `BarService` pair
    /// appears; drop the caller-map reuse and every expected pair vanishes;
    /// count a declaration per line without the anchor form and `service Foo`
    /// inside the rpc body would leak in.
    #[test]
    fn warm_emits_service_contract_edges_for_proto_service_declarations() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        write_proto(
            root.path(),
            "protos/demo.proto",
            "syntax = \"proto3\";\n\npackage demo;\n\n\
             // service CommentedOut {\n\
             service FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n",
        );
        warm_fixture(root.path(), home.path());

        assert_eq!(
            service_contract_pairs(root.path()),
            expected_foo_contract_pairs("protos/demo.proto"),
            "one contract edge per (caller, declaring proto) pair"
        );

        // The phase-1 dimension is untouched by the new one.
        assert_eq!(
            service_call_pairs(root.path()),
            expected_foo_service_pairs(),
            "adding the contract dimension must not change service_call edges"
        );

        // Provenance is the fixed stamp that keeps the pass idempotent.
        let raw = std::fs::read_to_string(root.path().join(".vfs/graph/edges.jsonl")).unwrap();
        let stamped = raw
            .lines()
            .filter(|l| l.contains("\"service_contract\"") && l.contains("\"grpc_proto\""))
            .count();
        assert_eq!(stamped, 2, "every contract edge carries grpc_proto: {raw}");
    }

    #[test]
    fn commented_out_service_declaration_emits_no_contract_edge() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        // `BarService` HAS callers in the fixture (client1/client2 call
        // `NewBarServiceClient`), so a commented-out declaration that was
        // counted would show up as an extra pair.
        write_proto(
            root.path(),
            "protos/demo.proto",
            "syntax = \"proto3\";\n\n\
             // service BarService {\n\
             //   rpc GetBar(BarRequest) returns (BarResponse);\n\
             // }\n\n\
             service FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n",
        );
        warm_fixture(root.path(), home.path());

        assert_eq!(
            service_contract_pairs(root.path()),
            expected_foo_contract_pairs("protos/demo.proto"),
            "a commented-out declaration is not a declaration"
        );
    }

    #[test]
    fn declared_service_with_no_caller_emits_no_contract_edge() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        // `BazService` is declared and never called: no fabricated dependent.
        write_proto(
            root.path(),
            "protos/demo.proto",
            "syntax = \"proto3\";\n\n\
             service FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n\n\
             service BazService {\n  rpc GetBaz(BazRequest) returns (BazResponse);\n}\n",
        );
        warm_fixture(root.path(), home.path());

        let pairs = service_contract_pairs(root.path());
        assert_eq!(pairs, expected_foo_contract_pairs("protos/demo.proto"));
        assert!(
            !pairs.iter().any(|(_, to)| to.is_empty()),
            "no edge may be emitted for the caller-less service: {pairs:?}"
        );
    }

    #[test]
    fn duplicate_proto_declarations_each_get_an_edge() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        let decl = "syntax = \"proto3\";\n\nservice FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n";
        // Checked-in copies of the same contract, as microservices-demo ships
        // them (./protos/demo.proto plus per-service src/<svc>/proto copies).
        write_proto(root.path(), "protos/demo.proto", decl);
        write_proto(root.path(), "src/cartservice/src/protos/Foo.proto", decl);
        warm_fixture(root.path(), home.path());

        let mut expected = expected_foo_contract_pairs("protos/demo.proto");
        expected.extend(expected_foo_contract_pairs(
            "src/cartservice/src/protos/Foo.proto",
        ));
        expected.sort();
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "every declaring file gets an edge — no canonical-copy preference"
        );
    }

    #[test]
    fn proto_files_in_pruned_directories_are_ignored() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        let decl = "syntax = \"proto3\";\n\nservice FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n";
        write_proto(root.path(), "node_modules/vendor-lib/dep.proto", decl);
        write_proto(root.path(), "vendor/legacy/old.proto", decl);
        warm_fixture(root.path(), home.path());

        assert!(
            fs::read_to_string(root.path().join(".vfs/graph/edges.jsonl"))
                .unwrap()
                .lines()
                .all(|l| !l.contains("\"service_contract\"")),
            "a proto under a pruned directory must never become an edge endpoint"
        );
        assert!(service_contract_pairs(root.path()).is_empty());
    }

    /// PERF-002 trap, contract dimension: a corpus with a FULL parse cache whose
    /// edges.jsonl predates this pass must not take the fast path, and a re-warm
    /// that already carries the lines must stay idempotent.
    #[test]
    fn warm_adds_service_contract_edges_when_parse_cache_is_full() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        write_proto(
            root.path(),
            "protos/demo.proto",
            "syntax = \"proto3\";\n\nservice FooService {\n  rpc GetFoo(FooRequest) returns (FooResponse);\n}\n",
        );
        warm_fixture(root.path(), home.path());
        let expected = expected_foo_contract_pairs("protos/demo.proto");
        assert_eq!(service_contract_pairs(root.path()), expected);

        // Simulate the pre-pass corpus: strip the contract lines, keep the
        // parse cache (still complete — no file changed).
        let edges = root.path().join(".vfs").join("graph").join("edges.jsonl");
        let kept: String = std::fs::read_to_string(&edges)
            .unwrap()
            .lines()
            .filter(|l| !l.contains("\"service_contract\""))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&edges, kept).unwrap();
        assert!(
            service_contract_pairs(root.path()).is_empty(),
            "precondition: the stripped corpus carries no service_contract edge"
        );

        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "a full parse cache must not strand the service_contract dimension"
        );

        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "re-warm must be idempotent"
        );
    }

    #[test]
    fn generated_go_marker_is_found_in_the_file_head_not_just_line_one() {
        let licensed = format!(
            "{}// Code generated by protoc-gen-go-grpc. DO NOT EDIT.\npackage genproto\n",
            "// Copyright 2020 Google LLC\n".repeat(4)
        );
        assert!(is_generated_go(&licensed));
        assert!(is_generated_go(
            "// Code generated by protoc-gen-go. DO NOT EDIT.\npackage pb\n"
        ));
        assert!(!is_generated_go("package main\n\nfunc serve() {}\n"));
    }

    // ======================================================================
    // GAP-081 phase 2b: non-Go client anchors (Python, Java, C#/TS/JS)
    // ======================================================================

    /// A fixture body from lines — avoids string-continuation escaping and
    /// keeps each fixture readable in the test that owns it.
    fn fixture(lines: &[&str]) -> String {
        let mut body = lines.join("\n");
        body.push('\n');
        body
    }

    /// Write a fixture file (creating parents). `write_proto` stays for the
    /// proto fixtures; these are `.py`/`.java`/`.cs`/`.ts`/`.js`.
    fn write_source(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
    }

    /// One proto declaring every named service, so a phase 2b caller fixture
    /// that resolves to the right service name yields exactly one contract
    /// edge (to `protos/demo.proto`) and a caller that resolves to a wrong
    /// name yields none.
    fn write_phase2b_proto(root: &Path, services: &[&str]) {
        let mut body = String::from("syntax = \"proto3\";\n\npackage demo;\n\n");
        for service in services {
            body.push_str(&format!(
                "service {service} {{\n  rpc Call{service}(DemoRequest) returns (DemoResponse);\n}}\n\n"
            ));
        }
        write_proto(root, "protos/demo.proto", &body);
    }

    /// The contract edge every phase 2b caller fixture produces: the file the
    /// call site lives in -> the proto that declares the service it calls.
    fn phase2b_pair(from: &str) -> (String, String) {
        (from.to_string(), "protos/demo.proto".to_string())
    }

    /// (a) Python: `<Name>ServiceStub(` is a caller of `<Name>Service`.
    /// Falsification: reuse the Go shape for this form (capture a stem, then
    /// `format!("{stem}Service")`) and the pair below becomes
    /// `EmailServiceService` -> no declared service -> the assertion fails.
    #[test]
    fn python_service_stub_anchor_records_caller() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/pyservice/client.py",
            &fixture(&[
                "import demo_pb2_grpc",
                "",
                "",
                "def make_stub(channel):",
                "    stub = demo_pb2_grpc.EmailServiceStub(channel)",
                "    return stub",
            ]),
        );
        write_phase2b_proto(root.path(), &["EmailService"]);
        warm_fixture(root.path(), home.path());

        assert_eq!(
            service_contract_pairs(root.path()),
            vec![phase2b_pair("src/pyservice/client.py")],
            "a Python `<Name>ServiceStub(` call site is a dependent of the contract"
        );
    }

    /// (b) Java/Kotlin: `<Name>ServiceGrpc.newBlockingStub(|newStub(|newFutureStub(`
    /// all resolve to `<Name>Service` — and two java lines that are NOT call
    /// sites must not: the generated-stub FIELD declaration and the
    /// constructor of a hand-written wrapper class (`new AdServiceClient(`,
    /// which is only an anchor form in the C#/TS/JS languages).
    /// Falsification: drop the `(?:Blocking|Future)?` alternation and
    /// `src/javaservice/AdStubClient.java` (newBlockingStub) disappears from
    /// the assertion; register `NewServiceClient` for `.java` and
    /// `src/javaservice/WrapperClient.java` appears in it.
    #[test]
    fn java_grpc_stub_anchor_records_caller() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/javaservice/AdStubClient.java",
            &fixture(&[
                "package hipstershop;",
                "",
                "public class AdStubClient {",
                "  private final hipstershop.AdServiceGrpc.AdServiceBlockingStub blockingStub;",
                "",
                "  AdStubClient(ManagedChannel channel) {",
                "    blockingStub = hipstershop.AdServiceGrpc.newBlockingStub(channel);",
                "  }",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/javaservice/CartStubClient.java",
            &fixture(&[
                "package hipstershop;",
                "",
                "public class CartStubClient {",
                "  CartStubClient(ManagedChannel channel) {",
                "    hipstershop.CartServiceGrpc.newStub(channel);",
                "  }",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/javaservice/ShippingStubClient.java",
            &fixture(&[
                "package hipstershop;",
                "",
                "public class ShippingStubClient {",
                "  ShippingStubClient(ManagedChannel channel) {",
                "    hipstershop.ShippingServiceGrpc.newFutureStub(channel);",
                "  }",
                "}",
            ]),
        );
        // Field declaration only — no factory/constructor call anywhere.
        write_source(
            root.path(),
            "src/javaservice/FieldOnly.java",
            &fixture(&[
                "package hipstershop;",
                "",
                "public class FieldOnly {",
                "  private final hipstershop.AdServiceGrpc.AdServiceBlockingStub blockingStub;",
                "}",
            ]),
        );
        // A wrapper class's own constructor: matches the C#/TS/JS form, not
        // the Java one.
        write_source(
            root.path(),
            "src/javaservice/WrapperClient.java",
            &fixture(&[
                "package hipstershop;",
                "",
                "public class WrapperClient {",
                "  static WrapperClient of(String host, int port) {",
                "    AdServiceClient client = new AdServiceClient(host, port);",
                "    return client;",
                "  }",
                "}",
            ]),
        );
        write_phase2b_proto(
            root.path(),
            &["AdService", "CartService", "ShippingService"],
        );
        warm_fixture(root.path(), home.path());

        let mut expected = vec![
            phase2b_pair("src/javaservice/AdStubClient.java"),
            phase2b_pair("src/javaservice/CartStubClient.java"),
            phase2b_pair("src/javaservice/ShippingStubClient.java"),
        ];
        expected.sort();
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "the three java stub factories are callers; the field declaration \
             and the wrapper constructor are not"
        );
    }

    /// (c) C#/TS/JS: `new <Name>ServiceClient(` is a caller of `<Name>Service`.
    /// Falsification: drop the `new_client` form from `stub_anchor_forms` (or
    /// from `NonGoAnchorRes`) and every expected pair below vanishes.
    #[test]
    fn csharp_or_ts_new_client_anchor_records_caller() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/cartservice/tests/CartServiceTests.cs",
            &fixture(&[
                "namespace CartService.Tests;",
                "",
                "public class CartServiceTests {",
                "    public void AddItem(Channel channel) {",
                "        var cartClient = new CartServiceClient(channel);",
                "    }",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/tsservice/client.ts",
            &fixture(&[
                "export function makeClient(addr: string) {",
                "  const emailClient = new EmailServiceClient(addr);",
                "  return emailClient;",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/jsservice/client.js",
            &fixture(&[
                "function makeClient(addr) {",
                "  const adClient = new AdServiceClient(addr);",
                "  return adClient;",
                "}",
            ]),
        );
        write_phase2b_proto(root.path(), &["CartService", "EmailService", "AdService"]);

        // The mapping itself, asserted directly (a mutation that drops the
        // form shows up here as a precise missing-pair diff rather than as a
        // fixture that produced no edge at all).
        let sources: Vec<PathBuf> = [
            "src/cartservice/tests/CartServiceTests.cs",
            "src/tsservice/client.ts",
            "src/jsservice/client.js",
        ]
        .iter()
        .map(|rel| root.path().join(rel))
        .collect();
        let sites = collect_service_call_sites(&sources, root.path());
        let mut found: Vec<(String, String)> = sites
            .callers
            .iter()
            .flat_map(|(service, files)| {
                files
                    .iter()
                    .map(move |file| (service.clone(), file.clone()))
            })
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![
                (
                    "AdService".to_string(),
                    "src/jsservice/client.js".to_string()
                ),
                (
                    "CartService".to_string(),
                    "src/cartservice/tests/CartServiceTests.cs".to_string()
                ),
                (
                    "EmailService".to_string(),
                    "src/tsservice/client.ts".to_string()
                ),
            ],
            "each C#/TS/JS form maps to the service name spelled in the call"
        );

        warm_fixture(root.path(), home.path());

        let mut expected = vec![
            phase2b_pair("src/cartservice/tests/CartServiceTests.cs"),
            phase2b_pair("src/tsservice/client.ts"),
            phase2b_pair("src/jsservice/client.js"),
        ];
        expected.sort();
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "a C#/TS/JS `new <Name>ServiceClient(` call site is a dependent of \
             the contract"
        );
    }

    /// (c-2c) GAP-081 phase 2c: the ESM/CJS module flavours of the same
    /// JavaScript language reach the anchor pass — a `.mjs`/`.cjs` gRPC-web
    /// caller is a dependent of the contract exactly like its `.js` twin —
    /// while a `.mjs` file with no form match stays out.
    ///
    /// Two independent halves, both load-bearing:
    /// - DISCOVERY: before phase 2c `Language::from_extension` returned `None`
    ///   for `mjs`/`cjs`, so `collect_source_files` never put those paths in
    ///   `source_files` and this scan never saw the file at all. Falsification:
    ///   drop `"mjs" | "cjs"` from `from_extension` and the two expected pairs
    ///   below vanish from `service_contract_pairs` even though
    ///   `stub_anchor_forms` still names the extensions.
    /// - ANCHOR FORM: `stub_anchor_forms` must map those extensions to
    ///   [`StubAnchorForm::NewServiceClient`], because the discovery half alone
    ///   would only give the file an AST (import edges), never a service edge.
    ///   Falsification: drop `"mjs" | "cjs"` from that arm and the same two
    ///   pairs vanish from the anchors while the files stay discovered.
    #[test]
    fn mjs_and_cjs_new_client_anchor_records_caller() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/esm/client.mjs",
            &fixture(&[
                "import { CartServiceClient } from './gen/cart_grpc_web_pb.js';",
                "",
                "export function makeClient(addr) {",
                "  return new CartServiceClient(addr);",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/cjs/client.cjs",
            &fixture(&[
                "const { AdServiceClient } = require('./gen/ad_grpc_web_pb.js');",
                "",
                "module.exports.makeClient = function (addr) {",
                "  return new AdServiceClient(addr);",
                "};",
            ]),
        );
        // No `new <Name>ServiceClient(` anywhere: a plain module in the same
        // corpus must contribute no anchor (the assertion below cannot pass
        // merely because every `.mjs` file became a caller).
        write_source(
            root.path(),
            "src/esm/plain.mjs",
            &fixture(&[
                "import { readFile } from 'node:fs/promises';",
                "",
                "export const load = (path) => readFile(path, 'utf8');",
            ]),
        );
        write_phase2b_proto(root.path(), &["CartService", "AdService"]);

        // The mapping itself, asserted directly: a mutation that drops the
        // form shows up as a precise missing-pair diff rather than as a
        // fixture that produced no edge at all.
        let sources: Vec<PathBuf> = [
            "src/esm/client.mjs",
            "src/cjs/client.cjs",
            "src/esm/plain.mjs",
        ]
        .iter()
        .map(|rel| root.path().join(rel))
        .collect();
        let sites = collect_service_call_sites(&sources, root.path());
        let mut found: Vec<(String, String)> = sites
            .callers
            .iter()
            .flat_map(|(service, files)| files.iter().map(move |f| (service.clone(), f.clone())))
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![
                ("AdService".to_string(), "src/cjs/client.cjs".to_string()),
                ("CartService".to_string(), "src/esm/client.mjs".to_string()),
            ],
            "each `.mjs`/`.cjs` form maps to the service name spelled in the \
             call; the anchor-less module contributes nothing"
        );

        warm_fixture(root.path(), home.path());

        let mut expected = vec![
            phase2b_pair("src/cjs/client.cjs"),
            phase2b_pair("src/esm/client.mjs"),
        ];
        expected.sort();
        assert_eq!(
            service_contract_pairs(root.path()),
            expected,
            "a `.mjs`/`.cjs` `new <Name>ServiceClient(` call site is a dependent \
             of the contract — the file must reach the warm at all, and the \
             form must be registered for its extension"
        );
    }

    /// (f) GAP-081 phase 2c: the C# codegen banner. protoc's C# output carries
    /// `<auto-generated>` and does not necessarily carry `DO NOT EDIT`, and no
    /// name row covers `*.cs` — so before phase 2c a generated `*Grpc.cs` under
    /// a name the table does not know was counted as a caller of every service
    /// it declares.
    ///
    /// The decoy below carries NO other marker (no `DO NOT EDIT`, no
    /// `@generated`, no known name suffix), so the exclusion is attributable to
    /// `<auto-generated>` alone — falsification: delete that one row from
    /// [`STUB_GENERATED_MARKERS`] and the decoy becomes a caller. The live
    /// hand-written `.cs` caller in the same fixture pins the other half: a
    /// `.cs` file with no banner is still counted (the guard is banner-driven,
    /// not extension-driven).
    ///
    /// The decoy deliberately does NOT live under a `vendor/`-named directory:
    /// that name is in `DEFAULT_PRUNE_DIRS`, so a decoy placed there would be
    /// pruned before the scan and the scan assertion would pass vacuously. The
    /// discovery premise is asserted explicitly below, from the same walk the
    /// warm uses.
    #[test]
    fn csharp_auto_generated_banner_excludes_vendored_grpc_cs() {
        const DECOY: &str = "src/generated/hipstershop/CartServiceGrpc.cs";
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            DECOY,
            &fixture(&[
                "// <auto-generated>",
                "namespace Hipstershop {",
                "  public static class CartServiceClientFactory {",
                "    public static CartServiceClient Make(Channel channel) {",
                "      return new CartServiceClient(channel);",
                "    }",
                "  }",
                "}",
            ]),
        );
        write_source(
            root.path(),
            "src/cartservice/RealCaller.cs",
            &fixture(&[
                "namespace CartService;",
                "",
                "public class RealCaller {",
                "    public void AddItem(Channel channel) {",
                "        var cartClient = new CartServiceClient(channel);",
                "    }",
                "}",
            ]),
        );
        write_phase2b_proto(root.path(), &["CartService"]);

        // Discovery premise, from the SAME walk `graph warm` uses: the decoy
        // path must actually reach `source_files`. Without this the scan
        // assertion below could pass because the file was pruned, not because
        // the banner excluded it.
        let mut discovered: Vec<PathBuf> = Vec::new();
        collect_source_files(
            root.path(),
            Path::new(""),
            None,
            &[],
            &mut discovered,
            &mut ExclusionReport::default(),
        )
        .unwrap();
        let discovered: Vec<String> = discovered
            .iter()
            .map(|p| {
                p.strip_prefix(root.path())
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            discovered.iter().any(|p| p == DECOY),
            "premise: the decoy must survive discovery, or the exclusion below \
             is untested (discovered: {discovered:?})"
        );

        // Direct predicate check: the banner alone decides, with no other row
        // of either table able to answer for this file name.
        let decoy = std::fs::read_to_string(root.path().join(DECOY)).unwrap();
        assert!(
            is_generated_stub(Path::new(DECOY), &decoy),
            "`<auto-generated>` on its own must mark a generated `*Grpc.cs` as \
             generated — no name row covers `*.cs`"
        );
        assert!(
            STUB_GENERATED_NAME_SUFFIXES
                .iter()
                .all(|suffix| !"CartServiceGrpc.cs".ends_with(suffix)),
            "premise: the decoy's NAME is not in the generated-name table, so \
             the exclusion can only come from the banner"
        );

        let sources: Vec<PathBuf> = [DECOY, "src/cartservice/RealCaller.cs"]
            .iter()
            .map(|rel| root.path().join(rel))
            .collect();
        let sites = collect_service_call_sites(&sources, root.path());
        let mut found: Vec<(String, String)> = sites
            .callers
            .iter()
            .flat_map(|(service, files)| files.iter().map(move |f| (service.clone(), f.clone())))
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![(
                "CartService".to_string(),
                "src/cartservice/RealCaller.cs".to_string()
            )],
            "the generated `*Grpc.cs` is excluded; the hand-written caller \
             with no banner is still counted"
        );

        warm_fixture(root.path(), home.path());
        assert_eq!(
            service_contract_pairs(root.path()),
            vec![phase2b_pair("src/cartservice/RealCaller.cs")],
            "only the hand-written C# caller is a dependent of the contract"
        );

        let raw = std::fs::read_to_string(root.path().join(".vfs/graph/edges.jsonl")).unwrap();
        let decoys: Vec<&str> = raw
            .lines()
            .filter(|l| l.contains("CartServiceGrpc.cs"))
            .filter(|l| l.contains("\"service_contract\"") || l.contains("\"service_call\""))
            .collect();
        assert!(
            decoys.is_empty(),
            "the generated C# stub must never be a service endpoint: {decoys:?}"
        );
    }

    /// (d) The generated-stub trap: a `*_pb2_grpc.py` declares
    /// `<X>ServiceStub` for EVERY service in the project, so counting it
    /// would make it a dependent of all of them. All three real shapes are
    /// excluded — banner + generated name, stripped banner with a generated
    /// name, and a banner under a name no table knows — while a live caller
    /// in the same fixture still produces its edge (the assertion cannot pass
    /// vacuously).
    /// Falsification: delete the `is_generated_stub` guard and the three decoy
    /// files each become callers of every declared service.
    #[test]
    fn generated_stub_file_declaring_every_stub_is_never_a_caller() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/emailservice/demo_pb2_grpc.py",
            &fixture(&[
                "# Copyright 2018 Google LLC",
                "#",
                "# Generated by the gRPC Python protocol compiler plugin. DO NOT EDIT!",
                "\"\"\"Client and server classes corresponding to protobuf-defined services.\"\"\"",
                "import grpc",
                "",
                "",
                "class EmailServiceStub(object):",
                "    def __init__(self, channel):",
                "        self.Send = channel.unary_unary('/demo.EmailService/Send')",
                "",
                "",
                "class CartServiceStub(object):",
                "    def __init__(self, channel):",
                "        self.Get = channel.unary_unary('/demo.CartService/Get')",
                "",
                "",
                "class AdServiceStub(object):",
                "    def __init__(self, channel):",
                "        self.Get = channel.unary_unary('/demo.AdService/Get')",
            ]),
        );
        // Vendored stub whose banner was stripped: the file NAME is the only
        // discriminator left.
        write_source(
            root.path(),
            "src/vendor/checked_in_pb2_grpc.py",
            &fixture(&[
                "class ProductCatalogServiceStub(object):",
                "    def __init__(self, channel):",
                "        self.List = channel.unary_unary('/demo.ProductCatalogService/List')",
            ]),
        );
        // Banner under a name no generated-name table knows: the BANNER is the
        // only discriminator left.
        write_source(
            root.path(),
            "src/legacy/handwritten_looking.py",
            &fixture(&[
                "# Generated by the gRPC Python protocol compiler plugin. DO NOT EDIT!",
                "def make(channel):",
                "    return demo_pb2_grpc.CurrencyServiceStub(channel)",
            ]),
        );
        // The live caller that proves the scan is still running.
        write_source(
            root.path(),
            "src/recommendationservice/client.py",
            &fixture(&[
                "import demo_pb2_grpc",
                "",
                "",
                "def make_stub(channel):",
                "    stub = demo_pb2_grpc.EmailServiceStub(channel)",
                "    return stub",
            ]),
        );
        write_phase2b_proto(
            root.path(),
            &[
                "EmailService",
                "CartService",
                "AdService",
                "ProductCatalogService",
                "CurrencyService",
            ],
        );
        warm_fixture(root.path(), home.path());

        assert_eq!(
            service_contract_pairs(root.path()),
            vec![phase2b_pair("src/recommendationservice/client.py")],
            "only the live caller is a dependent; a generated stub that declares \
             every stub in the project is a dependent of none"
        );

        let raw = std::fs::read_to_string(root.path().join(".vfs/graph/edges.jsonl")).unwrap();
        let decoys: Vec<&str> = raw
            .lines()
            .filter(|l| l.contains("demo_pb2_grpc") || l.contains("checked_in_pb2_grpc"))
            .filter(|l| l.contains("\"service_contract\"") || l.contains("\"service_call\""))
            .collect();
        assert!(
            decoys.is_empty(),
            "generated stubs must never be service endpoints: {decoys:?}"
        );
    }

    /// (e) An anchor for a service nothing declares emits nothing, and the
    /// reason is the missing declaration — not a missed anchor. Both halves
    /// are asserted: the scan really did record the caller, and the contract
    /// pass refused to fabricate a dependent for it.
    /// Falsification: make `discover_service_contracts` emit for a caller-less
    /// declaration lookup (e.g. fall back to a default proto path) and the
    /// empty expectation fails; break the anchor regex and the scan assertion
    /// fails.
    #[test]
    fn non_go_anchor_with_no_declared_service_emits_no_edge() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_source(
            root.path(),
            "src/pyservice/client.py",
            &fixture(&[
                "import demo_pb2_grpc",
                "",
                "",
                "def make_stub(channel):",
                "    stub = demo_pb2_grpc.MissingServiceStub(channel)",
                "    return stub",
            ]),
        );
        write_phase2b_proto(root.path(), &["EmailService"]);
        warm_fixture(root.path(), home.path());

        // Half one: the anchor was seen (the scan is not silently skipping the
        // file or the form).
        let files: Vec<PathBuf> = vec![root.path().join("src/pyservice/client.py")];
        let sites = collect_service_call_sites(&files, root.path());
        assert_eq!(
            sites
                .callers
                .get("MissingService")
                .map(|files| files.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["src/pyservice/client.py".to_string()]),
            "the non-Go anchor must be recorded in the shared caller map"
        );

        // Half two: no declaration anywhere => no edge, not a fabricated one.
        assert!(
            service_contract_pairs(root.path()).is_empty(),
            "a service nothing declares must not receive a dependent"
        );
    }

    /// (f) The two families share ONE caller map: a non-Go caller of the
    /// service the Go fixture serves gains a phase 1 `service_call` edge to
    /// that Go provider, and the Go edge set itself is unchanged (it is
    /// asserted exactly, against the pinned Go expectation).
    /// Falsification: write the non-Go anchors into a second map instead of
    /// `sites.callers` and the extra `service_call` pair disappears; drop the
    /// `import_edges`-visible Go skip and the Go pairs break.
    #[test]
    fn non_go_caller_joins_the_go_provider_via_the_shared_caller_map() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        write_grpc_fixture(root.path());
        write_phase2b_proto(root.path(), &["FooService"]);
        write_source(
            root.path(),
            "src/pyservice/foo_client.py",
            &fixture(&[
                "import demo_pb2_grpc",
                "",
                "",
                "def make_stub(channel):",
                "    stub = demo_pb2_grpc.FooServiceStub(channel)",
                "    return stub",
            ]),
        );
        warm_fixture(root.path(), home.path());

        // Go semantics unchanged (the pinned Go pairs) plus exactly one new
        // caller->provider pair, contributed by the Python call site.
        let mut expected_calls = expected_foo_service_pairs();
        expected_calls.push((
            "src/pyservice/foo_client.py".to_string(),
            "src/foo/server.go".to_string(),
        ));
        expected_calls.sort();
        assert_eq!(
            service_call_pairs(root.path()),
            expected_calls,
            "a non-Go caller of a Go-served service resolves through phase 1"
        );

        let mut expected_contracts = expected_foo_contract_pairs("protos/demo.proto");
        expected_contracts.push(phase2b_pair("src/pyservice/foo_client.py"));
        expected_contracts.sort();
        assert_eq!(
            service_contract_pairs(root.path()),
            expected_contracts,
            "the same caller is a dependent of the declaring proto"
        );
    }

    /// (g) A commented-out call site is not a call site — `#`, `//` and the
    /// C-family `/*`, in the three languages the corpus anchors live in. The
    /// live caller in the same fixture keeps this from passing vacuously.
    /// Falsification: remove the `is_non_go_comment` skip and every commented
    /// file below becomes a dependent of a declared service.
    #[test]
    fn commented_out_non_go_anchor_emits_no_edge() {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let files = [
            (
                "src/pyservice/client.py",
                "# stub = demo_pb2_grpc.EmailServiceStub(channel)",
            ),
            (
                "src/javaservice/Client.java",
                "// hipstershop.AdServiceGrpc.newBlockingStub(channel);",
            ),
            (
                "src/javaservice/Block.java",
                "/* hipstershop.CartServiceGrpc.newStub(channel); */",
            ),
            (
                "src/tsservice/client.ts",
                "// const c = new ShippingServiceClient(addr);",
            ),
        ];
        for (rel, line) in files {
            write_source(root.path(), rel, &fixture(&[line]));
        }
        // Live caller: also the only thing that gives the fixture an edge at
        // all (a corpus with zero edges has no edges.jsonl to assert against).
        write_source(
            root.path(),
            "src/liveservice/live_client.py",
            &fixture(&[
                "import demo_pb2_grpc",
                "",
                "",
                "def make_stub(channel):",
                "    stub = demo_pb2_grpc.EmailServiceStub(channel)",
                "    return stub",
            ]),
        );
        write_phase2b_proto(
            root.path(),
            &[
                "EmailService",
                "AdService",
                "CartService",
                "ShippingService",
            ],
        );
        warm_fixture(root.path(), home.path());

        assert_eq!(
            service_contract_pairs(root.path()),
            vec![phase2b_pair("src/liveservice/live_client.py")],
            "commented-out anchors must not create dependents"
        );

        let sources: Vec<PathBuf> = files.map(|(rel, _)| root.path().join(rel)).to_vec();
        let sites = collect_service_call_sites(&sources, root.path());
        assert!(
            sites.callers.is_empty(),
            "no commented-out line may reach the caller map: {:?}",
            sites.callers
        );
    }

    /// The generated-stub predicate's two discriminators, including the rows
    /// the scan itself cannot exercise (`*.pb.go` never reaches it) and the
    /// head window (a banner past line 60 is not a banner).
    #[test]
    fn generated_stub_discriminators_cover_banner_and_file_name() {
        // Every banner row, on its own, in a file whose name no row knows.
        for marker in STUB_GENERATED_MARKERS {
            assert!(
                is_generated_stub(
                    Path::new("src/legacy/unknown_name.py"),
                    &fixture(&[marker, "x = 1"])
                ),
                "banner marker must be recognised on its own: {marker}"
            );
        }
        // Hardcoded corpus banner: this (not the loop above) pins the CONTENT
        // of the table — deleting a row would leave the loop passing.
        let banner = "# Generated by the protocol buffer compiler.  DO NOT EDIT!";
        assert!(is_generated_stub(
            Path::new("src/legacy/unknown_name.py"),
            &fixture(&[banner])
        ));
        // GAP-081 phase 2c, pinned as CONTENT for the same reason: the
        // canonical C#/VB.NET codegen banner, alone (no `DO NOT EDIT`, no
        // `@generated`), on a file name no row of either table knows.
        let csharp_banner = "// <auto-generated>";
        assert!(is_generated_stub(
            Path::new("src/legacy/unknown_name.cs"),
            &fixture(&[csharp_banner, "public class Foo {}"])
        ));
        // ... and it is the bracketed banner, not the bare phrase, that the
        // table keys on: prose mentioning the words is not a generated file.
        assert!(!is_generated_stub(
            Path::new("src/live/notes.py"),
            &fixture(&["# this file is not auto-generated by protoc"])
        ));
        // Every generated-name row, with no banner at all.
        for suffix in STUB_GENERATED_NAME_SUFFIXES {
            let name = format!("src/vendor/generated{suffix}");
            assert!(
                is_generated_stub(
                    Path::new(&name),
                    &fixture(&["class FooServiceStub(object):"])
                ),
                "generated file name must be recognised on its own: {suffix}"
            );
        }
        assert!(is_generated_stub(
            Path::new("src/vendor/vendored_pb2_grpc.py"),
            &fixture(&["class FooServiceStub(object):"])
        ));
        assert!(!is_generated_stub(
            Path::new("src/live/client.py"),
            &fixture(&[
                "import demo_pb2_grpc",
                "stub = demo_pb2_grpc.EmailServiceStub(channel)"
            ])
        ));

        let mut long = fixture(&["# filler"; 60]);
        long.push_str(&fixture(&[banner]));
        assert!(
            !is_generated_stub(Path::new("src/live/long_header.py"), &long),
            "the banner window is the file HEAD, not the whole file"
        );
    }

    /// REV-WARPFS-2: the crate-scope note fires only for a result set that
    /// holds crate-scoped rows, and it states the crate hop plus the GAP-048
    /// family caveat — the two things a bare row count hides.
    #[test]
    fn crate_scope_note_states_crate_hop_and_family_expansion() {
        use hilo_graph::impact::{SCOPE_CRATE, SCOPE_FILE};

        let row = |scope: &str, via: Option<&str>| hilo_graph::ImpactFile {
            path: "crates/b/src/main.rs".to_string(),
            relation: "imports".to_string(),
            depth: 2,
            scope: scope.to_string(),
            via: via.map(str::to_string),
            provenance: None,
            confidence: None,
        };

        // Nothing to explain: empty result set, or file-scoped rows only.
        assert!(crate_scope_note(&[], "crates/a/src/lib.rs").is_none());
        assert!(
            crate_scope_note(&[row(SCOPE_FILE, None)], "crates/a/src/lib.rs").is_none(),
            "a file-scoped-only result set needs no note"
        );

        // One file-scoped row among two crate-scoped ones: the note counts
        // only the crate-scoped rows and names the crate node it went
        // through, deduplicated.
        let results = [
            row(SCOPE_FILE, None),
            row(SCOPE_CRATE, Some("pkg:a")),
            row(SCOPE_CRATE, Some("pkg:a")),
        ];
        let note = crate_scope_note(&results, "crates/a/src/lib.rs")
            .expect("crate-scoped rows must produce a note");
        assert!(note.contains("2 of 3 rows are crate-scoped"), "{note}");
        assert!(note.contains("via pkg:a"), "{note}");
        assert!(note.contains("crates/a/src/lib.rs"), "{note}");
        assert_eq!(
            note.matches("pkg:a").count(),
            1,
            "the via list is deduplicated: {note}"
        );
        assert!(note.contains("GAP-048"), "{note}");
        assert!(
            note.contains("sibling pkg members"),
            "the note must name the family-expansion caveat: {note}"
        );
        assert!(note.starts_with("note: "), "{note}");
        assert_eq!(note.lines().count(), 1, "the note is one line: {note}");
    }

    /// A rendered harmonic answer, in the engine's own shape.
    fn harmonic_fixture() -> &'static str {
        "## MAP\nsrc/a.rs →\n  - A\n\n## SIGNATURES\nsrc/a.rs:1  fn a()\n\n## DETAIL\nsrc/a.rs [provenance=ast_exact, score=1.00]\nfn a() {}\n\n"
    }

    /// DF-WARPFS-118 acceptance, CLI half: `--tier detail` must hand back the
    /// DETAIL section — the file's exact lines — and nothing else, because the
    /// acceptance criterion is stated as a `--tier detail` invocation and the
    /// flag did not exist before the fix.
    #[test]
    fn understand_tier_selection_keeps_only_the_requested_section() {
        let text = harmonic_fixture();

        let detail = select_tier_sections(text, Some("detail")).unwrap();
        assert!(detail.starts_with("## DETAIL\n"), "got: {detail:?}");
        assert!(
            detail.contains("src/a.rs [provenance=ast_exact, score=1.00]"),
            "the DETAIL header must survive the slice, got: {detail:?}"
        );
        assert!(
            !detail.contains("## MAP") && !detail.contains("## SIGNATURES"),
            "no other tier may print, got: {detail:?}"
        );

        let map = select_tier_sections(text, Some("MAP")).unwrap();
        assert!(
            map.starts_with("## MAP\n"),
            "tier names are case-insensitive"
        );
        assert!(!map.contains("## DETAIL"), "got: {map:?}");

        // The slice is exactly the text the full answer carried: same bytes,
        // no re-render.
        assert!(
            text.contains(map.trim_end()),
            "MAP slice must come from {text:?}"
        );
    }

    /// `--tier all` and an absent flag both print the whole answer; an unknown
    /// value fails with the accepted set named rather than silently printing
    /// everything to a caller who asked for one tier.
    #[test]
    fn understand_tier_selection_defaults_to_the_whole_answer_and_rejects_unknown() {
        let text = harmonic_fixture();

        assert_eq!(select_tier_sections(text, None).unwrap(), text);
        assert_eq!(select_tier_sections(text, Some("all")).unwrap(), text);

        let err = select_tier_sections(text, Some("detial"))
            .expect_err("an unknown tier must be an error");
        let message = err.to_string();
        assert!(
            message.contains("detial"),
            "error names the value: {message}"
        );
        assert!(
            message.contains("map, signatures, detail, all"),
            "error names the accepted set: {message}"
        );
    }

    /// DF-WARPFS-160: the plain-text report must state the predicate it is
    /// actually derived from. The list comes from import/test edges only, so a
    /// file exercised by a test that SPAWNS the binary looks untested; without
    /// the predicate line a reader concludes "no test exercises this at all".
    /// This is the formatting seam, asserted without a warmed graph.
    #[test]
    fn untested_files_text_names_the_import_edge_predicate() {
        let files = vec![
            "hilo-cli/src/commands/graph.rs".to_string(),
            "hilo-graph/src/graph.rs".to_string(),
        ];
        let text = format_untested_files(&files);

        assert!(
            text.contains("2 untested file(s):"),
            "the count line keeps its historical shape: {text:?}"
        );
        assert!(
            text.contains("IMPORTS"),
            "the predicate must be named literally (IMPORTS): {text:?}"
        );
        assert!(
            text.contains("CLI/integration tests"),
            "the CLI-invocation blind spot must be stated: {text:?}"
        );
        // The per-file listing lines keep their exact historical shape.
        for f in &files {
            assert!(
                text.contains(&format!("\n  {f}\n")) || text.ends_with(&format!("  {f}\n")),
                "expected an unchanged `  <path>` line for {f}: {text:?}"
            );
        }
        // The predicate sits after the count line and before the blank line
        // that separates it from the listing, so no path can be misread as it.
        let count_at = text.find("untested file(s):").unwrap();
        let pred_at = text.find("predicate:").unwrap();
        let first_file_at = text.find(&files[0]).unwrap();
        assert!(count_at < pred_at && pred_at < first_file_at, "{text:?}");
    }

    /// DF-WARPFS-160: the empty case keeps the historical single line (an
    /// existing consumer's `All files have test coverage.` check still matches);
    /// the note is only added where a list could be misread.
    #[test]
    fn untested_files_text_empty_case_keeps_the_historical_line() {
        assert_eq!(
            format_untested_files(&[]),
            "All files have test coverage.\n"
        );
    }
}
