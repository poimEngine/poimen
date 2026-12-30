//! Shared per-account plan quota cache with deduplicated refresh, staleness,
//! retry-after respect, bounded retries and identity-change invalidation (#475).

use poimen_config::accounts::{Account, account_env, accounts_file, load_accounts, profile_env};
use poimen_protocol::v2::quota::{
    AccountQuotaReport, CreditBalance, QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit,
    QuotaWindow, SpendPeriod, WindowKind,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default freshness window for cached account quota readings (60 seconds).
const DEFAULT_TTL_MS: i64 = 60_000;
/// Maximum wall-clock wait for a single provider quota probe subprocess.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum attempts for a transient probe failure before serving stale / unavailable.
const MAX_ATTEMPTS: usize = 2;
/// Backoff before the single retry on transient failure.
const RETRY_DELAY: Duration = Duration::from_millis(120);
/// Hard cap on stdout read from a provider quota probe.
const MAX_PROBE_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug)]
struct CacheEntry {
    profile: Option<PathBuf>,
    provider: String,
    identity_fingerprint: Option<String>,
    report: AccountQuotaReport,
    expires_at_ms: i64,
    retry_after_until_ms: Option<i64>,
}

#[derive(Default)]
struct CacheState {
    entries: BTreeMap<String, CacheEntry>,
    /// Account IDs currently being probed so concurrent callers deduplicate into one probe.
    in_flight: BTreeSet<String>,
    /// Monotonic generation per account ID to discard stale late arrivals after identity/profile changes.
    generations: BTreeMap<String, u64>,
}

/// Shared across every v2 client connected to the daemon.
#[derive(Default)]
pub(crate) struct QuotaCache {
    state: Mutex<CacheState>,
    done: Condvar,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl QuotaCache {
    /// Query registered accounts matching `provider` and/or `account` selector (alias or id).
    pub(crate) fn query(
        &self,
        owner_uid: u32,
        provider_filter: Option<&str>,
        account_filter: Option<&str>,
        refresh: bool,
    ) -> Result<Vec<AccountQuotaReport>, &'static str> {
        let root = poimen_config::config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(|_| "config_root_error")?;
        let all = load_accounts(&accounts_file(&root)).map_err(|_| "accounts_unreadable")?;
        let selected: Vec<Account> = if let Some(sel) = account_filter {
            let found = all
                .iter()
                .find(|a| a.active() && a.alias == sel)
                .or_else(|| all.iter().find(|a| a.id == sel))
                .ok_or("account_not_found")?;
            if let Some(p) = provider_filter
                && found.provider != p
            {
                return Err("account_provider_mismatch");
            }
            vec![found.clone()]
        } else {
            all.into_iter()
                .filter(|a| a.active() && provider_filter.is_none_or(|p| a.provider == p))
                .collect()
        };

        let vendor_commands = poimen_config::load(&root, None, owner_uid)
            .map(|r| {
                r.config
                    .vendors
                    .into_iter()
                    .map(|(name, v)| (name, v.command))
                    .collect::<BTreeMap<String, String>>()
            })
            .unwrap_or_default();

        let mut out = Vec::with_capacity(selected.len());
        for acct in selected {
            let cmd = vendor_commands.get(&acct.provider).map(String::as_str);
            out.push(self.get_or_refresh(&acct, cmd, refresh));
        }
        Ok(out)
    }

