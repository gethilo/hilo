//! DF-WARPFS-185 — `hilo parity record` end-to-end through the compiled
//! `hilo` binary.
//!
//! ch:trace row=DF-WARPFS-185 spec=.coding-hermes/board/tasks.jsonl#DF-WARPFS-185 wave=warpfs-foreman-2026-11-30-17-20-36.json#rows[1] test=hilo-cli/tests/dfwarpfs185_parity_record.rs doc=docs/hilo-cli.md+README.md evidence=guard/commit logs witness=worker report verdict=none
//!
//! Board acceptance, every arm exercised live against the real binary in a
//! scratch project dir (a throwaway tempdir with only `.vfs/graph/` — the
//! same resolution rule `hilo value report` uses):
//!
//! (a) `hilo parity record --expected 181 --actual 181 --verifier grep`
//!     appends a record `hilo value report` reads back as parity 1/1 →
//!     `ac_a_parity_record_flips_the_report_to_value_positive`
//! (b) a seeded ledger with 4/5 parity matches shows parity-verified rate
//!     80% and verdict value-positive (with at least one check); 3/5 shows
//!     60% and NOT value-positive → `ac_b_parity_rate…`
//! (c) `--json` emits the same record machine-readable →
//!     `ac_c_json_emits_the_appended_record`
//! (d) parity records do not perturb the usage/retraction totals →
//!     `ac_d_parity_records_do_not_perturb_usage_or_retraction_totals`
//!
//! Run: `cargo test -p hilo-cli --test dfwarpfs185_parity_record`

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_hilo");

const RELINK_RETRIES: usize = 3;
const RELINK_RETRY_SLEEP: Duration = Duration::from_secs(2);

/// Start building a hardened `hilo` command (INT-GITREINS-004 pattern).
fn hilo_cmd() -> Command {
    Command::new(BIN)
}

fn spawn_hit_relink(spawn_err: Option<&std::io::Error>, output: Option<&Output>) -> bool {
    if let Some(err) = spawn_err {
        if err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(26) {
            return true;
        }
    }
    if let Some(out) = output {
        let empty = out.stdout.is_empty() && out.stderr.is_empty();
        let instant_link_death = empty
            && !out.status.success()
            && (out.status.code().is_none()
                || out.status.code() == Some(132)
                || out.status.code() == Some(134));
        if instant_link_death {
            return true;
        }
    }
    false
}

fn run_hilo_with_retry(cmd: &mut Command) -> Output {
    for attempt in 0..=RELINK_RETRIES {
        match cmd.output() {
            Ok(out) => {
                if attempt < RELINK_RETRIES && spawn_hit_relink(None, Some(&out)) {
                    std::thread::sleep(RELINK_RETRY_SLEEP);
                    continue;
                }
                return out;
            }
            Err(err) => {
                if attempt < RELINK_RETRIES && spawn_hit_relink(Some(&err), None) {
                    std::thread::sleep(RELINK_RETRY_SLEEP);
                    continue;
                }
                panic!("failed to spawn hilo: {err}");
            }
        }
    }
    unreachable!("retry loop always returns or panics")
}

/// Unique tempdir outside any git repository, as its own scratch project.
fn unique_tempdir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock went backwards")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{label}-{nanos}"));
    fs::create_dir_all(&dir).expect("failed to create scratch dir");
    dir
}

/// A scratch project root with the graph cache dir (the ledger's parent).
fn scratch_project(label: &str) -> PathBuf {
    let dir = unique_tempdir(label);
    fs::create_dir_all(dir.join(".vfs").join("graph")).expect("failed to create .vfs/graph");
    dir
}

fn ledger_of(dir: &Path) -> PathBuf {
    dir.join(".vfs").join("graph").join("telemetry.jsonl")
}

/// Current epoch milliseconds, for seeding fresh records.
fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock went backwards")
        .as_millis()
}

