//! Claude Code profile isolation, identity verification and official statusline
//! 5-hour / 7-day quota adapter (#477).
//!
//! - Uses per-process `CLAUDE_CONFIG_DIR` only (never mutates global env or reads raw secrets).
//! - Verifies effective identity via `claude auth status --json` and computes a non-reversible
//!   SHA-256 fingerprint (never stores or prints emails/tokens).
//! - Consumes structured official statusline fields (`rate_limits.five_hour`,
//!   `rate_limits.seven_day`, separate monetary `extra_usage` / `cost`) without ever
//!   scraping terminal text or sending a billable prompt.
//! - Keeps 5-hour quota visible when 7-day is absent (`status: partial`), separates
//!   API-key spend from subscription plan percentages, and blocks attribution when the
//!   effective identity does not match or the profile is logged out.

use poimen_config::accounts::{Access, Account};
use poimen_protocol::v2::quota::{
    AccountQuotaReport, QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit, QuotaWindow,
    SpendPeriod, WindowKind,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STATUSLINE_SNAPSHOT_FILE: &str = "poimen-statusline.json";
pub const STATUSLINE_BACKUP_FILE: &str = "poimen-statusline.prev.json";
pub const STATUSLINE_BRIDGE_SCRIPT: &str = "poimen-statusline-bridge.sh";

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AUTH_BYTES: u64 = 64 * 1024;
const FIVE_HOUR_SECS: u64 = 5 * 3600;
const SEVEN_DAY_SECS: u64 = 7 * 86_400;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Debug)]
pub(crate) enum ClaudeAuthProbe {
    Auth(ClaudeAuthIdentity),
    GenericQuotaJson(Value),
    EmptyNoData,
    Failed {
        reason: String,
        retry_after_secs: Option<u64>,
    },
    UnsupportedSubcommand,
}

#[derive(Debug)]
pub(crate) enum ClaudeProbeOutcome {
    Report(Box<AccountQuotaReport>),
    GenericQuotaJson(Value),
    Failed {
        reason: String,
        retry_after_secs: Option<u64>,
    },
    Fallback,
}

fn hash_identity(email: &str, org: &str, method: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"poimen:claude-id:v1:");
    h.update(email.trim().to_ascii_lowercase().as_bytes());
    h.update(b"|");
    h.update(org.trim().as_bytes());
    h.update(b"|");
    h.update(method.trim().as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) struct ClaudeAuthIdentity {
    pub logged_in: bool,
    pub auth_method: String,
    pub fingerprint: Option<String>,
}

