//! Bounded autonomy policy controller: preview, durable decision logging, and strict
//! enforcement without silent provider substitution (A21, A23, A24, A26 · P25 / #171).

use crate::store::Store;
use crate::store::autonomy::AutonomyDecisionRecord;
use poimen_config::policy::{
    AutonomyOutcome, AutonomyPolicy, AutonomyRequest, PolicyPreview, evaluate_autonomy,
};
use std::io;
use uuid::Uuid;

/// Outcome of evaluating and recording an automated assignment request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedDecision {
    pub decision_uid: Uuid,
    pub preview: PolicyPreview,
}

/// Controller enforcing user-defined autonomy bounds before any automated assignment launches.
pub struct AutonomyController;

impl AutonomyController {
    /// Side-effect-free preview of how `policy` evaluates `req`.
    pub fn preview(policy: &AutonomyPolicy, req: &AutonomyRequest) -> PolicyPreview {
        evaluate_autonomy(policy, req)
    }

    /// Evaluate `req` against `policy` and persist an auditable decision record (no secrets).
    /// Returns [`RecordedDecision`] where `preview.auto_launch_allowed` is `true` ONLY when
    /// `policy.enabled == true` and every configured bound is satisfied. Never substitutes a
    /// provider (`preview.provider_substituted == false`).
    pub fn evaluate_and_record(
        store: &Store,
        policy: &AutonomyPolicy,
        req: &AutonomyRequest,
        actor: &str,
        now_ms: i64,
    ) -> io::Result<RecordedDecision> {
        let preview = evaluate_autonomy(policy, req);
        let decision_uid = Uuid::now_v7();
        let (outcome_str, violations_json) = match &preview.outcome {
            AutonomyOutcome::Authorized => ("authorized", "[]".to_owned()),
            AutonomyOutcome::AwaitingAuthorization { violations } => (
                "awaiting_authorization",
                serde_json::to_string(violations).unwrap_or_else(|_| "[]".into()),
            ),
            AutonomyOutcome::BlockedDisabled => ("blocked_disabled", "[]".to_owned()),
            AutonomyOutcome::BlockedSecrets => ("blocked_secrets", "[]".to_owned()),
        };
        let rec = AutonomyDecisionRecord {
            decision_uid,
            policy_name: policy.name.clone(),
            actor: actor.to_owned(),
            host: req.host.clone(),
            provider: req.provider.clone(),
            outcome: outcome_str.into(),
            auto_launch_allowed: preview.auto_launch_allowed,
            provider_substituted: false,
            violations_json,
            created_at_ms: now_ms,
        };
        store.record_autonomy_decision(&rec)?;
        Ok(RecordedDecision {
            decision_uid,
            preview,
        })
    }

    /// Read persisted decisions from the durable audit log.
    pub fn list_decisions(
        store: &Store,
        policy_name: Option<&str>,
    ) -> io::Result<Vec<AutonomyDecisionRecord>> {
        store.list_autonomy_decisions(policy_name)
    }
}
