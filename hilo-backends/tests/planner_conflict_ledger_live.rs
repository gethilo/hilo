// Live conflict-ledger check (DF-WARPFS-67 / DF-WARPFS-124, conflicts.jsonl half).
//
// The row's second acceptance half: "conflicts.jsonl rows carry PRE-transfer
// decision mtimes". The in-module planner tests prove it against `MockBackend`
// (an in-memory map); this test proves the same property against a REAL
// filesystem driver and a REAL ledger file on disk, driving the shipped
// `plan_sync` / `execute_sync` functions — plan, mutate the store behind the
// plan, execute, then read `.vfs/sync/conflicts.jsonl` from disk.
//
// The discriminator: the row must hold the mtimes hilo DECIDED on (local
// 3000, remote 9000 at execute time), not the post-transfer values (both
// re-stat'd/aligned to "now" after the push). A regression that sampled the
// ledger after the transfer would record (now, now) and fail here.
//
// No env gate: this is a hermetic, always-on check (temp dirs only).

use filetime::{set_file_mtime, FileTime};
use hilo_backends::{
    execute_sync, plan_sync, ConflictKind, EphemeralMatcher, IgnoreMatcher, LocalDriver,
    ResolvedBy, SyncDirection, SyncMode,
};
use std::fs;
use std::path::Path;

fn write_with_mtime(path: &Path, bytes: &[u8], mtime: i64) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, bytes).expect("write file");
    set_file_mtime(path, FileTime::from_unix_time(mtime, 0)).expect("set mtime");
}

fn mtime(path: &Path) -> i64 {
    fs::metadata(path)
        .expect("stat")
        .modified()
        .expect("mtime")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after epoch")
        .as_secs() as i64
}

#[test]
/// ch:trace row=DF-WARPFS-124 spec=specs/backend-backed-workspace-spec.md#7 wave=none:serial \
///   test=hilo-backends/tests/planner_conflict_ledger_live.rs::conflict_ledger_records_pre_transfer_decision_mtimes \
///   doc=docs/cli-reference.md evidence=scripts/df-warpfs-124-staleness-battery.sh \
///   witness=none:worker-branch verdict=none:pending-foreman-judge commit=none:self-referential-hash \
///   memory=none:pending
fn conflict_ledger_records_pre_transfer_decision_mtimes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let backend_root = root.join("backend");
    let workspace = root.join("ws");
    fs::create_dir_all(&backend_root).expect("mkdir backend");
    fs::create_dir_all(&workspace).expect("mkdir workspace");
    let backend = LocalDriver::new(backend_root.clone(), SyncMode::Mirror);

    let remote_path = backend_root.join("zzz.txt");
    let local_path = workspace.join("zzz.txt");
    // Remote older, local newer → the plan must decide Push.
    write_with_mtime(&remote_path, b"remote-old\n", 500);
    write_with_mtime(&local_path, b"local-new\n", 3_000);

    let matcher = IgnoreMatcher::empty();
    let ephemeral = EphemeralMatcher::load(&workspace, None).expect("ephemeral matcher");
    let plan = plan_sync(
        &backend,
        &workspace,
        &matcher,
        &ephemeral,
        SyncDirection::Both,
    )
    .expect("plan_sync");
    assert_eq!(plan.to_transfer.len(), 1, "plan: {plan:?}");
    assert_eq!(plan.to_transfer[0].key, "zzz.txt");
    assert_eq!(plan.to_transfer[0].direction, SyncDirection::Push);

    // The store moves UNDER the plan: the counterpart is now strictly newer
    // than the local side, so execution must record a divergent overwrite
    // with the PRE-transfer decision mtimes.
    write_with_mtime(&remote_path, b"remote-newer\n", 9_000);

    let stats = execute_sync(&plan, &backend, &workspace).expect("execute_sync");
    assert_eq!(stats.conflicts.len(), 1, "stats: {stats:?}");
    assert_eq!(stats.transferred, 1);

    // The post-transfer state: the push re-stats the remote and aligns the
    // local mtime to it, so both sides now carry "now", not the decision
    // mtimes. That is exactly what the ledger must NOT have recorded.
    let local_after = mtime(&local_path);
    let remote_after = mtime(&remote_path);
    assert_eq!(local_after, remote_after, "push aligns local to remote");
    assert_ne!(local_after, 3_000, "aligned mtime moved past the decision");
    assert_ne!(remote_after, 9_000, "aligned mtime moved past the decision");

    // The live ledger on disk.
    let ledger = workspace.join(".vfs").join("sync").join("conflicts.jsonl");
    let body = fs::read_to_string(&ledger).expect("conflicts.jsonl exists after a conflict");
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "one row per divergent overwrite: {body}");
    let row: hilo_backends::ConflictRecord = serde_json::from_str(lines[0]).expect("parse row");
    assert_eq!(row.key, "zzz.txt");
    assert_eq!(row.kind, ConflictKind::DivergentOverwrite);
    assert_eq!(row.resolved, ResolvedBy::LocalWins);
    assert_eq!(
        row.local_mtime, 3_000,
        "row must carry the PRE-transfer local decision mtime, not the aligned one ({local_after})"
    );
    assert_eq!(
        row.remote_mtime, 9_000,
        "row must carry the PRE-transfer remote decision mtime, not the post-push one ({remote_after})"
    );
    assert!(
        row.remote_mtime > row.local_mtime,
        "the divergence is the remote being newer at decision time"
    );

    // A routine one-sided resolution must NOT touch the ledger: remote moves
    // newer than local (the conflict push aligned both sides to "now", so the
    // newer remote is expressed relative to that) → Pull, resolved++ and no
    // new row.
    write_with_mtime(&remote_path, b"remote-later\n", local_after + 1_000);
    let plan2 = plan_sync(
        &backend,
        &workspace,
        &matcher,
        &ephemeral,
        SyncDirection::Both,
    )
    .expect("plan_sync 2");
    assert_eq!(plan2.to_transfer[0].direction, SyncDirection::Pull);
    let stats2 = execute_sync(&plan2, &backend, &workspace).expect("execute_sync 2");
    assert_eq!(
        stats2.resolved, 1,
        "routine pull is a resolution: {stats2:?}"
    );
    assert_eq!(stats2.conflicts.len(), 0);
    let body2 = fs::read_to_string(&ledger).expect("ledger still readable");
    assert_eq!(
        body2.lines().filter(|l| !l.trim().is_empty()).count(),
        1,
        "routine resolutions must not append conflict rows: {body2}"
    );
}
