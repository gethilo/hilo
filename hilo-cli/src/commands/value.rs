//! `hilo value` (DF-WARPFS-182): aggregate the telemetry ledger into the
//! owner's standing question — is hilo providing value, or chasing damage?
//!
//! `hilo value report [--window 7d]` reads ONLY
//! `<project_root>/.vfs/graph/telemetry.jsonl` (DF-WARPFS-181's per-invocation
//! usage records plus the DF-WARPFS-182 retraction and parity record types)
//! and prints per-verb weekly rows: calls, median duration, the share of
//! answers served stale, the share of consulted edges that were guessed or
//! unresolved, the parity-verified rate, and retractions — plus one verdict
//! per window (value-positive / neutral / damage-suspect / no-data) with the
//! thresholds printed in the footer, so the verdict is self-describing.
//!
//! The command is a pure READER and deliberately appends nothing itself: a
//! report invocation must never pollute the ledger it reports on. Window
//! parsing is defensive (`<days>d`, positive; anything else is a loud error
//! naming the accepted forms). Records without `ts_ms` (the DF-WARPFS-181
//! shape) are undated and kept under an explicit `undated` week rather than
//! silently dropped. Like every ledger reader, [`hilo_graph::telemetry::
//! read_ledger`] skips malformed and foreign records — one bad line never
//! takes down the report.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use clap::Subcommand;
use hilo_graph::telemetry::{self as graph_telemetry, LedgerRecord};

/// Verdict thresholds. Printed in the footer verbatim so the verdict is
/// self-describing (the row's acceptance names that requirement).
const RETRACTION_RATE_SUSPECT_PCT: f64 = 10.0;
const STALE_SHARE_SUSPECT_PCT: f64 = 50.0;
const PARITY_VALUE_POSITIVE_PCT: f64 = 80.0;

const MS_PER_DAY: u64 = 86_400_000;

/// The label for records whose schema predates timestamps (undated usage
/// records are kept, never dropped).
const UNDATED_WEEK: &str = "undated";

#[derive(Subcommand)]
pub enum ValueCommand {
    /// Aggregate the telemetry ledger into value vs damage, per verb and week.
    ///
    /// Reads only `.vfs/graph/telemetry.jsonl`; appends nothing. Verdicts and
    /// thresholds are printed in the footer (self-describing).
    Report {
        /// Look-back window: `<days>d` — e.g. 7d (default), 14d, 30d.
        #[arg(long, default_value = "7d", value_name = "WINDOW")]
        window: String,
    },
}

/// Parse a `--window` value defensively: `<positive-integer>d`, with the
/// unit accepted case-insensitively and whitespace tolerated. Anything else
/// (no digits, a wrong unit, zero days) is a loud error naming the accepted
/// forms — never a silent fallback to the default window.
fn parse_window(arg: &str) -> Result<u64> {
    let trimmed = arg.trim();
    let Some(unit) = trimmed.chars().last() else {
        bail!("invalid --window {arg:?}: expected a positive day count followed by 'd' (e.g. 7d, 14d, 30d)");
    };
    if !unit.eq_ignore_ascii_case(&'d') {
        bail!("invalid --window {arg:?}: the unit must be 'd' (e.g. 7d, 14d, 30d)");
    }
    let digits = trimmed[..trimmed.len() - unit.len_utf8()].trim();
    let days: u64 = digits.parse().map_err(|_| {
        anyhow::anyhow!(
            "invalid --window {arg:?}: {digits:?} is not a day count (e.g. 7d, 14d, 30d)"
        )
    })?;
    if days == 0 {
        bail!("invalid --window {arg:?}: the window must cover at least one day");
    }
    Ok(days)
}

