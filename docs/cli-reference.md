# CLI Reference

## `hilo init`

Initialize Hilo in the current directory. Creates `.vfs/` with inventory
files and a default manifest.

```bash
hilo init
```

Git hooks (`.git/hooks/post-commit` + `post-merge`) are only installed
when the directory is a git repository. Without `.git/`, the hooks are
skipped and a warning is printed:

```
Initialized Hilo in <dir>
warning: .git/ not found — skipping git hook installation
  Run 'git init' first, then 'hilo init' to enable hooks.
```

Hooks are enabled by running `git init` first, then `hilo init` again.

Refuses to run when the current directory is your HOME directory — an
accidental `hilo init` there scatters `.vfs/` state across your home.
Pass `--allow-home` to override explicitly:

```bash
hilo init --allow-home
```

## `hilo meta`

Read and write extended attributes on files.

```bash
# Read all Hilo xattrs
hilo meta hilo-cli/src/main.rs

# Set a specific attribute (path positional comes FIRST)
hilo meta --set user.vfs.role --value entrypoint hilo-cli/src/main.rs

# Read (prints all xattrs — no per-key read flag)
hilo meta hilo-cli/src/main.rs
```

### Git-tracked annotations sidecar (`.vfs/annotations.jsonl`)

Xattrs do not survive `git push`/`git clone` — a set annotation would die at
the push. Inside a Hilo workspace, every successful `--set` is therefore
also mirrored into `.vfs/annotations.jsonl` (one compact JSON record per
`rel_path` + `attr`; re-annotating the same key updates the record in
place). Because `.vfs/` is committed, annotations now travel with the
repository:

```console
$ hilo meta app.rs --set role --value entrypoint
Set user.vfs.role = entrypoint on app.rs
Recorded in .vfs/annotations.jsonl
$ cat .vfs/annotations.jsonl
{"rel_path":"app.rs","attr":"role","value":"entrypoint"}
```

Outside a workspace the command stays xattr-only (no sidecar, no
"Recorded" line).

List mode merges: it shows the live xattrs first, then any sidecar record
for the same file whose attribute has no local xattr, marked with a
`(sidecar)` suffix — exactly the gap a fresh clone has:

```console
$ hilo meta app.rs          # in a fresh clone (xattr lost in transit)
role: entrypoint (sidecar)
```

### `hilo meta apply`

Re-applies sidecar records as xattrs — run this after a fresh clone to
restore annotations. Idempotent: a record is applied ONLY when its xattr is
currently missing, so a local xattr is never clobbered. Missing or empty
sidecar is not an error (`no sidecar annotations`, exit 0).

```bash
# Preview what would be applied
hilo meta apply --dry-run

# Apply every record whose xattr is missing
hilo meta apply
```

```console
$ hilo meta apply --dry-run
would apply user.vfs.role on app.rs = entrypoint
would apply 1 of 1 records (dry run)
$ hilo meta apply
applied user.vfs.role on app.rs = entrypoint
applied 1 of 1 records
$ hilo meta apply            # idempotent — the xattr now exists
applied 0 of 1 records
```

## `hilo graph`

### `warm`

