---
name: hilo-usage
description: "How to USE hilo (warpfs) — the agent-first virtual filesystem — for real work: fresh-machine no-sudo install (run 35), init/warm/query workflows, verified per-language workarounds, sandbox reality + MCP HTTP facts as of 2026-10-16 (run 44); run 46 (2026-10-20) adds the warm-before-query law, the pkg-vs-file query-form gap, and the core.hooksPath check before init; run 46c (2026-10-20) adds the number-reading rules (symbol nodes counted as files, the audit unknown-bucket claim, what impact does NOT see) and measured timings."
version: "1.5.0"
category: software-development
---

# Using Hilo (warpfs) — field guide for agents

## 2026-12-05 dogfood caution

On a disposable target checkout use `hilo init --no-hooks`, then `hilo graph warm` before impact queries. Bind `hilo --version` to the intended source revision: the executable used in this run was older and dirty, so its results do not establish current behavior. Crate-scoped results are broader than direct file imports; check representative results against source. See `docs/dogfood-warpfs-2026-12-05-211609.md` for the run and its limitations.

## 2026-12-05 verified walk (tick warpfs-dogfood-2026-12-05-20-26-06) — HEAD build, use this over the caution above

Built HEAD `9759269` from `git archive` on a bare agent through the no-sudo path (sha256
`2ce227bd…`), ran it on an 825-file Go corpus (crier snapshot). Measured: `init` 0.01 s; cold
`graph warm` **5.82 s** / 12,209 edges / 889 files; no-change warm 2.09 s; warm after one edit
**1.97 s** with honest `incremental: 1 modified … Go=1` lines; point queries 0.04–0.41 s; `audit`
1.25 s; MCP `initialize`/`tools/list` (20 tools)/`vfs_graph_impact` call clean; `serve --http`
answers `/health` + `/metrics` and fails loudly (rc=1) when the port is taken. Time to first
blast-radius answer ≈ 6.4 s. Evidence: `.coding-hermes/evidence/warpfs-dogfood-2026-12-05-20-26-06/`,
report `docs/dogfood/2026-12-05-integration.md`.

Read these before trusting the help text:
- **`graph warm --help` overpromises JIT (DF-WARPFS-189).** With only `hilo init` run, `related`,
  `understand`, `search` and `audit` answer, but `impact`, `stats`, `module` and `untested` exit 1
  `No complete graph warm found`. Warm once before any of those four.
- **A "graph is out of date … run a full `hilo graph warm`" warning right after a warm is a false
  positive for uncommitted files (DF-WARPFS-190).** The warm already parsed the file; no number of
  warms clears it — only committing does. Do not loop on warm; the data is fresh.
- **The `File census` "predates the last warm" sentence is definitional noise (DF-WARPFS-43-R2)**:
  compare all edge sources against import-contributing files, so it fires on graphs warmed seconds
  ago. Size a graph from `Total edges` / `edges.jsonl`, not from that sentence.
- Default `impact` depth is 10 and returns the full transitive closure (254 rows / 37 KB for a leaf
  file). Start at `--max-depth 2` and read `scope=` / `via pkg:` per row.

Hilo pre-computes a dependency graph for a codebase and answers structural
questions (blast radius, importers, coverage, classification) without file
reads — via CLI, MCP (20 tools), or FUSE xattrs. Rust workspace at repo
root; binary is `hilo` (not `hilo-cli`).

