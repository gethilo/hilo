# Incremental `graph warm` (DF-WARPFS-183)

<!-- ch:trace row=DF-WARPFS-183 spec=.coding-hermes/board/tasks.jsonl#DF-WARPFS-183 wave=warpfs-foreman-2026-11-30-17-20-36.json#rows[0] test=hilo-graph/src/dirty.rs::tests + hilo-graph/src/content_hash.rs::tests + hilo-graph/src/freshness.rs::built_at_head_matches_* + hilo-cli/src/commands/graph.rs::warm_* doc=docs/incremental-warm.md evidence=/home/kara/.hermes/cache/scratch/warpfs-172036/183/battery.log witness=/home/kara/.hermes/cache/scratch/warpfs-172036/183/battery.log verdict=none -->

`hilo graph warm` re-parses only what changed. This document is the
behavior contract for that incremental path; the legacy `--changed`
mtime-cutoff mode keeps its exact historical semantics and is unaffected.

## The three warm plans

Every non-`--changed` warm picks one of three plans before parsing, from
the freshness ledger (`.vfs/graph/state.json`, the built-at HEAD record
DF-WARPFS-83 stamps on every completed warm) and at most one `git status`
call:

1. **Git-native incremental** (built-at HEAD == current HEAD): the dirty
   set comes from ONE `git status --porcelain=v1 --untracked-files=all`
   call (`hilo_graph::dirty::git_dirty_set`), rebased onto the warm root.
   * modified (tracked content differs) → re-parsed outright, even when
     the (mtime, size) fingerprint still matches the parse cache;
   * added / untracked → confirmed with the (mtime, size) fingerprint and
     a blake3 content hash before a re-parse (git has no content baseline
     for an untracked file);
   * deleted → the prune pass owns the rows.
2. **HEAD moved** (commit / pull / rebase between the built-at sha and
   now): the dirty set is the UNION of the worktree status and a
   `git diff --name-status --no-renames <built-at> <HEAD>` call
   (`hilo_graph::dirty::git_commit_dirty_set`). This is the state `git
   status` cannot see — a pull rewrites both the index and the worktree,
   so the status comes back clean while the content moved under the
   graph. The union is the same set of files a full rebuild would
   enumerate as *possibly* different from what warm last saw, so the
   correctness guarantee of a full rebuild holds without paying one after
   an ordinary post-commit warm.
3. **No readable built-at sha** (not a git repository, git unavailable,
   never stamped, corrupt ledger, garbage-collected sha): no force set at
   all. Every (mtime, size) stat miss is confirmed with blake3
   (`hilo_graph::content_hash`) before a re-parse — the owner's
   hash-first directive: stat pass first, content hash only the
   candidates. A touch-only change hashes to the same digest and is
   skipped; a real edit hashes differently and is re-parsed.

All three plans share the ONE parse cache (`.vfs/graph/.parse_cache.json`,
now keyed with a blake3 `h` field per entry) and the ONE freshness
ledger — no new store. Parse-cache entries written before this feature
carry no `h` field; they confirm nothing and are re-parsed once, then
re-stamped.

## Re-resolution

Warm re-resolves an edge only by re-parsing the file that owns it. When
the file LIST changes (a source file appeared or disappeared), the files
whose edges a re-derivation could change are re-parsed:

* owners of a cached edge whose `to` is a node form an ADDED file
  satisfies (`PkgResolver`);
* owners of guessed/unresolved edges (lexical / unresolved rows);
* for Rust adds, every cached file in the same crate — Rust import
  emission depends on target existence, so a `use crate::missing::…`
  whose module file was absent is *skipped* at parse time and leaves no
  cached trace; only a crate-scoped re-derivation can discover the edge
  once the module exists.

`exact_file` edges from untouched files are never in this set: a list
change cannot alter an edge whose endpoints both exist, so their rows
stay byte-identical across the warm. In languages whose import rows are
path-form pseudo-nodes (`pkg:` — Go, Python, Kotlin, …) resolution to a
file happens at query time (`PkgResolver` / impact), so `impact` answers
change as soon as the tree changes, with no edge-row rewrite.

## Prune on delete

A deleted source file's rows leave `.vfs/graph/edges.jsonl` (missing-path
rule of `hilo_graph::prune`), the DuckDB cache (`prune_cache`), and — new
in DF-WARPFS-183 — the parse cache, in the SAME warm pass, even when
nothing else was re-parsed.

## Symbol index delta

The persisted symbol index (`.symbols_cache.json`, the query-side
vocabulary) used to pay a whole-corpus tree-sitter rescan on the
full-write path — the difference between a ~3 s and a ~5.5 s warm. The
incremental warm refreshes it as a delta instead: one hash-only pass
refreshes the corpus fingerprint and per-file stat identities, and every
path whose stat moved takes its vocabulary from its parse-cache entry
(warm derived the exact vocabulary for those bytes this run) or, when the
parse cache cannot prove it, from the file's own bytes alone.

## What warm prints

```
  incremental: 1 modified, 0 added, 1 deleted (git dirty set)
  incremental: 2 re-parse shard(s): Go=1, Rust=1
  incremental: re-resolving 1 file(s) whose edges a file-list change can upgrade
  parse cache: 1463/1464 files skipped (unchanged)
```

The shard line is per-language accounting of the re-parse work the warm
owes, reported on the same summary surface warm already uses.

## Measured (acceptance battery, consensus corpus copy, 2026-11-30)

| arm | result |
|-----|--------|
| full cold warm | ~9.5-10.3 s |
| warm with zero changes | ~3.1-3.4 s (fast path, all cached) |
| warm after a touch-only change | same, 1464/1464 files skipped |
| warm after a real one-file edit | ~3.4-4.6 s, 1 file re-parsed |
| warm after a delete | rows pruned from edges.jsonl, graph.db and the parse cache |
| warm after an add | new rows appear; untouched rows byte-identical |
| non-git tree | same skip/re-parse decisions through the hash fallback |

The full log is the acceptance battery's evidence artifact; see the
`ch:trace` marker at the top of this file.
