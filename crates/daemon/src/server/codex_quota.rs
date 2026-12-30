//! Codex (`CODEX_HOME`) profile isolation and ephemeral App Server rate-limit
//! adapter (`account/rateLimits/read` & `account/rateLimits/updated`) (#478).
//!
//! - Uses per-process `CODEX_HOME` only (never mutates global env or reads auth files).
//! - Spawns `codex app-server` ephemerally on demand and exits cleanly after reading
//!   (zero permanent background processes for inactive accounts).
//! - Preserves each `limitId`, `primary` and `secondary` window, `usedPercent`,
//!   `windowDurationMins`, and `resetsAt` without assuming `primary` is always 5h.
//! - Deduplicates global + per-group views so shared limits are never double-counted.
//! - Keeps ChatGPT plan limits, credits, and API spend strictly separate from ACP context %.

use poimen_config::accounts::{Access, Account};
use poimen_protocol::v2::quota::{
    AccountQuotaReport, CreditBalance, QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit,
    QuotaWindow, SpendPeriod, WindowKind,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(12);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn hash_codex_identity(account_obj: &Value) -> Option<String> {
    let email = account_obj
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = account_obj
        .get("planType")
        .or_else(|| account_obj.get("plan_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let acct_id = account_obj
        .get("accountId")
        .or_else(|| account_obj.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if email.is_empty() && acct_id.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"poimen:codex-id:v1:");
    h.update(email.trim().to_ascii_lowercase().as_bytes());
    h.update(b"|");
    h.update(acct_id.trim().as_bytes());
    h.update(b"|");
    h.update(plan.trim().as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

fn duration_label(mins: u64) -> String {
    if mins == 0 {
        return "unknown".into();
    }
    if mins.is_multiple_of(10_080) {
        format!("{}w", mins / 10_080)
    } else if mins.is_multiple_of(1_440) {
        format!("{}d", mins / 1_440)
    } else if mins.is_multiple_of(60) {
        format!("{}h", mins / 60)
    } else {
        format!("{mins}m")
    }
}

fn parse_reset_ms(win: &Value) -> Option<i64> {
    if let Some(ms) = win
        .get("resetsAtMs")
        .or_else(|| win.get("resets_at_ms"))
        .and_then(Value::as_i64)
    {
        return Some(ms);
    }
    if let Some(ts) = win
        .get("resetsAt")
        .or_else(|| win.get("resets_at"))
        .and_then(Value::as_i64)
    {
        return Some(if ts > 10_000_000_000 {
            ts
        } else {
            ts.saturating_mul(1000)
        });
    }
    if let Some(iso) = win
        .get("resetsAt")
        .or_else(|| win.get("resets_at"))
        .and_then(Value::as_str)
    {
        return poimen_config::accounts::parse_utc(iso).map(|s| s.saturating_mul(1000));
    }
    None
}

struct WindowContext<'a> {
    limit_id: &'a str,
    model_group: Option<&'a str>,
    models: &'a [String],
    observed_at_ms: i64,
    now: i64,
}

fn push_window_limit(
    out: &mut Vec<QuotaLimit>,
    seen: &mut BTreeSet<String>,
    ctx: &WindowContext<'_>,
    slot_name: &str,
    win: &Value,
) {
    if win.is_null() || !win.is_object() {
        return;
    }
    let mins = win
        .get("windowDurationMins")
        .or_else(|| win.get("window_duration_mins"))
        .and_then(Value::as_u64);
    let duration_secs = mins.filter(|m| *m > 0).map(|m| m.saturating_mul(60));
    // Never assume primary == 5h: label strictly from reported windowDurationMins (or slot).
    let label = mins
        .filter(|m| *m > 0)
        .map(duration_label)
        .unwrap_or_else(|| slot_name.to_owned());
    let key = format!("{}:{slot_name}", ctx.limit_id);
    if !seen.insert(key.clone()) {
        return;
    }
    let pct = win
        .get("usedPercent")
        .or_else(|| win.get("used_percent"))
        .and_then(Value::as_f64);
    let measurement = match pct {
        Some(p) => QuotaMeasurement::from_percent(p),
        None => QuotaMeasurement::unknown(),
    };
    let exhausted = measurement.is_exhausted();
    out.push(QuotaLimit {
        id: key,
        source: "codex_app_server".into(),
        observed_at_ms: ctx.observed_at_ms,
        age_secs: ctx.now.saturating_sub(ctx.observed_at_ms).max(0) as u64 / 1000,
        model_group: ctx.model_group.map(str::to_owned),
        models: ctx.models.to_vec(),
        window: QuotaWindow {
            kind: if duration_secs.is_some() {
                WindowKind::Rolling
            } else {
                WindowKind::Unknown
            },
            duration_secs,
            label: Some(label),
            starts_at_ms: None,
            ends_at_ms: None,
            resets_at_ms: parse_reset_ms(win),
        },
        unit: QuotaUnit::Percent,
        measurement,
        exhausted,
    });
}

fn parse_rate_limit_entry(
    out: &mut Vec<QuotaLimit>,
    seen: &mut BTreeSet<String>,
    fallback_id: &str,
    entry: &Value,
    observed_at_ms: i64,
    now: i64,
) {
    let limit_id = entry
        .get("limitId")
        .or_else(|| entry.get("limit_id"))
        .and_then(Value::as_str)
        .unwrap_or(fallback_id);
    let model_group = entry
        .get("limitName")
        .or_else(|| entry.get("modelGroup"))
        .or_else(|| entry.get("model_group"))
        .and_then(Value::as_str);
    let models: Vec<String> = entry
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let ctx = WindowContext {
        limit_id,
        model_group,
        models: &models,
        observed_at_ms,
        now,
    };
    if let Some(p) = entry.get("primary") {
        push_window_limit(out, seen, &ctx, "primary", p);
    }
    if let Some(s) = entry.get("secondary") {
        push_window_limit(out, seen, &ctx, "secondary", s);
    }
}

/// Parse a Codex App Server `account/rateLimits/read` result OR an
/// `account/rateLimits/updated` notification payload into `AccountQuotaReport`.
pub(crate) fn parse_codex_rate_limits_payload(
    acct: &Account,
    payload: &Value,
    identity_fingerprint: Option<String>,
    now: i64,
) -> AccountQuotaReport {
    let observed_at_ms = payload
        .get("observedAtMs")
        .or_else(|| payload.get("observed_at_ms"))
        .and_then(Value::as_i64)
        .unwrap_or(now);

    let mut limits = Vec::new();
    let mut seen = BTreeSet::new();

    // Parse per-limit map first (or single global rateLimits) with deduplication by limitId
    // so having both global `rateLimits` and `rateLimitsByLimitId` never double-counts!
    if let Some(by_id) = payload
        .get("rateLimitsByLimitId")
        .or_else(|| payload.get("rate_limits_by_limit_id"))
        .and_then(Value::as_object)
    {
        for (id, entry) in by_id {
            parse_rate_limit_entry(&mut limits, &mut seen, id, entry, observed_at_ms, now);
        }
    }
    if let Some(single) = payload
        .get("rateLimits")
        .or_else(|| payload.get("rate_limits"))
        && single.is_object()
    {
        parse_rate_limit_entry(
            &mut limits,
            &mut seen,
            "default",
            single,
            observed_at_ms,
            now,
        );
    }
    // Also handle notification params carrying `primary`/`secondary` directly.
    if limits.is_empty() && (payload.get("primary").is_some() || payload.get("secondary").is_some())
    {
        parse_rate_limit_entry(
            &mut limits,
            &mut seen,
            "default",
            payload,
            observed_at_ms,
            now,
        );
    }

    // Separate credits from ChatGPT subscription limits.
    let mut credits = Vec::new();
    let credit_src = payload
        .get("rateLimits")
        .and_then(|r| r.get("credits"))
        .or_else(|| payload.get("credits"));
    if let Some(c) = credit_src.and_then(Value::as_object) {
        let balance = c.get("balance").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });
        let has_credits = c
            .get("hasCredits")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if balance.is_some() || has_credits {
            credits.push(CreditBalance {
                id: "codex_credits".into(),
                source: "codex_app_server".into(),
                observed_at_ms,
                unit: "credits".into(),
                remaining: balance,
                total: c.get("total").and_then(Value::as_f64),
                resets_at_ms: None,
            });
        }
    }

    // Separate API spend when present.
    let mut spend = Vec::new();
    if let Some(s) = payload
        .get("apiSpend")
        .or_else(|| payload.get("api_spend"))
        .and_then(Value::as_object)
    {
        spend.push(SpendPeriod {
            id: "codex_api_spend".into(),
            source: "codex_app_server".into(),
            observed_at_ms,
            currency: s
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or("USD")
                .to_owned(),
            period: s
                .get("period")
                .and_then(Value::as_str)
                .unwrap_or("monthly")
                .to_owned(),
            spent: s.get("spent").and_then(Value::as_f64),
            limit: s.get("limit").and_then(Value::as_f64),
            starts_at_ms: None,
            ends_at_ms: None,
        });
    }

    let is_api_only = acct.access == Access::ApiKey
        || payload
            .get("planType")
            .or_else(|| payload.get("plan_type"))
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("api_key"));

    let any_exhausted = limits.iter().any(|l| l.exhausted);
    let partial = payload
        .get("partial")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (status, reason) = if is_api_only && limits.is_empty() {
        (
            if spend.is_empty() {
                QuotaStatus::Unsupported
            } else {
                QuotaStatus::Ok
            },
            Some("Codex API key account does not expose ChatGPT subscription rate limits".into()),
        )
    } else if limits.is_empty() && credits.is_empty() && spend.is_empty() {
        (
            QuotaStatus::NoData,
            Some("no Codex rate limits reported".into()),
        )
    } else if any_exhausted {
        (QuotaStatus::Exhausted, None)
    } else if partial {
        (
            QuotaStatus::Partial,
            payload
                .get("partialReason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    } else {
        (QuotaStatus::Ok, None)
    };

    AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint,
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

/// Ephemerally query `codex app-server` over stdio JSON-RPC 2.0 (`initialize`,
/// `account/read`, `account/rateLimits/read`, plus any `account/rateLimits/updated`
/// notification arriving before shutdown) using isolated `CODEX_HOME`.
/// Returns `None` if `codex app-server` is unsupported by the configured binary.
pub(crate) fn try_probe_codex(
    acct: &Account,
    cmd: &str,
    profile_dir: Option<&Path>,
) -> Option<AccountQuotaReport> {
    let mut proc_cmd = Command::new(cmd);
    proc_cmd
        .arg("app-server")
        .env_remove("CODEX_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = profile_dir {
        proc_cmd.env("CODEX_HOME", dir);
    }
    let mut child = proc_cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    // Send initialize, account/read, and account/rateLimits/read then close stdin so
    // the ephemeral app-server exits promptly after answering.
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"poimen","version":"0.0.0"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"account/read","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"account/rateLimits/read","params":{}}),
    ];
    for req in &requests {
        if writeln!(stdin, "{req}").is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    let _ = stdin.flush();
    drop(stdin);

    let reader_handle = std::thread::spawn(move || {
        let mut lines = Vec::new();
        let reader = BufReader::new(stdout);
        for line in reader.lines().take(64) {
            let Ok(l) = line else { break };
            if !l.trim().is_empty() {
                lines.push(l);
            }
        }
        lines
    });

    let deadline = Instant::now() + APP_SERVER_TIMEOUT;
    let exited = loop {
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
    let lines = reader_handle.join().unwrap_or_default();
    if exited.is_none() || lines.is_empty() {
        return None;
    }

    let mut init_ok = false;
    let mut account_obj: Option<Value> = None;
    let mut rate_limits_result: Option<Value> = None;
    let mut rate_limits_updated: Option<Value> = None;
    let mut rate_limits_error: Option<String> = None;

    for l in &lines {
        let Ok(v) = serde_json::from_str::<Value>(l) else {
            continue;
        };
        if v.get("method").and_then(Value::as_str) == Some("account/rateLimits/updated") {
            if let Some(params) = v.get("params") {
                rate_limits_updated = Some(params.clone());
            }
            continue;
        }
        match v.get("id").and_then(Value::as_u64) {
            Some(1) => {
                if v.get("result").is_some() {
                    init_ok = true;
                }
            }
            Some(2) => {
                if let Some(res) = v.get("result") {
                    account_obj = Some(res.get("account").cloned().unwrap_or_else(|| res.clone()));
                }
            }
            Some(3) => {
                if let Some(res) = v.get("result") {
                    rate_limits_result = Some(res.clone());
                } else if let Some(err) = v.get("error") {
                    rate_limits_error = err
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            _ => {}
        }
    }

    if !init_ok && rate_limits_result.is_none() && rate_limits_updated.is_none() {
        return None;
    }

    let now = now_ms();
    // Differentiate an authenticated account from a logged-out config directory!
    if let Some(acc) = &account_obj {
        let logged_in = acc
            .get("loggedIn")
            .or_else(|| acc.get("authenticated"))
            .and_then(Value::as_bool)
            .unwrap_or(!acc.is_null());
        if !logged_in {
            return Some(AccountQuotaReport {
                account_id: acct.id.clone(),
                alias: acct.alias.clone(),
                provider: acct.provider.clone(),
                identity_fingerprint: None,
                status: QuotaStatus::Unavailable,
                observed_at_ms: Some(now),
                age_secs: Some(0),
                stale: false,
                stale_reason: Some(format!(
                    "Codex profile {:?} is not logged in; run `poimen account login {}`",
                    acct.alias, acct.alias
                )),
                retry_after_secs: None,
                limits: Vec::new(),
                credits: Vec::new(),
                spend: Vec::new(),
            });
        }
    }

    let fp = account_obj.as_ref().and_then(hash_codex_identity);

    // Prefer freshest `account/rateLimits/updated` notification if one arrived after read.
    if let Some(payload) = rate_limits_updated.or(rate_limits_result) {
        return Some(parse_codex_rate_limits_payload(acct, &payload, fp, now));
    }

    Some(AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint: fp,
        status: QuotaStatus::Unsupported,
        observed_at_ms: Some(now),
        age_secs: Some(0),
        stale: false,
        stale_reason: Some(
            rate_limits_error
                .unwrap_or_else(|| "Codex account does not support rate limit queries".into()),
        ),
        retry_after_secs: None,
        limits: Vec::new(),
        credits: Vec::new(),
        spend: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(alias: &str) -> Account {
        Account {
            id: format!("id-{alias}"),
            provider: "codex".into(),
            alias: alias.into(),
            access: Access::Subscription,
            profile: None,
            default: true,
            unlinked_ms: None,
            workspaces: vec![],
            authorized_peers: vec![],
        }
    }

    #[test]
    fn dedups_global_and_grouped_limits_and_never_assumes_primary_is_5h() {
        let payload = json!({
            "observedAtMs": 1_800_000_000_000i64,
            "rateLimits": {
                "limitId": "chatgpt-core",
                "limitName": "GPT-5",
                "models": ["gpt-5", "gpt-5-codex"],
                "primary": {"usedPercent": 15.0, "windowDurationMins": 180, "resetsAt": 1_800_010_800i64},
                "secondary": {"usedPercent": 40.0, "windowDurationMins": 10080, "resetsAt": 1_800_604_800i64},
                "credits": {"hasCredits": true, "balance": "12.50"}
            },
            "rateLimitsByLimitId": {
                "chatgpt-core": {
                    "limitId": "chatgpt-core",
                    "limitName": "GPT-5",
                    "models": ["gpt-5", "gpt-5-codex"],
                    "primary": {"usedPercent": 15.0, "windowDurationMins": 180, "resetsAt": 1_800_010_800i64},
                    "secondary": {"usedPercent": 40.0, "windowDurationMins": 10080, "resetsAt": 1_800_604_800i64}
                },
                "spark-group": {
                    "limitId": "spark-group",
                    "limitName": "Spark",
                    "models": ["codex-mini"],
                    "primary": {"usedPercent": 60.0, "windowDurationMins": 1440, "resetsAt": 1_800_086_400i64}
                }
            }
        });
        let rep = parse_codex_rate_limits_payload(
            &acct("team"),
            &payload,
            Some("fp1".into()),
            1_800_000_005_000,
        );
        // 3 limits total (chatgpt-core primary+secondary ONCE + spark-group primary), NOT 5!
        assert_eq!(rep.limits.len(), 3);
        let p = rep
            .limits
            .iter()
            .find(|l| l.id == "chatgpt-core:primary")
            .unwrap();
        assert_eq!(p.window.duration_secs, Some(180 * 60));
        assert_eq!(p.window.label.as_deref(), Some("3h")); // Not hardcoded 5h!
        assert_eq!(p.measurement.used_pct, Some(15.0));
        assert_eq!(rep.credits.len(), 1);
        assert_eq!(rep.credits[0].remaining, Some(12.5));
    }
}