Walk the directory tree, parse all source files with tree-sitter, and
build the dependency graph. Writes to `.vfs/graph/edges.jsonl` and
`.vfs/graph/graph.db`. With `--workspace`, the workspace manifest's mounted
member roots are scanned independently (using each member's inclusion rules),
and imports resolved into another member are recorded as `external:<repo>:<path>`.

```bash
hilo graph warm

# With cross-repo workspace edges
hilo graph warm --workspace

# Only parse files of a specific language
hilo graph warm --language rust

# Only parse files changed since the last warm (used by the post-commit hook)
hilo graph warm --changed

# Every completed warm stamps .vfs/graph/state.json with the git HEAD it saw.
# A warm is INCREMENTAL by default (DF-WARPFS-183): one `git status
# --porcelain` call classifies the change set and only dirty files re-parse;
# adds/untracked and every (mtime, size) stat miss are confirmed with a
# blake3 content hash first, so a touch-only change never re-parses.
# When HEAD moved since the built-at stamp (e.g. after a pull — a case the
# status cannot see, because a pull rewrites index and worktree together),
# the same warm reconciles the committed diff instead:
#   warning: git HEAD moved since the last warm (<old> -> <new>);
#            reconciling the committed diff instead of a full rebuild
#   incremental: 3 modified, 0 added, 1 deleted (git dirty set)
#   incremental: 3 re-parse shard(s): Go=2, Python=1
# See docs/incremental-warm.md for the full contract.

# Allow HOME (or its canonical equivalent) as the project root — without
# this flag `graph warm` refuses to walk the home directory
hilo graph warm --allow-home

# Removed dependencies are pruned (DF-WARPFS-170). A file endpoint that no
# longer exists, or an import the re-parse no longer emits, is dropped from
# edges.jsonl and from the DuckDB cache — so a dependency you REMOVED stops
# being reported as a live dependent. One line is printed when rows go:
#   Pruned 3 stale edge(s) from edges.jsonl: 2 missing path, 1 superseded (412 rows -> 409)
# The pass is idempotent: a reconciled corpus is not rewritten, so a re-warm
# of an untouched tree still prints [all cached, graph unchanged].
```

Supported languages (26): Go, Python, TypeScript, Rust, JavaScript,
Java, C, C++, Ruby, C#, Kotlin, PHP, Swift, Elixir, Haskell, Erlang,
Scala, Zig, Lua, Dart, Clojure, OCaml, R, Julia, Elm, Nim.

### Coverage accounting, including parse-miss (DF-WARPFS-85)

Every warm ends with a `Coverage:` line whose buckets close the arithmetic
against the discovered-file count:

```
Coverage: 817 files = 716 contribute edges + 42 package facades (__init__.py) + 59 no imports + 0 parse-miss + 0 unreadable + 0 unsupported extension
```

`parse-miss` counts files the grammar could not parse AND that yielded no
edges — a file we could not read the imports of, which must never be confused
with a file that declares no imports. Each one is listed below the verdict with
its reason (`  parse-miss: src/test/resources/Users.kt — syntax errors`), and
the count is persisted in `.vfs/graph/coverage.json` so `graph stats` reconciles
its zero-edge arithmetic against it.

A file whose syntax tree is broken but whose imports were still recovered
contributes normally and is listed as `  parse recovered: <path> — <reason>`.
Kotlin build templates are the driving case: a `package ${package}.db` header
is not valid Kotlin and used to make the grammar swallow the entire file, so
real `import` statements vanished from the graph. Templates are now re-parsed
with their `${...}` placeholders neutralised (still AST nodes, `ast_exact`),
falling back to a top-level import line scan (`lexical` provenance) when the
header breaks in some other way.

### Removed dependencies are pruned (DF-WARPFS-170)

`edges.jsonl` only ever gained rows, and the DuckDB cache only ever inserted
them, so a dependency that was **removed** kept answering `impact`, `related`,
`stats`, and `untested` as if it were still there — a deleted file stayed a
dependent forever. Every warm now reconciles the graph against the tree before
it decides whether anything changed:

- **A file endpoint that no longer exists under the project root** is pruned —
  whichever side of the row it sits on (`from` or `to`). This rule runs on
  every warm, including `--changed` and `--language`.
- **A row the source file no longer emits** (the import line was deleted, the
  file is still there) is pruned on a *complete* derivation only — `--changed`
  and `--language` derive just the files they re-parse, where "absent" cannot
  be told apart from "not looked at".
- Graph **node** endpoints are never treated as paths: `pkg:`, `std:`, `sys:`,
  `local:`, `iface:`, `type:`, and cross-repo `external:` rows are untouched by
  the filesystem rule, and `external:` rows survive a non-`--workspace` warm.
- **A derived edge whose file endpoint is gone is not written at all.** Import
  resolvers are structural — a Rust `mod lib;` still resolves `use
  crate::lib::…` to a deleted `src/lib.rs` — so warm filters the derivation
  before appending and prints `Dropped N edge(s) whose file endpoint no longer
  exists`. Without that, the prune pass and the append would fight each run.

The removal is mirrored into the DuckDB cache (exact identities deleted, the
reconcile checkpoint re-recorded), so the very next query reflects it — no
`graph clean` or manual `graph.db` deletion required. The pass is idempotent:
a reconciled inventory is rewritten not at all, so a re-warm of an untouched
tree still takes the `[all cached, graph unchanged]` path.

```
$ hilo graph warm
Pruned 3 stale edge(s) from edges.jsonl: 2 missing path, 1 superseded (412 rows -> 409)
  cache prune: 3 stale row(s) removed from graph.db
Discovered 1287 edges across 74 files (4 languages)
```

### Excluded directories

Dependency and cache trees are pruned before descending, so their contents
never reach the parser: `go/pkg/mod/`, `vendor/`, `node_modules/`, `venv/`,
`__pycache__/`, `.venv/`, `site-packages/`, `target/`, `.cache/`, `.rustup/`,
`.npm/`, and every hidden (dot) entry.

To re-include one specific excluded path (e.g. a vendored crate that is part
of your project), list it under `graph.include_paths` in
`.vfs/manifest.yaml`. Only the listed path — and its subtree — becomes
visible; every other excluded tree stays pruned:

```yaml
graph:
  include_paths:
    - vendor/critical
```

### HOME guard

`hilo graph warm` (like `hilo init`) refuses to treat your HOME directory as
the project root. Running it from `$HOME` would otherwise parse — and later
JIT-parse on every query — every source file in your home directory,
including dependency and cache trees. The error names `--allow-home`; pass
it only when you really mean it:

```bash
hilo graph warm --allow-home
```

### Project precondition

`hilo graph warm` requires a Hilo project root: a directory with
`.vfs/manifest.yaml` (what `hilo init` writes) or a root-level
`manifest.yaml`. Outside a project it exits non-zero naming `hilo init`
instead of leaving a partial `.vfs/graph/` (parse cache, `edges.jsonl`,
DuckDB cache) behind. `--allow-home` overrides the HOME refusal only — it
does not stand in for `hilo init`.

`hilo serve --mcp` has the same precondition: outside a project it refuses
to start rather than serving tools that can only answer from an empty graph.
An initialized project with no edges yet is a valid server root.

### `stats`

Aggregate statistics about the dependency graph.

On an empty graph — before `hilo graph warm`, or after
`hilo graph clean` — `hilo graph stats` prints exactly one line:

```
Graph cache is empty. Query a file or run `hilo graph warm` to populate.
```

```bash
hilo graph stats

# Output:
# Total edges: 202 distinct / 292 raw (edges.jsonl)
# Total files discovered: 90
# Total files with edges: 81
# File census: 81 files with edges (distinct edge sources) — warm last counted 90 discovered files = 82 contribute + 8 zero-edge (7 no imports + 1 package facades); the census is missing contributors (stale or truncated graph cache — run `hilo graph warm`)
# Components (6 total):
#   src: 61 files, 180 edges
#   docs: 12 files, 8 edges
#   render: 4 files, 3 edges
# Conformance: 2 implements, 1 consumes (heuristic extraction — see `hilo graph wiring`)
#   codec: 2 files, 2 edges
#   .: 2 files, 1 edges
# Most connected: pkg:std
# Edge types:
#   imports: 200
#   tested_by: 1
#   tests: 1
```

The `Components` section enumerates the repository's top-level subsystems:
one entry per top-level directory, counted by distinct files and by the
edges whose source file lives inside it. Root-level files (no directory)
aggregate under `.`. Graph nodes that are not files (`pkg:`, `sys:`, `std:`,
`external:` resolved dependencies, `local:` import specifiers, `type:` /
`iface:` symbol nodes) never appear in the roster, and `Total files with edges`
counts that same file set — a `.` component therefore means root-level *files*
exist, never that symbol nodes were bucketed at the repo root
(DF-WARPFS-163). The header always shows the full component count; the list is
capped like the orphans list by `--limit` (default 25), with a
`... N more components (use --limit 0 to show all)` trailer — pass
`--limit 0` to print every component.

The two file headlines answer two different questions (DF-WARPFS-72).
`Total files with edges` is the graph's edge-source census: files the graph can
answer `impact`/`related` queries about. `Total files discovered` is the
project's on-disk file count as `hilo graph warm` discovered it, read from
`.vfs/graph/coverage.json`; it is the number to quote when asked "how many
files does this project have". A file with no imports is discovered but never
an edge source, so on most trees the discovered count is the larger one — with
only one headline number the project looked smaller than it is. Before the
first `hilo graph warm` there is no discovery census, and the line says so
(`Total files discovered: unknown (no coverage ledger yet — …)`) rather than
printing a fabricated count.

The `File census` line reconciles `Total files with edges` with the coverage
accounting `hilo graph warm` prints at the end of every run (persisted in
`.vfs/graph/coverage.json`). `Total files with edges` is a census of distinct file
sources in the graph — symbol and dependency nodes are edge sources too, but
they are not files and are not counted (DF-WARPFS-163); warm's Coverage line
counts every discovered file — zero-edge files (no imports, package facades,
parse-miss) never carry an edge source.
Warm prunes sources whose file no longer exists (see *Removed dependencies are
pruned* above), so a census still ahead of the ledger means the graph predates
the last warm (`hilo graph warm` fixes it, and a DB that was never warmed at
all is the usual cause). When the two definitions disagree, the line states
both numbers and names the difference instead of leaving two headline numbers
that look contradictory. A missing or unreadable ledger degrades gracefully:
the census line is simply omitted.

### `wiring`

The wiring report: the aggregate per-module view an external scorer reads
(GAP-113) plus the silent-fallback interface detector (GAP-112).

**GAP-113 — the report.** `hilo graph wiring` groups every module (the first
path component of a repo-relative path: `hilo-graph`, `hilo-cli`, …) and
emits, per module: its public surfaces (read from `.vfs/graph/surfaces.jsonl`),
inbound/outbound connection counts (from `.vfs/graph/edges.jsonl`), the
surfaces and edges added or removed against a stored baseline, the surfaces
with no coverage link (from `.vfs/graph/coverage_links.jsonl`), and a
classification:

- `entrypoint` — the module declares an executable entry (`main`).
- `service` — a non-test, non-entrypoint module another module imports.
- `lib` — a non-test, non-entrypoint leaf that still exports/imports.
- `test` — every source file in the module is a test file.
- `dead` — no edges in, none out, no public surfaces.

Baselines record the current per-module snapshot (surfaces + edge identities)
so a later run reports exactly what moved. Non-code top-level directories
(docs, hidden trees, dependency caches) are named in the report's `excluded`
list with the reason they are not modules — nothing is dropped silently. An
absent input artifact is a `notes` entry, never a silent zero.

```bash
hilo graph wiring                                   # scan the current directory
hilo graph wiring --json path/to/project
hilo graph wiring --write-baseline .wiring-base.json   # record the current state
hilo graph wiring --baseline .wiring-base.json --json  # report the delta
```

Baseline comparison keys on the content-derived `surface_id` (COV-1) and on
the edge identity `from|rel|to`, so a delta moves only when a surface's
identity or the edge set moves. A `pkg:<crate>` edge endpoint resolves to the
module that owns that crate when the name matches one (`pkg:hilo_metadata` →
`hilo-metadata`), and stays an external dependency otherwise.

**GAP-112 — the findings.** Detect silent-fallback wiring — the TRBL-084
shape. An interface consumed from at least one NON-test site (Go `x.(I)` type
assertions, Rust
`dyn Trait`, Python `isinstance`, TS/JS `instanceof`) whose ONLY satisfiers
classify test-role is reported as a FINDING: tests stay green while every
production run silently falls to a slow/absent path.

Three-way verdict per consumed interface — never collapsed:

- `pass` — a non-test satisfier exists.
- `FINDING` — consumed from non-test code, satisfiers all test-role.
- `unsupported` — the language has no conformance extraction. NEVER rendered
  as `pass`.

Conformance extraction (heuristic, not a type checker) exists for Go
(method-set matching against named interfaces, directory = package), Rust
(`impl Trait for Type`, `dyn Trait`), Python (ABC/Protocol subclassing,
`isinstance`/`issubclass`), and TypeScript/JavaScript (`implements` clauses,
`instanceof` against corpus-declared interfaces). Every other language seen
in the scan prints `conformance: unsupported (<lang>)`.

```bash
hilo graph wiring            # scan the current directory
hilo graph wiring --json path/to/project
```

Exit code is non-zero when findings exist, so CI can gate on it.

`--json` locks this field set (schema `hilo.graph.wiring/2`, exposed on both
the `version` and the retained `schema` field):

```json
{
  "version": "hilo.graph.wiring/2",
  "schema": "hilo.graph.wiring/2",
  "root": "/abs/path/scanned",
  "scope": "self" | "foreign",
  "scanned_files": 215,
  "languages_unsupported": ["java"],
  "modules": [
    {
      "module": "hilo-graph",
      "classification": "service" | "entrypoint" | "lib" | "test" | "dead",
      "surfaces": [
        { "surface_id": "…", "name": "GraphDB", "owner_file": "hilo-graph/src/lib.rs" }
      ],
      "surface_count": 66,
      "inbound_edges": 3,
      "outbound_edges": 113,
      "untested_surfaces": [
        { "surface_id": "…", "name": "…", "owner_file": "…" }
      ],
      "untested_count": 0,
      "delta": null
    }
  ],
  "excluded": [
    { "path": "docs", "reason": "no supported source files" }
  ],
  "baseline": { "path": "/abs/baseline.json", "compared": true, "written": null },
  "notes": [],
  "interfaces": [
    {
      "interface": "BatchWriter",
      "state": "pass" | "finding" | "unsupported",
      "consumers": ["batch/flush.go"],
      "satisfiers": [
        { "type": "FileSink", "file": "batch/filesink.go", "role": "production" },
        { "type": "FakeSink", "file": "batch/sink_test.go", "role": "test" }
      ]
    }
  ],
  "finding_count": 0,
  "totals": {
    "modules": 16,
    "surfaces": 208,
    "untested_surfaces": 28,
    "inbound_edges": 5,
    "outbound_edges": 422,
    "findings": 0
  }
}
```

With a compared baseline, each module's `delta` becomes an object with
`surfaces_added`, `surfaces_removed` (each `{surface_id, name, owner_file}`),
`edges_added` and `edges_removed` (edge identities).

Warm emits the underlying edge families (provenance `ast_heuristic`,
confidence 0.8): `type:<T> -[implements]-> iface:<I>`,
`<file> -[consumes]-> iface:<I>`, and `<file> -[conformance_of]-> type:<T>`.
`graph stats` shows them on a `Conformance:` line.

### `related`

Find files related to a given path through the dependency graph.

```bash
# Forward: what does this file import?
hilo graph related hilo-cli/src/main.rs

# Filter by relation type
hilo graph related hilo-cli/src/main.rs --relation imports

# Reverse: what imports this file?
hilo graph related hilo-graph/src/lib.rs --direction reverse

# Reverse with relation filter
hilo graph related hilo-graph/tests/fixtures/handler.go --direction reverse --relation tested_by
```

### `impact`

Find the review set for a changed file: the file itself, everything that
depends on it (directly or transitively, up to `--max-depth`), and the bounded
both-direction neighbourhood that carries its helpers, tests, fixtures and
build targets.

```bash
# Depth 1 = only edges that target this file itself (usually zero rows for a
# Rust/Java source — see Depth semantics below)
hilo graph impact hilo-graph/src/lib.rs --max-depth 1

# Full transitive closure (default: 10)
hilo graph impact hilo-graph/src/lib.rs --max-depth 10

# JSON output
hilo graph impact hilo-graph/src/lib.rs --format json

# Include external cross-repo edges in the traversal
hilo graph impact hilo-graph/src/lib.rs --external
```

#### Depth semantics

`--max-depth` counts HOPS between graph nodes, and dependency chains pass
through the `pkg:<crate>` pseudo-node: the parser emits edges that target
`pkg:<crate>` (and, for named imports, `pkg:<crate>::<item>`) instead of
file→file edges, so a file-form query reaches that file's real importers as
`file → pkg:<crate> → importer` — two hops, not one.

- `--max-depth 1` reports only edges whose target is the queried file itself
  (or a `local:` node resolving to it). For a Rust or Java source — whose
  imports resolve to `pkg:` nodes — that is usually **zero dependents**, even
  when the file has many importers. Read it as "no edge targets this file
  directly", never as "nothing depends on this file".
- **A file-form query typically needs `--max-depth 2` or more.** The default
  is 10, which is why the default answer looks right: the crate hop is inside
  the budget. Rows reached through a crate node print `scope=crate` and
  `via pkg:<crate>`; a true file-level dependent prints `scope=file`. That
  per-row scope is what keeps a crate-level match from being read as a
  dependent of the file itself.

#### Family expansion (`GAP-048`)

Resolving a `pkg:<crate>` node also matches that crate's **family**: the
member nodes the parser emits for named imports (`pkg:<crate>::<item>`) and
underscore-sibling companion crates (`pkg:<crate>_<sibling>`, e.g.
`serde_derive` for `serde`). The match is prefix-anchored — `pkg:ab::Thing`
never leaks into a query on `pkg:a`.

The tradeoff, stated plainly: **the reported count can exceed the number of
direct importers of the queried file.** A crate-level query also counts
importers of its sibling members (`pkg:grep_matcher`, `pkg:grep_searcher` for
`pkg:grep`), and a symbol member counts once per importing file. That is
deliberate — the parser emits member/member-crate nodes as the import targets,
so a crate query that matched only the exact `pkg:<crate>` node under-reported
the blast radius (the pre-GAP-048 measurement was 6 of 148 serde importers).
The cost is precision at the crate boundary.

To get just the direct importers of one file: filter the output to
`scope=file` rows (text output labels every row), or query the specific
`pkg:<crate>::<item>` node instead of the file. When a file-form query does
return crate-scoped rows, the text output ends with a one-line `note:` saying
how many rows were crate-scoped and that family expansion is included.
`--format json` adds no prose — every row carries `scope` and `via` instead.

#### Review set (`GAP-117`)

The answer leads with the queried file itself (`scope=self`, `depth: 0`), so an
empty row list is never mistaken for "there is no such subject" and a file with
no in-graph neighbours still answers with something.

After the subject come the dependents (unchanged `scope=file` / `scope=crate`
semantics), then a bounded both-direction expansion:

- `scope=dependency` — files reached by an OUTGOING edge, from the subject or
  from a node the expansion reached: the helper a rule calls, the header an
  implementation defines, the properties class a configuration binds;
- `scope=link` — files reached by an INCOMING edge during the expansion: the
  test/fixture/build target that references a *dependency* rather than the
  changed file (`alarm.cc → include/grpcpp/alarm.h ←
  test/cpp/common/alarm_test.cc ← test/cpp/common/BUILD`).

The expansion follows at most two forward hops and two reverse hops, so it
stays a review set rather than the whole repository. `pkg:` / `sys:`
pseudo-nodes are never emitted as rows — a review set is a list of files.

`--format json` emits `{"subject": "<path>", "total": <row count>,
"files": […]}`. On the degraded streaming path (the DuckDB cache skipped
replay) the expansion is skipped and the answer is the subject row plus the
streaming dependents — smaller, never wrong or empty.

### `understand`

Multi-resolution harmonic context output for a natural-language task.

```bash
hilo graph understand "how does plugin execution get sandboxed"
```

Output is three tiers — `## MAP` (file → symbols), `## SIGNATURES`
(`file:line  signature`) and `## DETAIL` (`file [provenance=…, score=…]` plus
whitespace-minified source). A tier with nothing to show says
`(no files in this tier)` instead of printing an empty body.

Print one tier only with `--tier` (`map`, `signatures`, `detail`; `all` is the
default). The engine always computes all three, so the printed section is
byte-identical to the one the full answer carried:

```bash
hilo graph understand "request flow WSGI->view->response" --tier detail
```

Token budget override (default: 6000):

```bash
hilo graph understand "how does plugin execution get sandboxed" --budget 12000
```

The budget sizes the harmonic tiers only — it caps the `DETAIL` tier at 60% of
the budget in characters, so for a fixed graph the output is non-decreasing in
`--budget` (higher budgets admit more detail blocks; `--budget 1` and
`--budget 200` both fit none and report the empty tier). The flat resolution
(MCP `vfs_graph_understand` with `resolution: "flat"`) ignores the budget by
design: it returns every matched file's detail block. The CLI itself only
exposes the harmonic resolution.

The `MAP` tier lists each file's definitions, with an allowance that follows
the task text: a file whose definitions name the task — one of them carries a
task word as a whole word, e.g. `dispatch_request` for "request" or
`ServeHTTP` for "servehttp" — lists its definitions in source order up to 24,
and any task-named definition past that is appended, so the file's own flow
vocabulary is never truncated. A file that only mentions the task in passing
keeps the historical 8. `SIGNATURES` covers the same definitions for the
`Detail`/`Signature` tiers.

`local:` import specifiers (`local:../duckdb/connection`) never appear as rows:
an unopenable import string names nothing, so it is resolved to the file it
names — against the importing file's own directory, with
extension/`index` probing — and the resolved file takes its place. A
specifier whose target is not in the graph is dropped rather than printed as
an empty row.

The pack also seeds the **modules the task's domain object names** (GAP-101).
A task token that matches a handful of distinct module sites is an object
name, and its modules are seeded just below the literal anchors:

- a file whose own name carries the token as a module word —
  `pydantic/type_adapter.py` for "TypeAdapter", `alarm.cc` for "alarm",
  `B905.py` for "B905";
- a directory named after it — `django/db/models/fields/` for "field",
  `cli/` for "cli" — and the files that directory directly holds;
- the object's **registration site**: module roots (`mod.rs`, `lib.rs`,
  `main.rs`, `__init__.py`, `index.*`, `BUILD`, `CMakeLists.txt`) and the
  sub-packages declared beside the object's own module — the `helpers.rs` next
  to a rule's `mod.rs`, the `BUILD` target that registers `alarm_test.cc`.

