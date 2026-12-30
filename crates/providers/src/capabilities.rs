//! Explicit per-product, per-version, per-mode account & quota capability matrix (#480).
//!
//! Distinguishes Antigravity (`agy`) from Gemini CLI (`gemini-cli`), models API-only
//! accounts and local runtimes (such as Ollama where plan quota is `NotApplicable`),
//! and enforces strict bounds on structured quota queries without breaking launch-only
//! adapters.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Maximum structured bytes read from any provider quota/status probe.
pub const MAX_PROBE_BYTES: u64 = 128 * 1024;
/// Default upper bound on probe execution wall time.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Minimum interval between consecutive unforced probes of the same account.
pub const MIN_PROBE_INTERVAL_MS: i64 = 5_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Pty,
    Acp,
    CliProbe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaApplicability {
    /// Provider exposes structured plan/subscription quota percentages or windows.
    Supported,
    /// Provider may have an account/plan but exposes no structured quota query in this mode/version.
    Unavailable,
    /// Quota does not apply (e.g. local runtime such as Ollama): display "No aplica" and keep local activity.
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductKind {
    ClaudeCode,
    Codex,
    /// Antigravity (`agy`). Preserves compatibility when the built-in `gemini` vendor invokes `agy`.
    Antigravity,
    /// Separate Google Gemini CLI installation (`gemini` / `gemini-cli`), never sharing quota with `agy`.
    GeminiCli,
    /// Direct API key provider (currency/period/budget spend without subscription percentage).
    ApiKey,
    /// Local model runtime such as Ollama (`QuotaApplicability::NotApplicable`).
    LocalRuntime,
    /// User-configured generic/custom executable.
    Custom,
}

impl ProductKind {
    /// Classify a vendor `(vendor_name, command_basename)` without trusting project config
    /// or terminal output. Preserves legacy `vendor="gemini"` + `command="agy"` as `Antigravity`
    /// while distinguishing a standalone `gemini` CLI binary as `GeminiCli`.
    pub fn detect(vendor_name: &str, command: &str) -> Self {
        let bin = Path::new(command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(command)
            .to_ascii_lowercase();
        let vendor = vendor_name.to_ascii_lowercase();
        if bin == "agy" || bin.starts_with("agy-") || vendor == "antigravity" || vendor == "agy" {
            return Self::Antigravity;
        }
        if bin == "claude" || bin.contains("claude") || vendor == "claude" {
            return Self::ClaudeCode;
        }
        if bin == "codex" || bin.contains("codex") || vendor == "codex" {
            return Self::Codex;
        }
        if bin == "ollama" || vendor == "ollama" || vendor == "local" {
            return Self::LocalRuntime;
        }
        if bin == "gemini" || bin == "gemini-cli" || vendor == "gemini-cli" || vendor == "gemini" {
            return Self::GeminiCli;
        }
        if vendor.ends_with("-api") || vendor == "api" {
            return Self::ApiKey;
        }
        Self::Custom
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity (agy)",
            Self::GeminiCli => "Gemini CLI",
            Self::ApiKey => "API",
            Self::LocalRuntime => "Local runtime",
            Self::Custom => "Custom",
        }
    }
}

/// Explicit capability matrix row for one `(product, version, mode)`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccountCapabilities {
    pub product: ProductKind,
    pub mode: ExecutionMode,
    pub version: Option<String>,
    /// Can verify the effective account identity via an official structured channel.
    pub identify_account: bool,
    /// Can select an isolated profile directory per process without altering global login.
    pub select_profile: bool,
    /// Supports concurrent sessions on distinct accounts of this product.
    pub concurrent_profiles: bool,
    /// Whether plan quota applies and can be queried structurally.
    pub quota_applicability: QuotaApplicability,
    /// Reports structured usage windows (rolling/fixed) and/or reset timestamps.
    pub quota_windows: bool,
    pub quota_resets: bool,
    /// Reports structured credits or monetary spend (currency/period/budget).
    pub spend_or_credits: bool,
    /// Records turn-level token/cost activity via structured ACP/provider events.
    pub turn_tokens: bool,
    pub turn_cost: bool,
    /// Profile isolation environment variable when supported (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, etc.).
    pub profile_env_var: Option<&'static str>,
}

