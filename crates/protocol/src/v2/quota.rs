//! Account plan quota percentages, windows, resets, credits and spend (#475).
//!
//! Kept strictly independent from per-turn token/context metrics (`thread_usage`)
//! and host system memory (`resources`). Every limit preserves its own source,
//! original observation timestamp, age, window kind/duration, unit and reset.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuotaStatus {
    Ok,
    Partial,
    Exhausted,
    NoData,
    Stale,
    Unavailable,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    Rolling,
    Fixed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuotaUnit {
    Percent,
    Requests,
    Tokens,
    Credits,
    Currency,
    Messages,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MeasurementState {
    Known,
    Unknown,
    Invalid { reason: String },
}

/// Time window declared by the provider. Never inferred from limit ordering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct QuotaWindow {
    pub kind: WindowKind,
    /// Duration in seconds when declared by the provider (e.g. 3600 = 1h, 18000 = 5h,
    /// 604800 = 7d, 2592000 = 30d). `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
}

/// Consumed and remaining quota measurement preserving exact `0%`, unknown, and invalid values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct QuotaMeasurement {
    pub state: MeasurementState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
}

fn round_pct(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

impl QuotaMeasurement {
    /// Construct from an unambiguous consumed percentage in `[0.0, 100.0]`.
    /// Preserves exact `0.0%` (`used_pct: Some(0.0), remaining_pct: Some(100.0)`).
    pub fn from_percent(used_pct: f64) -> Self {
        if !used_pct.is_finite() || !(0.0..=100.0).contains(&used_pct) {
            return Self::invalid(format!("percentage out of range: {used_pct}"));
        }
        let u = round_pct(used_pct);
        let r = round_pct((100.0 - u).max(0.0));
        Self {
            state: MeasurementState::Known,
            used_pct: Some(u),
            remaining_pct: Some(r),
            used: None,
            remaining: None,
            total: None,
        }
    }

    /// Construct from comparable `(used, total)` magnitudes with `total > 0`.
    /// Example: `32` of `100` -> `32.0%` used and `68.0%` remaining.
    pub fn from_ratio(used: f64, total: f64) -> Self {
        if !used.is_finite() || !total.is_finite() {
            return Self::invalid("non-finite quota values");
        }
        if total <= 0.0 {
            return Self::invalid(format!("non-positive quota total: {total}"));
        }
        if used < 0.0 {
            return Self::invalid(format!("negative quota usage: {used}"));
        }
        if used > total {
            return Self::invalid(format!("used ({used}) exceeds total ({total})"));
        }
        let used_pct = round_pct((used / total) * 100.0);
        let remaining_pct = round_pct((100.0 - used_pct).max(0.0));
        let remaining = (total - used).max(0.0);
        Self {
            state: MeasurementState::Known,
            used_pct: Some(used_pct),
            remaining_pct: Some(remaining_pct),
            used: Some(used),
            remaining: Some(remaining),
            total: Some(total),
        }
    }

    pub fn unknown() -> Self {
        Self {
            state: MeasurementState::Unknown,
            used_pct: None,
            remaining_pct: None,
            used: None,
            remaining: None,
            total: None,
        }
    }

    pub fn invalid(reason: impl Into<String>) -> Self {
        Self {
            state: MeasurementState::Invalid {
                reason: reason.into(),
            },
            used_pct: None,
            remaining_pct: None,
            used: None,
            remaining: None,
            total: None,
        }
    }

    pub fn is_exhausted(&self) -> bool {
        matches!(self.state, MeasurementState::Known)
            && (self.remaining_pct.is_some_and(|r| r <= 0.0)
                || self.used_pct.is_some_and(|u| u >= 100.0))
    }
}

/// One subscription/plan limit. A limit shared across multiple models is recorded
/// once with `models` listing the covered models rather than duplicated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct QuotaLimit {
    pub id: String,
    pub source: String,
    pub observed_at_ms: i64,
    pub age_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    pub window: QuotaWindow,
    pub unit: QuotaUnit,
    pub measurement: QuotaMeasurement,
    #[serde(default)]
    pub exhausted: bool,
}

/// Prepaid or plan credit balance, kept separate from subscription quota percentages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CreditBalance {
    pub id: String,
    pub source: String,
    pub observed_at_ms: i64,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
}

/// Monetary spend per currency and period, separate from subscription quota, credits,
/// turn tokens, context window, and host system memory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SpendPeriod {
    pub id: String,
    pub source: String,
    pub observed_at_ms: i64,
    pub currency: String,
    pub period: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at_ms: Option<i64>,
}