A token matching more than 40 distinct module sites is ordinary task prose
(`source`, `context`, `tests`) and seeds nothing; so is a token whose only
module files are test fixtures. Seeds are **additive**: a file that already
anchored keeps rank `1.0` and a seeded file sits at `0.95` and below, above a
one-hop traversal neighbour (≤ 0.8), and the whole result is re-capped at
`max_nodes` — so the boost adds reach at the cost of the lowest-ranked
traversal context, never at the cost of an anchor.

Measured against the six pinned Wave 11 context-pack cases (Pydantic
TypeAdapter, Ruff B905, Svelte keyed-each, Deno CLI/worker, Spring Boot
auto-configuration, gRPC Alarm), with the committed reduced-corpus fixtures:
mean required-path recall rises from 2.8% to 61.8%, and the strongest case
(Deno) improves rather than regresses. The fixtures and their provenance live
in `hilo-graph/tests/fixtures/wave11-context/`; the final full-corpus
re-measurement is GAP-118.

### `search`

Deterministic semantic code search (TF-IDF + BM25 + RRF) over three weighted
channels — path, the symbols a file defines, and the file's own
documentation. Natural-language prompts therefore reach the file that *owns*
a behaviour, not just the files that name it in their paths; query question
words and prepositions are dropped before matching.