## Fresh-machine no-sudo install (run 35, 2026-10-10, PROVEN on a bare Debian 13 agent)

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --profile minimal
source "$HOME/.cargo/env"
git clone https://github.com/gethilo/hilo.git && cd hilo
cargo build --release -p hilo-cli --no-default-features --features vendored-openssl
cp target/release/hilo ~/.cargo/bin/hilo
```

- Cold build 26m32s measured (README's 15-30min estimate is accurate); no sudo,
  no pkg-config, no libfuse3-dev needed. Binary has ZERO libfuse3 link.
- On a fresh box `attr` (getfattr) is absent — xattr-inspection doc examples
  need `apt install attr`; Hilo itself does not.
- `hilo meta` syntax: `hilo meta --set KEY --value VAL <path>`; get = `hilo meta <path>`.
- DF-WARPFS-115: `hilo mount <dir>` prints "Hilo mounted at <dir>" then fails
  ENOENT when <dir> doesn't exist — mkdir the mount point FIRST.
- DF-WARPFS-116: `graph search` self-describes as semantic (TF-IDF+BM25) but on
  a small corpus it is lexical over file/package names; a real symbol can
  return "No results found".
- On shared build hosts, write build logs to $HOME, never /tmp (tenant collisions).

# Using Hilo (warpfs) — field guide for agents

Hilo pre-computes a dependency graph for a codebase and answers structural
questions (blast radius, importers, coverage, classification) without file
reads — via CLI, MCP (20 tools), or FUSE xattrs. Rust workspace at repo
root; binary is `hilo` (not `hilo-cli`).

## Setup (any repo)

```bash
git clone https://github.com/gethilo/hilo.git && cd hilo
cargo build --release -p hilo-cli     # ~7-19 min FIRST build (duckdb-sys);
cp target/release/hilo ~/.cargo/bin/  #   incremental after: seconds
cd /your/target/repo
hilo init && hilo graph warm && hilo classify
```

Requirements reality (verified on 3 fresh boxes): rustup + gcc + make.
clang/CMake listed in README are NOT needed unless you deviate from the
default build. libfuse3-dev only for mounts.

## Run 47 (2026-10-23, real MCP client on a Go/TS repo): read this before serving MCP

1. **NEVER set `performance.rate_limit_rps` above 0 with a standard MCP
   client.** At HEAD cb65cc8a every throttled `tools/call` is answered with a
   frame carrying `"id": null`, and the official Python SDK (`mcp==1.28.0`)
   REFUSES it (`id.int`/`id.str` validation error), kills its stdout reader,
   and then hangs — the client never returns, it does not raise a usable
   error. At `rate_limit_rps: 1` even the first tool call is rejected, so the
   server handshakes and answers nothing. Leave the knob at 0 (DF-WARPFS-166).
2. **`graph stats`'s census line is unusable right after a commit.** The
   `post-commit` hook runs `graph warm --changed`, which rewrites
   `.vfs/graph/coverage.json` with the INCREMENTAL run's counts: on a 786-file
   repo the same `graph stats` prints `Total files: 890` and `warm last
   counted 1 discovered files` (DF-WARPFS-167). Read `Total edges` /
   `Components`, never the census sentence, unless you just ran a FULL warm.
3. **A fresh clone has NO hooks** — `.git/hooks/` is not tracked, so the map
   never refreshes itself and nothing says it is stale. A new importer was
   invisible to `graph impact` with no warning until `hilo init` installed the
   hooks (DF-WARPFS-168). On any clone: run `hilo init` (the docs call it
   "usually unnecessary"; it is what installs the refresh) or re-`warm` after
   edits, and treat an impact count as an as-of-last-warm fact.
4. **Verified correct at HEAD (use it with confidence):** MCP
   `vfs_graph_impact` on a `pkg:` path returns `dependents` equal to the grep
   importer set (16/16) and `total` = unique union (16, not 32) —
   REV-WARPFS-10 holds; `hilo init` refuses a host-wide `core.hooksPath` and
   writes nothing — DF-WARPFS-162 holds.

## The one rule that saves you: match the query form to the language

The graph stores edge targets in language-specific dialects. FILE-form
`impact`/`related` resolves for Rust crate roots, and (verified 2026-10-23 at
HEAD cb65cc8a on a Go repo) **for a real Go FILE** — `graph impact
internal/context/compiler.go` listed the whole package's importers at depth 2.
It does NOT resolve for a DIRECTORY path or for a non-crate-root path, so when
a file-form answer is empty the dialect form below is still the reliable query:

| Language | edges target | working blast-radius query |
|---|---|---|
| Rust | `pkg:<crate>` (+ family) | file-form OK on crate roots; `pkg:<crate>` always works |
| Go | `pkg:<full-import-path>/<dir>` | resolve file's dir → `pkg:<module>/<dir>` |
| Python | `pkg:<module.dots>` | drop `.py`, slashes→dots → `pkg:<module>` |
| TS/JS | `local:<relative-specifier>` | query the EXACT specifier: `hilo graph related 'local:./pluginContainer' --direction reverse` (each `./x` vs `../server/x` variant is a separate query — GAP-069) |
| Java | `pkg:<fully.qualified.Class>` | drop `.java`, slashes→dots → `pkg:com.foo.Bar` (verified exact: 112/112 on gson; file-form answers empty — DF-WARPFS-34) |

If a file-form answer says "No dependents found" on a non-Rust repo,
**do not trust it** — resolve the dialect form and re-query. Empty result
is structural, not informational (verified: file had 24 incoming edges).
The same defect makes `graph stats`'s **Orphans** block wrong on those
repos: gson's `Gson.java` is listed as having no incoming edges while 194
edges target `pkg:com.google.gson.Gson` (DF-WARPFS-34).

## Run 11 (2026-09-23, Java + concurrency): read this before parallel queries

1. **Run ONE `hilo` graph command at a time.** Every command opens
   `graph.db` read-write (hilo-graph/src/graph.rs:1080) and DuckDB allows a
   single writer, so 7 of 8 parallel invocations died with
   `Could not set lock on file … (DF-WARPFS-33)`. If you fan out queries,
   serialize them, or expect the failures.
2. **A `--triggers` mount leaks after unmount.** `fusermount3 -u` returns 0
   but the daemon kept running and held the graph.db lock ≥26 s (until
   killed) on 2/2 runs, while a plain mount exits within 4 s (DF-WARPFS-32).
   After unmounting a trigger mount, check for a surviving
   `hilo mount … --triggers` process and `hilo graph stats` before trusting
   the lock is free.
3. **Java symbol/coverage surfaces are weak:** `graph understand` symbols
   come back as `@Override`-style fragments and the defining file is often
   missing from the pack (DF-WARPFS-35); `classify` leaves public API classes
   `role=unknown` while tagging `metrics/**/*Benchmark.java` as `entrypoint`
   (DF-WARPFS-36); `module` reports `Tests: 0.0%` with 1744 `tested_by` edges
   present (DF-WARPFS-37).
4. **`hilo init` DOES write `.gitignore` entries at HEAD** (2026-10-23 run 47: on a
   clone of a foreign project it appended 13 lines — a DuckDB wildcard section plus a
   managed block hiding `graph.db*`, `.parse_cache.json`, `.symbols_cache.json`,
   `.last_warm`, `.last_reconcile`). The old DF-WARPFS-38 advice ("init writes no
   `.gitignore` entries, add them yourself") is **stale**; do not hand-maintain those
   lines. What is still true: `.vfs/manifest.yaml` and `.vfs/graph/edges.jsonl` are
   inventory truth and must stay tracked, and an entry `init` adds for a file the repo
   ALREADY tracks (e.g. `.symbols_cache.json`) is a no-op, so such a repo sees that file
   go dirty after every warm.

## FFI (Python) consumer — the working recipe (run 11, 2026-09-23)

The FFI really works from Python; the documented flow just stops one step
short of a loadable module (DF-WARPFS-40):

```bash
cd hilo-ffi
mkdir -p /tmp/bind/python && rm -rf /tmp/bind/python/*
# documented generator (the repo builds it; `cargo run -p hilo_ffi --bin uniffi-bindgen -- generate …` is the same thing)
uniffi-bindgen generate src/hilo.udl --language python --no-format --out-dir /tmp/bind/python
cargo build -p hilo_ffi                      # DOCUMENTED build = debug, ~8s warm; --release = 45min+ duckdb C++
cp ../target/debug/libhilo_ffi.so /tmp/bind/python/libuniffi_hilo.so   # ← the undocumented step
LD_LIBRARY_PATH=/tmp/bind/python python3 -c "
import sys; sys.path.insert(0, '/tmp/bind/python'); import hilo
h = hilo.HiloHandle('/abs/path/to/repo')      # ctor takes the repo root; no cwd dependency
print(h.vfs_graph_stats())                    # GraphStats(total_files=…, total_edges=…, tested_pct=…)
print(h.vfs_graph_impact('pkg:com.foo.Bar', 3).total)
print(hilo.vfs_get_metadata('/abs/path/f.rs', 'user.vfs.role'))   # namespace fn, no handle
"
```

Notes: the generated `hilo.py` hard-codes `libuniffi_hilo.so` **in its own
directory** (hilo.py:449-451), so the copy is the whole trick. Verified calls:
`vfs_get_metadata` (reads xattrs the CLI wrote — cross-surface), `HiloHandle`,
`vfs_graph_stats`, `vfs_graph_impact` (112 == grep truth on gson),
`vfs_graph_related` (forward edges), `vfs_list_directory`.


## Verified-fast paths (trust these)

- `graph stats` / `related` / `search` / `untested`: ~20-30ms at 1-5k files
- `graph impact 'pkg:x'`: ~20-100ms
- Incremental: touch files → `graph warm --changed` (~1s, reparses only changes)
- Byte-deterministic stats output (safe to diff across runs/machines)
- `hilo mount <dir> --daemon` → instant; xattrs visible to `getfattr` through
  the mount; unmount with `fusermount -u <dir>`

## Traps (each burned a real run)

1. **`graph clean` then `graph warm` leaves the graph EMPTY (GAP-070).**
   clean deletes edges but not the parse cache; warm says "all cached,
   graph unchanged" and stats says "Graph cache is empty." Fix:
   `rm .vfs/graph/.parse_cache.json && hilo graph warm`.
2. **`hilo meta` syntax is attr-first:** `hilo meta <path> --set <attr>
   --value <val>`. The `--set attr=value` typo now errors cleanly (rc 1,
   GAP-067 fixed) — previously it silently wrote a garbage xattr.
3. **`hilo serve --mcp` is NDJSON** (one JSON-RPC message per line).
   LSP Content-Length framing → `-32700 Parse error`. stdout is pure
   JSON (20 tools); tracing goes to stderr.
4. **`hilo init` without `.git/` is fine** (skips hooks with a warning),
   but `hilo serve --mcp` requires `hilo init` in that project first.
5. **HOME graphs are refused** without `--allow-home` (vendor/HOME guard,
   on by default — this is correct behavior, don't override casually).

## Coverage queries: read the edges, not the summary

`graph untested` / `graph module` under-report on non-Rust repos because
they don't resolve all tested_by target dialects (GAP-066 fixed for
pkg-form; GAP-071 open for TS/JS `local:`-form). Ground truth that always
works:

```bash
grep -c '"rel":"tested_by"' .vfs/graph/edges.jsonl
grep '"rel":"tested_by"' .vfs/graph/edges.jsonl | grep -c '"to":"local:\.\./<module>"'
```

## Understand/search expectations

`graph search` is lexical (TF-IDF/BM25), fast, ranks the right module —
but prints raw `local:` node names on TS/JS (GAP-072). `graph understand`
MAP needs symbol-extraction parity for TS/JS (GAP-037 family); treat its
empty bullets as "not extracted", not "no symbols".

## MCP quickstart

```bash
printf '%s\n%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | hilo serve --mcp
```

20 tools; `vfs_graph_impact` with a `pkg:`/`local:` dialect path works,
file paths on Go/Python/TS currently return `{"total":0}` without an
error flag — same trap as the CLI.

## FUSE mount: read this BEFORE you mount anything (run 7, 2026-09-20)

The mount is the surface the README leads with, and the one most likely to
waste your time. Three hard rules:

1. **Do not pre-emptively edit `/etc/fuse.conf`** (DF-WARPFS-6 / DF-WARPFS-52).
   Neither `hilo mount` nor `hilo workspace mount` requests `allow_other` by
   default — auto-unmount is only emitted alongside an explicit
   `--allow-other`, because fuser otherwise pairs `auto_unmount` with
   `allow_other` and `fusermount3` then refuses the mount on a stock box
   (`option allow_other only allowed if 'user_allow_other' is set`). If you
   *do* pass `--allow-other` (multi-user only), the failure names the exact
   `/etc/fuse.conf` line to add. Verify with
   `grep -v '^#' /etc/fuse.conf | grep user_allow_other` before blaming the
   mount.
2. **Do not walk the mount with `find` / recursive glob / `git status`**
   (DF-WARPFS-5). `readdir` on an **empty** directory never returns a reply,
   so `find <mount> -type f` returns 0 rows and hangs forever on any repo
   with one empty dir. Non-empty dirs answer in ~110 ms. Always cap with
   `timeout` and treat "0 rows + no error" as a hang, not an empty result.
3. **The mount serves ignored trees** — `.git/`, `.vfs/`, and `target/`
   (130 GB here) despite `hilo ignore check target/` saying `ignored: true`
   (DF-WARPFS-7). The mount does not consult the ignore stack at all.

What DOES work through the mount (verified): exact sizes and sha256 match
disk; `cat` works; `user.vfs.*` xattrs set by `hilo classify` read back
through the mount and `hilo meta <mount-path>` resolves them. So xattr
queries through a mount are safe **if** you address the file directly rather
than walking the tree. Unmount with `fusermount3 -u <dir>` — clean, no
leftover process.

Timestamps through the mount are fabricated: every file reports the mtime of
the stat call, so "what changed recently?" is unanswerable there
(DF-WARPFS-8). Use the real working tree for anything mtime-based.

## Run 39 (2026-10-10) — FUSE mount RE-DISCOVERY: run 7's rules 1-3 are FIXED; new traps

Re-drove the mount on a 222-file/3524-edge scratch copy at HEAD 3a62d63b. The
run-20 blockers no longer exist: default `mount --daemon` works on this box
(DF-6 fix), empty/nested readdir instant (DF-5/48), `.git` excluded (DF-7),
mtimes byte-identical to disk (DF-8), no process leak after unmount (DF-32),
no graph.db lock held while mounted (DF-30). Read-only is the documented
contract (hilo-permissions.md:19); writes get honest EROFS. Xattr passthrough
(set via `hilo meta` on the repo path, read through the mount with `hilo meta`
AND `getfattr`) is clean.

New traps (rows DF-WARPFS-133/134/135, full evidence in
`docs/dogfood/2026-10-10-run39-fuse-rediscovery.md`):

1. **`graph related` on an ABSOLUTE path silently returns "No outgoing edges"
   exit 0** (DF-133). Same file via repo-relative path → full edges; absolute
   path of the underlying repo fails identically, so it is absolute-path
   resolution, not the mount. `graph impact`/`understand` handle absolute
   paths fine. From a mount path, use the repo-relative form — or better,
   make the CLI canonicalize (fix direction filed).
2. **`--triggers --daemon` gives you NO signal** (DF-134): trigger logging
   goes to stderr, daemon mode captures stdout only. Foreground control shows
   the same edit firing ~6-10s after the write (inotify + 500ms debounce +
   lazy DuckDB open). If you need to SEE triggers fire, run the mount in the
   foreground under a timeout, not `--daemon`.
3. **Traversal cost is real on a corpus this size** (DF-135): cold first
   `find -name '*.rs'` 14-20s, warm 1.16-2.1s vs 9ms native (~129x), even
   with graph.db pre-warmed (the mount never touches it). Profiled: ~52% of
   daemon samples in std::path parse/compare inside readdir's
   `Path::parent()` + ~12.6% in populate_directory's linear `.any()` scan.
   Prefer bounded, shallow reads through the mount on big trees; this
   UPDATES PERF-011.

## Status snapshot (2026-09-20, run 7)

- ✅ Rust/Go/Python pkg-form workflows + CLI/graph surface: SHIPPABLE
- ✅ Installability: proven on 3 independent fresh boxes (build 1142-1217 s)
- 🟡 Mount: 🟡 PROMISING-BUT-ROUGH — unusable on a stock box (DF-WARPFS-6)
  and traversal-hostile (empty-dir hang DF-WARPFS-5, ignore gap DF-WARPFS-7,
  fabricated mtimes DF-WARPFS-8). xattr-through-mount DOES work.
- 🟡 TS/JS: value real (warm/classify/FUSE/stats all clean) but blast
  radius + coverage need the dialect workarounds above (GAP-069/071/072)
- Full run histories: `docs/dogfood/` (7 integration reports +
  diagnostics.md); run 7 = `2026-09-20-run7-fuse-integration.md`

## Backends + FFI: read this BEFORE you mount or embed anything (run 8, 2026-09-20)

Two surfaces nobody had used before run 8. Both currently require workarounds.

**S3 backend overlay — use `workspace sync`, not `backend sync`.** They are
different engines with different flags and different bugs. For pushing a local
directory to a bucket, this is the one that works on a fresh bucket:

```bash
export AWS_ENDPOINT_URL=http://minio:9000   # or whatever your endpoint is
export AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=… AWS_DEFAULT_REGION=us-east-1
hilo workspace sync --bucket <B> --at <DIR> --dry-run   # plan first
hilo workspace sync --bucket <B> --at <DIR>             # two-way, last-writer-wins
```

It is verified byte-exact (3 MB binary sha256 matched), honours `.hiloignore`
(ignored files never leave the machine), never transfers `.vfs/` or the ignore
file, is idempotent on re-run, and handles nested + unicode paths.

> **Direction flags on `workspace sync` are INERT (DF-WARPFS-119, 2026-10-10):**
> `--push/--pull/--both` exist and parse, but only recolor the header line —
> every run is a full two-way sync (a `--push` run will DOWNLOAD remote-only
> files, a `--pull` run will UPLOAD local-only files). Until that is fixed,
> treat every `workspace sync` as two-way LWW regardless of flags. If you need
> true one-way direction semantics, use `hilo backend sync --push/--pull`
> (the planner-based engine honors directions correctly), or verify the fix
> landed before scripting one-way backups.

**Do not use `hilo backend mount` without a §9 flag.** The plain form exits 0,
prints `mounted s3://…`, and registers nothing (D1). Any one of
`--tool native` / `--mode mirror` / `--poll-secs 30` selects the real path —
but even then `hilo backend list` will still say `No backends configured in
manifest.`, because the list half reads a different file (D3). Read
`.vfs/backends/mounts.yaml` directly if you need to know what is mounted.

**`hilo backend sync` fails on the first push against a real S3 endpoint** (D2):
it plans the file, then dies with `aws sdk error: service error` because it
HEADs the absent remote key and only converts an error to "not found" when the
message contains the literal `NotFound`. Pre-creating the remote object makes
the same command succeed — useful as a workaround, and decisive as proof of the
cause.

> **Endpoint trap (D4):** `S3Client` only uses an explicit endpoint when
> `AWS_ENDPOINT_URL` is set; otherwise it falls back to the ambient AWS chain
> (`~/.aws/config` + credentials). With the var unset, `backend sync` silently
> targeted a real production bucket from `~/.aws/config` and reported a real
> object to transfer. **Always set `AWS_ENDPOINT_URL` explicitly**, and confirm
> from the plan/bucket listing which store you are actually pointed at before
> letting a sync run.

**Ignore the S3 integration test suite's green tick.** `cargo test -p
hilo_backends --test s3_integration_test` reports `7 passed` in ~0.05–0.23 s
whether or not an S3 endpoint is reachable: it gates on MinIO's own
`/minio/health/live` and reports the early-return skip as `ok` (D5). It is not
evidence about any S3 endpoint.

**FFI (`hilo-ffi`): the library is real, the path to it is not.** The crate
builds and exports the full UniFFI ABI for Go/Python/Kotlin/Swift, but:

- `uniffi-bindgen` is not provided by the repo (no `[[bin]]`, no docs on
  installing it) — the documented `uniffi-bindgen generate …` exits 127 (D8).
  Generate bindings outside this repo, or pin the generator yourself.
- Every graph function opens the literal `.vfs/graph/graph.db` **relative to the
  embedding process's CWD**, and `vfs_graph_related`'s `path` argument is not
  used to find the graph (D6). In a host app the "empty result" you get from the
  wrong CWD is indistinguishable from "no dependencies". Run the embedding
  process with its CWD at the repo root, or expect zeros.
- `vfs_resolve_backend` and the MCP `vfs_backend_status`/`vfs_sync_backend`/
  `vfs_resolve_path` return **constants** (`backend:"local"`, `last_synced:"synced"`,
  `synced_files:1`) regardless of any mounted backend (D7). Do not use them to
  answer "where does this file come from" or "is my remote copy current".

**MCP `serverInfo.version` lies.** `initialize` reports `0.2.0` while the CLI and
workspace are `0.3.0` (D9) — key bug reports off `hilo --version`, not the MCP
handshake.

**Testing this surface cheaply:** a throwaway `moto_server` (S3-compatible) plus
the AWS CLI gives you an independent ground truth to diff every "sync complete"
line against — that comparison produced three of run 8's findings.

## Backend/plugin surface honesty (run 9 findings FIXED 2026-09-22; was "git/local don't exist + plugin load lies")

**Backend mount types are exactly s3|gdrive|onedrive|dropbox|external.**
`--type git` / `--type local` are REJECTED honestly since fix 2ba3969
(2026-09-22, DF-WARPFS-19): exit 2, `unknown backend type: git (expected
s3|gdrive|onedrive|dropbox|external)`, nothing on stdout, nothing persisted.
Run-9's silent-success clone-into-`~/.hilo/worktrees` path is gone. If you
need remote code: clone it yourself and run the normal graph workflow on the
clone.

**The one-command honesty check for ANY backend mount:** after the mount
reports success, `cat .vfs/backends/mounts.yaml`. File exists → real
registration, and `backend list` reads it (the run-8-era "list is blind"
defect is fixed — verified 2026-09-22). File missing → you hit a silent
path; nothing was mounted.

**`hilo plugin load` is honest since e113f59 + 2de2af2 (2026-09-22,
DF-WARPFS-22/26):** non-wasm files are rejected with a `\0asm` magic /
version error naming the byte offset; a valid-header module loads with
truthful `hooks: 0 / edge_types: []` (no fabricated metadata anywhere —
`plugin list` derives the same way, skips invalid files, shows version `?`);
the load PERSISTS to `.vfs/plugins/<name>.wasm` where `plugin list` finds
it. Still missing: a checked-in example `.wasm` and a CLI section in
`docs/hilo-plugins.md` (tracked as DF-WARPFS-27).

**`hilo serve --mcp` no longer refuses to run outside a project** (the
cli-reference.md claim is false at 0.3.0): it starts anywhere and serves all
20 tools over an empty graph, so a mis-rooted server answers every structural
question with zeros instead of an error. Pin the server's CWD to an
initialized project yourself, and treat empty graph answers as suspect until
`hilo graph stats` in the same directory shows edges.

## Run 10 (2026-09-23, triggers + permissions): what actually works

**`hilo mount --triggers` is a no-op on a stock `hilo init` project** (run
10, v0.3.0-20-g8832da0): `hilo init` writes `triggers: []`, and that empty
list suppresses the 9 default parse-and-diff watchers — the stderr banner
honestly says `loaded 0 triggers` while stdout prints "(triggers enabled)".
Check the BANNER, not stdout. Even after you delete the `triggers:` key
from `.vfs/manifest.yaml` (loads the defaults), parse-and-diff fires ONLY
for files at the project ROOT — writes to `src/**` silently do nothing
(FileEvent gets the bare inotify name, engine.rs:195; the directory
reconstruction exists but never reaches the event; failures are logged via
`info!` with no subscriber installed anywhere in hilo-cli).

**The 10-second liveness canary for the trigger pipeline** (works at any
version):

```bash
printf 'use crate::config::Config;\nfn main() {}\n' > probe_root.rs   # ROOT, not src/
sleep 2 && grep -c probe_root .vfs/graph/edges.jsonl                   # 0 = engine dead
```

Root file fires in ~0.5 s when the engine works; nested files never fire
(fixed-or-not, re-probe both before trusting the pipeline).

**Never run `hilo graph stats`/`warm`/`understand` while a mount is up:**
the trigger engine holds the DuckDB lock on `.vfs/graph/graph.db`, so CLI
graph commands die with `Conflicting lock is held … PID <mount pid>`.
Unmount (`fusermount3 -u <mnt>`), or treat every lock error as
"something of mine still holds graph.db". Two `--triggers` mounts on one
project fight each other the same way, and the loser runs with impact
computation silently disabled.

**Manifest `permissions.rules` currently have NO effect on any surface**
(run 10): the FUSE engine is built from hardcoded default protections only
(ops.rs:113; no manifest read in the mount path), the mount is read-only
anyway (EROFS from the kernel), and hilo-mcp contains zero permission code
despite docs/hilo-permissions.md claiming MCP enforcement. Do not promise
path-level access control to an agent based on this manifest block; the
only real protections today are `.vfs/**`/`.git/**` hiding via the ignore
stack and the read-only mount itself.

## Run 12 (2026-09-23, MCP server): read this before driving `hilo serve --mcp`

**Connect as a real client:** NDJSON JSON-RPC 2.0 on stdio — `initialize`
first, then `tools/list` (returns exactly 18 tools with real schemas), then
`tools/call` batches. One persistent connection: spawn+handshake ≈ 1 s, but
in-server answers are tens of ms — batching independent calls on ONE process
is the right way (6 sessions this run, 0 protocol errors).

**Argument names are `path` and `task`** (not `file`) — read the
`inputSchema` from `tools/list` before your first battery; a wrong guess
fails with `missing 'path' argument` (actionable, not a bug).

**DO NOT TRUST `vfs_list_directory` at 0.3.x (DF-WARPFS-41):** it returns
`{"entries":[],"total":0}` with NO error on every real populated directory
(verified 7/7 path shapes incl. absolute, plus a file path). For directory
orientation use `vfs_workspace_ephemeral` (enumerates correctly) or
`vfs_graph_search`.

**What works well over MCP (drive these first):** `vfs_graph_impact`
(file form, depth 3 → 27/27 exact), `vfs_graph_search` (lexical, top hit =
the real file), `vfs_graph_understand` (anchored on real files, tiered
excerpts), `vfs_graph_stats` (matches CLI byte-for-byte), `vfs_get_metadata`
/ `vfs_set_metadata` (xattrs persist across server restart). Error messages
are good: unknown file → `-32603` listing all accepted id forms (bare /
`sys:` / `pkg:`); unknown tool → clean error. Stdout is pure JSON-RPC (0
violations in 6 sessions; tracing goes to stderr). `serverInfo.version` is
honest (0.3.1-dev).

**Known count mismatch (DF-WARPFS-43):** `graph stats` "Total files: 666" vs
`graph warm` coverage "705 files" on the same tree — quote warm's coverage
number in reports; stats under-reports by the no-imports set.

## Run 13 (2026-09-24, docs site + fix re-verification): what changed, what to trust

**Fixed and verified by use — safe to rely on now:**

- `vfs_list_directory` works (real entries + explicit errors on bad paths;
  commit 8476574). The run-12 "do not trust" rule above is RETIRED.
- Concurrent readers coexist: multiple MCP servers / parallel CLI graph
  commands on one repo all succeed (read-only DuckDB opens, f2aa69c).
- `--triggers` mounts hold no graph.db lock (stats work during mount) and
  the daemon self-exits ~1s after `fusermount3 -u` — no manual kill needed.
- `hilo init`'s `triggers: []` manifest loads the 9 default triggers on
  mount --triggers (no more silent no-op), and nested-path file writes fire
  parse-and-diff.

**STILL BROKEN (DF-WARPFS-45):** default triggers watch only 9 extensions —
no `*.tsx` / `*.jsx` (hilo-cli/src/commands/mount.rs:502). On a React repo,
`hilo mount --triggers` silently ignores every component edit. Until fixed,
use `graph warm` (or a custom trigger list in the manifest) on .tsx-heavy
trees instead of trusting the living map.

**Public docs site (gethilo.github.io/hilo):** landing-page guide links fixed
2026-09-24 (b6e2c53 — all hrefs now carry `.md`); `dashboard.html` was a stale
July v0.2 snapshot (wrong tool/crate/gate counts, fake-green gate legs) and was
deleted 2026-09-24 — cite live `hilo graph stats` / `tools/list` output instead.

## Run 14 (2026-09-24, workspace surface): what works, what to avoid

`hilo workspace mount` is DO-NOT-USE until DF-WARPFS-48/49 close: through the
mount, only each repo's TOP-LEVEL files resolve (nested paths ENOENT forever)
and the whole tree is read-only regardless of `writable:` (log prints "(rw)"
anyway). The managed worktrees it creates under `~/.hilo/worktrees/<name>/`
ARE complete and usable directly — if you need multi-repo work today, clone or
let the mount clone, then point the regular single-repo `hilo mount` /
`hilo graph` at each worktree. Manifest gotchas (DF-WARPFS-50): the workspace
manifest is NOT `.vfs/manifest.yaml` (rejected), spec §4's `at:` field is
rejected, `auto_pull` is an integer of SECONDS not a boolean, and repos[] do
nothing without explicit mounts[] entries. `graph warm --workspace` from the
workspace root silently covers 0 files. Single-repo surfaces (CLI, graph,
MCP, FUSE mount, classify) remain the trustworthy paths — runs 7-13.

## Run 15 (2026-09-25, MCP over the official SDK): drive it like a real client

```python
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
p = StdioServerParameters(command="hilo", args=["serve", "--mcp"], cwd="<warmed repo>")
async with stdio_client(p) as (r, w):
    async with ClientSession(r, w) as s:
        await s.initialize()                      # protocolVersion 2024-11-05
        tools = await s.list_tools()              # exactly 18, schemas accurate
        res = await s.call_tool("vfs_graph_understand",
                                {"task": "trigger debounce", "budget": 6000})
```

Rules learned this run:
- Arg names come from the SERVED SCHEMAS, not spec §11 (`module_name`, `name`,
  `task`; §11 is stale — DF-WARPFS-52). `tools/list` is the contract.
- `vfs_graph_related` → flat list of edge objects (no `{files:...}` wrapper).
- `vfs_graph_understand` wants a 3-6 word CONCRETE task; one generic word returns
  few anchors (works, but recall scales with specificity — "trigger debounce"
  anchored 7/7 right files, "workspace" only 3).
- `test_coverage_pct` is always 0.0 for Rust modules BY DESIGN (Cargo-crate
  granularity); don't misread it as "no tests".
- `vfs_sync_backend` refuses unmanaged local paths (use `hilo backend sync`);
  `vfs_workspace_ephemeral/wipe` operate on the LOCAL tree and work fine — the
  run-14 workspace-mount defects don't apply to them.
- SSE does not exist; stdio is the only transport. Outside a Hilo project the
  server exits 1 telling you to run `hilo init`.

## Run 16 (2026-09-25, Go FFI consumer): embed the .so in Go — and never trust impact() across CWDs

The Go bindings COMPILE AND RUN end to end; the docs just stop one step short
(DF-WARPFS-56). Working recipe (Go 1.26, bindings from `uniffi-bindgen-go
v0.4.0+v0.28.3`):

```bash
cd hilo-ffi
cargo build -p hilo_ffi                        # debug ~10s warm; the .so IS the Go link target
uniffi-bindgen-go src/hilo.udl --out-dir /tmp/bind/go --no-format
mkdir -p mymodule/hilo-ffi && cp /tmp/bind/go/hilo/hilo.go /tmp/bind/go/hilo/hilo.h mymodule/hilo-ffi/
sed -i '1s/package hilo/package hilo-ffi/' mymodule/hilo-ffi/hilo.go   # rename pkg to taste
cd mymodule && CGO_LDFLAGS="-L/home/…/target/debug -lhilo_ffi -Wl,-rpath,/home/…/target/debug" \
  CGO_CFLAGS="-I$(pwd)/hilo-ffi" go build -o mytool .
LD_LIBRARY_PATH=/home/…/target/debug ./mytool /abs/path/to/repo
```

Rules learned this run:
- The README's "Go bindings do not consume this .so directly" is WRONG — cgo
  links `libhilo_ffi.so`; without `-lhilo_ffi` the build fails at link time.
  Run `ldd ./mytool` to prove which .so you are actually exercising.
- `vfs_get_metadata` / `vfs_set_metadata` are NAMESPACE functions taking a
  RAW path: they do NOT join the handle root and resolve against CWD. Use an
  ABSOLUTE path (`root + "/rel/path"`) with them; handle methods
  (`VfsGraphRelated` etc.) join the root and want repo-relative paths.
- **P0 (DF-WARPFS-55): `vfs_graph_impact` is CWD-dependent and silently
  wrong.** Run the consumer with CWD == the handle root, or expect silent 0
  dependents for any file whose dependents reach it through a `pkg:` node
  (Python packages, Go packages, Rust crates — most real graphs). The CLI
  `graph impact` has the same disease. Until DF-WARPFS-55 is fixed, treat
  cross-package impact results as trustworthy ONLY when the process CWD is
  the repo root.
- `related()` returns OUTGOING edges (what the file imports), not dependents
  — checked against the CLI, not a defect.
- Go generated code calls `C.go_pkg_node`-style errors as `HiloError` with
  clear messages; the NotFound path lists the joined absolute path (helpful).


## Run 17 (2026-09-25, plugin surface + manifest re-test): loading a plugin from .vfs/plugins destroys it

- **NEVER run `hilo plugin load` on a file that already lives inside
  `.vfs/plugins/`** (DF-WARPFS-58). The persist step copies the file onto
  itself and std::fs::copy's O_TRUNC leaves it 0 bytes — exit 0, "persisted
  to: …", plugin gone. Keep module sources outside the plugins dir and load
  them from there; only then does `plugin list` see them.
- **Manifest `plugins:` is a parsed no-op** (DF-WARPFS-59). The spec §4
  plugins block with `hooks: on: file_write` parses and does nothing: no
  code reads manifest.plugins, and the trigger/FUSE engines never call
  dispatch_hook. Declared hooks will not fire — do not build on them.
- **`hilo plugin list` metadata is honest but thin**: any valid-header wasm
  loads with `v? — 0 hooks, 0 edge types` (hook discovery not implemented,
  docs/hilo-plugins.md). Rejected inputs (text-as-.wasm, wrong version)
  fail with precise byte-level errors — trust those.
- **Hidden gem: `hilo graph rule-check <name>`** — add a `rules:` block to
  `.vfs/manifest.yaml` with a raw DuckDB query over `edges` and run it by
  name; wrong names list the available rules. Undocumented in README but
  works (13.8 ms warm).
- **Manifest `permissions.rules` still do nothing** (DF-WARPFS-60, re-test
  of DF-31): files serve at default 0644 through the mount regardless of
  declared modes. The honest status note is docs/hilo-permissions.md; the
  spec §4 example is misleading. Read-only enforcement comes from the
  kernel on `hilo mount`, nothing else.
- Core read path re-verified healthy at 47f153b: init → warm → stats →
  impact → classify → meta all green on a fresh project; stats 20.1 ms ±2.0
  warm (n=20); mount round-trip + xattr + clean unmount clean.

## Run 18 (2026-09-25, cross-surface session): cold-start cache rules and the inner-mount hang

Using the surfaces TOGETHER (CLI writes → FUSE + MCP read → triggers
update the graph) re-verified a long list of fixes live (DF-WARPFS-6
stock-box mount now MOUNTS on Debian 13; DF-WARPFS-28/29 trigger defaults
+ nested-path events append edges within ~2s; DF-WARPFS-30 no lock errors
in steady state; MCP serverInfo now 0.3.1-dev). CLI-set xattr reads back
through the mount (`getfattr`) AND through MCP `vfs_get_metadata`; the
same structural question answered identically on all three surfaces in
steady state.

**Cross-surface rules (follow these or impact lies):**

1. After starting `hilo mount --triggers`, treat the graph as unproven
   until you compare `hilo graph stats` "distinct" against the distinct
   `from→to` count of `.vfs/graph/edges.jsonl`. An edit landing during the
   daemon's cold-start reconcile can leave graph.db persistently wrong
   (P0 DF-WARPFS-61) and every `impact` then silently misses dependents.
2. `hilo graph warm` printing "[all cached, graph unchanged]" does NOT
   mean graph.db is populated — it means the parse cache skipped parsing.
   If graph.db was deleted/lost, warm writes an EMPTY db and exits 0.
   Full recovery: `rm .vfs/graph/graph.db .vfs/graph/.parse_cache.json
   && hilo graph warm` (DF-WARPFS-61/64).
3. `stats` with a missing graph.db says "Graph cache is empty" and exits 0
   forever — it never rebuilds from edges.jsonl by itself (DF-WARPFS-64).
4. Trigger re-parses append a file's FULL edge set each edit, so
   edges.jsonl grows duplicates (`x → pkg:y` ×2, ×3 …). Distinct counts
   stay right; raw lines churn the git-tracked inventory (DF-WARPFS-62).
5. On stock Debian boxes, mount OUTSIDE the project tree. An inner-tree
   mount (`hilo mount <project>/mt`) daemonized and then hung on every
   read on the fresh install box while working perfectly on the dev host
   (DF-WARPFS-63) — environment-dependent, zero diagnostics because
   `--daemon` eats the tracing stderr.
6. Bunker/tmpfs gotcha: smoke dirs under `/tmp` on bunker boxes can carry
   uid-residue from previous agents (`init` fails EACCES). Smoke under
   `$HOME`.

Perf (release, 4-file fixture): impact d3 33.5ms ±6.8 warm, 1.54s ±0.74
cold (deleted db — the DF-WARPFS-61/64 recovery gap in numbers); warm
cached 8.7ms ±0.5; MCP spawn+init+impact median 20ms; fresh-box
rustup+build 1493s on 6 vCPU.

## Run 19 (2026-09-25) — backend sync suite: what works, what bites

Working end-to-end against a real S3-compatible store (verified Hetzner hel1,
dedicated prefix): `backend setup` (honest engine/cred/tool table + next
steps), `backend mount --type s3 --tool native` + `backend list`, `backend
sync --push/--pull/--both` with per-plan endpoint/bucket/region disclosure,
default ignores skipping `target/`, no ping-pong on repeated `--both`
(equal-mtime tie-break holds), mtime alignment after transfers.
Timings: first push 6.3s cold, incremental 2.5s, no-op --both 0.66s.

Pitfalls (rows 65-68):
1. Explicit-endpoint S3 mounts read credentials ONLY from
   AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY env vars. AWS_PROFILE /
   shared-credentials-file auth → opaque `InvalidArgument (400): service
   error` from empty-credential signing, while `backend setup` says
   "credentials: found" (it checks the whole chain). Cross-check with any
   second S3 client to localize (DF-WARPFS-65).
2. `hilo mount --triggers` on a workspace with a backend mount panics
   (runtime-in-runtime, s3.rs:1125) inside SyncHook::new; the mount still
   comes up and prints "triggers enabled, N active", but the §7.1 sync hook
   is silently absent — grep the stderr for the panic and for
   "backend sync hook enabled" (count 0 = hook never enabled)
   (DF-WARPFS-66).
3. `hilo mount` is READ-ONLY by default; only the §8 stream-mode branch
   flips read_only=false. Writes through the mount fail with
   "Read-only file system" — edit the underlying tree instead
   (undocumented; part of DF-WARPFS-66's scope).
4. `.vfs/sync/conflicts.jsonl` records routine LWW resolutions
   (LocalWins/RemoteWins/equal) as "conflicts" — N conflicts recorded on a
   clean push is normal today; only mtime+size divergence matters
   (DF-WARPFS-67).
5. `--pull` reports transfers for the whole union (local-only files
   included); reconcile against the remote listing, not the summary
   (DF-WARPFS-68).

Recommended auth for scripted runs until 65 fixes: export static env creds
(never commit them) or keep AWS_PROFILE for the aws CLI but expect hilo's
endpoint client to ignore it.

## Python FFI consumer × live backend — the working recipe (run 20, 2026-09-25)

The embedder story is real now. Verified end-to-end on a fresh Debian 13 box
and on the dev host (HEAD 075e447):

```bash
cd hilo-ffi
cargo run -p hilo_ffi --bin uniffi-bindgen -- generate src/hilo.udl \
  --language python --no-format --out-dir /tmp/bind/python   # repo's own generator
cargo build -p hilo_ffi                                       # debug, ~8s warm
cp target/debug/libhilo_ffi.so /tmp/bind/python/libuniffi_hilo.so  # the rename step
```

```python
import sys, os
sys.path.insert(0, "/tmp/bind/python")
h = hilo.HiloHandle("/abs/repo")          # CWD-independent (DF-55 fix holds from Python too)
h.vfs_graph_stats()                        # total_edges honest; total_files = files WITH edges (DF-72)
h.vfs_graph_impact("pkg:util", 3)          # matches CLI, incl. backend-pulled files
h.vfs_resolve_backend("s3data/src/lib.rs") # REAL since the DF-12 era: backend='s3',
                                           # remote_url='s3://bucket/', cached=True — verify
                                           # with `cat .vfs/backends/mounts.yaml` first
hilo.vfs_get_metadata("/abs/repo/src/lib.rs", "user.vfs.role")
```

Backend bring-up that works with MinIO (README omits --endpoint, DF-71):
`hilo backend mount --type s3 --bucket B --endpoint http://127.0.0.1:9000 --at s3data`
then `hilo backend sync --push`. Remote-only file → `--pull` → `graph warm
--changed` → the file is in the graph and FFI-visible.

Run-20 gotchas:
1. xattrs are FROZEN at mount time (DF-70): set metadata BEFORE `hilo mount`,
   or you cannot see it through the mount; writes through the mount are
   read-only. Metadata is a pre-mount step.
2. conflicts.jsonl grows per-sync-full-set (DF-69): after N syncs expect ~6N
   rows on a clean workspace. Ground truth = the `mc`/aws listing, never the
   ledger.
3. stats' "Total files" counts files with edges only (DF-72); the warm
   coverage line has the real discovered count.
4. bunker las-03 fresh legs: scratch under $HOME ALWAYS (DF-74) — /tmp
   carries prior-agent uid residue and Permission-denied redirects read as
   BUILD_RC=1 with 0 crates compiled.
5. graph numbers: `graph stats` 19ms, `graph impact` 16ms warm (release,
   2-file fixture, n=20); Python FFI script end-to-end 231ms (import of the
   125MB cdylib dominates). Nothing a user waits on.

## C/C++, Ruby, sandbox reality, search cost, damaged-cache recovery (run 21, 2026-09-25)

HEAD f13a95d, release v0.3.0-104-gce9de75-dirty. Corpora: sidekiq (Ruby,
177 files) and redis (C, 562 files warmed).

### Querying C/C++ repos — what works, what lies

- **Works**: `.c`-file blast radius for a header is EXACT
  (`impact local:server.h` → 72/72 vs grep). `related <file>` shows a .c
  file's includes. warm 11.2s/562 files; non-UTF-8 files named honestly.
- **Lies (DF-75)**: header→header includes do not exist in the graph —
  every header's impact under-counts by exactly its `.h`-includer count,
  and transitive blast radius is unanswerable. Treat hilo's C impact as
  "direct .c includers", nothing more, until DF-75 lands.
- **Id-form trap (DF-80)**: C headers are nodes named `local:adlist.h`
  (bare basename). The CLI's accepted-forms error advertises `sys:<header>`
  — that form FAILS on C corpora today. Try `local:` when `sys:` fails.

### Querying Ruby repos

- **pkg-form exact**: `impact pkg:sidekiq/api` → 21/21 vs grep
  (`require 'sidekiq/api'` sites). `pkg:sidekiq/manager` → 2/2.
- **file-form silently empty (DF-78)**: `impact lib/sidekiq/api.rb` →
  "No dependents found" rc=0. Same family as Go/Python/TS/JS/Java — on
  Ruby, use the `pkg:` form (translate the require path to the package
  path yourself).
- **stats Orphans is untrustworthy for Ruby (same class)**: it listed
  `lib/sidekiq.rb` — the gem entrypoint — as an orphan despite 21+ real
  importers. Verify with grep before believing an orphan line.

### `graph search` on real repos: use --no-symbols until DF-76 lands

Default search re-reads + re-parses EVERY source file per invocation:
4.2s on 539 files (243ms on 103) — superlinear, `--limit` doesn't help,
cost is index build. `--no-symbols` = 33ms on the same graph with the
path+symbol-recall tradeoff. If you need symbol hits and can pay 4s,
fine; otherwise run `--no-symbols` and grep the top hits.

### sandbox: FIXED at HEAD 2026-10-16 (DF-77) — real isolation via `hilo sandbox exec`, with limits (run 44)

The run-21 finding (block ignored, unwired) is CLOSED: commits 7070d1b8 +
f7826092 wired the manifest `sandbox:` block and shipped `hilo sandbox
check|exec` (verified live run 44 at a8f01fc5). What you get, measured:

- `hilo sandbox check` — end-to-end bwrap probe; exit 0 = works. No block or
  disabled block = explicit "nothing to check" no-op. bwrap missing from
  PATH = loud warning + exit 1 (honest, not fail-silent).
- `hilo sandbox exec -- CMD` — child's exit status propagates (`sh -c
  'exit 7'` → CLI exit 7). isolate_network verifiably blocks (curl rc=6);
  isolate_pid gives a 4-pid /proc; read_only_root makes / read-only while
  the workspace stays rw. **/tmp inside the sandbox is a fresh per-exec
  tmpfs — host /tmp is NOT visible even when writable_paths includes /tmp.**