/// Seed one parity record line into the scratch ledger.
fn seed_parity(dir: &Path, verb: &str, matched: bool) {
    let line = format!(
        r#"{{"type":"parity","verb":"{verb}","ts_ms":{},"verifier":"grep","expected":"181","actual":"{}","match":{matched}}}"#,
        now_ms(),
        if matched { "181" } else { "182" },
    );
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(ledger_of(dir))
        .unwrap()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

/// Seed one usage record line (the DF-WARPFS-181 shape, freshly stamped).
fn seed_usage(dir: &Path, verb: &str) {
    let line = format!(
        r#"{{"version":1,"verb":"{verb}","duration_ms":12,"resolution_class":{{"exact_file":2,"package":0,"guessed":0,"unresolved":0}},"unresolved_count":0,"freshness_state":"fresh","answer_shape":"dependents:2","ts_ms":{}}}"#,
        now_ms()
    );
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(ledger_of(dir))
        .unwrap()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

/// Seed one retraction record line (the DF-WARPFS-182 shape).
fn seed_retraction(dir: &Path, verb: &str) {
    let line = format!(
        r#"{{"type":"retraction","verb":"{verb}","ts_ms":{},"edges":["src/a.rs -> src/b.rs"]}}"#,
        now_ms()
    );
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(ledger_of(dir))
        .unwrap()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

/// AC (a): the board's literal command appends a record the report reads
/// back as parity 1/1 → value-positive.
#[test]
fn ac_a_parity_record_flips_the_report_to_value_positive() {
    let dir = scratch_project("df185-ac-a");

    let out = run_hilo_with_retry(
        hilo_cmd()
            .args([
                "parity",
                "record",
                "--expected",
                "181",
                "--actual",
                "181",
                "--verifier",
                "grep",
            ])
            .current_dir(&dir),
    );
    assert!(
        out.status.success(),
        "parity record must succeed: {} | {}",
        stdout_of(&out),
        stderr_of(&out)
    );
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("parity recorded: match"),
        "human summary must name the match: {stdout}"
    );
    assert!(
        stdout.contains("verifier: grep"),
        "verifier echoed: {stdout}"
    );

    // Exactly one appended ledger line, of the parity shape.
    let raw = fs::read_to_string(ledger_of(&dir)).expect("ledger written");
    assert_eq!(raw.lines().count(), 1, "one record per invocation: {raw}");
    let record: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(record["type"], "parity");
    assert_eq!(record["verifier"], "grep");
    assert_eq!(record["expected"], "181");
    assert_eq!(record["actual"], "181");
    assert_eq!(record["match"], true);

    // The report reads it back: parity 1/1 → 100% → value-positive.
    let report = run_hilo_with_retry(
        hilo_cmd()
            .args(["value", "report", "--window", "7d"])
            .current_dir(&dir),
    );
    assert!(report.status.success(), "value report must succeed");
    let report_out = stdout_of(&report);
    assert!(
        report_out.contains("parity=100%"),
        "parity 1/1 must read back as 100%: {report_out}"
    );
    assert!(
        report_out.contains("verdict: value-positive"),
        "a single matching parity check flips the verdict: {report_out}"
    );
}

/// AC (b): seeded ledger, 4/5 → 80% → value-positive; 3/5 → 60% → neutral.
#[test]
fn ac_b_parity_rate_80_is_value_positive_60_is_not() {
    for (matched_count, expected_pct, expected_verdict) in [
        (4usize, "parity=80%", "verdict: value-positive"),
        (3, "parity=60%", "verdict: neutral"),
    ] {
        let dir = scratch_project("df185-ac-b");
        for i in 0..5 {
            seed_parity(&dir, "graph.impact", i < matched_count);
        }
        let report = run_hilo_with_retry(
            hilo_cmd()
                .args(["value", "report", "--window", "7d"])
                .current_dir(&dir),
        );
        assert!(report.status.success());
        let out = stdout_of(&report);
        assert!(
            out.contains(expected_pct),
            "seeded {matched_count}/5 must show {expected_pct}: {out}"
        );
        assert!(
            out.contains(expected_verdict),
            "seeded {matched_count}/5 must reach {expected_verdict}: {out}"
        );
        if expected_verdict == "verdict: neutral" {
            assert!(
                !out.contains("verdict: value-positive"),
                "{matched_count}/5 must NOT be value-positive: {out}"
            );
        }
    }
}

/// AC (c): `--json` emits the appended record as one machine-readable line,
/// byte-for-byte the ledger line.
#[test]
fn ac_c_json_emits_the_appended_record() {
    let dir = scratch_project("df185-ac-c");

    let out = run_hilo_with_retry(
        hilo_cmd()
            .args([
                "parity",
                "record",
                "--expected",
                "182",
                "--actual",
                "182",
                "--verifier",
                "grep",
                "--subject",
                "src/main.rs",
                "--json",
            ])
            .current_dir(&dir),
    );
    assert!(out.status.success());
    let stdout = stdout_of(&out);
    let record: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("--json must print one JSON line");
    assert_eq!(record["type"], "parity");
    assert_eq!(record["verb"], "src/main.rs", "--subject is the verb");
    assert_eq!(record["verifier"], "grep");
    assert_eq!(record["expected"], "182");
    assert_eq!(record["actual"], "182");
    assert_eq!(record["match"], true);
    assert!(record["ts_ms"].as_u64().is_some(), "timestamped");

    let raw = fs::read_to_string(ledger_of(&dir)).expect("ledger written");
    assert_eq!(
        raw.trim(),
        stdout.trim(),
        "--json output must be byte-for-byte the appended ledger line"
    );

    // The mismatch arm emits the same shape with match:false.
    let out = run_hilo_with_retry(
        hilo_cmd()
            .args([
                "parity",
                "record",
                "--expected",
                "5",
                "--actual",
                "6",
                "--json",
            ])
            .current_dir(&dir),
    );
    assert!(out.status.success());
    let record: serde_json::Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(record["match"], false, "expected != actual → match:false");

    // And the JSON record still feeds the report.
    let report = run_hilo_with_retry(
        hilo_cmd()
            .args(["value", "report", "--window", "7d"])
            .current_dir(&dir),
    );
    let out = stdout_of(&report);
    assert!(
        out.contains("src/main.rs") && out.contains("parity=100%"),
        "the recorded subject must surface as the report's parity row: {out}"
    );
}

/// AC (d): parity records do not perturb the usage/retraction totals — and
/// a damage-suspect window stays damage-suspect even at 100% parity (the
/// report's damage rule outranks parity).
#[test]
fn ac_d_parity_records_do_not_perturb_usage_or_retraction_totals() {
    let dir = scratch_project("df185-ac-d");
    seed_usage(&dir, "graph.impact");
    seed_retraction(&dir, "graph.warm");

    let before = run_hilo_with_retry(
        hilo_cmd()
            .args(["value", "report", "--window", "7d"])
            .current_dir(&dir),
    );
    assert!(before.status.success());
    let before_out = stdout_of(&before);
    assert!(
        before_out.contains("calls=1"),
        "one usage record: {before_out}"
    );
    assert!(
        before_out.contains("retractions=1"),
        "one retraction record: {before_out}"
    );
    assert!(
        before_out.contains("verdict: damage-suspect"),
        "1 retraction / 1 call = 100% rate → damage-suspect: {before_out}"
    );

    let parity = run_hilo_with_retry(
        hilo_cmd()
            .args([
                "parity",
                "record",
                "--expected",
                "1",
                "--actual",
                "1",
                "--json",
            ])
            .current_dir(&dir),
    );
    assert!(parity.status.success());

    let after = run_hilo_with_retry(
        hilo_cmd()
            .args(["value", "report", "--window", "7d"])
            .current_dir(&dir),
    );
    let after_out = stdout_of(&after);
    assert!(
        after_out.contains("calls=1") && after_out.contains("retractions=1"),
        "usage/retraction totals unperturbed by the parity record: {after_out}"
    );
    assert!(
        after_out.contains("verdict: damage-suspect"),
        "damage-suspect outranks parity — 100% parity cannot rescue it: {after_out}"
    );
    assert!(
        after_out.contains("parity=100%"),
        "the parity record still shows as its own row: {after_out}"
    );
}

/// Honesty arm: an explicit writer must fail LOUDLY outside a project (no
/// `.vfs/graph/`), naming the ledger path, and never create `.vfs` state.
#[test]
fn parity_record_refused_without_a_graph_dir() {
    let dir = unique_tempdir("df185-refused");

    let out = run_hilo_with_retry(
        hilo_cmd()
            .args(["parity", "record", "--expected", "1", "--actual", "1"])
            .current_dir(&dir),
    );
    assert!(
        !out.status.success(),
        "a refused append must exit non-zero, not silently drop the record"
    );
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("parity record") && stderr.contains(".vfs/graph/telemetry.jsonl"),
        "the error must name the ledger it refused to write: {stderr}"
    );
    assert!(
        !dir.join(".vfs").exists(),
        "telemetry must not create .vfs state in a non-project tree"
    );
}
