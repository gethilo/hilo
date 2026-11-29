# QA-WARPFS-047 — fix evidence: identity-alias bridge in deployed QA driver

Tick: warpfs-foreman-2026-11-29-06-57-16
Status: FIXED + VERIFIED (all acceptance probes executed by the foreman, not only the worker)

## Artifact surface (deployed fleet harness — unversioned, outside any git repo)
- Driver: /home/kara/.hermes/scripts/bunker-qa.sh (post-fix sha256 0ebe4a214b02d7ad9b7eece376fa96b7f6a7a775c66aece6e4fc28c863137981)
- Backup: /home/kara/.hermes/scripts/bunker-qa.sh.bak-QA-WARPFS-047-20261129T071144Z
- Registration file: /home/kara/.hermes/qa/identity-aliases.jsonl (sha256 ec524ad25b92f44f43a4522b758bc38a497ab0487218fec7475be7e128a31ff3)
  content: {"alias":"warpfs","identity":"hilo","registered_by":"QA-WARPFS-047","ts":"2026-11-29"}
- Worker evidence file: /home/kara/.hermes/qa/evidence/qa-warpfs-047-20261129T071409Z.txt (sha256 4624da5cad227a2dd911c14b736b2b0ae525ed712a3f6779cab147ec9170a1d1)

## Change (58 diff lines vs backup, verified by foreman diff read)
- NEW qa_alias_bridge() at lines 5020-5046: opt-in identity-alias map, default
  ${BUNKER_QA_IDENTITY_ALIAS_FILE:-$HOME/.hermes/qa/identity-aliases.jsonl};
  sed-only parse (no jq on the gate path), CRLF-tolerant, malformed + self-alias
  rows skipped, missing/empty file = behavior byte-identical to pre-fix.
- qa_target_binding_check() lines 5052-5136: declared/target/runner claims are
  compared through the bridge (exact normalized-key match only); bridged claims
  print `  alias-bridge <claim>=<orig> -> <mapped>` evidence lines AFTER
  evidence-project (prefix deliberately avoids the gate's pinned sed parsers
  ^  repo-identity= / ^  evidence-project= / ^  MISMATCH:); refusal reason
  strings byte-identical for unregistered claims; qa_project_identity untouched
  (repo-identity resolution and evidence-project remain hilo/source=origin-remote).

## Acceptance probes (foreman-executed 2026-11-29 ~07:15-07:20Z, rc= markers)
- P1 POSITIVE (AC1): CODING_HERMES_PROJECT=warpfs-qa CODING_HERMES_QA_TARGET=warpfs
  bunker-qa.sh __target-bind /home/kara/warpfs -> rc=0,
  verdict=bound, target=warpfs, runner=warpfs-qa,
  repo-identity=hilo (source=origin-remote), evidence-project=hilo,
  alias-bridge target=warpfs -> hilo, alias-bridge runner=warpfs-qa -> hilo.
- P2 NEGATIVE (AC3): CODING_HERMES_QA_TARGET=crier -> rc=3 target-invalid,
  MISMATCH string byte-identical to pre-fix refusal class.
- P3 NEGATIVE (AC3): alias file moved away -> rc=3 target-invalid; file restored
  -> rc=0 bound. (Worker ran the same pair: 3 then 0; foreman re-ran: 3 then 0.)
- P4: bash -n bunker-qa.sh -> rc=0.
- P5 NEGATIVE: BUNKER_QA_IDENTITY_ALIAS_FILE=/nonexistent/x.jsonl + P1 env -> rc=3
  target-invalid (registration file is the only bridge source).

## Acceptance criterion AC2 (full clean-machine battery grades product cells)
ARMED, not yet graded: the gate no longer refuses, so the next warpfs-qa lane
fire can launch and grade the battery. Launching a hours-long JIT bunker battery
is out of scope for this foreman tick (single-worker tick; QA host load rules).
Disclosure: zero product cells graded THIS tick; gate proven open by P1.

## Worker seat disclosure (INT-CI-025 recurrence, new data point)
Dispatched -m glm-5.3-flash --provider opencode-go-2; state.db
session_model_usage for session local-0beb2c0efda1ce0f19ab0a22a9a0e796c75df1a50bff0464672317309623b09e
(cwd=/home/kara/warpfs) served model=glm-5.3-flash billing_provider=zai-glm-default
(base https://api.z.ai/api/coding/paas/v4/) — the mandated MODEL was honored but
the declared provider was NOT (mirrored to zai-glm-default). 11-26 observation on
the same dispatch form was deepseek-flash@deepseek-foreman. The opencode-go-2
provider label does not bind; INT-CI-025 stays open.

## Repo constraint
No product code under /home/kara/warpfs changed (git status clean except board
closeout + .gitreins/tasks.yaml lifecycle stamp). This evidence file is the
board-repo artifact binding the out-of-repo fix.