    fn get_or_refresh(
        &self,
        acct: &Account,
        vendor_command: Option<&str>,
        refresh: bool,
    ) -> AccountQuotaReport {
        if !acct.active() {
            self.invalidate(&acct.id);
            return empty_report(acct, QuotaStatus::Unavailable, Some("account unlinked"));
        }

        // Fast path & identity/profile invalidation + deduplication loop.
        let (prior, generation) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                // Invalidate immediately if profile or provider changed for this account id.
                if let Some(existing) = st.entries.get(&acct.id)
                    && (existing.profile != acct.profile || existing.provider != acct.provider)
                {
                    st.entries.remove(&acct.id);
                    let g = st.generations.entry(acct.id.clone()).or_insert(0);
                    *g += 1;
                }

                let now = now_ms();
                let cached = st.entries.get(&acct.id).cloned();

                // Respect provider retry-after window even on refresh requests.
                if let Some(entry) = &cached
                    && let Some(until) = entry.retry_after_until_ms
                    && now < until
                {
                    let rem = ((until - now) as u64).div_ceil(1000);
                    let mut rep = entry.report.with_age_at(now);
                    rep.alias = acct.alias.clone();
                    rep.retry_after_secs = Some(rem);
                    return rep;
                }

                // Fresh cache hit when refresh is not requested.
                if !refresh
                    && let Some(entry) = &cached
                    && now < entry.expires_at_ms
                {
                    let mut rep = entry.report.with_age_at(now);
                    rep.alias = acct.alias.clone();
                    return rep;
                }

                // Deduplicate: if another client is already probing this account, wait for it.
                if st.in_flight.contains(&acct.id) {
                    st = self.done.wait(st).unwrap_or_else(|e| e.into_inner());
                    // After waking up, return the result produced by the in-flight probe if valid.
                    let now_after = now_ms();
                    if let Some(entry) = st.entries.get(&acct.id)
                        && entry.profile == acct.profile
                        && entry.provider == acct.provider
                    {
                        let mut rep = entry.report.with_age_at(now_after);
                        rep.alias = acct.alias.clone();
                        return rep;
                    }
                    continue;
                }

                // Claim the single in-flight probe slot for this account.
                st.in_flight.insert(acct.id.clone());
                let g = *st.generations.entry(acct.id.clone()).or_insert(0);
                break (cached, g);
            }
        };

        // Run the provider probe outside the cache lock with bounded retries.
        let outcome = run_probe_with_retries(acct, vendor_command);
        let now = now_ms();

        // Commit result under lock, checking generation/profile to ignore stale late arrivals.
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight.remove(&acct.id);

        let current_gen = *st.generations.get(&acct.id).unwrap_or(&0);
        // Re-check accounts.toml on disk to detect profile/unlink changes that happened mid-probe!
        let still_same_account = verify_account_unchanged(acct);

        if current_gen != generation || !still_same_account {
            // Identity/profile changed while probe was in flight: invalidate and never pollute cache.
            st.entries.remove(&acct.id);
            let g = st.generations.entry(acct.id.clone()).or_insert(0);
            *g += 1;
            self.done.notify_all();
            return empty_report(
                acct,
                QuotaStatus::Stale,
                Some("account identity or profile changed during refresh"),
            );
        }

        let final_report = match outcome {
            ProbeOutcome::Ok {
                report,
                ttl_ms,
                retry_after_secs,
            } => {
                let report = *report;
                // If identity fingerprint changed compared to prior cached entry, invalidate old state.
                let identity_changed = prior.as_ref().is_some_and(|p| {
                    p.identity_fingerprint.is_some()
                        && report.identity_fingerprint.is_some()
                        && p.identity_fingerprint != report.identity_fingerprint
                });
                if identity_changed {
                    st.entries.remove(&acct.id);
                    let g = st.generations.entry(acct.id.clone()).or_insert(0);
                    *g += 1;
                }
                let entry = CacheEntry {
                    profile: acct.profile.clone(),
                    provider: acct.provider.clone(),
                    identity_fingerprint: report.identity_fingerprint.clone(),
                    report: report.clone(),
                    expires_at_ms: now.saturating_add(ttl_ms.unwrap_or(DEFAULT_TTL_MS)),
                    retry_after_until_ms: retry_after_secs
                        .map(|s| now.saturating_add((s as i64).saturating_mul(1000))),
                };
                st.entries.insert(acct.id.clone(), entry);
                report.with_age_at(now)
            }
            ProbeOutcome::Failed {
                reason,
                retry_after_secs,
            } => {
                let retry_until =
                    retry_after_secs.map(|s| now.saturating_add((s as i64).saturating_mul(1000)));
                if let Some(prev) = prior {
                    let stale = prev.report.as_stale(now, reason, retry_after_secs);
                    let entry = CacheEntry {
                        report: stale.clone(),
                        expires_at_ms: now,
                        retry_after_until_ms: retry_until,
                        ..prev
                    };
                    st.entries.insert(acct.id.clone(), entry);
                    stale
                } else {
                    let mut rep = empty_report(acct, QuotaStatus::Unavailable, Some(&reason));
                    rep.retry_after_secs = retry_after_secs;
                    if retry_until.is_some() {
                        st.entries.insert(
                            acct.id.clone(),
                            CacheEntry {
                                profile: acct.profile.clone(),
                                provider: acct.provider.clone(),
                                identity_fingerprint: None,
                                report: rep.clone(),
                                expires_at_ms: now,
                                retry_after_until_ms: retry_until,
                            },
                        );
                    }
                    rep
                }
            }
        };

        self.done.notify_all();
        final_report
    }

    pub(crate) fn invalidate(&self, account_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.entries.remove(account_id);
        let g = st.generations.entry(account_id.to_owned()).or_insert(0);
        *g += 1;
    }
}

