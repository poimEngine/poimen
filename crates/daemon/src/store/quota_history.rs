//! Bounded durable storage for dated account quota samples and historical usage
//! aggregation by hour, day, calendar week, rolling 7 days, month and plan window (#476).
//!
//! No conversation text is stored here — only numeric quota observations and
//! local turn usage metadata read from `thread_usage`.

use super::{Store, db_err};
use poimen_config::accounts::Account;
use poimen_domain::thread::Usage;
use poimen_protocol::v2::history::{
    AccountHistory, AccountUsageHistoryReport, HistoryBucket, HistoryCoverage, HistoryGranularity,
    HistoryRange, LocalActivityGroup, QuotaClosingSample, format_tz_offset,
};
use poimen_protocol::v2::quota::{AccountQuotaReport, MeasurementState, WindowKind};
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use uuid::Uuid;

/// Maximum dated quota samples retained per account.
pub(crate) const MAX_SAMPLES_PER_ACCOUNT: usize = 2_000;
/// Maximum retention age for dated quota samples (45 days in ms).
pub(crate) const MAX_RETENTION_MS: i64 = 45 * 86_400 * 1_000;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

pub(super) fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS account_quota_samples (
             id                   INTEGER PRIMARY KEY AUTOINCREMENT,
             account_id           TEXT NOT NULL,
             provider             TEXT NOT NULL,
             observed_at_ms       INTEGER NOT NULL,
             identity_fingerprint TEXT,
             status               TEXT NOT NULL,
             payload_json         TEXT NOT NULL,
             UNIQUE(account_id, observed_at_ms, payload_json)
         );
         CREATE INDEX IF NOT EXISTS account_quota_samples_acct_ts
             ON account_quota_samples(account_id, observed_at_ms);",
    )
}

#[derive(Clone, Debug)]
pub(crate) struct LocalTurnRow {
    pub account_id: Option<String>,
    pub vendor: Option<String>,
    pub timestamp_ms: i64,
    pub cost_key: Option<String>,
    pub has_provider_session: bool,
    pub usage: Usage,
}

