//! The value-report aggregation behind the MCP `value_report` tool
//! (DF-WARPFS-187).
//!
//! `hilo value report` (DF-WARPFS-182, `hilo-cli/src/commands/value.rs`)
//! owns the OWNER-FACING presentation: it prints per-verb weekly rows and a
//! window verdict. This module ports the AGGREGATION half of that verb —
//! the row/week bucketing, the median, the shares, the parity and retraction
//! accounting, the window filter, and the verdict rule with its thresholds —
//! into `hilo-mcp` so the MCP surface can answer the same question as JSON
//! without a dependency on `hilo-cli` (layering: `hilo-mcp` may depend on
//! `hilo-graph`, not on the CLI shim).
//!
//! PORT DISCLOSURE (DF-WARPFS-187): the logic here is a faithful port of
//! the CLI's aggregation, not a shared call site — until the CLI verb
//! switches over to a shared implementation the two must be kept in sync by
//! review, and the CLI stays untouched (a sibling row owns
//! `hilo-cli/src/commands/value.rs`). Every constant and rule mirrors the
//! CLI source this module was ported from.
//!
//! The reader underneath is the SHARED [`hilo_graph::telemetry::read_ledger`]
//! (tolerant: malformed/foreign records skipped), so MCP and CLI always read
//! the same ledger, and the CLI's `hilo value report` will see records the
//! MCP tools appended (`mcp.*` verbs included) in its own table.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use hilo_graph::telemetry::{self as graph_telemetry, LedgerRecord};

/// Verdict thresholds. Printed in the MCP answer verbatim so the verdict is
/// self-describing — the same numbers the CLI report's footer prints.
pub const RETRACTION_RATE_SUSPECT_PCT: f64 = 10.0;
pub const STALE_SHARE_SUSPECT_PCT: f64 = 50.0;
pub const PARITY_VALUE_POSITIVE_PCT: f64 = 80.0;

const MS_PER_DAY: u64 = 86_400_000;

/// The label for records whose schema predates timestamps (undated usage
/// records are kept, never dropped).
const UNDATED_WEEK: &str = "undated";

/// Parse a `window` value defensively: `<positive-integer>d`, whitespace
/// tolerated, unit case-insensitive. Anything else is a loud error naming
/// the accepted forms — never a silent fallback to a default window.
///
/// # Errors
/// Any value that is not a positive day count followed by `d`.
pub fn parse_window(arg: &str) -> Result<u64, String> {
    let trimmed = arg.trim();
    let Some(unit) = trimmed.chars().last() else {
        return Err(format!(
            "invalid window {arg:?}: expected a positive day count followed by 'd' (e.g. 7d, 14d, 30d)"
        ));
    };
    if !unit.eq_ignore_ascii_case(&'d') {
        return Err(format!(
            "invalid window {arg:?}: the unit must be 'd' (e.g. 7d, 14d, 30d)"
        ));
    }
    let digits = trimmed[..trimmed.len() - unit.len_utf8()].trim();
    let days: u64 = digits.parse().map_err(|_| {
        format!("invalid window {arg:?}: {digits:?} is not a day count (e.g. 7d, 14d, 30d)")
    })?;
    if days == 0 {
        return Err(format!(
            "invalid window {arg:?}: the window must cover at least one day"
        ));
    }
    Ok(days)
}

/// The Monday-00:00-UTC week start of an epoch-millisecond timestamp,
/// formatted `YYYY-MM-DD` — the weekly bucket key.
#[must_use]
pub fn week_label(ts_ms: u64) -> String {
    let days = (ts_ms / MS_PER_DAY) as i64;
    // 1970-01-01 was a Thursday: `(days + 3).rem_euclid(7)` is 0 on Mondays,
    // so subtracting it lands every timestamp on its week's Monday.
    let monday = days - ((days + 3).rem_euclid(7));
    civil_from_days(monday)
}