/// Return the declared capability matrix entry for `(product, version, mode)`.
/// Never infers capabilities from PTY text or project-scoped configuration.
pub fn capabilities_for(
    product: ProductKind,
    version: Option<&str>,
    mode: ExecutionMode,
) -> AccountCapabilities {
    let ver = version.map(str::to_owned);
    match (product, mode) {
        (ProductKind::ClaudeCode, ExecutionMode::Pty | ExecutionMode::CliProbe) => {
            AccountCapabilities {
                product,
                mode,
                version: ver,
                identify_account: true,
                select_profile: true,
                concurrent_profiles: true,
                quota_applicability: QuotaApplicability::Supported,
                quota_windows: true,
                quota_resets: true,
                spend_or_credits: true,
                turn_tokens: false,
                turn_cost: false,
                profile_env_var: Some("CLAUDE_CONFIG_DIR"),
            }
        }
        (ProductKind::ClaudeCode, ExecutionMode::Acp) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: true,
            select_profile: true,
            concurrent_profiles: true,
            quota_applicability: QuotaApplicability::Supported,
            quota_windows: true,
            quota_resets: true,
            spend_or_credits: true,
            turn_tokens: true,
            turn_cost: true,
            profile_env_var: Some("CLAUDE_CONFIG_DIR"),
        },
        (ProductKind::Codex, ExecutionMode::Pty | ExecutionMode::CliProbe) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: true,
            select_profile: true,
            concurrent_profiles: true,
            quota_applicability: QuotaApplicability::Supported,
            quota_windows: true,
            quota_resets: true,
            spend_or_credits: true,
            turn_tokens: false,
            turn_cost: false,
            profile_env_var: Some("CODEX_HOME"),
        },
        (ProductKind::Codex, ExecutionMode::Acp) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: true,
            select_profile: true,
            concurrent_profiles: true,
            quota_applicability: QuotaApplicability::Supported,
            quota_windows: true,
            quota_resets: true,
            spend_or_credits: true,
            turn_tokens: true,
            turn_cost: false,
            profile_env_var: Some("CODEX_HOME"),
        },
        (ProductKind::Antigravity, _) => {
            // `agy usage --json` is available on modern versions (e.g. >= 1.6); older versions
            // without `--json` degrade cleanly to Unavailable.
            let supports_json = version.is_none_or(|v| !v.starts_with("0."));
            AccountCapabilities {
                product,
                mode,
                version: ver,
                identify_account: supports_json,
                select_profile: false,
                concurrent_profiles: false,
                quota_applicability: if supports_json {
                    QuotaApplicability::Supported
                } else {
                    QuotaApplicability::Unavailable
                },
                quota_windows: supports_json,
                quota_resets: supports_json,
                spend_or_credits: supports_json,
                turn_tokens: mode == ExecutionMode::Acp,
                turn_cost: false,
                profile_env_var: None,
            }
        }
        (ProductKind::GeminiCli, _) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: false,
            select_profile: false,
            concurrent_profiles: false,
            quota_applicability: QuotaApplicability::Unavailable,
            quota_windows: false,
            quota_resets: false,
            spend_or_credits: false,
            turn_tokens: mode == ExecutionMode::Acp,
            turn_cost: false,
            profile_env_var: None,
        },
        (ProductKind::ApiKey, _) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: false,
            select_profile: false,
            concurrent_profiles: true,
            quota_applicability: QuotaApplicability::Unavailable,
            quota_windows: false,
            quota_resets: false,
            spend_or_credits: true,
            turn_tokens: mode == ExecutionMode::Acp,
            turn_cost: mode == ExecutionMode::Acp,
            profile_env_var: None,
        },
        (ProductKind::LocalRuntime, _) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: false,
            select_profile: false,
            concurrent_profiles: true,
            quota_applicability: QuotaApplicability::NotApplicable,
            quota_windows: false,
            quota_resets: false,
            spend_or_credits: false,
            turn_tokens: mode == ExecutionMode::Acp,
            turn_cost: false,
            profile_env_var: None,
        },
        (ProductKind::Custom, _) => AccountCapabilities {
            product,
            mode,
            version: ver,
            identify_account: false,
            select_profile: false,
            concurrent_profiles: false,
            quota_applicability: QuotaApplicability::Unavailable,
            quota_windows: false,
            quota_resets: false,
            spend_or_credits: false,
            turn_tokens: mode == ExecutionMode::Acp,
            turn_cost: false,
            profile_env_var: None,
        },
    }
}

/// Bounded execution outcome of an offline/structured provider quota probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundedProbeResult {
    Json(serde_json::Value),
    NoData,
    NotApplicable,
    InvalidOutput(String),
    TimedOut,
    Failed(String),
}

/// Execute a user-scope provider command with strict timeout, output-size cap, and isolated
/// per-process profile env. Never reads PTY bytes and never executes project-supplied commands.
pub fn run_bounded_structured_probe(
    caps: &AccountCapabilities,
    program: &str,
    args: &[&str],
    profile_dir: Option<&Path>,
    timeout: Duration,
    max_bytes: u64,
) -> BoundedProbeResult {
    if caps.quota_applicability == QuotaApplicability::NotApplicable {
        return BoundedProbeResult::NotApplicable;
    }
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("POIMEN_QUOTA_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(var) = caps.profile_env_var {
        cmd.env_remove(var);
        if let Some(dir) = profile_dir {
            cmd.env(var, dir);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return BoundedProbeResult::Failed(format!("cannot spawn {program}: {e}")),
    };
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let cap = max_bytes.min(MAX_PROBE_BYTES);
    let out_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(cap + 1).read_to_end(&mut buf);
        buf
    });
    let err_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(16 * 1024).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = out_h.join().unwrap_or_default();
    let err = err_h.join().unwrap_or_default();
    let Some(st) = status else {
        return BoundedProbeResult::TimedOut;
    };
    if out.len() as u64 > cap {
        return BoundedProbeResult::InvalidOutput(format!("probe output exceeded {cap} bytes"));
    }
    let text = String::from_utf8_lossy(&out).trim().to_owned();
    if !st.success() {
        let msg = String::from_utf8_lossy(&err).trim().to_owned();
        return BoundedProbeResult::Failed(if msg.is_empty() {
            format!("{program} exited with {st}")
        } else {
            msg
        });
    }
    if text.is_empty() {
        return BoundedProbeResult::NoData;
    }
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if v.is_object() => BoundedProbeResult::Json(v),
        Ok(_) => BoundedProbeResult::InvalidOutput("probe JSON must be an object".into()),
        Err(e) => BoundedProbeResult::InvalidOutput(format!("invalid probe JSON: {e}")),
    }
}