Limits (run-44 rows, file before trusting the sandbox for hostile code):

- DF-WARPFS-151 (P0): the child inherits the FULL host env — live API keys,
  SSH private keys and ~/.aws/credentials are readable inside. Filesystem
  namespace isolation ≠ environment isolation; do not run untrusted code
  here yet.
- DF-WARPFS-150 (P1): the child starts in your HOST cwd; under
  read_only_root:true that cwd is read-only. cd into the workspace first or
  use --source and cd there inside the shell.
- The FUSE mount never bwrap-wraps anything — sandbox enforcement exists
  only through `sandbox exec` (DF-WARPFS-153).

### Sandbox build traps (run 44)

- `hilo init` already generates a `sandbox:` block (enabled:false) in
  .vfs/manifest.yaml — appending a SECOND block makes the parser misread the
  file; edit the generated block in place.
- On hosts with CARGO_TARGET_DIR set (fleet build policy), ./target/debug/hilo
  can be days stale while builds "pass" — check the `built:` stamp in
  `hilo --version` before smoking a new surface.

### graph.db damage recovery (updated run-18 guidance)

- db file DELETED → self-heals on next command (DF-61/64 fix verified).
- db file exists but 0 bytes → every command AND `graph warm` fail with
  an opaque DuckDB IO error (DF-79). The fix: `rm .vfs/graph/graph.db`,
  then any command replays edges.jsonl. No doc mentions this yet.