fn verify_account_unchanged(acct: &Account) -> bool {
    let Ok(root) = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ) else {
        return true;
    };
    let Ok(all) = load_accounts(&accounts_file(&root)) else {
        return true;
    };
    all.iter().any(|a| {
        a.id == acct.id && a.active() && a.provider == acct.provider && a.profile == acct.profile
    })
}

fn empty_report(acct: &Account, status: QuotaStatus, reason: Option<&str>) -> AccountQuotaReport {
    AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint: None,
        status,
        observed_at_ms: None,
        age_secs: None,
        stale: status == QuotaStatus::Stale,
        stale_reason: reason.map(str::to_owned),
        retry_after_secs: None,
        limits: Vec::new(),
        credits: Vec::new(),
        spend: Vec::new(),
    }
}

enum ProbeOutcome {
    Ok {
        report: Box<AccountQuotaReport>,
        ttl_ms: Option<i64>,
        retry_after_secs: Option<u64>,
    },
    Failed {
        reason: String,
        retry_after_secs: Option<u64>,
    },
}

fn run_probe_with_retries(acct: &Account, vendor_command: Option<&str>) -> ProbeOutcome {
    let env_binding = match account_env(acct) {
        Ok(b) => b,
        Err(code) => {
            return ProbeOutcome::Ok {
                report: Box::new(empty_report(acct, QuotaStatus::Unsupported, Some(code))),
                ttl_ms: Some(DEFAULT_TTL_MS),
                retry_after_secs: None,
            };
        }
    };
    let Some(cmd) = vendor_command else {
        return ProbeOutcome::Ok {
            report: Box::new(empty_report(
                acct,
                QuotaStatus::Unsupported,
                Some("provider command is not configured"),
            )),
            ttl_ms: Some(DEFAULT_TTL_MS),
            retry_after_secs: None,
        };
    };

    let mut last_err = String::from("quota probe failed");
    let mut last_retry_after: Option<u64> = None;
    for attempt in 0..MAX_ATTEMPTS {
        match run_single_probe(acct, cmd, env_binding) {
            ProbeOutcome::Ok {
                report,
                ttl_ms,
                retry_after_secs,
            } => {
                return ProbeOutcome::Ok {
                    report,
                    ttl_ms,
                    retry_after_secs,
                };
            }
            ProbeOutcome::Failed {
                reason,
                retry_after_secs,
            } => {
                last_err = reason;
                last_retry_after = retry_after_secs;
                // Do not retry immediately if the provider explicitly told us to wait.
                if retry_after_secs.is_some() || attempt + 1 >= MAX_ATTEMPTS {
                    break;
                }
                std::thread::sleep(RETRY_DELAY);
            }
        }
    }
    ProbeOutcome::Failed {
        reason: last_err,
        retry_after_secs: last_retry_after,
    }
}