impl Store {
    /// Persist one dated quota snapshot with bounded retention (idempotent on exact duplicates).
    pub(crate) fn record_quota_sample(&self, report: &AccountQuotaReport) -> io::Result<()> {
        let Some(observed_at_ms) = report.observed_at_ms else {
            return Ok(());
        };
        let payload_json = serde_json::to_string(report).map_err(io::Error::other)?;
        let status = serde_json::to_string(&report.status)
            .unwrap_or_else(|_| "\"ok\"".into())
            .trim_matches('"')
            .to_owned();
        self.conn
            .execute(
                "INSERT OR IGNORE INTO account_quota_samples
                 (account_id, provider, observed_at_ms, identity_fingerprint, status, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    report.account_id,
                    report.provider,
                    observed_at_ms,
                    report.identity_fingerprint,
                    status,
                    payload_json,
                ],
            )
            .map_err(db_err)?;

        // Enforce bounded retention by age and max rows per account.
        let cutoff = observed_at_ms.saturating_sub(MAX_RETENTION_MS);
        self.conn
            .execute(
                "DELETE FROM account_quota_samples WHERE account_id=?1 AND observed_at_ms < ?2",
                params![report.account_id, cutoff],
            )
            .map_err(db_err)?;
        self.conn
            .execute(
                "DELETE FROM account_quota_samples
                 WHERE account_id=?1 AND id NOT IN (
                     SELECT id FROM account_quota_samples
                     WHERE account_id=?1
                     ORDER BY observed_at_ms DESC, id DESC
                     LIMIT ?2
                 )",
                params![report.account_id, MAX_SAMPLES_PER_ACCOUNT as i64],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Delete stored dated quota samples for one account id (or all accounts when `None`).
    pub(crate) fn clear_quota_samples(&self, account_id: Option<&str>) -> io::Result<u64> {
        let n = match account_id {
            Some(id) => self
                .conn
                .execute(
                    "DELETE FROM account_quota_samples WHERE account_id=?1",
                    [id],
                )
                .map_err(db_err)?,
            None => self
                .conn
                .execute("DELETE FROM account_quota_samples", [])
                .map_err(db_err)?,
        };
        Ok(n as u64)
    }

    /// Load dated quota samples for `account_id` within `[start_ms, end_ms)` in chronological order.
    pub(crate) fn quota_samples_in_range(
        &self,
        account_id: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> io::Result<Vec<AccountQuotaReport>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT payload_json FROM account_quota_samples
                 WHERE account_id=?1 AND observed_at_ms >= ?2 AND observed_at_ms < ?3
                 ORDER BY observed_at_ms ASC, id ASC",
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in stmt
            .query_map(params![account_id, start_ms, end_ms], |r| {
                r.get::<_, String>(0)
            })
            .map_err(db_err)?
        {
            let raw = row.map_err(db_err)?;
            if let Ok(rep) = serde_json::from_str::<AccountQuotaReport>(&raw) {
                out.push(rep);
            }
        }
        Ok(out)
    }

    /// Latest stored quota sample for `account_id` (used to resolve `PlanWindow` bounds).
    pub(crate) fn latest_quota_sample(
        &self,
        account_id: &str,
    ) -> io::Result<Option<AccountQuotaReport>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT payload_json FROM account_quota_samples
                 WHERE account_id=?1
                 ORDER BY observed_at_ms DESC, id DESC
                 LIMIT 1",
            )
            .map_err(db_err)?;
        let mut rows = stmt
            .query_map([account_id], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        if let Some(row) = rows.next() {
            let raw = row.map_err(db_err)?;
            return Ok(serde_json::from_str(&raw).ok());
        }
        Ok(None)
    }

    /// Read ALL local `thread_usage` turns (no 100-turn cap) whose UUIDv7 timestamp falls in
    /// `[start_ms, end_ms)`, resolving provider session id vs per-process attempt fallback.
    pub(crate) fn local_usage_turns_in_range(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> io::Result<Vec<LocalTurnRow>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT ta.account,
                        u.turn_uid,
                        a.provider_session,
                        u.attempt_uid,
                        u.vendor,
                        u.usage
                 FROM thread_usage u
                 LEFT JOIN thread_accounts ta ON ta.thread_uid = u.thread_uid
                 LEFT JOIN thread_attempts a
                   ON a.uid = u.attempt_uid AND a.thread_uid = u.thread_uid
                 ORDER BY u.rowid ASC",
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_err)?
        {
            let (account_id, turn_str, provider_session, attempt_uid, vendor, usage_raw) =
                row.map_err(db_err)?;
            let Ok(turn_uid) = turn_str.parse::<Uuid>() else {
                continue;
            };
            let Some(ts_ms) = uuidv7_ms(turn_uid) else {
                continue;
            };
            if ts_ms < start_ms || ts_ms >= end_ms {
                continue;
            }
            let Ok(usage) = serde_json::from_str::<Usage>(&usage_raw) else {
                continue;
            };
            let has_provider_session = provider_session.is_some();
            let cost_key = match (provider_session, attempt_uid) {
                (Some(s), _) => Some(format!("session:{s}")),
                (None, Some(a)) => Some(format!("attempt:{a}")),
                (None, None) => None,
            };
            out.push(LocalTurnRow {
                account_id,
                vendor,
                timestamp_ms: ts_ms,
                cost_key,
                has_provider_session,
                usage,
            });
        }
        Ok(out)
    }
}

/// Extract epoch milliseconds from a UUIDv7 (48-bit big-endian ms timestamp in bytes 0..6).
pub(crate) fn uuidv7_ms(id: Uuid) -> Option<i64> {
    let b = id.as_bytes();
    if (b[6] >> 4) != 7 {
        return None;
    }
    let ms = ((b[0] as u64) << 40)
        | ((b[1] as u64) << 32)
        | ((b[2] as u64) << 24)
        | ((b[3] as u64) << 16)
        | ((b[4] as u64) << 8)
        | (b[5] as u64);
    Some(ms as i64)
}