- Never copy a project mid-warm; stop the daemon first.

### Run 22 field notes — PHP + Kotlin (2026-09-25, 281b6ff)

- **PHP pkg-form impact exact on cross-namespace imports** (Solver 2/2 ==
  grep); BUT same-namespace reuse emits zero edges (DF-82): BaseCommand
  shows 0/31 dependents and stats calls it an orphan. Until fixed, PHP
  blast radius is use-statement-only — know the blind spot before
  trusting an empty answer.
- **Kotlin pkg-form impact 173/176 (98.3%) — superseded 2026-11-16 by
  181/181**: measured 2026-09-25; template .kt files under
  exposed-maven-plugin/src/test/resources were reported as contributing no
  edges (DF-85). See docs/dogfood/2026-11-16-df85-impact-parity.md and
  hilo-cli/tests/dfwarpfs85_impact_parity.rs.
- **File-form impact/related silently empty on PHP AND Kotlin (DF-84)** —
  same family as Ruby (DF-78, open) and Java (fixed). Translate to pkg:
  yourself.
- **Pull does NOT refresh the graph (DF-83)**: nothing writes
  `.vfs/.dirty`; post-merge is dead code. After pulling on a second
  machine, run `hilo graph warm` manually. Post-commit DOES work (new
  file's edge appeared immediately after `git commit`).
- **Self-heal at scale**: deleted graph.db on 866 files rebuilt silently
  in 28.5s on the next command — trust the replay, do not hand-rebuild.
- **related takes no --max-depth flag** (unlike impact); **meta --set
  needs --value** (`--set k --value v`, two flags).
- Perf on 866-file Kotlin graph (release, warm, n=20): stats 67.4ms ±7.5,
  impact d1 33.1ms ±3.7; search 4.84s ±0.47 (DF-76 re-parse family, use
  --no-symbols); cold-db rebuild 28.5s one-time. Nothing new to file.

### Run 23 field notes — functional family: Elixir, Haskell, Erlang, Elm (2026-09-25, d410fa8)

- **Elm is the trust champion so far**: `pkg:Api` impact 17/17 == grep
  (warm 0.86s, 335 edges / 34 files). Use pkg: form freely.
- **Elixir**: use/import/alias → exact pkg: edges; BUT qualified-call
  references (`Plug.Conn.put_status`, `%Plug.Conn{}`) are invisible —
  impact pkg:Plug.Conn = 34/44 real dependents (DF-89). Also expect a
  literal `pkg:unquote(target)` edge from `use Mod` with variable target.
- **Haskell**: extraction thorough (2727 edges / 204 files) but family
  expansion is asymmetric — pkg:PostgREST.Config impact = 57 with 31
  transitive extras AND 4 missing real importers (DF-90). Verify against
  grep before acting on a Haskell blast radius.
- **Erlang**: warm is green but the graph is include-only (6% coverage,
  DF-91) and comment text leaks into nodes: `local:AS IS` from BSD
  headers has 16 phantom edges (DF-88). Do not use Erlang graphs for
  structure yet.
- **search --limit is a post-filter everywhere** (445ms == 448ms on
  postgrest; 5th/6th language for DF-76). Use --no-symbols.
- Impact latency holds at 25–35ms on ~200-file corpora in all four
  languages; warm in 0.2–10.3s. The speed layer is not the problem —
  each extractor is.

## Run 24 field notes — metadata portability across a fresh clone (2026-09-26)

- **The map travels; annotations do not.** A fresh clone reads the committed
  `.vfs/graph` immediately (stats/impact 0.02s, no re-warm). But `hilo meta`
  writes ONLY xattrs — git strips them — so every annotation is invisible on
  machine B (DF-WARPFS-95). Until the fix lands: keep a repo-committed
  `meta --set` script and re-apply after cloning.
- **Never commit `.vfs/graph/graph.db`** — it's the derived 1MB DuckDB cache;
  edges.jsonl is the source of truth. init doesn't gitignore it (DF-WARPFS-96);
  check `.gitignore` yourself after `hilo init`.
- **After ANY killed or interrupted `graph warm`, run `hilo graph clean &&
  hilo graph warm` before trusting stats/impact.** A crash leaves an empty
  graph.db that the parse-cache short-circuit never rebuilds, and queries
  then silently return wrong numbers ("5 edges / 879 raw", "No dependents
  found") with exit 0 (DF-WARPFS-94). The 'graph unchanged' message after a
  crash is a lie, not a status.

## Run 25 field notes — workspace ephemeral/wipe + PERF-009 verification attempt (2026-09-28)

- **`hilo workspace ephemeral` works perfectly.** Lists target/, .vfs/graph/
  (except edges.jsonl), __pycache__/, .gitreins/logs/ with sizes and glob
  patterns. Output format: `<path>\t<size>\t<glob>`. Honest, useful, no surprises.
- **`hilo workspace wipe --ephemeral` is a dry-run by default.** Prints "would
  remove <path>" for each ephemeral file. Safe to run without `--apply`.
- **`hilo workspace wipe --ephemeral --apply` deletes files and reports bytes
  freed.** Verified: created `target/debug/test.bin`, ran wipe --apply, file
  was gone, reported "freed 2087575 bytes across 31 file(s)". No defects.
- **PERF-009 (symbol-index persistence) CANNOT VERIFY.** Installed binary is
  stale (v0.3.0-14-g2b26d3f, built 2026-09-22, pre-dates PERF-009 commit
  75fdcdc by 6 days). Release builds timed out after 10+ minutes on both
  local and bunker-las-03. The .symbols_cache.json file does not exist after
  `graph warm` on the stale binary. Cannot verify whether the 23x-96x speedup
  claimed in PERF-009 holds, whether cache invalidation works, or whether the
  cache is actually persisted across CLI invocations.
- **Binary freshness is a blocker for verifying recent perf work.** The
  installed binary at ~/.cargo/bin/hilo is 6 days old. Full workspace release
  builds take 15-25 minutes on first compile, which exceeds the tick's time
  budget. Dogfood runs that need to verify perf fixes need a pre-built binary
  or a faster build path (e.g., `cargo build -p hilo-cli --release` instead
  of full workspace, or a cached target/ directory).
- **Install leg: SKIPPED (10th consecutive run).** Spawned agent 63217649 on
  bunker-las-03 (ssh reachable, bunkerd active, Docker 26.1.5), installed
  Rust 1.98.1 via rustup, cloned gethilo/hilo from GitHub, started
  `cargo build --release` — after 10+ minutes still building. Same locally.
  Root cause: full workspace release builds exceed tick time budget. The
  README's "Standard source build" path is correct but slow — a fresh user
  on a slow machine could wait 20-30 minutes. No defect in the install
  instructions themselves, but the time cost is a usability friction.

## Backend sync surface (run 37, 2026-10-10): what works, what is dead

**Native S3 path — WORKS (this is the one to use).** Verified against a local
`rclone serve s3` endpoint (a cloud-free stand-in for MinIO/real S3):

```bash
rclone serve s3 /tmp/remote-dir --addr 127.0.0.1:19018 --auth-key key,secret  # stand-in endpoint
cd my-hilo-workspace   # after `hilo init`
hilo backend mount --type s3 --bucket b --at s3work --endpoint http://127.0.0.1:19018
export AWS_ACCESS_KEY_ID=key AWS_SECRET_ACCESS_KEY=secret
hilo backend sync --push   # first run transfers everything, RC=0
hilo backend sync --pull   # repeat runs: full no-op (0 transferred, 0 conflicts)
```

- DF-WARPFS-69 verified live: repeat push/pull/both over an aligned set are
  no-ops; a genuinely changed file transfers exactly once and logs exactly one
  row in `.vfs/sync/conflicts.jsonl`; local mtime aligns to the remote after
  transfer. Warm 130ms, cold ~117ms (2-file corpus).
- Traps: (1) rclone serve caches listings ~5m (dir-cache-time) — an external
  edit is invisible to an immediate pull, no hint given (DF-WARPFS-124);
  (2) there is NO per-backend selector — `backend sync <name>` args are subtree
  PATHs, and one broken mount poisons the whole run with exit 3
  (DF-WARPFS-122); (3) transfer errors print the key but not the cause
  (DF-WARPFS-123).

**External/rclone path — DEAD at HEAD (DF-WARPFS-121, P0).**
`hilo backend mount --type external --remote <dir> --tool rclone` mounts fine,
but the first `backend sync` fails with `rclone (exit 2): unknown flag: --json`
— hilo calls `rclone lsf --json` (external.rs:170) and that flag does not
exist; the verb is `rclone lsjson`. Same defect kills gdrive/onedrive/dropbox.
Until fixed, do not plan any workflow on external backends; use the native S3
path above.

**`--type local` is CLI-rejected** (library-only LocalDriver,
DF-WARPFS-125) — the zero-credential try-it path does not exist on the CLI.
For a local-dir sync stand-in, use `rclone serve s3` as shown, or the
`workspace sync` engine (run 8 recipe above).

## Run 40 (2026-10-13, MCP server re-drive at HEAD): what changed, what to trust

- Tools/list now returns **18** tools (run 12 saw 17); count mismatch fixed.
- `vfs_list_directory` WORKS at HEAD (returned 3/3 entries on a populated
  dir; DF-WARPFS-41's empty-listing defect is fixed) — but see the P0 below
  before trusting it on any path.
- Cross-surface xattr parity PROVEN both directions: CLI `hilo meta --set` →
  MCP `vfs_get_metadata` shows it; MCP `vfs_set_metadata` → CLI `hilo meta`
  and getfattr(1) show it. Same file, same value.
- Search over MCP matches CLI byte-for-byte (same scores, same provenance).
- **P0 DF-WARPFS-139: no path confinement.** Absolute paths and `..` escapes
  reach the host filesystem — `vfs_get_metadata {path:"/etc/passwd"}` and
  `vfs_list_directory {path:"/home/kara"}` both served real data. Until fixed,
  only point the server at scratch workspaces you control.
- **P1 DF-WARPFS-140: search is blind to zero-import files** (constants,
  configs, data files). Same docstring queries return nothing until the file
  has at least one import edge. Quote this before telling an agent search is
  trustworthy.
- Perf (nothing user-noticeable, no PERF row): warm `graph search` 25.8ms
  ±1.8 (hyperfine 20 runs, 4-file corpus); full 7-call MCP session 322ms ±10
  (process spawn dominates); DuckDB-rebuild cold 224ms; init+warm+search
  from zero 50ms cold / 26.6ms ±1.1 warm.

## Run 41 (2026-10-13, DF-116 re-proof + install wall): search parity facts

- DF-WARPFS-116 fix CONFIRMED in real use: a symbol that lives ONLY in a file with zero
  import edges (defines but imports nothing) is now found by CLI `hilo graph search` after
  `graph warm` (was `No results found` on the pre-fix binary). No extra flags needed.
- BUT the fix reaches only the CLI path: MCP `vfs_graph_search` still returns
  `{"results":[],"total":0}` for the same zero-edge-file content on the same binary
  (DF-WARPFS-141). If you are an agent driving hilo over MCP, zero-import files
  (constants/config/docstrings) are currently UNSEARCHABLE — query them via the CLI
  surface, or grep the files directly, until DF-141 lands.
- Building from source on a ≤4GB-memory sandbox is a coin flip: the no-sudo path can die
  with a bare `cc-rs ... SIGABRT` inside libduckdb-sys (no memory hint printed). If that
  happens, retry once on a bigger box; do not assume your commands were wrong
  (DF-WARPFS-142).
- `hilo serve --mcp` is the MCP entrypoint (NOT `hilo mcp`); it requires a project
  manifest (init first) or it exits non-zero naming `hilo init`.

## Run 43 (2026-10-13, FFI HiloHandle first drive): Python-binding facts

- The documented 3-step pipeline WORKS verbatim at HEAD: `cargo build -p hilo_ffi` →
  `cd hilo-ffi && cargo run -p hilo_ffi --bin uniffi-bindgen -- generate src/hilo.udl
  --language python --no-format --out-dir <dir>` → copy `target/debug/libhilo_ffi.so` to
  `<dir>/libuniffi_hilo.so` (the rename is REQUIRED; the generated module dlopens that name).
- Run bindgen from `hilo-ffi/`, never the workspace root — from the root the relative
  `src/hilo.udl` cannot resolve and bindgen walks up to the workspace Cargo.toml, failing
  with a raw TOML error (`missing field 'package' at line 30`) that names no file.
- `HiloHandle(root)` is genuinely CWD-independent (ctor ~0ms; all 6 handle methods fine from
  a foreign cwd) — the one surface that holds the CWD contract, unlike mount --daemon
  (DF-144) and --triggers (DF-145).
- Caveat: `vfs_graph_impact`/`related` raise NotFound for real files whose edges only touch
  `pkg:` pseudo-nodes (DF-WARPFS-146) — use `pkg:` forms or catch NotFound; the CLI prints
  a graceful note for the same state.
- Caveat: the namespace fns `vfs_get_metadata`/`vfs_set_metadata` resolve RELATIVE paths
  against the process CWD (DF-WARPFS-147) — always pass absolute paths.
- `vfs_rule_check` needs a `rules:` block in `.vfs/manifest.yaml` (`{name, description,
  query}`; DuckDB SQL over graph.db, only the `edges` table; quote reserved `"from"`)
  — undocumented schema, DF-WARPFS-148.
- Cross-surface xattr parity is real: FFI-set ↔ getfattr ↔ `hilo meta` all agree, both
  directions. Numbers: import 9ms; 13-call session 316ms ±12 warm; cold first query 53ms.


## Run 45 field notes — `mount --daemon` logging (2026-10-13, HEAD 5deb8880)

- `--daemon` now always gets a log file: `--log-file <PATH>` or `$HOME/.vfs/logs/mount-daemon.log` —
  OUTSIDE the mounted tree (DF-WARPFS-63; the old in-mount default hung every read on a fresh Debian 13 box).
  `hilo workspace mount --daemon` appends its stderr to `$HOME/.vfs/logs/workspace-daemon.log` the same way.
  The banner prints the resolved path and the child pid — capture that line, it is the only handle on the daemon.
- The default log now lives OUTSIDE the mount, so the old failure mode (the log served BY the mount) is gone for
  defaults; an explicit `--log-file <PATH>` INSIDE the served tree can still reproduce it: after the daemon exits,
  reading such a log gives `Os { code: 107, kind: NotConnected, "Transport endpoint is not connected" }`, and the
  mountpoint still shows in
  `/proc/mounts`; `fusermount3 -u <dir>` may refuse and `umount -l <dir>` clears it. Read the log via a path
  outside the mount, or copy it before tearing the mount down.
- Harness, not product: run the daemon as a tracked background process, never under a tool `timeout` — a killed
  `hilo mount --daemon` looks like success and leaves a half-torn-down kernel mount.
- `--triggers` watches the mount PROCESS's CWD (DF-WARPFS-145) and `mount <path>` can serve the CWD
  (DF-WARPFS-144): drive trigger probes from the tree you actually mounted, and verify the served tree's identity
  before trusting any trigger result.
- Build-env trap: with `CARGO_TARGET_DIR` set (this host: `/var/tmp/hermes-cargo-target`) the binary is NOT at
  `target/release/hilo`; confirm the commit via the binary's own `--version` build stamp.


## Run 46 (2026-10-20, tick warpfs-dogfood-2026-10-20-12-00-33) — the map on a REAL consumer repo: warm FIRST, and never trust an unwarmed answer

Corpus: fresh clone of task-router @ d643ef4 (314 `.py`), HEAD `33ce3a24`,
binary `/var/tmp/hermes-cargo-target/release/hilo` (`v0.3.0-530-g33ce3a24-dirty`). Rules, in the
order they will burn you:

1. **Read the build stamp before anything.** The PATH binary is regularly STALE
   (`/home/kara/.cargo/bin/hilo` was `v0.3.0-293-g3adfb9ed`, 12 days behind HEAD). Use
   `$CARGO_TARGET_DIR/release/hilo` and check `--version` names the commit you think you are testing.
2. **`hilo graph warm` FIRST — before any query.** On an unwarmed tree `graph search` correctly refuses
   (`No graph data. Run \`hilo graph warm\` first.`), but **`impact`, `untested`, `stats` and `module`
   answer confidently with rc=0 over a one-file graph that the query itself parsed on demand**:
   `impact <file>` → "no dependents …", `untested` → "1 untested file(s)", `stats` → "Total files: 1"
   for a 314-file repo (DF-WARPFS-64-R2). Verified warm numbers for that corpus: 8.28 s warm → 3337 edges,
   then search 57.8 ms · impact 54.9 ms · related 21.3 ms · stats 41.4 ms · understand 195.3 ms.
3. **Query form matters, and the failure is silent.** File-form `graph impact <path>` was EXACT for a flat
   module (41 dependents, byte-for-byte the same set as `grep` for a real import statement) and EMPTY for a
   module in a **subdirectory imported by basename** (`impact scripts/drivers/base.py` → "no dependents"
   while 6 importers exist; `impact pkg:base` returns all 6, and the edges are in edges.jsonl). For a
   script-collection / sys.path-style package, query the **pkg form** as well and compare; the same gap
   makes `graph untested` list test-imported modules as untested (GAP-104-R2).
4. **Coverage on a foreign repo = 4 commands, not 8.** `graph surfaces` refuses by design outside Hilo
   (rc=1, `scope: foreign`), and `coverage-links`, `test-classes`, `rollup` then hard-fail rc=1 pointing at
   that refused command. Reachable: `untested`, `module`, `audit`, `wiring` (wiring prints its absence note
   and still reports) — DF-WARPFS-159.
5. **`untested` means "no test file IMPORTS this file".** A script exercised only through
   `subprocess`/CLI (37 of the 61 it listed on this corpus, e.g. `scripts/router_circuit.py`) is reported
   as having no coverage — DF-WARPFS-160.
6. **`graph understand` at the default budget can be a 27 KB symbol dump with ZERO context** —
   `## DETAIL (no files in this tier) — no detail block fits the 14400-char budget`, and `--budget 1000`
   produces the same 27,339 bytes as `--budget 6000`. Use `--budget 20000`+ when you actually want file
   context (DF-WARPFS-158).
7. **Before you run `hilo init` anywhere, check `git config core.hooksPath`.** init installs to whatever
   that resolves to — with a global hooksPath it edited this host's SHARED hooks dir
   (`/home/kara/.hermes/hooks/{post-commit,post-merge}`, +40 bytes each, editing a block that was NOT
   created by this run) and wrote no backup (DF-WARPFS-162). Snapshot the hook files first. Also: with
   core.hooksPath set, hilo's per-repo `.git/hooks/*` blocks are never executed at all.
8. `hilo classify --dry-run -v` (175 test / 98 entrypoint / 32 library / 9 unknown here) and
   `graph audit` (948 public fns; unreachable 8 / unlinked 354 / ok 586) are the two surfaces that
   behaved well on a foreign repo with no configuration.

## Run 46c (2026-10-20, HEAD 33ce3a24) — reading the map's NUMBERS honestly

Second angle of the same batch as run 46: instead of driving the map on a foreign repo, recompute the
numbers the map SERVES from `edges.jsonl` ground truth. Two of them are wrong today; check before you
quote either to a user.

1. **`graph stats`'s `Total files` counts SYMBOL NODES as files.** On a fresh clone of Hilo itself it
   prints `Total files: 297` where only **219** distinct file-like sources exist — the other 78 are
   `type:<Name>` conformance nodes (`{"from":"type:AuditOptions","to":"iface:Default","rel":"implements"}`).
   Same for the component roster: `.: 78 files, 81 edges` is the symbol-node bucket, not a root directory
   (this repo has **0** root-level source files). Minimal case: a 2-file crate that implements one trait
   reports `Total files: 2` and a `.: 1 files` component. Cross-check before quoting:
   `jq -r 'select(.from|test("^(pkg|sys|std|external|iface|type|module):")|not)|.from' .vfs/graph/edges.jsonl | sort -u | wc -l`
   — that number, not `Total files`, is the file count. (`DF-WARPFS-163`)
   **FIXED** (commit `47d181c4` on `wt/DF-WARPFS-163`): `Total files` and the component roster are now
   both built from edge sources filtered through `hilo_graph::prune::is_file_endpoint`, so a current
   binary reports the file count above (2-file crate: `Total files: 1`, no `.` component; a
   symbol-node-only graph: `Total files: 0`, no components). Still cross-check against a graph built by
   an older binary, or one whose `edges.jsonl` was hand-edited with non-file source rows.
2. **The census line's delta clause (`{census} > {contributes} means the graph predates the last
   warm` — DF-WARPFS-170) is not, by itself, a staleness signal.**
   It fires whenever `Total files` exceeds warm's contributor count, which the symbol-node over-count
   (item 1) can force on every repo with trait implementations — including immediately after
   `graph clean` + a full `warm` (the prune removes only sources whose FILE endpoint is gone; symbol
   nodes are nodes, not files). Never conclude "deleted files are still in the graph" from that
   sentence alone; diff the edge sources against disk first.
3. **`graph understand` can hand an agent rows that are not files.** Its MAP tier printed 54 entries for a
   task on this repo, of which **21** were `type:`/`iface:` pseudo-nodes rendered as files
   (`type:CacheConfig → (no symbols extracted)`). When feeding output to another agent, filter rows
   starting with `type:`, `iface:`, `pkg:`, `sys:`, `std:`, `external:`, `module:`.
4. **`graph audit`'s `unknown: 0 … nothing was left unaudited` is not a guarantee.** It is keyed on
   unsupported-language files that are neither test-bearing nor generated, so a corpus whose c/cpp/java
   files all live under `tests/fixtures/` (26 of 237 here) reports 0 while the census right below lists
   `c: 1`, `cpp: 13`, `java: 12` as `no public-function extractor`. Read the `census:` block, never the
   summary sentence. (`DF-WARPFS-164`)
5. **Verified-fast numbers on the HEAD build** (use these to size a plan, and re-measure after any
   rebuild): `graph warm` **9.6 s cold** / **0.65 s warm** for 237 files (3818 edges, 8 languages);
   `stats` 0.03 s; `understand` ~1.05 s; `audit` 0.61 s; `impact` 0.12 s; `surfaces` 0.11 s;
   `coverage-links` 1.21 s; `test-classes`/`rollup` 0.11 s; `hilo init` ~0 s. Nothing here is
   user-noticeable; the only felt cost is the first cold warm.
6. **`impact` is a `use`-statement graph, not an identifier graph.** Rust extraction is `use …` /
   `extern crate …` only, so a file that calls `hilo_core::manifest::Manifest::from_file(...)` inline with
   no `use` is invisible: on this repo `graph impact hilo-core/src/manifest.rs` returned 101 rows and
   missed **4 of the 20** textual referencers (`hilo-cli/src/commands/serve.rs:121`,
   `hilo-ffi/src/lib.rs:438`, `hilo-fuse/src/daemon.rs:24`,
   `hilo-core/tests/plugins_not_implemented.rs:24`). Report a blast radius as "importers in the graph",
   not "all callers".
7. **Two knobs that do NOT do what their names suggest** (both documented, easy to lose an hour to):
   `.hiloignore` controls BACKEND SYNC only and never scopes graph discovery (`graph warm --help` says so);
   `graph.map_exclude_paths` demotes trees out of the **MAP tier only** — SIGNATURES/DETAIL still carry
   every file (on this repo 170 of 278 SIGNATURES rows were `tests/fixtures`, which is the documented
   scope, not a bug). To re-include a pruned tree use `graph.include_paths`.


## Run 48 boundary (2026-10-26)

A four-file Rust consumer using the available release artifact completed init and metadata, but `graph warm` discovered 0 edges and subsequent stats reported an empty graph. Treat this as stale-artifact evidence only: the artifact stamp was `v0.3.0-542-gd1f88c75-dirty`, while the target tree was `763f94b`; re-prove Rust import behavior with a binary built from the current target before filing a recurrence.

## Run 49 (2026-11-17, `v0.4.1` = `v0.4.0-50-g4216c7f`) — a Go service as the corpus: what to trust in `audit`, how to read the census line, how to time a cold warm

Corpus: a scratch copy of a 243-file Go service (81 non-test + 162 test `.go`, a few Python scripts; 256 discovered files). Artifact: the installed certified `v0.4.1`, which is an ancestor of `origin/master`. Evidence: `.coding-hermes/evidence/warpfs-dogfood-2026-11-17-12-14-37/`.

1. **Steady-state queries are fast; the cold warm is the only thing a user feels.** `init` 0.046 s; cold `graph warm` **23.4 s / 26.7 s** wall and **20.2 / 20.7 s CPU** (402 MB RSS) for 256 files; cached warm 0.84 s (`256/256 files skipped`); `stats` 0.09 s; `impact` 0.23 s; `understand` 0.82 s; `audit` 0.74 s. Do not `graph clean` casually — it re-buys the 20 s.
2. **`HILO_WARM_TIMING=1` is the profiler you have.** On this host `perf_event_paranoid=4`, so `perf record` refuses (`Failure to open any events for recording`) and no flamegraph is possible. The env var prints the phase split: `GraphDB::open (incl reconcile)` 9.54 s, `insert_edges` 10.47 s, `conformance edges` 1.00 s, `service contracts` 1.03 s, everything else <30 ms. Cite those phase names, not a guessed profile.
3. **Five counts, five populations — never quote one against another.** 256 discovered files (`coverage.json.discovered_files`), 242 import-contributing (`unique_edge_sources`), 245 distinct edge sources (`edges.jsonl` distinct `from` minus `std:`), 2321 stored rows (= distinct identities), 2370 "discovered" this run (pre-dedup). `stats`'s "Total files" is the 245 one; its census sentence *"245 > 242 means the graph predates the last warm"* is **false on a graph warmed seconds earlier** and names a remedy (`graph warm`) that cannot clear it (`DF-WARPFS-43-R2`). Size a graph from `edges.jsonl`, not from `stats`.
4. **`graph audit` is lexical, so treat `unreachable` as a shortlist, never a deletion list.** On a Go repo, 4 of 5 `unreachable` entries were `net.Addr`/`net.Conn` implementations on unexported receiver types (`cmd/toolsd/serve.go:299,327,329,330`) — live code reached only through interface dispatch, which "no reachable file names the symbol" cannot see. 31 of the 199 "public symbols" were methods on **unexported** receiver types (public by name, uncallable from another package). `unlinked` means "no test names the symbol", so a helper exercised through a public wrapper reports `unlinked`. Verify each candidate with `sed -n '<line>p' <file>` before believing it (`DF-WARPFS-174`).
5. **The COV chain still refuses on any consumer repo** (`surfaces`/`coverage-links`/`test-classes`/`rollup`, rc=1, `scope: foreign` — documented, `DF-WARPFS-159`). `audit` + `impact` is the whole coverage arsenal outside the Hilo tree.
6. **`impact` is trustworthy when you read its caveat.** For `internal/patch/patch.go` it returned 9 rows; the 5 crate-scoped ones were exactly the 5 files whose `import` of that package `grep` finds, and the note explains that crate-scoped rows come from the package node and family expansion can exceed direct importers. Report it as "importers in the graph".
7. **Probe hygiene that bit this run**: a `jq` census over a fleet board must use `((.detail//"")|tostring)` — `detail` is sometimes an object/array and every such row aborts a string concat; and when classifying a method's receiver, the receiver TYPE is the LAST token inside `func ( … )` (`func (connModeAddr) Network()`), not the first.