/// Quota snapshot for a single registered provider account. Accounts are never summed together.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountQuotaReport {
    pub account_id: String,
    pub alias: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_fingerprint: Option<String>,
    pub status: QuotaStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_secs: Option<u64>,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<QuotaLimit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<CreditBalance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spend: Vec<SpendPeriod>,
}

impl AccountQuotaReport {
    /// Recompute `age_secs` for the report and each limit against `now_ms` without
    /// altering the original `observed_at_ms` timestamps.
    pub fn with_age_at(&self, now_ms: i64) -> Self {
        let mut out = self.clone();
        out.age_secs = out
            .observed_at_ms
            .map(|ts| now_ms.saturating_sub(ts).max(0) as u64 / 1000);
        for lim in &mut out.limits {
            lim.age_secs = now_ms.saturating_sub(lim.observed_at_ms).max(0) as u64 / 1000;
        }
        out
    }

    /// Return a copy marked stale after a refresh failure while keeping original observation timestamps.
    pub fn as_stale(
        &self,
        now_ms: i64,
        reason: impl Into<String>,
        retry_after_secs: Option<u64>,
    ) -> Self {
        let mut out = self.with_age_at(now_ms);
        out.stale = true;
        out.status = QuotaStatus::Stale;
        out.stale_reason = Some(reason.into());
        if retry_after_secs.is_some() {
            out.retry_after_secs = retry_after_secs;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_32_of_100_yields_exact_used_and_remaining_percentages() {
        let m = QuotaMeasurement::from_ratio(32.0, 100.0);
        assert_eq!(m.state, MeasurementState::Known);
        assert_eq!(m.used_pct, Some(32.0));
        assert_eq!(m.remaining_pct, Some(68.0));
        assert_eq!(m.used, Some(32.0));
        assert_eq!(m.remaining, Some(68.0));
        assert_eq!(m.total, Some(100.0));
        assert!(!m.is_exhausted());
    }

    #[test]
    fn zero_percent_is_preserved_and_distinct_from_unknown_and_invalid() {
        let zero = QuotaMeasurement::from_percent(0.0);
        assert_eq!(zero.state, MeasurementState::Known);
        assert_eq!(zero.used_pct, Some(0.0));
        assert_eq!(zero.remaining_pct, Some(100.0));

        let unk = QuotaMeasurement::unknown();
        assert_eq!(unk.state, MeasurementState::Unknown);
        assert_eq!(unk.used_pct, None);
        assert_eq!(unk.remaining_pct, None);

        let inv_neg = QuotaMeasurement::from_percent(-5.0);
        assert!(matches!(inv_neg.state, MeasurementState::Invalid { .. }));
        assert_eq!(inv_neg.used_pct, None);

        let inv_zero_total = QuotaMeasurement::from_ratio(10.0, 0.0);
        assert!(matches!(
            inv_zero_total.state,
            MeasurementState::Invalid { .. }
        ));

        let inv_nan = QuotaMeasurement::from_percent(f64::NAN);
        assert!(matches!(inv_nan.state, MeasurementState::Invalid { .. }));

        let full = QuotaMeasurement::from_ratio(100.0, 100.0);
        assert!(full.is_exhausted());
    }

    #[test]
    fn with_age_preserves_original_observed_timestamp() {
        let report = AccountQuotaReport {
            account_id: "id-1".into(),
            alias: "work".into(),
            provider: "claude".into(),
            identity_fingerprint: Some("fp-a".into()),
            status: QuotaStatus::Ok,
            observed_at_ms: Some(1_700_000_000_000),
            age_secs: Some(0),
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![QuotaLimit {
                id: "5h".into(),
                source: "provider_cli".into(),
                observed_at_ms: 1_700_000_000_000,
                age_secs: 0,
                model_group: None,
                models: vec!["sonnet".into(), "opus".into()],
                window: QuotaWindow {
                    kind: WindowKind::Rolling,
                    duration_secs: Some(18_000),
                    label: Some("5h".into()),
                    starts_at_ms: None,
                    ends_at_ms: None,
                    resets_at_ms: Some(1_700_018_000_000),
                },
                unit: QuotaUnit::Percent,
                measurement: QuotaMeasurement::from_ratio(32.0, 100.0),
                exhausted: false,
            }],
            credits: vec![],
            spend: vec![],
        };
        let aged = report.with_age_at(1_700_000_045_000);
        assert_eq!(aged.observed_at_ms, Some(1_700_000_000_000));
        assert_eq!(aged.age_secs, Some(45));
        assert_eq!(aged.limits[0].observed_at_ms, 1_700_000_000_000);
        assert_eq!(aged.limits[0].age_secs, 45);
    }
}