fn run_single_probe(
    acct: &Account,
    cmd: &str,
    env_binding: Option<(&'static str, &Path)>,
) -> ProbeOutcome {
    if acct.provider == "claude" {
        match super::claude_quota::try_probe_claude(
            acct,
            cmd,
            env_binding.map(|(_, p)| p).or(acct.profile.as_deref()),
        ) {
            super::claude_quota::ClaudeProbeOutcome::Report(report) => {
                return ProbeOutcome::Ok {
                    report,
                    ttl_ms: Some(DEFAULT_TTL_MS),
                    retry_after_secs: None,
                };
            }
            super::claude_quota::ClaudeProbeOutcome::GenericQuotaJson(v) => {
                return parse_provider_quota(acct, &v, now_ms());
            }
            super::claude_quota::ClaudeProbeOutcome::Failed {
                reason,
                retry_after_secs,
            } => {
                return ProbeOutcome::Failed {
                    reason,
                    retry_after_secs,
                };
            }
            super::claude_quota::ClaudeProbeOutcome::Fallback => {}
        }
    }
    if acct.provider == "codex"
        && let Some(rep) = super::codex_quota::try_probe_codex(
            acct,
            cmd,
            env_binding.map(|(_, p)| p).or(acct.profile.as_deref()),
        )
    {
        return ProbeOutcome::Ok {
            report: Box::new(rep),
            ttl_ms: Some(DEFAULT_TTL_MS),
            retry_after_secs: None,
        };
    }
    if super::antigravity_quota::is_antigravity_vendor(&acct.provider, cmd) {
        let rep = super::antigravity_quota::probe_antigravity(
            acct,
            cmd,
            env_binding.map(|(_, p)| p).or(acct.profile.as_deref()),
        );
        return ProbeOutcome::Ok {
            report: Box::new(rep),
            ttl_ms: Some(DEFAULT_TTL_MS),
            retry_after_secs: None,
        };
    }
    let mut child_cmd = Command::new(cmd);
    child_cmd
        .args(["usage", "--json"])
        .env("POIMEN_QUOTA_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Isolate only this child process's profile env; never inherit another profile.
    if let Some(var) = profile_env(&acct.provider) {
        child_cmd.env_remove(var);
    }
    if let Some((var, dir)) = env_binding {
        child_cmd.env(var, dir);
    }

    let mut child = match child_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ProbeOutcome::Failed {
                reason: format!("cannot spawn {cmd}: {e}"),
                retry_after_secs: None,
            };
        }
    };

    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(MAX_PROBE_BYTES).read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(16 * 1024).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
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

    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    let out_str = String::from_utf8_lossy(&out_bytes).trim().to_owned();
    let err_str = String::from_utf8_lossy(&err_bytes).trim().to_owned();

    let Some(st) = status else {
        return ProbeOutcome::Failed {
            reason: format!("{cmd} usage probe timed out"),
            retry_after_secs: None,
        };
    };

    // Even on non-zero exit, check if provider returned a structured error JSON with retry_after_secs.
    if !st.success() {
        if let Ok(v) = serde_json::from_str::<Value>(&out_str) {
            let retry_after = v.get("retry_after_secs").and_then(Value::as_u64);
            let msg = v
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| v.get("message").and_then(Value::as_str))
                .unwrap_or("provider quota probe failed");
            return ProbeOutcome::Failed {
                reason: msg.to_owned(),
                retry_after_secs: retry_after,
            };
        }
        return ProbeOutcome::Failed {
            reason: if err_str.is_empty() {
                format!("{cmd} usage exited with {st}")
            } else {
                err_str
            },
            retry_after_secs: None,
        };
    }

    if out_str.is_empty() {
        return ProbeOutcome::Ok {
            report: Box::new(empty_report(acct, QuotaStatus::NoData, None)),
            ttl_ms: Some(DEFAULT_TTL_MS),
            retry_after_secs: None,
        };
    }

    let Ok(v) = serde_json::from_str::<Value>(&out_str) else {
        return ProbeOutcome::Ok {
            report: Box::new(empty_report(
                acct,
                QuotaStatus::NoData,
                Some("provider did not return structured quota JSON"),
            )),
            ttl_ms: Some(DEFAULT_TTL_MS),
            retry_after_secs: None,
        };
    };

    parse_provider_quota(acct, &v, now_ms())
}

fn parse_window_kind(raw: Option<&str>) -> WindowKind {
    match raw {
        Some("rolling") => WindowKind::Rolling,
        Some("fixed") => WindowKind::Fixed,
        _ => WindowKind::Unknown,
    }
}

fn parse_unit(raw: Option<&str>) -> QuotaUnit {
    match raw {
        Some("percent") => QuotaUnit::Percent,
        Some("requests") => QuotaUnit::Requests,
        Some("tokens") => QuotaUnit::Tokens,
        Some("credits") => QuotaUnit::Credits,
        Some("currency") => QuotaUnit::Currency,
        Some("messages") => QuotaUnit::Messages,
        _ => QuotaUnit::Unknown,
    }
}

fn parse_measurement(item: &Value) -> QuotaMeasurement {
    if let Some(pct) = item.get("used_pct").and_then(Value::as_f64) {
        return QuotaMeasurement::from_percent(pct);
    }
    if let (Some(used), Some(total)) = (
        item.get("used").and_then(Value::as_f64),
        item.get("total").and_then(Value::as_f64),
    ) {
        return QuotaMeasurement::from_ratio(used, total);
    }
    if item.get("used_pct").is_some() || item.get("used").is_some() || item.get("total").is_some() {
        return QuotaMeasurement::invalid("incomplete or non-numeric quota measurement");
    }
    QuotaMeasurement::unknown()
}

