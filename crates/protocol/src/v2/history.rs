//! Historical account usage & quota aggregation by hour, day, week and month (#476).
//!
//! Keeps provider plan quota closing samples strictly separate from locally observed
//! Poimen turn activity (`origin = "observed_by_poimen"`), preserves missing-data gaps
//! without zero-filling, detects mid-interval resets and plan changes, and never
//! fabricates hourly percentages by dividing rolling multi-hour windows.

use crate::v2::quota::WindowKind;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryRange {
    LastHour,
    Last24Hours,
    Day,
    CalendarWeek,
    Rolling7Days,
    Month,
    PlanWindow,
}

impl HistoryRange {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1h" | "last_hour" => Some(Self::LastHour),
            "24h" | "last_24h" | "last_24_hours" => Some(Self::Last24Hours),
            "day" | "calendar_day" => Some(Self::Day),
            "week" | "calendar_week" => Some(Self::CalendarWeek),
            "7d" | "rolling_7d" | "rolling_7_days" => Some(Self::Rolling7Days),
            "month" | "calendar_month" => Some(Self::Month),
            "plan" | "plan_window" => Some(Self::PlanWindow),
            _ => None,
        }
    }

    pub fn kind_label(self) -> &'static str {
        match self {
            Self::LastHour => "last_1h",
            Self::Last24Hours => "last_24h",
            Self::Day => "calendar_day",
            Self::CalendarWeek => "calendar_week",
            Self::Rolling7Days => "rolling_7d",
            Self::Month => "calendar_month",
            Self::PlanWindow => "plan_window",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryGranularity {
    Hour,
    Day,
}

impl HistoryGranularity {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hour" => Some(Self::Hour),
            "day" => Some(Self::Day),
            _ => None,
        }
    }
}

/// Closing provider quota reading observed in a bucket for a specific limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct QuotaClosingSample {
    pub limit_id: String,
    pub source: String,
    pub observed_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    pub window_kind: WindowKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    #[serde(default)]
    pub exhausted: bool,
    /// Populated ONLY when the provider reports a direct limit matching the bucket interval
    /// (e.g. a 1h quota inside an hourly bucket) or a compatible fixed-denominator delta.
    /// Never computed by dividing a 5h window or subtracting rolling window readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_consumed_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_pct_basis: Option<String>,
    #[serde(default)]
    pub reset_in_bucket: bool,
    #[serde(default)]
    pub plan_changed_in_bucket: bool,
}

/// Locally observed Poimen activity for one `(model, currency)` group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LocalActivityGroup {
    /// Always `"observed_by_poimen"`.
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    /// `"provider_session"` when every costed turn carried a provider session id,
    /// `"process_attempt_fallback"` when some costed turns lacked a session id
    /// (so cost deduplication was per process attempt), or `"none"` when no cost was reported.
    pub session_cost_basis: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HistoryBucket {
    pub start_ms: i64,
    pub end_ms: i64,
    pub label: String,
    pub has_quota_sample: bool,
    pub has_local_activity: bool,
    /// True when neither provider quota samples nor local activity were observed in this bucket.
    /// Missing buckets are never filled with synthetic zeroes.
    pub missing_data: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_closing: Vec<QuotaClosingSample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_activity: Vec<LocalActivityGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HistoryCoverage {
    pub total_buckets: u32,
    pub buckets_with_quota_samples: u32,
    pub buckets_with_local_activity: u32,
    pub missing_buckets: u32,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resets_detected_ms: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_changes_detected_ms: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountHistory {
    pub account_id: String,
    pub alias: String,
    pub provider: String,
    pub coverage: HistoryCoverage,
    pub buckets: Vec<HistoryBucket>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_totals: Vec<LocalActivityGroup>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountUsageHistoryReport {
    pub range: HistoryRange,
    pub range_kind: String,
    pub group_by: HistoryGranularity,
    pub start_ms: i64,
    pub end_ms: i64,
    pub tz_offset_mins: i32,
    pub timezone_label: String,
    pub accounts: Vec<AccountHistory>,
}

/// Format an offset in minutes as `"UTC"`, `"UTC+01:00"`, `"UTC-05:00"`, etc.
pub fn format_tz_offset(mins: i32) -> String {
    if mins == 0 {
        return "UTC".into();
    }
    let sign = if mins >= 0 { '+' } else { '-' };
    let abs = mins.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
}
