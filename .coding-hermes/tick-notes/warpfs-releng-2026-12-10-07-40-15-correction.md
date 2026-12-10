# Correction — pass 63 (tick `warpfs-releng-2026-12-10-07-40-15`), 2026-12-10

This correction answers a claim in the pass-63 readiness artifact
`.coding-hermes/tick-notes/warpfs-releng-2026-12-10-07-40-15.md`
(sha256 `e0b74816d480ceff7b762ea7cc5dbc7db995a6f1b7c6f2a0ed34f687d7ce2a5b`, commit
`bb24e9d2a9eb9762e54d0e8151ff6fb290fec00f`). That artifact's `foreman_note` delta and
`detail.evidence` entry 21 repeat the same sentence, so both are answered here rather than
edited in place: the cited digest is the copy of record and is left intact.

## The corrected claim

The pass-63 artifact described the sibling fire `warpfs-releng-2026-12-10-07-31-56` as having
landed "no artifact, **no board carrier and no ledger key**". The first two legs are correct.
**The third is wrong: that fire did mint a ledger key.**

Measured this pass:

- `/releng/ticks/warpfs-releng-2026-12-10-07-31-56/readiness` exists in namespace `warpfs`,
  record id `73e975fb-9ff2-4b30-b0ec-2e87e6f14dad`, `action: add`, timestamp
  **2026-12-10T07:37:09.672Z**, author `hermes-mcp-http@duckbrain.local`. Confirmed twice: on disk
  in `namespaces/warpfs/event/2026-12/current.jsonl` and through `list-keys --namespace warpfs
  --prefix /releng/ticks/warpfs-releng-2026-12-10-07` (prefix count `1` for that tick).
- The carrier legs are unaffected: greps over every commit reachable from the authority tip before
  this pass's own carriers return **0** hits for the tick id `07-31-56`, so it landed no artifact
  commit and no board carrier. Its scratch notes file
  (`…/warpfs-releng-2026-12-10-07-31-56/readiness.txt`, mtime 07:36:58Z) is untracked residue, and
  its own text declares the sweep incomplete.

So the accurate classification is the reverse of what was published: the sibling is a **key-bearing
fire with no carriers**, not a fire with no ledger key. That is the stranded-session shape the
skill names — a draft that reached memory but never reached the remote tree.

## A second stranded fire, named for completeness

The same probe found `warpfs-releng-2026-12-10-07-11-46`: a `/readiness` key exists (record id
`ebe1bf1e-1677-4776-8442-81e3a0c3d08a`, timestamp 2026-12-10T07:28:05.878Z) and **0** commits
reference that tick id. It left no notes file either — key only, no carriers of any kind. Both
siblings are consistent with the lane's established `/readiness`-only pattern: such fires are
**named, not numbered**, so neither consumes an ordinal in the numbered pass series.

## What this does not change

- **The decision stands: NO CUT.** Nothing in the release evidence moves. Tip, candidate binding,
  the 415-commit census, the 0-path product delta, the 0-hit exact-tip check-runs, run
  `48482200268`, the advisory gate's re-measured `REAL_EXIT=1` for `serde_json` + `wasmtime`, the
  empty `[Unreleased]`, and the zero-run `release.yml` are all measured independently of this
  correction.
- **Ordinals are unchanged.** This pass remains artifact label **63** and ledger **pass-60**, since
  `/readiness`-only fires are named rather than numbered — a rule applied consistently to the
  earlier fires in the lineage table, and now demonstrably load-bearing because two of the
  predecessors in this very window carried keys without numbers.
- **No gate moved and no row is owed.** The blocker order in the pass-63 artifact stands verbatim.

## Why it is worth correcting at all

The claim is the kind that reads as a clean negative and is therefore never re-probed: a later pass
inheriting "no ledger key" would skip the key family for these ticks entirely, and the lane's
ordinal arithmetic is exactly what that family is enumerated for. The correction also sharpens the
stewardship finding: a fire can reach memory and still strand its product, which is a worse failure
mode than doing nothing, because `list-keys` then reports coverage that the remote tree does not
carry.

## Disposition

- Correction artifact: this file, committed and pushed to the authority remote.
- `RELEASE-012`: a CORRECTION note appended (the field is append-only, so the superseded sentence
  is answered rather than deleted), and `detail.evidence[20]` gains a `corrections` array naming
  this artifact, its digest and the exact claim it replaces. Entry 21's own `artifact_sha256` and
  `evidence_commit` are left byte-identical so the cited copy of record stays verifiable.
- Ledger: `/releng/ticks/warpfs-releng-2026-12-10-07-40-15/pass-60-correction` records the same
  correction with the sibling keys and record ids, so a future pass enumerating the family sees it
  beside `pass-60` and `pass-60-delivery`.
- Verify-only: no tag, no Release, no asset, no version or product write; 0 of 2 wave workers used.

**Rule fired:** correction of an unsupported published claim in the durable chain — the skill's
requirement to correct claims against receipts rather than only in delivery, executed as an
addendum so the artifact digest the board row already cites is not silently rewritten. Second rule
fired: ledger-family reconciliation across the whole family, which is what caught the error — the
negative came from the artifact's own prose, and only an independent family read disproved it.