/// Days since the Unix epoch → `YYYY-MM-DD` (Howard Hinnant's civil_from_days).
fn civil_from_days(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

/// The median of a duration sample in milliseconds: the middle value for an
/// odd count, the mean of the two middle values for an even count.
#[must_use]
fn median_ms(mut durations: Vec<u64>) -> Option<u64> {
    if durations.is_empty() {
        return None;
    }
    durations.sort_unstable();
    let mid = durations.len() / 2;
    if durations.len() % 2 == 1 {
        Some(durations[mid])
    } else {
        Some((durations[mid - 1] + durations[mid]) / 2)
    }
}

/// A whole-percent figure rounded to nearest.
fn pct(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64 * 100.0
    }
}

/// One per-verb, per-week row of the report.
#[derive(Debug, Default, Serialize)]
pub struct WeekRow {
    /// How many usage invocations of this verb landed this week.
    pub calls: usize,
    /// Median recorded wall duration, milliseconds (`null` when no calls).
    pub median_ms: Option<u64>,
    /// Share of answers served while the freshness guard reported stale.
    pub stale_pct: f64,
    /// Share of consulted rows that were guessed or unresolved.
    pub guessed_or_unresolved_pct: f64,
    /// Parity checks recorded this week, and how many matched.
    pub parity_checks: usize,
    pub parity_matched: usize,
    /// Retractions warm's prune pass recorded this week.
    pub retractions: usize,
}

/// The machine-readable verdict answer the MCP `value_report` tool returns.
#[derive(Debug, Serialize)]
pub struct ValueReport {
    /// The window the report covers, in days.
    pub window_days: u64,
    /// Absolute path of the ledger the report read.
    pub ledger: String,
    /// Per-verb, per-week rows (sorted by verb, then week).
    pub rows: BTreeMap<String, WeekRow>,
    /// How many records fell outside the window (kept out of the numbers,
    /// never silently dropped from the accounting).
    pub excluded_old: usize,
    /// Window totals the verdict is computed from.
    pub totals: WindowTotals,
    /// The verdict: `value-positive` / `neutral` / `damage-suspect` / `no-data`.
    pub verdict: &'static str,
    /// The thresholds, so the verdict is self-describing (CLI footer parity).
    pub thresholds: Thresholds,
}

/// Window-wide totals the verdict is computed from.
#[derive(Debug, Default, Serialize)]
pub struct WindowTotals {
    pub calls: usize,
    pub retractions: usize,
    pub stale_answers: usize,
    pub parity_checks: usize,
    pub parity_matched: usize,
}

/// The verdict rule, printed alongside it (self-describing answer).
#[derive(Debug, Serialize)]
pub struct Thresholds {
    pub damage_suspect_retraction_rate_over_pct: f64,
    pub damage_suspect_stale_share_over_pct: f64,
    pub value_positive_parity_verified_at_least_pct: f64,
    pub no_data: &'static str,
}

/// The window's verdict. Rules, in order (the thresholds name them):
/// 1. no records of any kind → `no-data` (an empty ledger is NEVER zeros
///    as success);
/// 2. retraction rate > 10% (of calls; retractions with zero recorded calls
///    read as 100%) or stale share > 50% → `damage-suspect`;
/// 3. parity-verified rate >= 80% with at least one parity check →
///    `value-positive`;
/// 4. everything else → `neutral`.
#[must_use]
pub fn window_verdict(totals: &WindowTotals) -> &'static str {
    if totals.calls == 0 && totals.retractions == 0 && totals.parity_checks == 0 {
        return "no-data";
    }
    let retraction_rate = if totals.calls > 0 {
        pct(totals.retractions, totals.calls)
    } else {
        100.0
    };
    let stale_share = pct(totals.stale_answers, totals.calls);
    if retraction_rate > RETRACTION_RATE_SUSPECT_PCT || stale_share > STALE_SHARE_SUSPECT_PCT {
        return "damage-suspect";
    }
    if totals.parity_checks > 0
        && pct(totals.parity_matched, totals.parity_checks) >= PARITY_VALUE_POSITIVE_PCT
    {
        return "value-positive";
    }
    "neutral"
}

/// Internal per-(verb, week) accumulator mirroring the CLI's `WeekRow`.
#[derive(Debug, Default)]
struct Acc {
    calls: usize,
    durations: Vec<u64>,
    stale_answers: usize,
    consulted: usize,
    guessed_or_unresolved: usize,
    parity_checks: usize,
    parity_matched: usize,
    retractions: usize,
}

