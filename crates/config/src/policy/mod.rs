//! Explicit bounded autonomy policies (host, data, duration, cost, concurrency) and preview
//! evaluation (A21, A23, A24, A26 · P25 / #171).
//!
//! User TOML scope only (`[autonomy.<name>]`). Project files and `init.lua` can never enable or
//! relax autonomy policies. Unknown mandatory cost NEVER starts work or substitutes a provider.

use crate::skills::validate_slug;
use serde::{Deserialize, Serialize};

/// Maximum duration cap accepted in an autonomy policy (7 days in seconds).
pub const MAX_POLICY_DURATION_SECS: u64 = 7 * 24 * 3600;

/// Maximum concurrent automated tasks allowed by one policy.
pub const MAX_POLICY_CONCURRENT: u32 = 64;

/// Opt in by setting both thresholds in a user autonomy policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PressurePolicy {
    pub high_percent: u8,
    pub recovery_percent: u8,
}

/// Raw TOML representation under `[autonomy.<name>]` in user `config.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawAutonomyPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub pressure: Option<PressurePolicy>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allowed_providers: Vec<String>,
    #[serde(default)]
    pub max_transfer_bytes: u64,
    #[serde(default = "default_duration_secs")]
    pub max_duration_secs: u64,
    #[serde(default)]
    pub max_cost_cents: Option<u64>,
    #[serde(default = "default_concurrent")]
    pub max_concurrent: u32,
}

fn default_duration_secs() -> u64 {
    1800
}

fn default_concurrent() -> u32 {
    1
}

/// Validated user-scoped autonomy policy bounding automated delegation (P25 / #171).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomyPolicy {
    pub name: String,
    /// Off by default; disabling halts all new automated assignments immediately.
    pub enabled: bool,
    #[serde(default)]
    pub pressure: Option<PressurePolicy>,
    /// Allowed target host IDs or prefixes (empty permits only local execution, never remote).
    pub allowed_hosts: Vec<String>,
    /// Explicitly allowed provider names (empty blocks all automated launches; never substitutes).
    pub allowed_providers: Vec<String>,
    /// Maximum input data bytes allowed to leave the local machine (`0` forbids transfers).
    pub max_transfer_bytes: u64,
    /// Maximum allowed task duration in seconds (`1..=MAX_POLICY_DURATION_SECS`).
    pub max_duration_secs: u64,
    /// Optional mandatory cost cap in cents. When `Some(cap)`, an unknown estimated cost MUST
    /// wait for operator authorization without launching or switching provider (A23 §4 / #171).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_cents: Option<u64>,
    /// Maximum concurrent active assignments under this policy (`1..=MAX_POLICY_CONCURRENT`).
    pub max_concurrent: u32,
}

impl AutonomyPolicy {
    /// Validate a raw TOML autonomy policy entry.
    pub fn from_raw(name: String, raw: RawAutonomyPolicy) -> Result<Self, (String, String)> {
        validate_slug(&name).map_err(|m| (format!("autonomy.{name}"), m))?;
        if raw.max_duration_secs == 0 || raw.max_duration_secs > MAX_POLICY_DURATION_SECS {
            return Err((
                format!("autonomy.{name}.max_duration_secs"),
                format!("must be in 1..={MAX_POLICY_DURATION_SECS}"),
            ));
        }
        if raw.max_concurrent == 0 || raw.max_concurrent > MAX_POLICY_CONCURRENT {
            return Err((
                format!("autonomy.{name}.max_concurrent"),
                format!("must be in 1..={MAX_POLICY_CONCURRENT}"),
            ));
        }
        if let Some(p) = raw.pressure
            && (p.high_percent > 100 || p.recovery_percent >= p.high_percent)
        {
            return Err((
                format!("autonomy.{name}.pressure"),
                "require recovery_percent < high_percent <= 100".into(),
            ));
        }
        let mut allowed_hosts = Vec::with_capacity(raw.allowed_hosts.len());
        for h in raw.allowed_hosts {
            let trimmed = h.trim().to_ascii_lowercase();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err((
                    format!("autonomy.{name}.allowed_hosts"),
                    format!("invalid host identifier {h:?}"),
                ));
            }
            allowed_hosts.push(trimmed);
        }
        let mut allowed_providers = Vec::with_capacity(raw.allowed_providers.len());
        for p in raw.allowed_providers {
            let trimmed = p.trim().to_owned();
            validate_slug(&trimmed)
                .map_err(|m| (format!("autonomy.{name}.allowed_providers"), m))?;
            allowed_providers.push(trimmed);
        }
        Ok(Self {
            name,
            enabled: raw.enabled,
            pressure: raw.pressure,
            allowed_hosts,
            allowed_providers,
            max_transfer_bytes: raw.max_transfer_bytes,
            max_duration_secs: raw.max_duration_secs,
            max_cost_cents: raw.max_cost_cents,
            max_concurrent: raw.max_concurrent,
        })
    }

    fn host_allowed(&self, host: &str, is_local: bool) -> bool {
        if is_local && self.allowed_hosts.iter().any(|h| h == "local") {
            return true;
        }
        let h_lower = host.trim().to_ascii_lowercase();
        self.allowed_hosts.iter().any(|allowed| {
            !allowed.is_empty() && (h_lower == *allowed || h_lower.starts_with(allowed))
        })
    }
}