/// Civil date `(year, month 1..12, day 1..31)` from days since 1970-01-01 (Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Resolve `[start_ms, end_ms)` for `range` in the caller's timezone offset (`tz_offset_mins`).
pub(crate) fn resolve_range_bounds(
    range: HistoryRange,
    now_ms: i64,
    tz_offset_mins: i32,
    plan_window: Option<(i64, i64)>,
) -> (i64, i64) {
    let offset_ms = (tz_offset_mins as i64) * 60_000;
    let local_ms = now_ms + offset_ms;
    let local_day = local_ms.div_euclid(DAY_MS);
    let local_midnight_utc = local_day * DAY_MS - offset_ms;

    match range {
        HistoryRange::LastHour => {
            let end = now_ms;
            let start = end - HOUR_MS;
            (start, end)
        }
        HistoryRange::Last24Hours => {
            let end = now_ms;
            let start = end - DAY_MS;
            (start, end)
        }
        HistoryRange::Day => (local_midnight_utc, local_midnight_utc + DAY_MS),
        HistoryRange::CalendarWeek => {
            // 1970-01-01 was Thursday (index 3 when Monday = 0).
            let weekday_mon0 = (local_day + 3).rem_euclid(7);
            let monday_day = local_day - weekday_mon0;
            let start = monday_day * DAY_MS - offset_ms;
            (start, start + 7 * DAY_MS)
        }
        HistoryRange::Rolling7Days => (now_ms - 7 * DAY_MS, now_ms),
        HistoryRange::Month => {
            let (y, m, _) = civil_from_days(local_day);
            let first_day = days_from_civil(y, m, 1);
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let next_first_day = days_from_civil(ny, nm, 1);
            (
                first_day * DAY_MS - offset_ms,
                next_first_day * DAY_MS - offset_ms,
            )
        }
        HistoryRange::PlanWindow => {
            if let Some((s, e)) = plan_window
                && e > s
            {
                (s, e)
            } else {
                // Fallback to last 24h if no provider plan window bounds are known yet.
                (now_ms - DAY_MS, now_ms)
            }
        }
    }
}

fn bucket_label(start_ms: i64, tz_offset_mins: i32, granularity: HistoryGranularity) -> String {
    let offset_ms = (tz_offset_mins as i64) * 60_000;
    let local_ms = start_ms + offset_ms;
    let local_day = local_ms.div_euclid(DAY_MS);
    let ms_in_day = local_ms.rem_euclid(DAY_MS);
    let hour = ms_in_day / HOUR_MS;
    let (y, m, d) = civil_from_days(local_day);
    match granularity {
        HistoryGranularity::Hour => format!("{y:04}-{m:02}-{d:02} {hour:02}:00"),
        HistoryGranularity::Day => format!("{y:04}-{m:02}-{d:02}"),
    }
}

fn build_bucket_edges(
    start_ms: i64,
    end_ms: i64,
    tz_offset_mins: i32,
    granularity: HistoryGranularity,
) -> Vec<(i64, i64)> {
    let step = match granularity {
        HistoryGranularity::Hour => HOUR_MS,
        HistoryGranularity::Day => DAY_MS,
    };
    let offset_ms = (tz_offset_mins as i64) * 60_000;
    // Align first bucket boundary to the hour/day grid in the requested timezone.
    let first_local = (start_ms + offset_ms).div_euclid(step) * step;
    let mut cur = first_local - offset_ms;
    let mut edges = Vec::new();
    while cur < end_ms && edges.len() < 1_000 {
        let next = cur + step;
        if next > start_ms {
            edges.push((cur.max(start_ms), next.min(end_ms)));
        }
        cur = next;
    }
    if edges.is_empty() {
        edges.push((start_ms, end_ms.max(start_ms + 1)));
    }
    edges
}

