# Hilo real-use integration report — 2026-12-05

Tick: `warpfs-dogfood-2026-12-05-20-26-06` (dogfood lane). Product: HEAD `9759269` (`d20c791` on
product paths is record-only). Binary: built from `git archive HEAD` through the README's no-sudo
install path on a bare bunker agent; sha256 `2ce227bd…` (see evidence dir).

## Promise under test

"Point hilo at a codebase and get a pre-built map — dependencies, entrypoints, test coverage,
blast radius — without burning context window on file reads."

Tested as an agent would use it: an unfamiliar repo, no prior knowledge, the documented commands,
then the questions that actually come up while editing code.

## Corpus

`crier` snapshot `087e050` (825 Go files, 892 discovered files, 4 languages), copied to scratch with
no `.vfs`, `git init` + one commit. Fresh project per arm. No writes to the real checkout.

## What worked

| Step | Result |
|---|---|
| `hilo init` | 0.01 s, clean |
| `hilo graph warm` (cold) | 5.82 s, 12,209 edges / 889 files, coverage line closes its arithmetic |
| `hilo graph warm` (no change) | 2.09 s, `[all cached, graph unchanged]` |
| edit one file → `warm` | 1.97 s; honest `incremental: 1 modified … re-parse shard(s): Go=1` |
| commit → `warm` | 1.91 s with `warning: git HEAD moved … reconciling the committed diff` |
| touch only → `warm` | 1.88 s, no re-parse (content-hash confirm works) |
| `graph stats` | 0.06 s, components + edge types readable |
| `graph impact <file>` | 0.41 s, file-form works on Go (2 real importers + transitive, scope labels per row) |
| `graph impact 'pkg:<path>'` | 0.38 s, exact |
| `graph related --direction reverse` | 0.06 s, separates file-level vs crate-level dependents |
| `graph search` | 0.09 s, top hit correct |
| `graph understand` | 0.20 s, MAP of symbols per file |
| `graph audit --json` | 1.25 s, 1.37 MB report |
| MCP stdio | initialize / tools-list (20 tools) / `vfs_graph_impact` call all valid JSON-RPC; stdout pure |
| `serve --http` | `/health` 200 `{"status":"ok","version":"0.4.1"}`, `/metrics` returns the telemetry ledger |
| port already bound | loud `rc=1` with `Address already in use` — no silent claim |
| `meta --set/--get` | round-trip works |
| unknown path | `impact`/`related` exit 1 with a message naming accepted id forms |

Time-to-first-success (init → first blast-radius answer): **≈ 6.4 s** including the cold warm.

## What broke (filed)

1. **DF-WARPFS-189 — the JIT claim is false for four verbs.** With only `hilo init` run,
   `related`, `understand`, `search`, `audit` answer, but `impact`, `stats`, `module` and
   `untested` all exit 1 with "No complete graph warm found. Run `hilo graph warm` first". Yet
   `hilo graph warm --help`, `hilo-cli/src/commands/graph.rs:3-5,44` and `docs/performance.md:53`
   all say queries are JIT and warm is never required.
2. **DF-WARPFS-190 — false "graph is out of date" warning after a warm parsed the file.**
   `graph related` warns and tells you to run a full warm; a full warm (three times, including
   `graph clean` + rebuild) cannot clear it — only committing does. Cause:
   `hilo-graph/src/freshness.rs:221-226` flags any worktree change since HEAD as stale; the
   ledger records only `last_warm_head`, never the dirty set the warm ingested.

Not re-filed (already owned): the `stats` census line "260 > 256 means the graph predates the last
warm" right after two warms — this is `DF-WARPFS-43-R2`, with the same mechanism (all edge sources
vs import-contributing files); this run reproduces it on the product's own tree (hilo source,
8 languages) at HEAD.

## Performance verdict

Nothing a user would call slow: point queries 0.04–0.41 s, cold warm 5.8 s for 892 files, warm
after an edit 1.9–2.0 s. No PERF row filed. PERF-018's premise ("no incremental default path,
re-parses the whole corpus, 59.6 s") is now stale for this tree — incremental warm landed
(DF-WARPFS-183) and the measured cold cost is 5.82 s; PERF-019's three-freshness-pass tax is real
but millisecond-scale per query.

## Install leg

Bare `dedi-2` agent (no sudo, no `pkg-config`, no cargo), rustup bootstrap + `cargo build --release
-p hilo-cli --no-default-features`: **rc=0, 23m03s, 6.1 GB peak, 127 MB stripped binary, no
libfuse3 link**; init + warm smoke on the agent passed (5.76 s / 3,509 edges). Details in
`.coding-hermes/evidence/warpfs-dogfood-2026-12-05-20-26-06/install-leg-bunker.txt`. A sibling tick's
`bunker-qa.sh` battery is still running on bunker-mvp agent `1edd9850`; its cells are not graded here.

## Right-way patterns confirmed by this run

1. `hilo init` → `hilo graph warm` → query. Do not rely on the help text's JIT promise for
   `impact`/`stats`/`module`/`untested`.
2. Ignore an "graph is out of date" warning on a file you have not committed yet when the warm ran
   after the edit; the data is fresh and only a commit silences the message.
3. For blast radius, start at `--max-depth 2` and read the `scope=`/`via pkg:` labels; the default
   depth 10 returns the transitive closure (254 rows / 37 KB for a leaf file).
4. Treat the `File census` sentence as advisory; `DF-WARPFS-43-R2` explains why it can cry stale on
   a graph warmed seconds ago.