/// Probe `claude auth status --json` with per-process `CLAUDE_CONFIG_DIR` isolation.
/// Distinguishes Claude's `auth status --json` payload (`loggedIn`) from generic
/// `usage --json` test doubles so the binary is never spawned twice unnecessarily.
pub(crate) fn probe_claude_auth(cmd: &str, profile_dir: Option<&Path>) -> ClaudeAuthProbe {
    let mut c = Command::new(cmd);
    c.args(["auth", "status", "--json"])
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = profile_dir {
        c.env("CLAUDE_CONFIG_DIR", dir);
    }
    let Ok(mut child) = c.spawn() else {
        return ClaudeAuthProbe::UnsupportedSubcommand;
    };
    let Some(mut stdout) = child.stdout.take() else {
        return ClaudeAuthProbe::UnsupportedSubcommand;
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(MAX_AUTH_BYTES).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + AUTH_TIMEOUT;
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
    let raw = reader.join().unwrap_or_default();
    let Some(st) = status else {
        return ClaudeAuthProbe::Failed {
            reason: format!("{cmd} auth status timed out"),
            retry_after_secs: None,
        };
    };
    let trimmed = String::from_utf8_lossy(&raw).trim().to_owned();
    if !st.success() {
        if let Ok(v) = serde_json::from_str::<Value>(&trimmed)
            && (v.get("retry_after_secs").is_some()
                || v.get("error").is_some()
                || v.get("message").is_some())
        {
            return ClaudeAuthProbe::Failed {
                reason: v
                    .get("error")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .unwrap_or("provider quota probe failed")
                    .to_owned(),
                retry_after_secs: v.get("retry_after_secs").and_then(Value::as_u64),
            };
        }
        return ClaudeAuthProbe::UnsupportedSubcommand;
    }
    if trimmed.is_empty() {
        return ClaudeAuthProbe::EmptyNoData;
    }
    let Ok(v) = serde_json::from_str::<Value>(&trimmed) else {
        return ClaudeAuthProbe::UnsupportedSubcommand;
    };
    let Some(logged_in) = v.get("loggedIn").and_then(Value::as_bool) else {
        return ClaudeAuthProbe::GenericQuotaJson(v);
    };
    let auth_method = v
        .get("authMethod")
        .and_then(Value::as_str)
        .unwrap_or(if logged_in { "subscription" } else { "none" })
        .to_owned();
    let email = v.get("email").and_then(Value::as_str).unwrap_or("");
    let org = v.get("orgId").and_then(Value::as_str).unwrap_or("");
    let fingerprint = if logged_in && (!email.is_empty() || !org.is_empty()) {
        Some(hash_identity(email, org, &auth_method))
    } else if logged_in {
        v.get("accountId")
            .and_then(Value::as_str)
            .map(|id| hash_identity(id, org, &auth_method))
    } else {
        None
    };
    ClaudeAuthProbe::Auth(ClaudeAuthIdentity {
        logged_in,
        auth_method,
        fingerprint,
    })
}

fn parse_reset_ms(v: &Value) -> Option<i64> {
    if let Some(ms) = v.get("resets_at_ms").and_then(Value::as_i64) {
        return Some(ms);
    }
    if let Some(secs) = v.get("resets_at").and_then(Value::as_i64) {
        // Distinguish seconds vs milliseconds cleanly.
        return Some(if secs > 10_000_000_000 {
            secs
        } else {
            secs.saturating_mul(1000)
        });
    }
    if let Some(iso) = v.get("resets_at").and_then(Value::as_str) {
        return poimen_config::accounts::parse_utc(iso).map(|s| s.saturating_mul(1000));
    }
    None
}

fn parse_rate_limit_window(
    id: &str,
    label: &str,
    duration_secs: u64,
    kind: WindowKind,
    obj: &Value,
    observed_at_ms: i64,
    now: i64,
) -> Option<QuotaLimit> {
    if obj.is_null() || !obj.is_object() {
        return None;
    }
    let pct = obj
        .get("used_percentage")
        .or_else(|| obj.get("used_pct"))
        .or_else(|| obj.get("utilization"))
        .and_then(Value::as_f64);
    let measurement = match pct {
        Some(p) => QuotaMeasurement::from_percent(p),
        None => QuotaMeasurement::unknown(),
    };
    let exhausted = measurement.is_exhausted();
    Some(QuotaLimit {
        id: id.into(),
        source: "claude_statusline".into(),
        observed_at_ms,
        age_secs: now.saturating_sub(observed_at_ms).max(0) as u64 / 1000,
        model_group: None,
        models: Vec::new(),
        window: QuotaWindow {
            kind,
            duration_secs: Some(duration_secs),
            label: Some(label.into()),
            starts_at_ms: None,
            ends_at_ms: None,
            resets_at_ms: parse_reset_ms(obj),
        },
        unit: QuotaUnit::Percent,
        measurement,
        exhausted,
    })
}

/// Try probing a registered `claude` account using official `claude auth status --json`
/// and `<profile>/poimen-statusline.json`.
pub(crate) fn try_probe_claude(
    acct: &Account,
    cmd: &str,
    profile_dir: Option<&Path>,
) -> ClaudeProbeOutcome {
    let snapshot_path = profile_dir.map(|d| d.join(STATUSLINE_SNAPSHOT_FILE));
    let has_snapshot = snapshot_path.as_ref().is_some_and(|p| p.is_file());
    let auth = match probe_claude_auth(cmd, profile_dir) {
        ClaudeAuthProbe::Auth(id) => Some(id),
        ClaudeAuthProbe::GenericQuotaJson(v) if !has_snapshot => {
            return ClaudeProbeOutcome::GenericQuotaJson(v);
        }
        ClaudeAuthProbe::EmptyNoData if !has_snapshot => {
            return ClaudeProbeOutcome::Report(Box::new(AccountQuotaReport {
                account_id: acct.id.clone(),
                alias: acct.alias.clone(),
                provider: acct.provider.clone(),
                identity_fingerprint: None,
                status: QuotaStatus::NoData,
                observed_at_ms: None,
                age_secs: None,
                stale: false,
                stale_reason: None,
                retry_after_secs: None,
                limits: Vec::new(),
                credits: Vec::new(),
                spend: Vec::new(),
            }));
        }
        ClaudeAuthProbe::Failed {
            reason,
            retry_after_secs,
        } if !has_snapshot => {
            return ClaudeProbeOutcome::Failed {
                reason,
                retry_after_secs,
            };
        }
        ClaudeAuthProbe::UnsupportedSubcommand if !has_snapshot => {
            return ClaudeProbeOutcome::Fallback;
        }
        _ => None,
    };

    let now = now_ms();
    // 1. If auth probe ran and reports logged out, block attribution and suggest re-login.
    if let Some(id) = &auth
        && !id.logged_in
    {
        return ClaudeProbeOutcome::Report(Box::new(AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: None,
            status: QuotaStatus::Unavailable,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some(format!(
                "Claude profile {:?} is not logged in; run `poimen account login {}`",
                acct.alias, acct.alias
            )),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        }));
    }

    let auth_fp = auth.as_ref().and_then(|a| a.fingerprint.clone());
    let is_api_key = acct.access == Access::ApiKey
        || auth
            .as_ref()
            .is_some_and(|a| a.auth_method.eq_ignore_ascii_case("api_key"));

    // 2. Read structured statusline snapshot if present. Never send a billable prompt to get one.
    let raw_snapshot = snapshot_path
        .as_ref()
        .filter(|p| p.is_file())
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());

    let Some(snap) = raw_snapshot else {
        let missing_msg = if is_api_key {
            "API key account: subscription plan quota does not apply; monetary spend appears after structured responses"
        } else {
            "no Claude statusline reading yet (missing 5h and 7d limits until first response; Poimen never sends a paid message to probe)"
        };
        return ClaudeProbeOutcome::Report(Box::new(AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: auth_fp,
            status: QuotaStatus::NoData,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some(missing_msg.into()),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        }));
    };

    // 3. Verify identity attribution: if snapshot carries a fingerprint that disagrees
    //    with the effective `claude auth status --json` identity, refuse attribution!
    let snap_fp = snap
        .get("identity_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let (Some(eff), Some(rec)) = (&auth_fp, &snap_fp)
        && eff != rec
    {
        return ClaudeProbeOutcome::Report(Box::new(AccountQuotaReport {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            identity_fingerprint: auth_fp,
            status: QuotaStatus::Unavailable,
            observed_at_ms: Some(now),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some(format!(
                "effective Claude identity does not match recorded profile {:?}; attribution blocked — re-authenticate with `poimen account login {}`",
                acct.alias, acct.alias
            )),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: Vec::new(),
        }));
    }

    let observed_at_ms = snap
        .get("observed_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(now);
    let mut limits = Vec::new();
    let mut missing_windows: Vec<&str> = Vec::new();

    // Never convert API-key monetary cost into subscription percentages!
    if !is_api_key {
        let rl = snap.get("rate_limits").unwrap_or(&Value::Null);
        match rl.get("five_hour").and_then(|w| {
            parse_rate_limit_window(
                "five_hour",
                "5h",
                FIVE_HOUR_SECS,
                WindowKind::Rolling,
                w,
                observed_at_ms,
                now,
            )
        }) {
            Some(lim) => limits.push(lim),
            None => missing_windows.push("5h"),
        }
        match rl.get("seven_day").and_then(|w| {
            parse_rate_limit_window(
                "seven_day",
                "7d",
                SEVEN_DAY_SECS,
                WindowKind::Rolling,
                w,
                observed_at_ms,
                now,
            )
        }) {
            Some(lim) => limits.push(lim),
            None => missing_windows.push("7d"),
        }
    }

    // Separate monetary spend / extra_usage from plan percentages.
    let mut spend = Vec::new();
    if let Some(extra) = snap.get("extra_usage").and_then(Value::as_object) {
        let spent = extra
            .get("used_usd")
            .or_else(|| extra.get("spent"))
            .and_then(Value::as_f64);
        let limit = extra
            .get("limit_usd")
            .or_else(|| extra.get("limit"))
            .and_then(Value::as_f64);
        if spent.is_some() || limit.is_some() {
            spend.push(SpendPeriod {
                id: "claude_extra_usage".into(),
                source: "claude_statusline".into(),
                observed_at_ms,
                currency: extra
                    .get("currency")
                    .and_then(Value::as_str)
                    .unwrap_or("USD")
                    .to_owned(),
                period: extra
                    .get("period")
                    .and_then(Value::as_str)
                    .unwrap_or("monthly")
                    .to_owned(),
                spent,
                limit,
                starts_at_ms: None,
                ends_at_ms: None,
            });
        }
    }
    if let Some(cost) = snap.get("cost").and_then(Value::as_object)
        && let Some(usd) = cost.get("total_cost_usd").and_then(Value::as_f64)
    {
        spend.push(SpendPeriod {
            id: "claude_session_cost".into(),
            source: "claude_statusline".into(),
            observed_at_ms,
            currency: "USD".into(),
            period: "session".into(),
            spent: Some(usd),
            limit: None,
            starts_at_ms: None,
            ends_at_ms: None,
        });
    }

    let any_exhausted = limits.iter().any(|l| l.exhausted);
    let (status, reason) = if is_api_key {
        if spend.is_empty() {
            (
                QuotaStatus::NoData,
                Some("API key account: no monetary spend recorded yet".into()),
            )
        } else {
            (QuotaStatus::Ok, None)
        }
    } else if limits.is_empty() {
        (
            QuotaStatus::NoData,
            Some("missing 5h and 7d rate_limits in Claude statusline snapshot".into()),
        )
    } else if any_exhausted {
        (QuotaStatus::Exhausted, None)
    } else if !missing_windows.is_empty() {
        (
            QuotaStatus::Partial,
            Some(format!(
                "missing Claude rate limit window(s): {}",
                missing_windows.join(", ")
            )),
        )
    } else {
        (QuotaStatus::Ok, None)
    };

    ClaudeProbeOutcome::Report(Box::new(AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint: auth_fp.or(snap_fp),
        status,
        observed_at_ms: Some(observed_at_ms),
        age_secs: Some(now.saturating_sub(observed_at_ms).max(0) as u64 / 1000),
        stale: false,
        stale_reason: reason,
        retry_after_secs: None,
        limits,
        credits: Vec::new(),
        spend,
    }))
}