/// Aggregate local turn rows into `LocalActivityGroup`s separated by `(model, currency)`,
/// preserving cumulative provider-session cost deduplication across resumed processes (#476).
pub(crate) fn aggregate_local_activity(rows: &[&LocalTurnRow]) -> Vec<LocalActivityGroup> {
    if rows.is_empty() {
        return Vec::new();
    }
    // Group by (model, currency).
    let mut groups: BTreeMap<(Option<String>, Option<String>), Vec<&LocalTurnRow>> =
        BTreeMap::new();
    for r in rows {
        let key = (r.usage.model.clone(), r.usage.currency.clone());
        groups.entry(key).or_default().push(*r);
    }

    let mut out = Vec::with_capacity(groups.len());
    for ((model, currency), turns) in groups {
        let sum_opt = |f: fn(&Usage) -> Option<u64>| -> Option<u64> {
            let mut any = false;
            let mut total = 0u64;
            for t in &turns {
                if let Some(v) = f(&t.usage) {
                    any = true;
                    total = total.saturating_add(v);
                }
            }
            any.then_some(total)
        };

        // Keep ONLY the latest cumulative session_cost per cost_key (provider_session when known,
        // otherwise attempt_uid). Resumed sessions sharing provider_session take their latest
        // value (e.g. 0.10 then 0.30 -> 0.30), while independent sessions sum (0.10 + 0.30 -> 0.40).
        let mut last_by_session: Vec<(Option<&str>, f64, bool)> = Vec::new();
        let mut any_cost = false;
        let mut any_missing_session_id = false;
        for t in &turns {
            if let Some(cost_str) = t.usage.session_cost.as_deref()
                && let Ok(val) = cost_str.parse::<f64>()
                && val.is_finite()
            {
                any_cost = true;
                if !t.has_provider_session {
                    any_missing_session_id = true;
                }
                let key = t.cost_key.as_deref();
                if let Some(slot) = last_by_session.iter_mut().find(|s| s.0 == key) {
                    slot.1 = val;
                    slot.2 = t.has_provider_session;
                } else {
                    last_by_session.push((key, val, t.has_provider_session));
                }
            }
        }
        let cost = any_cost.then(|| {
            let sum: f64 = last_by_session.iter().map(|s| s.1).sum();
            let text = format!("{sum:.6}");
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        });
        let session_cost_basis = if !any_cost {
            "none".into()
        } else if any_missing_session_id {
            "process_attempt_fallback".into()
        } else {
            "provider_session".into()
        };

        out.push(LocalActivityGroup {
            origin: "observed_by_poimen".into(),
            model,
            turns: turns.len() as u64,
            input_tokens: sum_opt(|u| u.input_tokens),
            output_tokens: sum_opt(|u| u.output_tokens),
            cached_read_tokens: sum_opt(|u| u.cached_read_tokens),
            cached_write_tokens: sum_opt(|u| u.cached_write_tokens),
            thought_tokens: sum_opt(|u| u.thought_tokens),
            total_tokens: sum_opt(|u| u.total_tokens),
            currency: cost.as_ref().and(currency),
            cost,
            session_cost_basis,
        });
    }
    out
}

