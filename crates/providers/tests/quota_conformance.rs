//! Offline conformance tests for explicit provider account & quota capabilities (#480).
//! No secrets, no network: exercises a simulated provider binary and all matrix entries.

use poimen_providers::capabilities::{
    BoundedProbeResult, ExecutionMode, MAX_PROBE_BYTES, ProductKind, QuotaApplicability,
    capabilities_for, run_bounded_structured_probe,
};
use poimen_providers::{Adapter, Capability};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::time::Duration;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("p-qc480-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

#[test]
fn product_detection_distinguishes_antigravity_from_gemini_cli_and_local_runtimes() {
    // Built-in `gemini` vendor invoking `agy` stays Antigravity.
    assert_eq!(
        ProductKind::detect("gemini", "/usr/local/bin/agy"),
        ProductKind::Antigravity
    );
    // Standalone Gemini CLI binary is distinct from Antigravity.
    assert_eq!(
        ProductKind::detect("gemini", "/usr/local/bin/gemini"),
        ProductKind::GeminiCli
    );
    assert_eq!(
        ProductKind::detect("gemini-cli", "gemini-cli"),
        ProductKind::GeminiCli
    );
    assert_eq!(
        ProductKind::detect("ollama", "/usr/bin/ollama"),
        ProductKind::LocalRuntime
    );
    assert_eq!(
        ProductKind::detect("openai-api", "/usr/local/bin/my-api"),
        ProductKind::ApiKey
    );
    assert_eq!(
        ProductKind::detect("my-custom", "/usr/local/bin/my-tool"),
        ProductKind::Custom
    );
}

#[test]
fn capability_matrix_declares_modes_versions_local_not_applicable_and_launch_only_compat() {
    // Local runtime (Ollama) explicitly marks quota NotApplicable ("No aplica") while preserving ACP tokens.
    let ollama_pty = capabilities_for(ProductKind::LocalRuntime, Some("0.6.0"), ExecutionMode::Pty);
    let ollama_acp = capabilities_for(ProductKind::LocalRuntime, Some("0.6.0"), ExecutionMode::Acp);
    assert_eq!(
        ollama_pty.quota_applicability,
        QuotaApplicability::NotApplicable
    );
    assert_eq!(
        ollama_acp.quota_applicability,
        QuotaApplicability::NotApplicable
    );
    assert!(ollama_acp.turn_tokens);
    assert!(!ollama_acp.turn_cost);

    // API account tracks spend/credits without claiming subscription quota percentages.
    let api = capabilities_for(ProductKind::ApiKey, None, ExecutionMode::Acp);
    assert_eq!(api.quota_applicability, QuotaApplicability::Unavailable);
    assert!(api.spend_or_credits);
    assert!(api.turn_cost);

    // Antigravity >= 1.6 supports structured quota; legacy 0.x degrades to Unavailable.
    let agy_new = capabilities_for(
        ProductKind::Antigravity,
        Some("1.6.4"),
        ExecutionMode::CliProbe,
    );
    let agy_old = capabilities_for(
        ProductKind::Antigravity,
        Some("0.9.0"),
        ExecutionMode::CliProbe,
    );
    assert_eq!(agy_new.quota_applicability, QuotaApplicability::Supported);
    assert_eq!(agy_old.quota_applicability, QuotaApplicability::Unavailable);

    // Launch-only generic adapter preserves Launch + Cancel without needing any quota probe.
    let custom = capabilities_for(ProductKind::Custom, None, ExecutionMode::Pty);
    assert_eq!(custom.quota_applicability, QuotaApplicability::Unavailable);
    assert!(
        Adapter::Generic
            .require(&[Capability::Launch, Capability::Cancel])
            .is_ok()
    );
}

#[test]
fn offline_simulated_provider_conformance_covers_accounts_invalid_slow_no_quota_and_local() {
    let root = temp_dir("sim");
    let fake = root.join("sim-provider");
    fs::write(
        &fake,
        r#"#!/bin/sh
mode="$1"
case "$mode" in
  no_quota) exit 0 ;;
  invalid) echo "not-json-at-all"; exit 0 ;;
  slow) sleep 2; echo '{"ok":true}'; exit 0 ;;
  oversize) dd if=/dev/zero bs=1024 count=200 2>/dev/null | tr '\0' 'a'; exit 0 ;;
  api_spend) echo '{"spend":[{"currency":"USD","period":"monthly","spent":12.5,"limit":100.0}]}'; exit 0 ;;
  profile_echo) printf '{"profile":"%s"}\n' "${CLAUDE_CONFIG_DIR:-none}"; exit 0 ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let fake_s = fake.to_str().unwrap();

    // 1. Local runtime short-circuits to NotApplicable without even spawning a probe.
    let local_caps = capabilities_for(ProductKind::LocalRuntime, None, ExecutionMode::CliProbe);
    assert_eq!(
        run_bounded_structured_probe(
            &local_caps,
            fake_s,
            &["slow"],
            None,
            Duration::from_millis(50),
            MAX_PROBE_BYTES
        ),
        BoundedProbeResult::NotApplicable
    );

    // 2. Provider without quotas returns NoData cleanly.
    let claude_caps = capabilities_for(
        ProductKind::ClaudeCode,
        Some("2.1"),
        ExecutionMode::CliProbe,
    );
    assert_eq!(
        run_bounded_structured_probe(
            &claude_caps,
            fake_s,
            &["no_quota"],
            None,
            Duration::from_secs(2),
            MAX_PROBE_BYTES
        ),
        BoundedProbeResult::NoData
    );

    // 3. Multiple accounts get isolated per-process profiles.
    let p1 = root.join("p1");
    let p2 = root.join("p2");
    fs::create_dir_all(&p1).unwrap();
    fs::create_dir_all(&p2).unwrap();
    let r1 = run_bounded_structured_probe(
        &claude_caps,
        fake_s,
        &["profile_echo"],
        Some(&p1),
        Duration::from_secs(2),
        MAX_PROBE_BYTES,
    );
    let r2 = run_bounded_structured_probe(
        &claude_caps,
        fake_s,
        &["profile_echo"],
        Some(&p2),
        Duration::from_secs(2),
        MAX_PROBE_BYTES,
    );
    assert_eq!(
        r1,
        BoundedProbeResult::Json(serde_json::json!({"profile": p1.display().to_string()}))
    );
    assert_eq!(
        r2,
        BoundedProbeResult::Json(serde_json::json!({"profile": p2.display().to_string()}))
    );

    // 4. API provider returns structured currency/period/budget JSON.
    let api_caps = capabilities_for(ProductKind::ApiKey, None, ExecutionMode::CliProbe);
    match run_bounded_structured_probe(
        &api_caps,
        fake_s,
        &["api_spend"],
        None,
        Duration::from_secs(2),
        MAX_PROBE_BYTES,
    ) {
        BoundedProbeResult::Json(v) => {
            assert_eq!(v["spend"][0]["currency"], "USD");
            assert_eq!(v["spend"][0]["limit"], 100.0);
        }
        other => panic!("expected ApiKey spend JSON, got {other:?}"),
    }

    // 5. Invalid JSON and oversized outputs are rejected safely.
    assert!(matches!(
        run_bounded_structured_probe(
            &claude_caps,
            fake_s,
            &["invalid"],
            None,
            Duration::from_secs(2),
            MAX_PROBE_BYTES
        ),
        BoundedProbeResult::InvalidOutput(_)
    ));
    assert!(matches!(
        run_bounded_structured_probe(
            &claude_caps,
            fake_s,
            &["oversize"],
            None,
            Duration::from_secs(2),
            4096
        ),
        BoundedProbeResult::InvalidOutput(_)
    ));

    // 6. Slow provider is bounded by timeout and killed cleanly.
    assert_eq!(
        run_bounded_structured_probe(
            &claude_caps,
            fake_s,
            &["slow"],
            None,
            Duration::from_millis(120),
            MAX_PROBE_BYTES
        ),
        BoundedProbeResult::TimedOut
    );

    let _ = fs::remove_dir_all(&root);
}
