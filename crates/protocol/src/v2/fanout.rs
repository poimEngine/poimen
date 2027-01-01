//! One task given to several agents, each in its own worktree. See
//! `docs/architecture/fanout.md`.

use super::threads::PermissionMode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Who makes one attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AttemptSpec {
    pub vendor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FanoutState {
    Running,
    Done,
    Picked,
    Cancelled,
    Discarded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Starting,
    Running,
    Finished,
    Failed,
    Stopped,
    Discarded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    None,
    Running,
    Passed,
    Failed,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AttemptInfo {
    pub index: u8,
    pub spec: AttemptSpec,
    pub thread: Option<Uuid>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub state: AttemptState,
    /// A short code.
    pub reason: String,
    pub checks: ChecksState,
    pub checks_exit: Option<i32>,
    /// Milliseconds the check command took; `None` until it has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_ms: Option<u64>,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    /// Changed files and lines against the base revision.
    pub files: Option<u32>,
    pub added: Option<u64>,
    pub removed: Option<u64>,
    pub tokens: Option<u64>,
    /// `None` means the provider did not report it.
    pub cost_micros: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FanoutInfo {
    pub fanout: Uuid,
    pub workspace: String,
    pub base_rev: String,
    pub base_branch: String,
    pub task: String,
    pub checks: Vec<String>,
    pub state: FanoutState,
    pub winner: Option<u8>,
    pub pull_request: Option<String>,
    pub created_ms: i64,
    pub attempts: Vec<AttemptInfo>,
}

/// The 8 hex digits that name a fan-out's worktrees, branches and commits.
pub fn short_id(fanout: Uuid) -> String {
    fanout.simple().to_string()[24..].to_owned()
}

/// What discarding one attempt would remove.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DiscardItem {
    pub index: u8,
    pub worktree: String,
    pub branch: String,
    /// It has uncommitted changes.
    pub dirty: bool,
    /// It has commits the base revision does not.
    pub unmerged: bool,
    /// Its worktree is already gone from disk.
    #[serde(default)]
    pub missing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{Operation, Reply, Uuid, pulls::PullDraft, threads::PermissionMode};
    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::{Value, json};

    fn round_trip<T: Serialize + DeserializeOwned>(value: T) -> Value {
        let sent = serde_json::to_value(value).unwrap();
        let read: T = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), sent);
        sent
    }

    #[test]
    fn fanout_operations_round_trip() {
        let id = Uuid::from_u128(1);
        let spec = AttemptSpec {
            vendor: "codex".into(),
            account: Some("work".into()),
            role: None,
            mode: Some(PermissionMode::Edit),
        };
        for operation in [
            Operation::FanoutStart {
                workspace: "w1".into(),
                request_id: id,
                cwd: crate::v2::git::GitPath::new(b"/repo"),
                task: "add retry".into(),
                attempts: vec![spec.clone()],
                checks: vec!["cargo".into(), "test".into()],
            },
            Operation::FanoutGet { fanout: id },
            Operation::FanoutList { workspace: None },
            Operation::FanoutCancel { fanout: id },
            Operation::FanoutPick {
                fanout: id,
                attempt: 1,
                confirm: Some("token".into()),
                title: None,
                description: None,
                draft: true,
                env: [("GH_TOKEN".into(), "x".into())].into(),
            },
            Operation::FanoutDiscard {
                fanout: id,
                attempts: vec![],
                confirm: None,
            },
        ] {
            let method = operation.capability();
            assert_eq!(round_trip(operation)["method"], method);
        }

        // What a client may leave out.
        let bare: Operation = serde_json::from_value(json!({
            "method": "fanout_start", "workspace": "w1", "request_id": id, "cwd": "L3JlcG8=",
            "task": "t", "attempts": [{"vendor": "claude"}],
        }))
        .unwrap();
        assert!(matches!(bare, Operation::FanoutStart { checks, .. } if checks.is_empty()));

        let info = FanoutInfo {
            fanout: id,
            workspace: "w1".into(),
            base_rev: "a".repeat(40),
            base_branch: "main".into(),
            task: "add retry".into(),
            checks: vec![],
            state: FanoutState::Picked,
            winner: Some(1),
            pull_request: Some("https://github.com/o/r/pull/1".into()),
            created_ms: 1,
            attempts: vec![AttemptInfo {
                index: 1,
                spec,
                thread: Some(id),
                worktree: Some("/w".into()),
                branch: Some("fanout-1".into()),
                state: AttemptState::Finished,
                reason: String::new(),
                checks: ChecksState::Passed,
                checks_exit: Some(0),
                checks_ms: Some(1500),
                started_ms: Some(1),
                finished_ms: Some(2),
                files: Some(1),
                added: Some(2),
                removed: Some(0),
                tokens: Some(10),
                cost_micros: None,
            }],
        };
        let draft = PullDraft {
            worktree: id,
            version: "v".into(),
            remote: "origin".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            branch: "fanout-1".into(),
            base: "main".into(),
            head: "b".repeat(40),
            commits: vec![],
            commits_total: 0,
            title: "t".into(),
            description: "d".into(),
            proposed_by: None,
            existing: None,
            uncommitted: true,
            links: vec![],
        };
        for reply in [
            Reply::Fanout {
                fanout: Box::new(info.clone()),
            },
            Reply::Fanouts {
                fanouts: vec![info.clone()],
            },
            Reply::FanoutPickPreview {
                draft: Box::new(draft),
                confirm: "token".into(),
            },
            Reply::FanoutDiscardPreview {
                items: vec![DiscardItem {
                    index: 2,
                    worktree: "/w2".into(),
                    branch: "fanout-2".into(),
                    dirty: true,
                    unmerged: false,
                    missing: false,
                }],
                confirm: "token".into(),
            },
            Reply::FanoutPicked {
                fanout: Box::new(info),
                url: "https://github.com/o/r/pull/1".into(),
            },
        ] {
            round_trip(reply);
        }
        assert_eq!(round_trip(FanoutState::Picked), "picked");
    }
}
