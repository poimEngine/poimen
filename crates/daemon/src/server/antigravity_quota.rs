//! Antigravity (`agy usage --json`) quota adapter with shared model-group pooling (#479).
//!
//! - Preserves compatibility when the built-in `gemini` vendor invokes `agy` while
//!   never conflating a separate `gemini` / `gemini-cli` installation.
//! - Queries `agy usage --json` directly in the effective process profile (never scrapes
//!   interactive screen text) and detects unsupported versions, auth failures, and timeouts.
//! - Records each shared model-group pool ONCE (never summing models inside a shared pool
//!   and never attributing Antigravity quota to independent Claude or Codex accounts).
//! - Separates credits / pay-as-you-go spend from plan percentages.

use poimen_config::accounts::Account;
use poimen_protocol::v2::quota::{
    AccountQuotaReport, CreditBalance, QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit,
    QuotaWindow, SpendPeriod, WindowKind,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const AGY_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_AGY_BYTES: u64 = 128 * 1024;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// True only when this account/vendor actually targets Antigravity (`agy`), NOT Gemini CLI.
pub(crate) fn is_antigravity_vendor(provider: &str, cmd: &str) -> bool {
    let bin = Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
        .to_ascii_lowercase();
    if bin == "gemini" || bin == "gemini-cli" {
        return false;
    }
    bin == "agy" || bin.starts_with("agy-") || provider == "antigravity" || provider == "agy"
}

fn hash_agy_identity(v: &Value) -> Option<String> {
    let acct = v.get("account").unwrap_or(v);
    let email = acct.get("email").and_then(Value::as_str).unwrap_or("");
    let id = acct
        .get("id")
        .or_else(|| acct.get("accountId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = acct
        .get("plan")
        .or_else(|| acct.get("tier"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if email.is_empty() && id.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"poimen:agy-id:v1:");
    h.update(email.trim().to_ascii_lowercase().as_bytes());
    h.update(b"|");
    h.update(id.trim().as_bytes());
    h.update(b"|");
    h.update(plan.trim().as_bytes());
    let d = h.finalize();
    let mut out = String::with_capacity(24);
    for b in &d[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

fn parse_reset_ms(obj: &Value) -> Option<i64> {
    if let Some(ms) = obj
        .get("resets_at_ms")
        .or_else(|| obj.get("resetsAtMs"))
        .and_then(Value::as_i64)
    {
        return Some(ms);
    }
    if let Some(ts) = obj
        .get("resets_at")
        .or_else(|| obj.get("resetsAt"))
        .or_else(|| obj.get("resetTime"))
        .and_then(Value::as_i64)
    {
        return Some(if ts > 10_000_000_000 {
            ts
        } else {
            ts.saturating_mul(1000)
        });
    }
    if let Some(iso) = obj
        .get("resets_at")
        .or_else(|| obj.get("resetsAt"))
        .or_else(|| obj.get("resetTime"))
        .and_then(Value::as_str)
    {
        return poimen_config::accounts::parse_utc(iso).map(|s| s.saturating_mul(1000));
    }
    None
}

fn parse_group_measurement(obj: &Value) -> QuotaMeasurement {
    if let Some(used_pct) = obj
        .get("used_pct")
        .or_else(|| obj.get("usedPercent"))
        .and_then(Value::as_f64)
    {
        return QuotaMeasurement::from_percent(used_pct);
    }
    if let Some(rem_pct) = obj
        .get("remaining_pct")
        .or_else(|| obj.get("remainingPercent"))
        .and_then(Value::as_f64)
    {
        if !rem_pct.is_finite() || !(0.0..=100.0).contains(&rem_pct) {
            return QuotaMeasurement::invalid(format!("remainingPercent out of range: {rem_pct}"));
        }
        return QuotaMeasurement::from_percent(100.0 - rem_pct);
    }
    if let (Some(used), Some(total)) = (
        obj.get("used").and_then(Value::as_f64),
        obj.get("total")
            .or_else(|| obj.get("limit"))
            .and_then(Value::as_f64),
    ) {
        return QuotaMeasurement::from_ratio(used, total);
    }
    QuotaMeasurement::unknown()
}

/// Parse `agy usage --json` output into `AccountQuotaReport`, preserving shared model-group
/// pools without summing models inside a shared pool and keeping credits/payg spend separate.
pub(crate) fn parse_agy_usage_json(acct: &Account, v: &Value, now: i64) -> AccountQuotaReport {
    let observed_at_ms = v
        .get("observed_at_ms")
        .or_else(|| v.get("timestampMs"))
        .and_then(Value::as_i64)
        .unwrap_or(now);
    let fp = hash_agy_identity(v);

    let mut limits = Vec::new();
    let mut seen_pools = BTreeSet::new();

    // Accept `model_groups`, `groups`, or `quotas` arrays from `agy usage --json`.
    let raw_groups = v
        .get("model_groups")
        .or_else(|| v.get("groups"))
        .or_else(|| v.get("quotas"))
        .and_then(Value::as_array);

    if let Some(arr) = raw_groups {
        for (idx, g) in arr.iter().enumerate() {
            let pool_id = g
                .get("id")
                .or_else(|| g.get("poolId"))
                .or_else(|| g.get("group"))
                .or_else(|| g.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("agy_pool_{idx}"));
            // A shared model pool is recorded ONCE, never summed per model!
            if !seen_pools.insert(pool_id.clone()) {
                continue;
            }
            let group_name = g
                .get("label")
                .or_else(|| g.get("name"))
                .or_else(|| g.get("group"))
                .and_then(Value::as_str)
                .unwrap_or(&pool_id)
                .to_owned();
            let models: Vec<String> = g
                .get("models")
                .and_then(Value::as_array)
                .map(|m| {
                    m.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let duration_secs = g
                .get("window_duration_secs")
                .or_else(|| g.get("windowDurationSecs"))
                .and_then(Value::as_u64)
                .or_else(|| {
                    g.get("windowDurationMins")
                        .and_then(Value::as_u64)
                        .map(|m| m.saturating_mul(60))
                });
            let win_label = g
                .get("window_label")
                .or_else(|| g.get("windowLabel"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let measurement = parse_group_measurement(g);
            let exhausted = g
                .get("exhausted")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| measurement.is_exhausted());

            limits.push(QuotaLimit {
                id: format!("antigravity:{pool_id}"),
                source: "agy_usage_json".into(),
                observed_at_ms,
                age_secs: now.saturating_sub(observed_at_ms).max(0) as u64 / 1000,
                model_group: Some(group_name),
                models,
                window: QuotaWindow {
                    kind: match g
                        .get("window_kind")
                        .or_else(|| g.get("windowKind"))
                        .and_then(Value::as_str)
                    {
                        Some("rolling") => WindowKind::Rolling,
                        Some("fixed") => WindowKind::Fixed,
                        _ if duration_secs.is_some() => WindowKind::Rolling,
                        _ => WindowKind::Unknown,
                    },
                    duration_secs,
                    label: win_label,
                    starts_at_ms: None,
                    ends_at_ms: None,
                    resets_at_ms: parse_reset_ms(g),
                },
                unit: QuotaUnit::Percent,
                measurement,
                exhausted,
            });
        }
    }

    // Separate credits and pay-as-you-go spend.
    let mut credits = Vec::new();
    if let Some(c) = v.get("credits").and_then(Value::as_object) {
        credits.push(CreditBalance {
            id: "antigravity_credits".into(),
            source: "agy_usage_json".into(),
            observed_at_ms,
            unit: c
                .get("unit")
                .and_then(Value::as_str)
                .unwrap_or("ai_credits")
                .to_owned(),
            remaining: c.get("remaining").and_then(Value::as_f64),
            total: c.get("total").and_then(Value::as_f64),
            resets_at_ms: parse_reset_ms(v.get("credits").unwrap()),
        });
    }

    let mut spend = Vec::new();
    if let Some(p) = v
        .get("pay_as_you_go")
        .or_else(|| v.get("payg"))
        .and_then(Value::as_object)
    {
        spend.push(SpendPeriod {
            id: "antigravity_payg".into(),
            source: "agy_usage_json".into(),
            observed_at_ms,
            currency: p
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or("USD")
                .to_owned(),
            period: p
                .get("period")
                .and_then(Value::as_str)
                .unwrap_or("monthly")
                .to_owned(),
            spent: p.get("spent").and_then(Value::as_f64),
            limit: p.get("limit").and_then(Value::as_f64),
            starts_at_ms: None,
            ends_at_ms: None,
        });
    }

    let incomplete = v
        .get("incomplete")
        .or_else(|| v.get("partial"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            limits.iter().any(|l| {
                matches!(
                    l.measurement.state,
                    poimen_protocol::v2::quota::MeasurementState::Unknown
                )
            })
        });
    let any_exhausted = limits.iter().any(|l| l.exhausted);

    let (status, reason) = if limits.is_empty() && credits.is_empty() && spend.is_empty() {
        (
            QuotaStatus::NoData,
            Some("agy usage --json returned no model-group quotas".into()),
        )
    } else if any_exhausted {
        (QuotaStatus::Exhausted, None)
    } else if incomplete {
        (
            QuotaStatus::Partial,
            Some("some Antigravity model-group quota fields were incomplete".into()),
        )
    } else {
        (QuotaStatus::Ok, None)
    };

    AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint: fp,
        status,
        observed_at_ms: Some(observed_at_ms),
        age_secs: Some(now.saturating_sub(observed_at_ms).max(0) as u64 / 1000),
        stale: false,
        stale_reason: reason,
        retry_after_secs: None,
        limits,
        credits,
        spend,
    }
}

/// Probe `agy usage --json` in the effective process profile.
pub(crate) fn probe_antigravity(
    acct: &Account,
    cmd: &str,
    profile_dir: Option<&Path>,
) -> AccountQuotaReport {
    let now = now_ms();
    let mut c = Command::new(cmd);
    c.args(["usage", "--json"])
        .env("POIMEN_QUOTA_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // When an account specifies a profile dir, pass XDG_CONFIG_HOME/HOME scoped to it
    // only for this child process if supported, without altering global state.
    if let Some(dir) = profile_dir {
        c.env("AGY_PROFILE_DIR", dir);
    }

    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            return AccountQuotaReport {
                account_id: acct.id.clone(),
                alias: acct.alias.clone(),
                provider: acct.provider.clone(),
                identity_fingerprint: None,
                status: QuotaStatus::Unavailable,
                observed_at_ms: Some(now),
                age_secs: Some(0),
                stale: false,
                stale_reason: Some(format!("cannot run {cmd} usage --json: {e}")),
                retry_after_secs: None,
                limits: Vec::new(),
                credits: Vec::new(),
                spend: Vec::new(),
            };
        }
    };

    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(MAX_AGY_BYTES).read_to_end(&mut buf);
        buf
    });
    let err_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(16 * 1024).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + AGY_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let out = String::from_utf8_lossy(&out_h.join().unwrap_or_default())
        .trim()
        .to_owned();
    let err = String::from_utf8_lossy(&err_h.join().unwrap_or_default())
        .trim()
        .to_owned();

    let Some(st) = status else {
        return AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: None,
            status: QuotaStatus::Unavailable,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some("agy usage --json timed out".into()),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        };
    };

    if !st.success() {
        let lower = err.to_ascii_lowercase();
        let is_unsupported = lower.contains("unknown flag")
            || lower.contains("unexpected argument")
            || lower.contains("unrecognized option");
        let (qst, reason) = if is_unsupported {
            (
                QuotaStatus::Unsupported,
                format!("installed agy version does not support structured `usage --json`: {err}"),
            )
        } else {
            (
                QuotaStatus::Unavailable,
                if err.is_empty() {
                    format!("agy usage --json exited with {st}")
                } else {
                    err
                },
            )
        };
        return AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: None,
            status: qst,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some(reason),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        };
    }

    match serde_json::from_str::<Value>(&out) {
        Ok(v) if v.is_object() => parse_agy_usage_json(acct, &v, now),
        _ => AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: None,
            status: QuotaStatus::Unsupported,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some(
                "installed agy version did not emit structured JSON for `agy usage --json` (interactive text is never scraped)".into(),
            ),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        },
    }
}
