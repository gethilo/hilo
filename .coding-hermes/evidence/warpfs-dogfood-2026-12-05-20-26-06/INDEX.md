# Evidence — tick warpfs-dogfood-2026-12-05-20-26-06

Real-use walk of hilo at product tree 9759269 (HEAD d20c791 on product paths — record-only delta).
Binary: built from `git archive HEAD` via the README no-sudo path on a bare dedi-2 agent;
sha256 `2ce227bd481580ab08bb45d155eef37d552d981a7f40ba184d238b225aed21ff`.

| File | What it is |
|---|---|
| `use-probe-timings.jsonl` | per-op wall/RSS/rc for init, cold warm, no-op warm, one-edit warm, commit warm, touch-only warm, every query, error paths (`/usr/bin/time -f`) |
| `jit-vs-warm-census.txt` | which verbs answer with only `hilo init` run; the shipped claims each contradicts (file:line); DF-WARPFS-189 |
| `freshness-false-positive.txt` | 7-step reproduction of the "graph is out of date" warning after a warm that parsed the file; DF-WARPFS-190 |
| `install-leg-bunker.txt` | host census, spawn failure on drs-01, bare-agent facts, no-sudo build numbers, post-install smoke, binary sha, sibling battery disclosure |
| `warm-help.txt` | verbatim `hilo graph warm --help` (the JIT claim) |
| `mcp-session.jsonl` | MCP stdio transcript: initialize, tools/list (20 tools), vfs_graph_impact call |

Reproduce (scratch, no repo writes): copy a git repo to a scratch dir, `hilo init`,
`hilo graph warm`, then the commands in `jit-vs-warm-census.txt` / `freshness-false-positive.txt`.
Corpus used: crier snapshot 087e050, 825 Go files.

Excluded from this directory: the 4.4 GB build tree and the 127 MB binary (scratch-only:
`/home/kara/.hermes/cache/scratch/dogfood-warpfs-2026-12-05-20-26-06/`); the full `audit --json`
report (1.37 MB, regenerable); raw per-command stdout/stderr beyond the two reproductions above
(scratch `evidence/use/stdout|stderr`).