/// Build the value report over the ledger of `project_root`.
///
/// # Errors
/// Only a malformed `window_arg` is an error. The ledger itself is
/// tolerated end to end: a missing file aggregates to the `no-data` verdict.
pub fn build_report(project_root: &Path, window_arg: &str) -> Result<ValueReport, String> {
    let window_days = parse_window(window_arg)?;
    let window_ms = window_days * MS_PER_DAY;

    let path = graph_telemetry::telemetry_path(project_root);
    let ledger = graph_telemetry::read_ledger(&path);

    let now = graph_telemetry::now_ms();
    let window_floor = now.saturating_sub(window_ms);
    let in_window = |ts_ms: Option<u64>| ts_ms.is_none_or(|ts| ts >= window_floor);

    let mut rows: BTreeMap<(String, String), Acc> = BTreeMap::new();
    let mut totals = WindowTotals::default();
    let mut excluded_old = 0usize;

    for record in ledger {
        match record {
            LedgerRecord::Usage(usage) => {
                if let Some(ts) = usage.ts_ms {
                    if ts < window_floor {
                        excluded_old += 1;
                        continue;
                    }
                }
                let week = usage
                    .ts_ms
                    .map(week_label)
                    .unwrap_or_else(|| UNDATED_WEEK.to_string());
                let entry = rows.entry((usage.verb.clone(), week)).or_default();
                entry.calls += 1;
                entry.durations.push(usage.duration_ms);
                if usage.freshness_state == graph_telemetry::FRESHNESS_STALE {
                    entry.stale_answers += 1;
                    totals.stale_answers += 1;
                }
                entry.consulted += usage.resolution_class.exact_file
                    + usage.resolution_class.package
                    + usage.resolution_class.guessed
                    + usage.resolution_class.unresolved;
                entry.guessed_or_unresolved +=
                    usage.resolution_class.guessed + usage.resolution_class.unresolved;
                totals.calls += 1;
            }
            LedgerRecord::Retraction(retraction) => {
                if !in_window(Some(retraction.ts_ms)) {
                    excluded_old += 1;
                    continue;
                }
                let week = week_label(retraction.ts_ms);
                rows.entry((retraction.verb.clone(), week))
                    .or_default()
                    .retractions += 1;
                totals.retractions += 1;
            }
            LedgerRecord::Parity(parity) => {
                if !in_window(Some(parity.ts_ms)) {
                    excluded_old += 1;
                    continue;
                }
                let week = week_label(parity.ts_ms);
                let entry = rows.entry((parity.verb.clone(), week)).or_default();
                entry.parity_checks += 1;
                if parity.matched {
                    entry.parity_matched += 1;
                    totals.parity_matched += 1;
                }
                totals.parity_checks += 1;
            }
        }
    }

    let verdict = window_verdict(&totals);

    let mut out_rows: BTreeMap<String, WeekRow> = BTreeMap::new();
    for ((verb, week), acc) in rows {
        let key = format!("{verb} {week}");
        out_rows.insert(
            key,
            WeekRow {
                calls: acc.calls,
                median_ms: median_ms(acc.durations),
                stale_pct: pct(acc.stale_answers, acc.calls),
                guessed_or_unresolved_pct: pct(acc.guessed_or_unresolved, acc.consulted),
                parity_checks: acc.parity_checks,
                parity_matched: acc.parity_matched,
                retractions: acc.retractions,
            },
        );
    }

    Ok(ValueReport {
        window_days,
        ledger: path.display().to_string(),
        rows: out_rows,
        excluded_old,
        totals,
        verdict,
        thresholds: Thresholds {
            damage_suspect_retraction_rate_over_pct: RETRACTION_RATE_SUSPECT_PCT,
            damage_suspect_stale_share_over_pct: STALE_SHARE_SUSPECT_PCT,
            value_positive_parity_verified_at_least_pct: PARITY_VALUE_POSITIVE_PCT,
            no_data: "when the window holds no records",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hilo_graph::telemetry::{ParityRecord, TelemetryRecord};

    fn outside_repo_tempdir() -> tempfile::TempDir {
        for base in [
            std::env::temp_dir(),
            std::path::PathBuf::from("/var/tmp"),
            std::path::PathBuf::from("/tmp"),
        ] {
            if let Ok(dir) = tempfile::tempdir_in(base) {
                if hilo_graph::freshness::git_head(dir.path()).is_none() {
                    return dir;
                }
            }
        }
        panic!("no temp root outside a git repository");
    }

    fn usage(root: &Path, verb: &str, ts_ms: Option<u64>, stale: bool) {
        let dir = root.join(".vfs").join("graph");
        std::fs::create_dir_all(&dir).unwrap();
        let record = TelemetryRecord {
            version: graph_telemetry::TELEMETRY_SCHEMA_VERSION,
            verb: verb.to_string(),
            duration_ms: 10,
            resolution_class: graph_telemetry::ResolutionMix::default(),
            unresolved_count: 0,
            freshness_state: if stale {
                graph_telemetry::FRESHNESS_STALE.to_string()
            } else {
                graph_telemetry::FRESHNESS_FRESH.to_string()
            },
            answer_shape: "json".to_string(),
            ts_ms,
        };
        graph_telemetry::append_record(root, &record).unwrap();
    }

    fn parity(root: &Path, verb: &str, matched: bool) {
        let dir = root.join(".vfs").join("graph");
        std::fs::create_dir_all(&dir).unwrap();
        let record = ParityRecord {
            record_type: graph_telemetry::RECORD_TYPE_PARITY.to_string(),
            verb: verb.to_string(),
            ts_ms: graph_telemetry::now_ms(),
            verifier: "mcp-parity_record".to_string(),
            expected: "a".to_string(),
            actual: if matched { "a" } else { "b" }.to_string(),
            matched,
        };
        graph_telemetry::append_parity(
            root,
            &record.verb,
            &record.verifier,
            &record.expected,
            &record.actual,
            matched,
        )
        .unwrap();
    }

    #[test]
    fn parse_window_accepts_and_rejects_the_same_forms_as_the_cli() {
        assert_eq!(parse_window("7d").unwrap(), 7);
        assert_eq!(parse_window(" 14D ").unwrap(), 14);
        for bad in ["", "d", "7", "d7", "7w", "0d", "-3d", "7dd"] {
            assert!(parse_window(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn week_label_buckets_to_mondays() {
        // 1970-01-01 (Thursday, epoch day 0) buckets to Monday 1969-12-29.
        assert_eq!(week_label(0), "1969-12-29");
        // 2026-11-29 (Sunday) buckets to Monday 2026-11-23.
        assert_eq!(week_label(1_795_953_600_000), "2026-11-23");
        assert_eq!(week_label(1_795_392_000_000), "2026-11-23");
    }

    #[test]
    fn verdict_table_matches_the_cli_rules() {
        let empty = WindowTotals::default();
        assert_eq!(window_verdict(&empty), "no-data");

        // Retraction rate 1/4 = 25% > 10% → damage-suspect.
        let damaged = WindowTotals {
            calls: 4,
            retractions: 1,
            stale_answers: 1,
            parity_checks: 1,
            parity_matched: 0,
        };
        assert_eq!(window_verdict(&damaged), "damage-suspect");

        // Retractions without any recorded call read as 100% → suspect.
        let orphan = WindowTotals {
            retractions: 1,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&orphan), "damage-suspect");

        // Stale share 3/4 = 75% > 50% → damage-suspect even without retractions.
        let stale_heavy = WindowTotals {
            calls: 4,
            stale_answers: 3,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&stale_heavy), "damage-suspect");

        // 8/10 = 80% parity → value-positive (exactly at the bar).
        let healthy = WindowTotals {
            calls: 10,
            parity_checks: 10,
            parity_matched: 8,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&healthy), "value-positive");

        // 7/10 = 70% parity → below the bar → neutral.
        let below_bar = WindowTotals {
            calls: 10,
            parity_checks: 10,
            parity_matched: 7,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&below_bar), "neutral");
        let no_parity = WindowTotals {
            calls: 10,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&no_parity), "neutral");
    }

    #[test]
    fn report_buckets_usage_and_parity_rows_and_keeps_undated() {
        let dir = outside_repo_tempdir();
        let root = dir.path().to_path_buf();

        // Usage records the MCP wrapper writes: mcp.* verbs, some undated
        // (the 181-era shape must not be dropped).
        usage(
            &root,
            "mcp.vfs_graph_impact",
            Some(graph_telemetry::now_ms()),
            false,
        );
        usage(&root, "graph.impact", Some(graph_telemetry::now_ms()), true);
        usage(&root, "graph.impact", None, false);
        // Parity records the MCP parity_record tool writes: 2 checks, 1 match.
        parity(&root, "mcp.vfs_graph_impact", true);
        parity(&root, "mcp.vfs_graph_impact", false);

        let report = build_report(&root, "7d").unwrap();
        assert_eq!(report.window_days, 7);
        // Row keys are "<verb> <week>" — mcp.* and graph.* verbs in ONE table.
        let this_week = week_label(graph_telemetry::now_ms());
        assert!(
            report
                .rows
                .contains_key(&format!("mcp.vfs_graph_impact {this_week}")),
            "{report:?}"
        );
        let mcp = report
            .rows
            .values()
            .find(|r| r.parity_checks == 2)
            .expect("the mcp impact week carries the parity checks");
        assert_eq!(mcp.parity_checks, 2);
        assert_eq!(mcp.parity_matched, 1);
        assert_eq!(mcp.calls, 1);
        assert!(
            report
                .rows
                .contains_key(&format!("graph.impact {this_week}")),
            "{report:?}"
        );
        assert!(
            report.rows.contains_key("graph.impact undated"),
            "undated records are kept under the explicit undated week: {report:?}"
        );

        // Totals: 3 usage calls + 2 parity checks; 1 stale; 1 parity matched.
        assert_eq!(report.totals.calls, 3);
        assert_eq!(report.totals.stale_answers, 1);
        assert_eq!(report.totals.parity_checks, 2);
        assert_eq!(report.totals.parity_matched, 1);
        // 1/2 = 50% parity, below the 80% bar → neutral.
        assert_eq!(report.verdict, "neutral");
    }

    /// The acceptance parity rule, end to end over the ledger: 4/5 matched
    /// parity → verdict value-positive; 3/5 → not.
    #[test]
    fn parity_rate_4_of_5_is_value_positive_and_3_of_5_is_not() {
        for (matched, expected) in [(4usize, "value-positive"), (3, "neutral")] {
            let dir = outside_repo_tempdir();
            let root = dir.path().to_path_buf();
            usage(
                &root,
                "mcp.vfs_graph_impact",
                Some(graph_telemetry::now_ms()),
                false,
            );
            for _ in 0..matched {
                parity(&root, "mcp.vfs_graph_impact", true);
            }
            for _ in 0..(5 - matched) {
                parity(&root, "mcp.vfs_graph_impact", false);
            }
            let report = build_report(&root, "7d").unwrap();
            assert_eq!(report.totals.parity_checks, 5);
            assert_eq!(report.totals.parity_matched, matched);
            assert_eq!(
                report.verdict, expected,
                "{matched}/5 parity must verdict {expected}"
            );
        }
    }

    #[test]
    fn empty_ledger_is_no_data_never_zeros_as_success() {
        let dir = outside_repo_tempdir();
        let report = build_report(dir.path(), "7d").unwrap();
        assert_eq!(report.verdict, "no-data");
        assert_eq!(report.totals.calls, 0);
        assert!(report.rows.is_empty());
    }

    #[test]
    fn old_records_are_excluded_and_counted() {
        let dir = outside_repo_tempdir();
        let root = dir.path().to_path_buf();
        // A record older than the window (40 days back).
        let old_ts = graph_telemetry::now_ms() - 40 * MS_PER_DAY;
        usage(&root, "graph.impact", Some(old_ts), false);
        usage(
            &root,
            "mcp.vfs_graph_impact",
            Some(graph_telemetry::now_ms()),
            false,
        );
        let report = build_report(&root, "7d").unwrap();
        assert_eq!(report.excluded_old, 1);
        assert_eq!(report.totals.calls, 1);
    }
}