/// Install an opt-in Claude Code `statusLine` bridge inside `profile_dir`, backing up
/// and chaining any existing user `statusLine` command while storing only structured
/// quota/spend fields in `poimen-statusline.json`.
pub fn install_statusline_bridge(profile_dir: &Path) -> std::io::Result<PathBuf> {
    let settings_path = profile_dir.join("settings.json");
    let backup_path = profile_dir.join(STATUSLINE_BACKUP_FILE);
    let bridge_path = profile_dir.join(STATUSLINE_BRIDGE_SCRIPT);
    let snap_path = profile_dir.join(STATUSLINE_SNAPSHOT_FILE);

    let mut settings: Value = if settings_path.is_file() {
        serde_json::from_str(&fs::read_to_string(&settings_path)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
    } else {
        json!({})
    };
    let obj = settings.as_object_mut().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "settings.json must be an object",
        )
    })?;

    // Preserve any existing user statusLine once in backup_path so install is idempotent.
    let existing_cmd: Option<String> = if backup_path.is_file() {
        serde_json::from_str::<Value>(&fs::read_to_string(&backup_path)?)
            .ok()
            .and_then(|v| v.get("command").and_then(Value::as_str).map(str::to_owned))
    } else if let Some(prev) = obj.get("statusLine").cloned() {
        fs::write(&backup_path, serde_json::to_string_pretty(&prev)?)?;
        fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600))?;
        prev.get("command")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        fs::write(&backup_path, "null")?;
        fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600))?;
        None
    };

    // Bridge script reads Claude Code statusline JSON on stdin, extracts ONLY
    // rate_limits/extra_usage/cost/observed_at_ms into poimen-statusline.json (0600),
    // and forwards the original stdin payload to the user's previous statusLine command.
    let forward_line = match existing_cmd {
        Some(prev_cmd) => format!(
            "printf '%s' \"$PAYLOAD\" | /bin/sh -c {}\n",
            shell_quote(&prev_cmd)
        ),
        None => String::new(),
    };
    let script = r#"#!/bin/sh