/// The Monday-00:00-UTC week start of an epoch-millisecond timestamp,
/// formatted `YYYY-MM-DD` — the value report's weekly bucket key.
#[must_use]
fn week_label(ts_ms: u64) -> String {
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

/// The per-verb, per-week aggregate the report prints one row for.
#[derive(Debug, Default)]
struct WeekRow {
    calls: usize,
    durations: Vec<u64>,
    stale_answers: usize,
    consulted: usize,
    guessed_or_unresolved: usize,
    parity_checks: usize,
    parity_matched: usize,
    retractions: usize,
}

/// Window-wide totals the final verdict is computed from.
#[derive(Debug, Default)]
struct WindowTotals {
    calls: usize,
    retractions: usize,
    stale_answers: usize,
    parity_checks: usize,
    parity_matched: usize,
}

/// The window's verdict. Rules, in order (thresholds are printed in the
/// report footer):
/// 1. no records of any kind → `no-data` (an empty ledger is NEVER zeros
///    as success);
/// 2. retraction rate > 10% (of calls; ORPHAN retractions with zero
///    recorded calls read as 100%) or stale share > 50% →
///    `damage-suspect`. DF-WARPFS-185: a window with NO retractions reads
///    0% whatever its call count — the orphan-retraction branch must not
///    paint a parity-only ledger (the recorded shape of worker
///    grep-verification) as damage, or value-positive could never be
///    reached through the parity path;
/// 3. parity-verified rate >= 80% with at least one parity check →
///    `value-positive`;
/// 4. everything else → `neutral`.
#[must_use]
fn window_verdict(totals: &WindowTotals) -> &'static str {
    if totals.calls == 0 && totals.retractions == 0 && totals.parity_checks == 0 {
        return "no-data";
    }
    let retraction_rate = if totals.retractions == 0 {
        0.0
    } else if totals.calls > 0 {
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

/// Run `hilo value report [--window …]`.
///
/// # Errors
/// A malformed `--window` value is a loud error; everything about the ledger
/// itself is tolerated (missing file → the no-data verdict, exit 0).
pub fn run_report(window_arg: &str) -> Result<()> {
    let window_days = parse_window(window_arg)?;
    let window_ms = window_days * MS_PER_DAY;

    // The same project-root resolution the graph query verbs answer for, so
    // the report reads the ledger the verbs actually write.
    let root = crate::commands::telemetry::query_root();
    let path = graph_telemetry::telemetry_path(&root);
    let ledger = graph_telemetry::read_ledger(&path);

    let now = graph_telemetry::now_ms();
    let window_floor = now.saturating_sub(window_ms);
    let in_window = |ts_ms: Option<u64>| ts_ms.is_none_or(|ts| ts >= window_floor);

    let mut rows: BTreeMap<(String, String), WeekRow> = BTreeMap::new();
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

    println!(
        "hilo value report — window {window_days}d (records older than {window_days}d excluded; times are UTC)"
    );
    println!("ledger: {}", path.display());
    if excluded_old > 0 {
        println!("excluded {excluded_old} record(s) outside the window");
    }
    println!();

    if rows.is_empty() {
        println!("(no ledger records in window)");
    } else {
        println!("verb  week  calls  median  stale  guessed_or_unresolved  parity  retractions");
        for ((verb, week), row) in &rows {
            let median = match median_ms(row.durations.clone()) {
                Some(ms) => format!("{ms}ms"),
                None => "-".to_string(),
            };
            let parity = if row.parity_checks > 0 {
                format!("{:.0}%", pct(row.parity_matched, row.parity_checks))
            } else {
                "-".to_string()
            };
            println!(
                "{verb}  {week}  calls={} median={median} stale={:.0}% \
                 guessed_or_unresolved={:.0}% parity={parity} retractions={}",
                row.calls,
                pct(row.stale_answers, row.calls),
                pct(row.guessed_or_unresolved, row.consulted),
                row.retractions,
            );
        }
    }
    println!();

    let verdict = window_verdict(&totals);
    println!("verdict: {verdict}");
    println!(
        "thresholds: damage-suspect when retraction rate > {RETRACTION_RATE_SUSPECT_PCT:.0}% \
         or stale share > {STALE_SHARE_SUSPECT_PCT:.0}%; value-positive when parity-verified \
         rate >= {PARITY_VALUE_POSITIVE_PCT:.0}% (with at least one parity check); no-data \
         when the window holds no records"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_window_accepts_day_forms() {
        assert_eq!(parse_window("7d").unwrap(), 7);
        assert_eq!(parse_window("14d").unwrap(), 14);
        assert_eq!(parse_window("30d").unwrap(), 30);
        assert_eq!(parse_window(" 7d ").unwrap(), 7);
        assert_eq!(parse_window("7D").unwrap(), 7);
    }

    #[test]
    fn parse_window_rejects_the_rest_loudly() {
        for bad in ["", "d", "7", "d7", "7w", "7 hours", "0d", "-3d", "7dd"] {
            assert!(parse_window(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn week_label_buckets_to_mondays() {
        // 1970-01-01 (Thursday, epoch day 0) buckets to Monday 1969-12-29.
        assert_eq!(week_label(0), "1969-12-29");
        // 2026-11-29 (Sunday) buckets to Monday 2026-11-23.
        // 2026-11-23 00:00 UTC = 1795392000s.
        assert_eq!(
            week_label(1_795_953_600_000), // 2026-11-29 12:00 UTC
            "2026-11-23"
        );
        // Monday itself lands on its own week.
        assert_eq!(week_label(1_795_392_000_000), "2026-11-23");
    }

    #[test]
    fn median_ms_is_the_middle_value() {
        assert_eq!(median_ms(vec![]), None);
        assert_eq!(median_ms(vec![20, 60, 40]), Some(40));
        assert_eq!(median_ms(vec![10]), Some(10));
        assert_eq!(median_ms(vec![10, 20]), Some(15));
    }

    #[test]
    fn verdict_table() {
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
        let orphan_retraction = WindowTotals {
            retractions: 1,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&orphan_retraction), "damage-suspect");

        // Stale share 3/4 = 75% > 50% → damage-suspect even without retractions.
        let stale_heavy = WindowTotals {
            calls: 4,
            stale_answers: 3,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&stale_heavy), "damage-suspect");

        // Healthy parity → value-positive.
        let healthy = WindowTotals {
            calls: 10,
            parity_checks: 10,
            parity_matched: 8,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&healthy), "value-positive");

        // Parity below the bar or absent → neutral.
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

        // DF-WARPFS-185: a parity-only window (worker grep-verification is
        // recorded without accompanying usage records) is NOT damage — the
        // orphan-retraction 100% branch fires only when there ARE
        // retractions. 1/1 → value-positive; a mismatch alone → neutral.
        let parity_only_match = WindowTotals {
            parity_checks: 1,
            parity_matched: 1,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&parity_only_match), "value-positive");
        let parity_only_80 = WindowTotals {
            parity_checks: 5,
            parity_matched: 4,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&parity_only_80), "value-positive");
        let parity_only_60 = WindowTotals {
            parity_checks: 5,
            parity_matched: 3,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&parity_only_60), "neutral");
        let parity_only_mismatch = WindowTotals {
            parity_checks: 1,
            parity_matched: 0,
            ..WindowTotals::default()
        };
        assert_eq!(window_verdict(&parity_only_mismatch), "neutral");
    }
}