```bash
# Top 20 matches (default)
hilo graph search "rate limiter"

# Natural-language intent — returns the defining file (indexing symbols and
# the documentation vocabulary comments/docstrings carry), not just files
# whose paths happen to contain the words
hilo graph search "where is the rate limiter applied?"

# Custom result limit
hilo graph search "rate limiter" --limit 50

# Cheap path-only index (skips symbol + documentation extraction)
hilo graph search "rate limiter" --no-symbols
```

### `module`

Per-module statistics and test coverage.

```bash
hilo graph module hilo-graph/src
```

### `untested`

List source files with no test coverage.

```bash
hilo graph untested
```

**Granularity (GAP-121).** By default the answer is FILE-level: a source file
is listed when no `tested_by` edge targets it. That says nothing about
individual functions — a file whose test file exercises one of its two
functions is omitted, which is a confident green over an untested function.
`--granularity function` asks the symbol question instead and names the
uncovered functions:

```bash
hilo graph untested --granularity function
hilo graph untested --granularity function --json
```

```
1 file(s) with uncovered public function(s) at function granularity (1 function(s)):
  src/lib.ts (1/2 covered)
    neverCalled  src/lib.ts:10
```

The function rule is stated in the output: a function is covered when at least
one test file names it OUTSIDE its import/use declarations (an unused import is
not a test), and the file-level `tested_by` edges are not consulted. The
function view reads sources, so it needs no `graph warm` and cannot answer from
a stale cache.

`graph related` prints the granularity on every row, so a file-level claim can
never be read as symbol-level proof:

```
src/lib.test.ts  →  local:./lib  (tested_by)  [ast_exact conf=1.00 granularity=file] (file-level: proves a test file targets this file, NOT that any function is exercised)
```

### `reachable`

Public functions with no static call path from a named entrypoint.

```bash
hilo graph reachable --from src/main.ts
hilo graph reachable --from src/main.ts --json
```

File reachability is almost always true in Go and TypeScript — importing a
package makes every file in it "reachable" — so a composition-root gap (a
function nothing ever calls) is invisible at file granularity. This roots the
same reference closure at exactly the file named by `--from` and reports the
SYMBOL answer:

```
reachable from src/main.ts: 1 public function(s) reachable, 1 with no static path
  reachable    used  src/lib.ts:4
  unreachable  neverCalled  src/lib.ts:10
```

A `--from` that names no source file is an error naming the path — never a
report where everything is silently unreachable.

### `rule-list`

List all rules defined in the manifest.

```bash
hilo graph rule-list
```

### `rule-check`

Execute a named rule query against the dependency graph. Rules are defined
in the project manifest; this repo currently defines none (see
`hilo graph rule-list`).

Each `rules:` entry in `.vfs/manifest.yaml` is a `QueryRule` with exactly
these keys (unknown keys are rejected):

```yaml
rules:
  - name: entrypoints                # required — the id rule-check takes
    description: Files nothing imports  # optional — defaults to ""
    query: 'SELECT "from" FROM edges WHERE "to" NOT IN (SELECT "from" FROM edges)'  # required — one DuckDB SQL statement
```