fn parse_provider_quota(acct: &Account, v: &Value, now: i64) -> ProbeOutcome {
    let observed_at_ms = v
        .get("observed_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(now);
    let ttl_ms = v
        .get("ttl_secs")
        .and_then(Value::as_i64)
        .map(|s| s.saturating_mul(1000));
    let retry_after_secs = v.get("retry_after_secs").and_then(Value::as_u64);
    let identity_fingerprint = v
        .get("identity_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_source = v
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("provider_cli");

    let mut limits = Vec::new();
    let mut seen_limit_ids = BTreeSet::new();
    if let Some(arr) = v.get("limits").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("limit_{idx}"));
            // Record a shared limit only once even if repeated by the provider payload.
            if !seen_limit_ids.insert(id.clone()) {
                continue;
            }
            let lim_obs = item
                .get("observed_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(observed_at_ms);
            let win_obj = item.get("window").unwrap_or(&Value::Null);
            let window = QuotaWindow {
                kind: parse_window_kind(win_obj.get("kind").and_then(Value::as_str)),
                duration_secs: win_obj.get("duration_secs").and_then(Value::as_u64),
                label: win_obj
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                starts_at_ms: win_obj.get("starts_at_ms").and_then(Value::as_i64),
                ends_at_ms: win_obj.get("ends_at_ms").and_then(Value::as_i64),
                resets_at_ms: win_obj.get("resets_at_ms").and_then(Value::as_i64),
            };
            let measurement = parse_measurement(item);
            let exhausted = item
                .get("exhausted")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| measurement.is_exhausted());
            let models = item
                .get("models")
                .and_then(Value::as_array)
                .map(|m| {
                    m.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            limits.push(QuotaLimit {
                id,
                source: item
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or(default_source)
                    .to_owned(),
                observed_at_ms: lim_obs,
                age_secs: now.saturating_sub(lim_obs).max(0) as u64 / 1000,
                model_group: item
                    .get("model_group")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                models,
                window,
                unit: parse_unit(item.get("unit").and_then(Value::as_str)),
                measurement,
                exhausted,
            });
        }
    }

    let credits: Vec<CreditBalance> = v
        .get("credits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(i, c)| CreditBalance {
                    id: c
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("credit_{i}")),
                    source: c
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or(default_source)
                        .to_owned(),
                    observed_at_ms: c
                        .get("observed_at_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(observed_at_ms),
                    unit: c
                        .get("unit")
                        .and_then(Value::as_str)
                        .unwrap_or("credits")
                        .to_owned(),
                    remaining: c.get("remaining").and_then(Value::as_f64),
                    total: c.get("total").and_then(Value::as_f64),
                    resets_at_ms: c.get("resets_at_ms").and_then(Value::as_i64),
                })
                .collect()
        })
        .unwrap_or_default();

    let spend: Vec<SpendPeriod> = v
        .get("spend")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(i, s)| SpendPeriod {
                    id: s
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("spend_{i}")),
                    source: s
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or(default_source)
                        .to_owned(),
                    observed_at_ms: s
                        .get("observed_at_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(observed_at_ms),
                    currency: s
                        .get("currency")
                        .and_then(Value::as_str)
                        .unwrap_or("USD")
                        .to_owned(),
                    period: s
                        .get("period")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned(),
                    spent: s.get("spent").and_then(Value::as_f64),
                    limit: s.get("limit").and_then(Value::as_f64),
                    starts_at_ms: s.get("starts_at_ms").and_then(Value::as_i64),
                    ends_at_ms: s.get("ends_at_ms").and_then(Value::as_i64),
                })
                .collect()
        })
        .unwrap_or_default();

    let partial = v.get("partial").and_then(Value::as_bool).unwrap_or(false);
    let any_exhausted = limits.iter().any(|l| l.exhausted);
    let status = match v.get("status").and_then(Value::as_str) {
        Some("no_data") => QuotaStatus::NoData,
        Some("partial") => QuotaStatus::Partial,
        Some("exhausted") => QuotaStatus::Exhausted,
        Some("unsupported") => QuotaStatus::Unsupported,
        Some("unavailable") => QuotaStatus::Unavailable,
        _ if limits.is_empty() && credits.is_empty() && spend.is_empty() => QuotaStatus::NoData,
        _ if partial => QuotaStatus::Partial,
        _ if any_exhausted => QuotaStatus::Exhausted,
        _ => QuotaStatus::Ok,
    };

    let report = AccountQuotaReport {
        account_id: acct.id.clone(),
        alias: acct.alias.clone(),
        provider: acct.provider.clone(),
        identity_fingerprint,
        status,
        observed_at_ms: Some(observed_at_ms),
        age_secs: Some(now.saturating_sub(observed_at_ms).max(0) as u64 / 1000),
        stale: false,
        stale_reason: v
            .get("partial_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        retry_after_secs,
        limits,
        credits,
        spend,
    };

    ProbeOutcome::Ok {
        report: Box::new(report),
        ttl_ms,
        retry_after_secs,
    }
}