/// Candidate assignment evaluated against an [`AutonomyPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomyRequest {
    pub host: String,
    pub is_local: bool,
    pub provider: String,
    pub transfer_bytes: u64,
    pub contains_secrets: bool,
    pub estimated_duration_secs: u64,
    /// Estimated cost in cents (`None` = unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_cents: Option<u64>,
    /// Currently active automated assignments under this policy.
    pub active_concurrent: u32,
}

/// Machine-readable reason why an assignment cannot proceed automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PolicyViolation {
    HostNotAllowed {
        host: String,
    },
    ProviderNotAllowed {
        provider: String,
    },
    TransferLimitExceeded {
        bytes: u64,
        max_bytes: u64,
    },
    DurationLimitExceeded {
        secs: u64,
        max_secs: u64,
    },
    UnknownMandatoryCost {
        max_cost_cents: u64,
    },
    CostBudgetExceeded {
        estimated_cents: u64,
        max_cost_cents: u64,
    },
    ConcurrencyLimitReached {
        active: u32,
        max_concurrent: u32,
    },
    SecretsBlocked,
}

/// Deterministic authorization outcome for an automated assignment (P25 / #171).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AutonomyOutcome {
    /// Within every configured bound while the policy is enabled.
    Authorized,
    /// Out of budget, unknown mandatory cost, or outside host/provider/concurrency bounds:
    /// MUST wait for explicit operator approval without launching or switching provider.
    AwaitingAuthorization { violations: Vec<PolicyViolation> },
    /// Policy is disabled: stops all new assignments immediately (active work stays untouched).
    BlockedDisabled,
    /// Transfer payload contains secrets and is unconditionally blocked.
    BlockedSecrets,
}

/// Preview of how an [`AutonomyPolicy`] evaluates a request (no side effects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyPreview {
    pub policy: String,
    pub enabled: bool,
    pub outcome: AutonomyOutcome,
    pub auto_launch_allowed: bool,
    /// Poimen NEVER substitutes an unauthorized or fallback provider automatically (A23/A24/#171).
    pub provider_substituted: bool,
    pub summary: String,
}

/// Pure deterministic evaluation and preview of an autonomy policy against a task request.
pub fn evaluate_autonomy(policy: &AutonomyPolicy, req: &AutonomyRequest) -> PolicyPreview {
    if !policy.enabled {
        return PolicyPreview {
            policy: policy.name.clone(),
            enabled: false,
            outcome: AutonomyOutcome::BlockedDisabled,
            auto_launch_allowed: false,
            provider_substituted: false,
            summary: format!(
                "BLOCKED {}: policy disabled (no new assignments)",
                policy.name
            ),
        };
    }

    if !req.is_local && req.contains_secrets {
        return PolicyPreview {
            policy: policy.name.clone(),
            enabled: true,
            outcome: AutonomyOutcome::BlockedSecrets,
            auto_launch_allowed: false,
            provider_substituted: false,
            summary: format!("BLOCKED {}: secrets cannot leave host", policy.name),
        };
    }

    let mut violations = Vec::new();
    if !policy.host_allowed(&req.host, req.is_local) {
        violations.push(PolicyViolation::HostNotAllowed {
            host: req.host.clone(),
        });
    }
    if !policy.allowed_providers.iter().any(|p| p == &req.provider) {
        violations.push(PolicyViolation::ProviderNotAllowed {
            provider: req.provider.clone(),
        });
    }
    if !req.is_local && req.transfer_bytes > policy.max_transfer_bytes {
        violations.push(PolicyViolation::TransferLimitExceeded {
            bytes: req.transfer_bytes,
            max_bytes: policy.max_transfer_bytes,
        });
    }
    if req.estimated_duration_secs > policy.max_duration_secs {
        violations.push(PolicyViolation::DurationLimitExceeded {
            secs: req.estimated_duration_secs,
            max_secs: policy.max_duration_secs,
        });
    }
    if let Some(cap) = policy.max_cost_cents {
        match req.estimated_cost_cents {
            None => violations.push(PolicyViolation::UnknownMandatoryCost {
                max_cost_cents: cap,
            }),
            Some(est) if est > cap => violations.push(PolicyViolation::CostBudgetExceeded {
                estimated_cents: est,
                max_cost_cents: cap,
            }),
            Some(_) => {}
        }
    }
    if req.active_concurrent >= policy.max_concurrent {
        violations.push(PolicyViolation::ConcurrencyLimitReached {
            active: req.active_concurrent,
            max_concurrent: policy.max_concurrent,
        });
    }

    if violations.is_empty() {
        PolicyPreview {
            policy: policy.name.clone(),
            enabled: true,
            outcome: AutonomyOutcome::Authorized,
            auto_launch_allowed: true,
            provider_substituted: false,
            summary: format!(
                "ALLOW {}: host={} provider={} (no provider swap)",
                policy.name,
                &req.host[..12.min(req.host.len())],
                req.provider
            ),
        }
    } else {
        let count = violations.len();
        PolicyPreview {
            policy: policy.name.clone(),
            enabled: true,
            outcome: AutonomyOutcome::AwaitingAuthorization { violations },
            auto_launch_allowed: false,
            provider_substituted: false,
            summary: format!(
                "WAIT {}: {} policy bound(s) require operator approval",
                policy.name, count
            ),
        }
    }
}