set -eu
PAYLOAD=$(cat)
printf '%s' "$PAYLOAD" | python3 -c '
import json, os, sys, time
snap_path = sys.argv[1]
data = json.loads(sys.stdin.read() or "{}")
out = {"observed_at_ms": int(time.time() * 1000)}
for k in ("rate_limits", "extra_usage", "cost", "identity_fingerprint"):
    if k in data:
        out[k] = data[k]
tmp = snap_path + ".tmp"
fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
with os.fdopen(fd, "w") as f:
    json.dump(out, f)
os.replace(tmp, snap_path)
' __SNAP__ 2>/dev/null || true
__FORWARD__"#
        .replace("__SNAP__", &shell_quote(&snap_path.display().to_string()))
        .replace("__FORWARD__", &forward_line);
    fs::write(&bridge_path, script)?;
    fs::set_permissions(&bridge_path, fs::Permissions::from_mode(0o700))?;

    obj.insert(
        "statusLine".into(),
        json!({
            "type": "command",
            "command": bridge_path.display().to_string(),
        }),
    );
    fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
    fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600))?;
    Ok(bridge_path)
}

/// Remove the opt-in statusLine bridge and restore the user's original `statusLine`.
pub fn remove_statusline_bridge(profile_dir: &Path) -> std::io::Result<bool> {
    let settings_path = profile_dir.join("settings.json");
    let backup_path = profile_dir.join(STATUSLINE_BACKUP_FILE);
    let bridge_path = profile_dir.join(STATUSLINE_BRIDGE_SCRIPT);
    let snap_path = profile_dir.join(STATUSLINE_SNAPSHOT_FILE);

    let mut changed = false;
    if settings_path.is_file() {
        let mut settings: Value = serde_json::from_str(&fs::read_to_string(&settings_path)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if let Some(obj) = settings.as_object_mut() {
            if backup_path.is_file() {
                let prev: Value =
                    serde_json::from_str(&fs::read_to_string(&backup_path)?).unwrap_or(Value::Null);
                if prev.is_null() {
                    obj.remove("statusLine");
                } else {
                    obj.insert("statusLine".into(), prev);
                }
                changed = true;
            } else if obj
                .get("statusLine")
                .and_then(|v| v.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|c| c.ends_with(STATUSLINE_BRIDGE_SCRIPT))
            {
                obj.remove("statusLine");
                changed = true;
            }
            if changed {
                fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
                fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    for p in [&backup_path, &bridge_path, &snap_path] {
        if p.exists() {
            let _ = fs::remove_file(p);
            changed = true;
        }
    }
    Ok(changed)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}