The query runs against `.vfs/graph/graph.db`, which exposes the `edges`
table only (`"from"`, `"to"`, `rel`, `provenance`, `confidence`, `granularity`
— `from`/`to` are reserved words and need double quotes; `granularity` is
`file` for every pre-GAP-121 row and `symbol` for a row whose endpoint names one
definition; the quoting rules and the full
error behavior are documented in `docs/hilo-ffi.md`, "Manifest `rules`
schema"). There is no `files` table. Malformed SQL fails with
`rule <name> failed: SQL parse error ...`, never a panic.

```bash
# List rules defined in the manifest
hilo graph rule-list

# Check a named rule (fails with "Rule not found" unless defined in .vfs/manifest.yaml)
hilo graph rule-check <RULE_NAME>
```

### `clean`

Delete the cached dependency graph (`edges.jsonl` + DuckDB cache) so the
next `graph warm` re-parses every source file from scratch. The reset path
for a corrupted or stale graph database.

```bash
hilo graph clean
```

### `gc`

Remove exact-duplicate rows from `.vfs/graph/edges.jsonl`. Rows are
identified by the `(from, to, rel, provenance)` 4-tuple — the same identity
dedup-on-append enforces (see docs/graph-engine.md, "Edge Deduplication and
`graph gc`") — and the FIRST occurrence of each identity is kept, preserving
row order. Safe to run while `hilo mount --triggers` or another
`hilo graph warm` is live: the rewrite is an atomic temp-file + rename under
the shared advisory edges lock. Idempotent.

```bash
hilo graph gc
```

Removes N duplicate rows and prints a `hilo graph warm` hint (the DuckDB
query cache has no unique constraint, so duplicates already inserted there
persist until the cache is rebuilt from the compacted file; queries dedupe
by pair in the meantime). On a directory with no `.vfs/graph/edges.jsonl`,
gc reports the missing inventory instead of failing.

### `surfaces`

Enumerate the repository's externally-visible contract surfaces (COV-1) —
CLI verbs and flags, MCP tools, FFI exports, FUSE ops, manifest config keys,
and public API items — and write them to `.vfs/graph/surfaces.jsonl`. Two
different kinds of provider feed it: the `cli_verb` / `cli_flag` / `mcp_tool`
rows come from the running binary's **own** registries, and the remaining
kinds are parsed from **Hilo's own** source files.

```bash
hilo graph surfaces
hilo graph surfaces --json
hilo graph surfaces --kind mcp_tool
```

`--json` prints the inventory (`schema`, `scope`, `surfaces`, `census`);
`--kind` restricts both the rows and the census to one kind.

**Scope.** Because the compiled rows always describe the `hilo` binary
itself, `graph surfaces` classifies the tree before enumerating it and
declares which it answered:

- `scope: "self"` — the tree is a Hilo checkout (it carries the workspace
  markers: `hilo-cli/src/cli.rs`, `hilo-mcp/src/tools/mod.rs`,
  `hilo-graph/src/lib.rs`), so the full self-inventory is returned and
  written to `.vfs/graph/surfaces.jsonl`.
- `scope: "foreign"` — the tree is not Hilo. **No** Hilo-owned row is
  presented as the target's surfaces: the command prints the `scope: foreign`
  marker with empty `surfaces` / `census`, writes nothing, and exits
  non-zero. Hilo does not derive the surface inventory of an arbitrary
  repository.

The classification walks up from the current directory (like `cargo` finding
`Cargo.toml`), so a run inside a Hilo subdirectory still reads as `self`; it
stops at the first repository root that is not Hilo, so a foreign checkout
nested under a Hilo tree reads as `foreign`.

The rest of the COV chain shares this gate: `graph coverage-links`,
`graph test-classes`, and `graph rollup` model the Hilo repository itself
only, so on a foreign tree each refuses up front with that limitation named —
never the missing-artifact instruction that would send the user to
`graph surfaces`, a command that refuses on this very tree.

### `coverage-links`

Link the repository's test files to the COV-1 contract surfaces with
evidence (COV-2). A coverage link is a first-class EVIDENCED relation:
every row carries how it was established (`evidence_kind`), a
`confidence` (0.0–1.0), and a `direction` — there is no link without
provenance. The command derives, persists to
`.vfs/graph/coverage_links.jsonl` (append-only, deduped by `link_id`,
upgrades in place — a stderr note counts the rows written when anything
changed), and prints the report as text or JSON:

```bash
hilo graph coverage-links                       # derive, persist, report
hilo graph coverage-links --json                # locked JSON shape instead of text
hilo graph coverage-links --surface <SURFACE>   # one surface, by surface_id or name
hilo graph coverage-links --unlinked            # only surfaces with no link at all
```

Requires the COV-1 inventory (`.vfs/graph/surfaces.jsonl` — run
`hilo graph surfaces` first); a missing inventory is an error naming that
runbook. Like the rest of the COV chain it is self-hosted-only: on a
foreign tree it refuses up front (see `surfaces`, above).

- `--json` — print the report as JSON (locked shape: `schema`, `links`,
  `unlinked`, `cause_census`, `rules`) instead of text.
- `--surface <SURFACE>` — restrict output to one surface, by `surface_id`
  or by the human-facing name `graph surfaces` shows (e.g. `graph warm`)
  — answers "what tests cover this surface". An unknown id or name is a
  loud error (DF-WARPFS-113: it is almost always a typo), never a
  success-shaped empty report; a KNOWN surface with zero links keeps the
  empty-output-with-cause path.
- `--unlinked` — show only the unlinked set (surfaces with no link at
  all), each with a cause. This mode only answers — no rows are written.

Each line of `.vfs/graph/coverage_links.jsonl` is one JSON object:

| field | meaning |
|-------|---------|
| `link_id` | content-derived sha256 over NUL-framed (`test_file`, `target`) — the same framing `surfaces.jsonl` uses, so a repo path and a surface id cannot collide by concatenation. One row per pair, always. |
| `test_file` | the test file, repo-relative, `/`-separated |
| `target` | the covered surface: a `surface_id` from `surfaces.jsonl` when the target resolves to exactly one surface, else the module/file path it was established against |
| `evidence_kind` | how the link was established (table below) — no link without provenance |
| `confidence` | 0.0–1.0, defaulting by evidence kind; a stronger layer RAISES it and upgrades the kind instead of duplicating the row, and a weaker re-derivation never lowers it |
| `direction` | `test_to_target` (the test exercises the target) or `target_to_test` (the target names the test as its witness — reserved for declared mappings written in that direction) |

Evidence kinds, strongest first (the default confidence is an attribute
of the kind — only an observed-at-runtime link is certain):

| kind | confidence | rule |
|------|------------|------|
| `runtime_trace` | 1.0 | the test observed the target at runtime — rows in an optional `.vfs/graph/runtime_trace.jsonl` (each needs only `test_file` + `target`) merge in as this kind and raise an existing link to 1.0 |
| `declared_mapping` | 0.9 | an explicit human/manifest-declared mapping names the pair |
| `import` | 0.7 | the test file's AST imports the target — the same `Parser` the graph itself uses, so coverage links and `tested_by` edges always agree on what an import IS |
| `symbol_name_match` | 0.5 | the test's source names the surface's contract name on a word boundary (names shorter than 4 characters are skipped — too short to be a meaningful match) |
| `fixture_or_helper` | 0.4 | the test reaches the target through an in-repo fixture/helper it imports (one hop) |

The layers are ADDITIVE and ordered, weakest first: `import`, then
`symbol_name_match`, then any recorded `runtime_trace`. The merge keeps
ONE row per (`test_file`, `target`) pair — `link_id` is that identity,
so confidence and evidence kind are attributes of the link, not its
identity.

A surface no test reaches never vanishes: it lands in the report's
unlinked set with a cause derived from what the derivation actually saw
— `owner file imported by a test but no surface-level evidence`;
`owner file not imported by any test (declaration-only surface)` for the
`cli_verb` / `cli_flag` / `ffi_export` / `config_key` kinds (surfaces
living in files tests cannot import); `no test file imports or names
this surface` otherwise; `no test files found in repo` on an empty
corpus. A `cause_census` counts each cause, and test files that
establish no link at all are counted into it (`test files with no
derived link`) rather than silently disappearing.

Downstream consumers join through this artifact: `graph test-classes`
(COV-3) for the per-surface class mix, `graph rollup` (COV-4) for the
coverage counts, and `graph audit` (COV-5), whose "linked" bucket reads
on-disk links as one of its two proofs.

### `test-classes`

Report the test-class taxonomy: how many tests of each **class** exist and,
per surface, the set of classes that actually reach it (joined through the
COV-2 coverage links). A surface with forty unit tests and zero
integration/e2e/conformance coverage is no longer indistinguishable from a
well-covered one — class diversity is the signal.

Requires the COV-1 inventory (`.vfs/graph/surfaces.jsonl`, from
`hilo graph surfaces`) and the COV-2 links (`.vfs/graph/coverage_links.jsonl`,
from `hilo graph coverage-links`). Each missing input is named in the error.

```bash
hilo graph surfaces          # COV-1: enumerate the contract surfaces
hilo graph coverage-links    # COV-2: link tests to surfaces with evidence
hilo graph test-classes      # COV-3: per-class totals + per-surface class mix
hilo graph test-classes --json
```

The eight classes. The rule is precedence-ordered (first match wins): the path
component / file name is consulted first, then a code marker — and the marker
layer applies only to a **test-bearing** file.

| class | path component / file name | code marker |
|-------|----------------------------|-------------|
| `bench` | `benches/`, `benchmark/`, `benchmarks/`, `*bench*` | `#[bench]`, `criterion_*` |
| `property_fuzz` | `fuzz/`, `fuzzers/`, `fuzz_targets/`, `*fuzz*` | `proptest!`, `quickcheck!`, `#[quickcheck]`, `fuzz_target!`, `libfuzzer_sys` |
| `chaos_fault` | `chaos/`, `faults/`, `fault_injection/`, `*chaos*`, `*fault*` | `fault_inject`, `inject_fault` |
| `conformance_golden` | `conformance/`, `golden/`, `goldens/`, `*golden*`, `*conformance*`, `*snapshot*` | `insta::assert*`, `assert_snapshot`, `expect_file!`, `expect_test` |
| `e2e_process` | `e2e/`, `e2e_tests/`, `end_to_end/`, `*e2e*` | `assert_cmd`, `cargo_bin`, `process::Command`, `subprocess`, `pexpect`, `rexpect` |
| `doc_smoke` | `doctests/`, `doc_tests/`, `smoke/`, `*smoke*`, `*doctest*` | `doctest` |
| `integration` | any `tests/` / `test/` / `spec/` directory | — |
| `unit` | any other test-bearing file (in-source / co-located) | — |

A file is **test-bearing** when its path matches a test pattern or a
class-specific directory, it declares a test function (`#[test]`, Go
`func Test*`, Python `def test_*`), or its source carries a test-framework
marker — so a production file that merely mentions `golden` in a comment is
not a conformance test.

A surface reached by exactly one class is flagged `CLASS-GAP` with the missing
classes named; a class with zero tests reports `0` and still names itself
(never an absent key). The rule is pinned by a test over a fixture tree that
holds one test of each class (`hilo-graph/tests/fixtures/test_classes/`).

### `rollup`

Group the COV-1 surfaces into **features/components** and roll coverage and the
class mix up to that level (COV-4), so "is the workspace-mount feature
covered?" is one query rather than a per-ask re-derivation.

```bash
hilo graph surfaces          # COV-1: enumerate the contract surfaces
hilo graph coverage-links    # COV-2: link tests to surfaces with evidence
hilo graph rollup            # COV-4: group + roll up (--by feature, the default)
hilo graph rollup --by crate
hilo graph rollup --by module --json
hilo graph rollup --group hilo-cli   # one group's own gap list
```

A surface's group is chosen by one documented precedence — first match wins:

| # | source | how it is decided |
|---|--------|-------------------|
| 1 | `user.vfs.feature` | explicit xattr on the surface's owner file |
| 2 | `user.vfs.component` | explicit xattr, consulted when no feature is set |
| 3 | crate boundary | nearest ancestor carrying a project manifest (`Cargo.toml`, `go.mod`, `package.json`, `pyproject.toml`, …) |
| 4 | module path prefix | the file's module path with the file name and a trailing `src/` dropped (`hilo-cli/src/commands/graph.rs` → `hilo_cli::commands`) |

The **chosen source is recorded on each surface row** (`source`:
`xattr_feature` | `xattr_component` | `crate` | `module`), so an annotated
group is always distinguishable from a structural stand-in — it is never
re-inferred when the report is read.

`--by crate` / `--by module` bias the structural fallback; explicit
annotations still win in every mode, because precedence (1) is unconditional.
On a repo with no annotations `--by feature` therefore degrades to the crate
boundary — the same grouping `--by crate` produces — because in an
un-annotated tree a crate is the coarsest structural stand-in for a feature.

An un-annotated repo still groups, and the report **states which fallback it
used** (`fallback_note`, plus the per-source `source_census`), so the report is
never empty and never silently fabricated.

Each group reports its member surface count, covered/uncovered counts, its
class mix (per test class, how many members it reaches — all eight classes,
zeroes included), and its own gap lists. The arithmetic is checked by a test:
`sum(group.surface_count) == total_surfaces == surfaces.len()` — every surface
lands in exactly one group, with no double counting and none dropped.

`--group <name>` restricts the report to one group and answers with that
group's own gap list (its uncovered surfaces and its `class_gap` surfaces); an
unknown name is a loud error, never a success-shaped empty report.

Requires the COV-1 inventory (`.vfs/graph/surfaces.jsonl`). The COV-2 links
(`.vfs/graph/coverage_links.jsonl`) supply the coverage counts and the class
mix — without them every surface reports **uncovered with that absence named**
in the report, never as a silent zero. Wiring numbers (GAP-113) are omitted
until that row lands, with the omission stated in `rules`.

### `audit` (COV-5 — symbol-level connection + test audit)

The graph's primitives (`impact`, `related`, `untested`) are FILE-scoped, so a
public function that is defined but never called from any entrypoint — or
called but never linked to a test — is invisible as an individual fact. The
audit answers, **per public function**, two questions and returns the NAMED
list, never a score:

1. is it reachable from a declared entrypoint?
2. does it carry a coverage link?

```bash
hilo graph audit            # scan the current directory
hilo graph audit --json     # locked shape
hilo graph audit path/to/project
```

The result partitions into three buckets, each with a count, the rule that
produced it, and its named members:

| bucket | meaning |
|--------|---------|
| `unreachable` | no caller path from a declared entrypoint |
| `unlinked` | reachable from an entrypoint, but no test link |
| `ok` | reachable AND linked |

```bash
hilo graph audit --json | jq '.buckets | keys'
# ["ok", "unlinked", "unreachable"]
```

The rules, exactly:

- **Public function** — Rust bare `pub fn` (`pub(crate)`/`pub(super)` are NOT
  public), Go `func`/method whose name is exported (leading uppercase), Python
  `def`/`async def` not starting with `_`, TypeScript/JavaScript declarations
  inside an `export`. Test files and generated files define no audited symbol
  (they are the link source, not the surface).
- **Declared entrypoint** — a file whose `classify_file` role is `entrypoint`
  (filename convention `main.rs`/`__main__.py`/`index.js`/`Program.cs`/
  `Main.kt`/`index.php`/`main.swift`, or an AST-detected `main`/canonical entry
  symbol). No hand list.
- **Reachable** — the defining file is itself a declared entrypoint, or a file
  reachable-from-an-entrypoint names the symbol, or the symbol is named inside
  its own file beyond its definition sites while that file is reachable. File
  reachability is the forward closure of `A names a public symbol of B` from
  the entrypoints.
- **Reference** — a lexical identifier occurrence (comments and string
  literals included). It deliberately over-approximates, so `unreachable` is a
  conservative, no-false-accusation claim: "the name is textually absent from
  every reachable file".
- **Linked** — a test file names the symbol, or an on-disk COV-2 link
  (`.vfs/graph/coverage_links.jsonl`) targets its name or file.

Languages without a public-function extractor are named under `unknown` — they
are never collapsed into `ok`. `census` carries a per-language row
(`files`, `public_symbols`, the extractor rule), so a zero is distinguishable
from an unexercised extractor, and every bucket reports its rule whether or not
it is empty. The command is a REPORT, not a gate: it always exits 0. (feat(graph): COV-5 symbol-level connection + test audit)

## `hilo classify`

Auto-tag every source file with `user.vfs.role` and `user.vfs.status`
using tree-sitter AST queries. No LLM required.

```bash
# Dry run — show what would be tagged
hilo classify --dry-run

# Apply tags
hilo classify

# Verbose output (per-file)
hilo classify --verbose

# Enable feature inference (sets user.vfs.feature xattrs from directory structure)
hilo classify --features
```

Roles detected: `entrypoint`, `library`, `test`, `script`, `example`,
`config`, `build`, `generated`, `unknown`.

Statuses detected: `stable`, `beta`, `unstable`, `deprecated`, `unknown`.

## `hilo mount`

Mount a directory as a FUSE filesystem with xattr passthrough.

By default the served (backing) tree is the current directory:

```bash
mkdir /mnt/vfs
hilo mount /mnt/vfs
```

Pass an explicit source as the second argument to serve a different tree —
without it the mount always serves the CLI process's working directory
(DF-WARPFS-144):

```bash
# Serve /path/to/project at /mnt/vfs regardless of the CWD
hilo mount /mnt/vfs /path/to/project

# With triggers (auto-reparse on file changes) — the trigger engine
# watches the SERVED source directory, not the CWD (DF-WARPFS-145)
hilo mount /mnt/vfs /path/to/project --triggers

# Allow other users to access
hilo mount /mnt/vfs --allow-other

# Run in the background (detached daemon — returns immediately)
hilo mount /mnt/vfs /path/to/project --daemon

# Run in the background with a custom log file (daemon stderr)
hilo mount /mnt/vfs /path/to/project --daemon --log-file /var/log/hilo/mnt-vfs.log
```

A missing source directory, or a source that is a file, is a hard error
before any mount or banner ("source directory <path> does not exist —
mount refused").

**Note:** `hilo mount` runs in the foreground and blocks the terminal
until unmounted. Run it in a separate terminal, background it with `&`,
or pass `--daemon` to detach it into a background process that keeps the
mount alive until `fusermount -u /mnt/vfs` unmounts it.

**Daemon logging (DF-WARPFS-134):** a `--daemon` mount no longer discards
its stderr. By default the daemon appends to
`$HOME/.vfs/logs/mount-daemon.log` (created on demand; DF-WARPFS-63 moved
the default OUT of the mount point — an in-mount log hung every read on a
fresh Debian 13 box and was unreadable through the dead mount); pass
`--log-file <PATH>` to choose the location. The resolved path is printed
in the "Hilo mount daemonized" banner. This is where trigger engine
output (`--triggers` — "loaded N triggers", fire/failure messages) and
tracing logs land when running detached.

**Bubblewrap sandboxing (DF-WARPFS-77):** at mount time, the manifest `sandbox:` block is stored and validated as a `BubblewrapConfig` carried by the FUSE session; process isolation applies only to processes launched through `hilo sandbox exec`. No process isolation happens at mount time: zero `bwrap` processes serve the tree. A missing or disabled block leaves the mount unsandboxed with no
change in behavior and no warning. When a block is present and enabled but
`bwrap` is not installed, the mount proceeds unsandboxed with a loud stderr
warning naming `sandbox` and `not found` (fail-open — sandboxing is optional).

Verify the sandbox end-to-end without mounting:

```bash
hilo sandbox check /path/to/project
```

`hilo sandbox check` builds a `BubblewrapExecutor` from the parsed manifest
block and runs a trivial command through `BubblewrapExecutor::run` (bwrap);
exit 0 means the sandboxed command succeeded.

Run a command INSIDE the sandbox (the spec §14.1 agent-shell model):

```bash
hilo sandbox exec -- sh -c 'echo hi'
hilo sandbox exec --source /path/to/project -- curl -s https://example.com
```

`hilo sandbox exec` builds the executor from the manifest `sandbox:` block and
launches the command via `BubblewrapExecutor::run_inherit` — stdio streams
through and the child's exit status becomes the CLI's exit status. With
`isolate_network: true` the sandboxed process cannot reach the network (bwrap
`--unshare-net`); with `read_only_root: true` the host root is mounted
read-only and only the workspace plus `writable_paths` stay writable.

**Every `writable_paths` entry must be an absolute path (REV-WARPFS-11).**
bwrap resolves each `--bind` source against the mount namespace's root, not the
project directory, so a relative entry such as `data/logs` or `.` can only fail
with a misleading chdir/mount error. The executor now rejects a relative entry
before building any bwrap arguments, with an error naming `writable_paths` and
echoing the offending value — use `/data/logs`, not `data/logs`. (A disabled
`enabled: false` block is not validated; it keeps mounting unsandboxed as
before.)

## `hilo serve`

Start the MCP server (`--mcp`, stdio) and/or the HTTP transport (`--http`).

```bash
# Stdio transport (for Claude Desktop, Hermes)
hilo serve --mcp

# HTTP transport (GET /health, GET /metrics)
hilo serve --http

# Both transports, one process
hilo serve --mcp --http
```

At least one mode is required; with neither, the command exits with a usage
error naming both flags.

| Flag | Meaning |
|------|---------|
| `--mcp` | MCP server on stdio (newline-delimited JSON-RPC 2.0). stdout carries protocol bytes only; logs go to stderr as JSON. |
| `--http` | HTTP transport on `0.0.0.0`. Serves exactly `GET /health` and `GET /metrics`; every other route answers `404` naming the stdio transport. The MCP transport is stdio-only — there is no HTTP/SSE MCP endpoint. |
| `--port <PORT>` | TCP port for `--http` (requires `--http`). |

Run it from inside a Hilo project (`hilo init` first): without a manifest the
server refuses to start and names `hilo init`, rather than exposing tools
that can only answer from an empty graph.

The HTTP port is resolved in this order: `--port`, then the manifest's
`interfaces.mcp.port`, then the default `8766`. The explicit flag wins over
the manifest so the transport stays startable on a host where the configured
port is already taken:

```bash
hilo serve --http --port 8767   # 8766 already bound on this host
```

## `hilo backend`

Manage virtual backends (S3, gdrive, onedrive, dropbox, external) and
backend-backed workspaces via sync tools
(spec `specs/backend-backed-workspace-spec.md` §9).

### `mount`

Mount a virtual backend.

```bash
hilo backend mount --type s3 --bucket my-bucket --prefix data --at /s3

# Explicit region (default: us-east-1)
hilo backend mount --type s3 --bucket my-bucket --at /s3 --region eu-west-1

# S3-compatible endpoint (MinIO et al.): connect THERE with static
# credentials and path-style addressing
hilo backend mount --type s3 --bucket my-bucket --at /s3 \
  --endpoint http://minio.internal:9000
```

`--endpoint <URL>` points the S3 driver at an explicit S3-compatible
endpoint (MinIO, R2, self-hosted gateways). When set, the driver connects
there with static credentials and path-style addressing, ignoring
`AWS_ENDPOINT_URL`. Without it, the endpoint is resolved from the
environment at sync time: `AWS_ENDPOINT_URL` is the env fallback, and the
resolved endpoint is disclosed on every `backend sync` plan line — never
silently consumed.

Backend-backed workspace mounts (new surface; `--type` s3/gdrive/onedrive/
dropbox/external):

```bash
# S3 with the native engine (default tool for s3)
hilo backend mount --type s3 --bucket my-bucket --prefix workspace/ \
  --at /mnt/vfs/ws --tool native --mode mirror

# External tool remote (gdrive/onedrive/dropbox/external)
hilo backend mount --type gdrive --remote "gdrive:workspace" --at /mnt/vfs/gd \
  --tool auto --mode stream --poll-secs 120

# Optional flags: --tool auto|native|rclone|s3sync|gdrive|onedrive|dropbox
#                 --mode stream|mirror (default mirror)
#                 --endpoint <URL> (S3-compatible endpoint: MinIO et al.)
#                 --url <URL> (remote URL for --type external)
#                 --ignore-file <PATH> (extra ignore file, optional)
#                 --poll-secs <N> (default 60)
#                 --no-default-ignores
```

`--tool auto` resolution: s3 → native engine; gdrive/onedrive/dropbox →
the matching official CLI if installed, else `rclone`, else the mount fails
with a "required tool not found" error. A successful mount writes the entry
to `.vfs/backends/mounts.yaml` (spec §11.3). The legacy `git`/`local` mount
types are NOT supported: `hilo backend mount --type git|local` fails with
`unknown backend type` (exit 2, nothing written); they were removed
2026-09-22 (DF-WARPFS-19) because they printed success while cloning into
`~/.hilo/worktrees`, invisible to `list`/`sync`.

### `list`

List all mounted backends.

```bash
hilo backend list
```

### `sync`

Sync a mounted backend against the current workspace (ignore-aware: matched
files stay local-only, never transferred).

```bash
hilo backend sync              # two-way (default)
hilo backend sync --push       # upload local changes only
hilo backend sync --pull       # download remote changes only
hilo backend sync --push sub/  # limit to a subtree
```

Conflict ledger (DF-WARPFS-67): the sync summary distinguishes routine
one-sided LWW resolutions (`N resolved (LWW)`) from genuine divergence
(`M conflicts`). Only a genuine divergent overwrite — a transfer whose
counterpart is strictly newer than the incoming side at execution time —
appends a row to `.vfs/sync/conflicts.jsonl` (one JSONL record per conflict,
carrying `kind: "divergent_overwrite"`). A clean incremental push where only
the local side changed appends zero rows and reports `0 conflicts`.

Listing freshness (DF-WARPFS-124): a remote listing may be a CACHED
snapshot, not the store's current state — `rclone serve s3
--dir-cache-time 5m` fronts ListObjectsV2 with a directory cache that is
TTL-bound for every enumeration (per-key HEAD/stat is TTL-bound too), and
some stores are eventually consistent. On `--pull`/`--both` runs against a
backend that cannot prove listing currency (the `s3` and external-tool
drivers), sync prints:

    note: remote listing may be cache-bound (dir-cache TTL up to Ns); keys changed after the cached listing may be missed until TTL expiry

(the TTL parenthetical appears only when the driver knows a bound; hilo
never can for S3). A `0 to transfer` plan behind such a store means
"nothing new in the listing hilo could see", not "the remote is fully
seen": keys created or changed after the cached snapshot may stay
invisible until the cache expires — re-run after the TTL window. Push-only
runs deliberately keep the cached listing (local state is truth, and a
stale listing under-deletes, which is safe), so they print no note. The
`local` backend (plain filesystem) proves currency and never prints the
note.

### `setup`

Detect sync tools and credentials for a backend type. Writes nothing.

```bash
hilo backend setup                # all types
hilo backend setup --type s3      # s3|gdrive|onedrive|dropbox|external
```

## `hilo workspace`

Manage multi-repo workspace mounts.

### `mount`

Mount every repo declared in the manifest as a peer in one FUSE tree.

```bash
# Mount point from the project manifest (interfaces.fuse.mount_point)
hilo workspace mount

# Explicit mount point; --manifest defaults to .vfs/manifest.yaml
hilo workspace mount /mnt/hilo
hilo workspace mount /mnt/hilo --manifest workspace.yaml

# Background: detach into a daemon process and return immediately
hilo workspace mount --daemon /mnt/hilo

# The daemon's stderr (trigger engine + tracing) is appended OUTSIDE the
# served tree, by default $HOME/.vfs/logs/workspace-daemon.log (created on
# demand); the "daemonized" banner prints the resolved path (DF-WARPFS-63)

# Multi-user: let other users read the mount (needs user_allow_other in
# /etc/fuse.conf; a single-user mount never asks for it — DF-WARPFS-52)
hilo workspace mount /mnt/hilo --allow-other
```

`--allow-other` is opt-in and off by default. Without it the mount requests
nothing privileged, so it works on a stock Debian/Ubuntu box where
`/etc/fuse.conf` leaves `user_allow_other` commented out (DF-WARPFS-52, the
workspace twin of DF-WARPFS-6). With it, a host that does not allow the
option fails with the exact `/etc/fuse.conf` line and command to add.

Two manifest schemas are accepted (DF-WARPFS-50), so the file `hilo init`
writes works unchanged:

| Schema | Top-level keys | Repo mount path |
|---|---|---|
| project (written by `hilo init`) | `version`, `project`, `interfaces`, `repos[]`, `backends:`, … | `repos[].at` (default `/<name>`) |
| workspace | `repos[]`, `backends[]`, `mounts[]`, `auto_dependency_order` | `repos[].at` or an explicit `mounts:` entry |

The run header always names the schema it read (`manifest <path>: project
schema`). A manifest that declares no `repos` and no `backends` mounts nothing:
the command prints the smallest addition that would mount something and exits
0. Declaring sources without mounting them is an error that names the schema
and the missing `mounts:` field. A manifest that fits neither schema is
rejected with both schema shapes, the rejected field, what it expected, and a
hint. See [workspace.md](workspace.md) for the full reference.

The mount point is the positional argument when given, otherwise the project
schema's `interfaces.fuse.mount_point`.

`hilo workspace mount` runs in the foreground and blocks the terminal until
unmounted (DF-WARPFS-130). Run it in a separate terminal, background it with
`&`, or pass `--daemon` to detach it into a background process: the parent
returns immediately and the mount stays alive until
`hilo workspace unmount /mnt/hilo` tears it down.

The workspace mount is a plain union of backing files. It does not pass
through the backing files' `user.vfs.*` extended attributes and does not
provide a workspace-level `.vfs/` graph. Run metadata and graph commands
against the backing repository paths when those features are needed.

Each repo's `ref` is resolved on a fresh clone by trying, in order: the
ref as given, as a branch (`refs/heads/<ref>`), then as a tag
(`refs/tags/<ref>`). If none resolve, the error names every form tried
and lists the repo's available branches (capped at the first 10), instead
of a bare `revspec ... not found` message.

### `unmount`

Unmount a workspace.

```bash
hilo workspace unmount /mnt/hilo
```

### `sync`

Sync a local directory against a remote backend prefix (S3 today).
`--both` (default) mirrors non-ignored files in both directions (newer side
wins); `--push` uploads only; `--pull` downloads only. The direction is
enforced on the sync plan, not just labeled: a `--push` run never
downloads and a `--pull` run never uploads — files that would move the
other way are skipped and reported (`N skipped by direction`) and stay
available for a later `--both`/`--push`/`--pull` run. Files matched by
the ignore file stay local-only and are never transferred.
See docs/ignore-file.md for the ignore format.

```bash
hilo workspace sync --bucket my-bucket --prefix data --at ./ws --dry-run
hilo workspace sync --bucket my-bucket --prefix data --at ./ws --push   # upload only
hilo workspace sync --bucket my-bucket --prefix data --at ./ws --pull   # download only
```

Listing freshness (DF-WARPFS-124): the native S3 engine enumerates through
plain ListObjectsV2, which cannot prove listing currency behind a
dir-cache-fronting endpoint — the same staleness contract as
`hilo backend sync` applies (see that section): on `--pull`/`--both` runs
the engine prints the cache-bound staleness note; a "0 downloaded"
completion behind a dir-cache means "nothing new in the cached listing",
not "the remote is fully seen".

### `ephemeral`

List ephemeral (rebuildable/redownloadable) files in the workspace — the
built-in catalog covers common build/artifact/cache paths (`target/`,
`node_modules/`, `.venv/`, `*.o`, `.vfs/graph/`, ...); a `.hiloephemeral`
file (same git-ignore-style syntax as `.hiloignore`) adds or (`!`) removes
patterns. Output is TSV: `path<TAB>size<TAB>reason`. PATH arguments limit
the listing to subtrees.

```bash
hilo workspace ephemeral
# target/artifact.bin	64	target/
# node_modules/pkg/index.js	32	node_modules/
```

### `wipe`

Plan or apply a wipe of ephemeral files. Default is a dry-run plan; pass
`--apply` to delete. Only ephemeral files are removed, `user.vfs.ephemeral
= false` is the only wipe protector (set it with `hilo meta --set
ephemeral --value false <file>`), and symlinks are never touched.

```bash
hilo workspace wipe --ephemeral
# would remove	target/artifact.bin
# would free 64 bytes across 1 file(s) (dry-run; pass --apply to delete)
hilo workspace wipe --ephemeral --apply
# removed	target/artifact.bin
# freed 64 bytes across 1 file(s)
```

## `hilo ignore`

Inspect ignore decisions (the git-ignore-style `.hiloignore` file, with
`.vfsignore` accepted as a legacy alias).

### `check`

Report whether a path would be ignored, and which rule decided it.

```bash
hilo ignore check build/out.o
# path: build/out.o
# ignored: true
# rule: build/
# source: /path/to/workspace/.hiloignore
```

## `hilo plugin`

Load and manage wasm plugins.

> **NOT IMPLEMENTED (DF-WARPFS-59):** plugin execution does not exist.
> `load`/`list` only validate metadata and persist files in
> `.vfs/plugins/`; declared manifest hooks never fire (see
> `docs/hilo-plugins.md`).

See [`docs/hilo-plugins.md` §CLI](hilo-plugins.md#cli) for the full
validate-and-persist behaviour, or load the checked-in example at
[`examples/plugins/minimal.wasm`](../examples/plugins/README.md).

### `load`

Load a .wasm plugin and register it in the runtime. *(The "runtime" is a
metadata registry — nothing is executed; DF-WARPFS-59.)* Validates the
`\0asm` magic + version 1 header, then persists the file to
`.vfs/plugins/`.

```bash
hilo plugin load examples/plugins/minimal.wasm
# loaded plugin: minimal
#   hooks: 0
#   edge_types: []
# persisted to: .vfs/plugins/minimal.wasm
```

### `list`

List plugins discovered in `.vfs/plugins/`. Invalid files (bad magic or
version) are skipped, and the version is reported as the unknown marker `?`
— no manifest is parsed yet.

```bash
hilo plugin list
# plugins in .vfs/plugins:
#   minimal v? — 0 hooks, 0 edge types
```