/// Build the complete historical report for `accounts` using stored quota samples and local turns.
pub(crate) fn build_history_report(
    store: &Store,
    accounts: &[Account],
    range: HistoryRange,
    group_by: HistoryGranularity,
    tz_offset_mins: i32,
    now_ms: i64,
) -> io::Result<AccountUsageHistoryReport> {
    // If PlanWindow was requested, derive bounds from the first account's latest stored window.
    let plan_window = if range == HistoryRange::PlanWindow {
        accounts.iter().find_map(|a| {
            store
                .latest_quota_sample(&a.id)
                .ok()
                .flatten()
                .and_then(|rep| {
                    rep.limits.iter().find_map(|l| {
                        match (
                            l.window.starts_at_ms,
                            l.window.ends_at_ms.or(l.window.resets_at_ms),
                        ) {
                            (Some(s), Some(e)) if e > s => Some((s, e)),
                            (None, Some(e)) if l.window.duration_secs.is_some() => {
                                let d =
                                    (l.window.duration_secs.unwrap() as i64).saturating_mul(1000);
                                Some((e - d, e))
                            }
                            _ => None,
                        }
                    })
                })
        })
    } else {
        None
    };

    let (start_ms, end_ms) = resolve_range_bounds(range, now_ms, tz_offset_mins, plan_window);
    let edges = build_bucket_edges(start_ms, end_ms, tz_offset_mins, group_by);
    let all_turns = store.local_usage_turns_in_range(start_ms, end_ms)?;

    let mut account_histories = Vec::with_capacity(accounts.len());
    for acct in accounts {
        let samples = store.quota_samples_in_range(&acct.id, start_ms, end_ms)?;
        let acct_turns: Vec<&LocalTurnRow> = all_turns
            .iter()
            .filter(|t| {
                t.account_id.as_deref() == Some(acct.id.as_str())
                    || (t.account_id.is_none()
                        && t.vendor.as_deref() == Some(acct.provider.as_str())
                        && t.usage.account.as_deref() == Some(acct.alias.as_str()))
            })
            .collect();

        let mut resets_detected_ms = Vec::new();
        let mut plan_changes_detected_ms = Vec::new();
        let mut prev_fp: Option<String> = None;
        let mut prev_limit_sig: Option<BTreeMap<String, Option<u64>>> = None;
        // Track previous (used_pct, resets_at_ms) per limit_id to detect resets across samples.
        let mut prev_limit_state: BTreeMap<String, (Option<f64>, Option<i64>, WindowKind)> =
            BTreeMap::new();

        // Pre-scan chronological samples to flag resets and plan changes with exact timestamps.
        let mut reset_flags: BTreeSet<(String, i64)> = BTreeSet::new();
        let mut plan_change_ts: BTreeSet<i64> = BTreeSet::new();
        for s in &samples {
            let obs = s.observed_at_ms.unwrap_or(0);
            if let Some(fp) = &s.identity_fingerprint {
                if prev_fp.as_ref().is_some_and(|p| p != fp) {
                    plan_changes_detected_ms.push(obs);
                    plan_change_ts.insert(obs);
                }
                prev_fp = Some(fp.clone());
            }
            let sig: BTreeMap<String, Option<u64>> = s
                .limits
                .iter()
                .map(|l| (l.id.clone(), l.window.duration_secs))
                .collect();
            if !sig.is_empty() {
                if prev_limit_sig.as_ref().is_some_and(|p| p != &sig) && plan_change_ts.insert(obs)
                {
                    plan_changes_detected_ms.push(obs);
                }
                prev_limit_sig = Some(sig);
            }
            for l in &s.limits {
                if let Some((prev_pct, prev_reset, kind)) = prev_limit_state.get(&l.id) {
                    let reset_moved_forward = match (prev_reset, l.window.resets_at_ms) {
                        (Some(a), Some(b)) => b > *a,
                        _ => false,
                    };
                    let fixed_dropped = *kind == WindowKind::Fixed
                        && match (prev_pct, l.measurement.used_pct) {
                            (Some(a), Some(b)) => b + 1e-6 < *a,
                            _ => false,
                        };
                    if reset_moved_forward || fixed_dropped {
                        resets_detected_ms.push(l.observed_at_ms);
                        reset_flags.insert((l.id.clone(), l.observed_at_ms));
                    }
                }
                prev_limit_state.insert(
                    l.id.clone(),
                    (l.measurement.used_pct, l.window.resets_at_ms, l.window.kind),
                );
            }
        }

        let mut buckets = Vec::with_capacity(edges.len());
        let mut with_quota = 0u32;
        let mut with_local = 0u32;
        let mut missing = 0u32;

        for &(b_start, b_end) in &edges {
            let bucket_samples: Vec<&AccountQuotaReport> = samples
                .iter()
                .filter(|s| {
                    s.observed_at_ms
                        .is_some_and(|ts| ts >= b_start && ts < b_end)
                })
                .collect();
            let bucket_turns: Vec<&LocalTurnRow> = acct_turns
                .iter()
                .copied()
                .filter(|t| t.timestamp_ms >= b_start && t.timestamp_ms < b_end)
                .collect();

            // Keep the latest sample per limit_id at the close of this bucket.
            let mut closing_by_limit: BTreeMap<String, QuotaClosingSample> = BTreeMap::new();
            let mut bucket_had_plan_change = false;
            for s in &bucket_samples {
                if s.observed_at_ms
                    .is_some_and(|ts| plan_change_ts.contains(&ts))
                {
                    bucket_had_plan_change = true;
                }
                for l in &s.limits {
                    let known = matches!(l.measurement.state, MeasurementState::Known);
                    // Only compute `interval_consumed_pct` when the provider directly gives a
                    // quota whose window matches the bucket duration (e.g., 1h quota in an Hour
                    // bucket). Never divide a 5h quota by 5 or subtract rolling window samples!
                    let (interval_consumed_pct, interval_pct_basis) = match (
                        group_by,
                        l.window.duration_secs,
                        known.then_some(l.measurement.used_pct).flatten(),
                    ) {
                        (HistoryGranularity::Hour, Some(3600), Some(pct)) => {
                            (Some(pct), Some("direct_1h_provider_quota".into()))
                        }
                        (HistoryGranularity::Day, Some(86400), Some(pct)) => {
                            (Some(pct), Some("direct_24h_provider_quota".into()))
                        }
                        _ => (None, None),
                    };
                    let reset_in_bucket = closing_by_limit
                        .get(&l.id)
                        .is_some_and(|prev| prev.reset_in_bucket)
                        || reset_flags.contains(&(l.id.clone(), l.observed_at_ms));
                    closing_by_limit.insert(
                        l.id.clone(),
                        QuotaClosingSample {
                            limit_id: l.id.clone(),
                            source: l.source.clone(),
                            observed_at_ms: l.observed_at_ms,
                            model_group: l.model_group.clone(),
                            models: l.models.clone(),
                            window_kind: l.window.kind,
                            window_duration_secs: l.window.duration_secs,
                            window_label: l.window.label.clone(),
                            used_pct: known.then_some(l.measurement.used_pct).flatten(),
                            remaining_pct: known.then_some(l.measurement.remaining_pct).flatten(),
                            resets_at_ms: l.window.resets_at_ms,
                            exhausted: l.exhausted,
                            interval_consumed_pct,
                            interval_pct_basis,
                            reset_in_bucket,
                            plan_changed_in_bucket: bucket_had_plan_change,
                        },
                    );
                }
            }

            let local_activity = aggregate_local_activity(&bucket_turns);
            let has_quota = !closing_by_limit.is_empty();
            let has_local = !local_activity.is_empty();
            let missing_data = !has_quota && !has_local;
            if has_quota {
                with_quota += 1;
            }
            if has_local {
                with_local += 1;
            }
            if missing_data {
                missing += 1;
            }

            buckets.push(HistoryBucket {
                start_ms: b_start,
                end_ms: b_end,
                label: bucket_label(b_start, tz_offset_mins, group_by),
                has_quota_sample: has_quota,
                has_local_activity: has_local,
                missing_data,
                quota_closing: closing_by_limit.into_values().collect(),
                local_activity,
            });
        }

        let local_totals = aggregate_local_activity(&acct_turns);
        let mut notes = Vec::new();
        if with_quota == 0 {
            notes.push("no_provider_quota_samples".into());
        }
        if missing > 0 {
            notes.push("incomplete_coverage_gaps_preserved".into());
        }
        if local_totals
            .iter()
            .any(|g| g.session_cost_basis == "process_attempt_fallback")
        {
            notes.push("per_process_cost_without_session_id".into());
        }

        let total_buckets = buckets.len() as u32;
        account_histories.push(AccountHistory {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            coverage: HistoryCoverage {
                total_buckets,
                buckets_with_quota_samples: with_quota,
                buckets_with_local_activity: with_local,
                missing_buckets: missing,
                complete: missing == 0 && total_buckets > 0,
                resets_detected_ms,
                plan_changes_detected_ms,
                notes,
            },
            buckets,
            local_totals,
        });
    }

    Ok(AccountUsageHistoryReport {
        range,
        range_kind: range.kind_label().into(),
        group_by,
        start_ms,
        end_ms,
        tz_offset_mins,
        timezone_label: format_tz_offset(tz_offset_mins),
        accounts: account_histories,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_config::accounts::Access;
    use poimen_protocol::v2::quota::{
        QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit, QuotaWindow,
    };

    fn test_acct(id: &str, alias: &str) -> Account {
        Account {
            id: id.into(),
            provider: "claude".into(),
            alias: alias.into(),
            access: Access::Subscription,
            profile: None,
            default: true,
            unlinked_ms: None,
            workspaces: vec![],
            authorized_peers: vec![],
        }
    }

    fn rolling_5h_sample(id: &str, ts_ms: i64, used_pct: f64, reset_ms: i64) -> AccountQuotaReport {
        AccountQuotaReport {
            account_id: id.into(),
            alias: "work".into(),
            provider: "claude".into(),
            identity_fingerprint: Some("fp-1".into()),
            status: QuotaStatus::Ok,
            observed_at_ms: Some(ts_ms),
            age_secs: Some(0),
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![QuotaLimit {
                id: "5h".into(),
                source: "provider_cli".into(),
                observed_at_ms: ts_ms,
                age_secs: 0,
                model_group: None,
                models: vec!["sonnet".into()],
                window: QuotaWindow {
                    kind: WindowKind::Rolling,
                    duration_secs: Some(18_000),
                    label: Some("5h".into()),
                    starts_at_ms: None,
                    ends_at_ms: None,
                    resets_at_ms: Some(reset_ms),
                },
                unit: QuotaUnit::Percent,
                measurement: QuotaMeasurement::from_percent(used_pct),
                exhausted: used_pct >= 100.0,
            }],
            credits: vec![],
            spend: vec![],
        }
    }

    #[test]
    fn rolling_5h_60_to_50_never_subtracts_or_divides_while_direct_1h_reports_basis() {
        let dir = std::env::temp_dir().join(format!("p-qh-roll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();

        // 2026-12-30 10:00 UTC and 11:00 UTC (example from #476).
        let t10 = days_from_civil(2026, 12, 30) * DAY_MS + 10 * HOUR_MS;
        let t11 = t10 + HOUR_MS;
        let now = t11 + 30 * 60_000;

        store
            .record_quota_sample(&rolling_5h_sample(
                "a1",
                t10 + 1000,
                60.0,
                t10 + 5 * HOUR_MS,
            ))
            .unwrap();
        let mut s11 = rolling_5h_sample("a1", t11 + 1000, 50.0, t11 + 5 * HOUR_MS);
        s11.limits.push(QuotaLimit {
            id: "1h".into(),
            source: "provider_cli".into(),
            observed_at_ms: t11 + 1000,
            age_secs: 0,
            model_group: None,
            models: vec![],
            window: QuotaWindow {
                kind: WindowKind::Fixed,
                duration_secs: Some(3600),
                label: Some("1h".into()),
                starts_at_ms: Some(t11),
                ends_at_ms: Some(t11 + HOUR_MS),
                resets_at_ms: Some(t11 + HOUR_MS),
            },
            unit: QuotaUnit::Percent,
            measurement: QuotaMeasurement::from_percent(18.0),
            exhausted: false,
        });
        store.record_quota_sample(&s11).unwrap();

        let rep = build_history_report(
            &store,
            &[test_acct("a1", "work")],
            HistoryRange::Day,
            HistoryGranularity::Hour,
            0,
            now,
        )
        .unwrap();
        let h = &rep.accounts[0];
        let b10 = h.buckets.iter().find(|b| b.start_ms == t10).unwrap();
        let b11 = h.buckets.iter().find(|b| b.start_ms == t11).unwrap();
        assert_eq!(b10.quota_closing[0].used_pct, Some(60.0));
        assert_eq!(b10.quota_closing[0].interval_consumed_pct, None);

        let lim5h = b11
            .quota_closing
            .iter()
            .find(|q| q.limit_id == "5h")
            .unwrap();
        assert_eq!(lim5h.used_pct, Some(50.0));
        assert_eq!(lim5h.interval_consumed_pct, None);
        assert!(lim5h.reset_in_bucket);

        let lim1h = b11
            .quota_closing
            .iter()
            .find(|q| q.limit_id == "1h")
            .unwrap();
        assert_eq!(lim1h.interval_consumed_pct, Some(18.0));
        assert_eq!(
            lim1h.interval_pct_basis.as_deref(),
            Some("direct_1h_provider_quota")
        );
        // Empty buckets are flagged missing, never zero-filled.
        assert!(h.coverage.missing_buckets > 0);
        assert!(!h.coverage.complete);

        // Clearing removes all local quota samples cleanly.
        assert_eq!(store.clear_quota_samples(Some("a1")).unwrap(), 2);
        let after = build_history_report(
            &store,
            &[test_acct("a1", "work")],
            HistoryRange::Day,
            HistoryGranularity::Hour,
            0,
            now,
        )
        .unwrap();
        assert_eq!(after.accounts[0].coverage.buckets_with_quota_samples, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumed_session_cost_is_0_30_while_two_independent_sessions_sum_to_0_40() {
        let mk = |key: &str, has_sess: bool, cost: &str| LocalTurnRow {
            account_id: Some("a1".into()),
            vendor: Some("claude".into()),
            timestamp_ms: 1_800_000_000_000,
            cost_key: Some(key.into()),
            has_provider_session: has_sess,
            usage: Usage {
                model: Some("sonnet".into()),
                currency: Some("USD".into()),
                session_cost: Some(cost.into()),
                total_tokens: Some(100),
                ..Usage::default()
            },
        };
        // Resumed session across two processes shares `session:s1` -> 0.30 USD (not 0.40).
        let r1 = mk("session:s1", true, "0.10");
        let r2 = mk("session:s1", true, "0.30");
        let resumed = aggregate_local_activity(&[&r1, &r2]);
        assert_eq!(resumed[0].cost.as_deref(), Some("0.3"));
        assert_eq!(resumed[0].turns, 2);
        assert_eq!(resumed[0].total_tokens, Some(200));
        assert_eq!(resumed[0].session_cost_basis, "provider_session");

        // Two independent sessions `session:s1` and `session:s2` -> 0.40 USD.
        let i1 = mk("session:s1", true, "0.10");
        let i2 = mk("session:s2", true, "0.30");
        let indep = aggregate_local_activity(&[&i1, &i2]);
        assert_eq!(indep[0].cost.as_deref(), Some("0.4"));
        assert_eq!(indep[0].session_cost_basis, "provider_session");

        // Missing provider session falls back per-attempt and flags the limitation.
        let p1 = mk("attempt:a1", false, "0.10");
        let p2 = mk("attempt:a2", false, "0.30");
        let fallback = aggregate_local_activity(&[&p1, &p2]);
        assert_eq!(fallback[0].session_cost_basis, "process_attempt_fallback");
    }

    #[test]
    fn calendar_week_vs_rolling_7d_vs_timezone_offset_bounds() {
        // Wednesday 2026-12-30 00:30 UTC -> in UTC-05:00 it is still Tuesday 2026-12-29 19:30!
        let now = days_from_civil(2026, 12, 30) * DAY_MS + 30 * 60_000;
        let (cw_s, cw_e) = resolve_range_bounds(HistoryRange::CalendarWeek, now, 0, None);
        let (r7_s, r7_e) = resolve_range_bounds(HistoryRange::Rolling7Days, now, 0, None);
        assert_ne!(cw_s, r7_s);
        assert_eq!(cw_e - cw_s, 7 * DAY_MS);
        assert_eq!(r7_e - r7_s, 7 * DAY_MS);

        let (day_utc_s, _) = resolve_range_bounds(HistoryRange::Day, now, 0, None);
        let (day_ny_s, _) = resolve_range_bounds(HistoryRange::Day, now, -300, None);
        assert_ne!(day_utc_s, day_ny_s);
    }

    #[test]
    fn aggregates_more_than_100_turns_without_truncation() {
        let rows: Vec<LocalTurnRow> = (0..125)
            .map(|i| LocalTurnRow {
                account_id: Some("a1".into()),
                vendor: Some("claude".into()),
                timestamp_ms: 1_800_000_000_000 + i * 1_000,
                cost_key: Some("session:s-big".into()),
                has_provider_session: true,
                usage: Usage {
                    model: Some("sonnet".into()),
                    currency: Some("USD".into()),
                    session_cost: Some(format!("{:.2}", (i + 1) as f64 * 0.01)),
                    total_tokens: Some(10),
                    ..Usage::default()
                },
            })
            .collect();
        let refs: Vec<&LocalTurnRow> = rows.iter().collect();
        let totals = aggregate_local_activity(&refs);
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].turns, 125);
        assert_eq!(totals[0].total_tokens, Some(1250));
        assert_eq!(totals[0].cost.as_deref(), Some("1.25"));
    }
}
