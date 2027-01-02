//! Per-user daemon: serves clients and tracks sessions. It starts a holder process but never links the holder crate.

mod access;
pub mod adapters;
mod admission;
pub mod agent_channel;
pub mod artifacts;
pub mod auth;
mod cleanup;
pub mod controllers;
mod git;
mod holder_client;
pub mod netd_client;
pub use netd_client::{NetSettings, default_key_path, default_state_path, find_helper};
mod peer_reads;
pub use peer_reads::PeerReads;
pub mod plugins;
pub mod projections;
mod queue;
mod reconcile;
pub mod scheduler;
mod server;
mod ssh_host;
mod store;
pub use store::clients::client_verifier;
pub mod terminal_client;
pub mod terminal_host;
mod topology_state;
mod transport;
pub mod watch;

pub use holder_client::{HolderMeta, probe_holder, query_status, read_meta};
pub use reconcile::{ReconcileReport, reconcile};
pub use server::serve_until_with_net;
pub use server::{
    Config, install_claude_statusline_bridge, remove_claude_statusline_bridge, serve, serve_until,
    serve_until_with_governor,
};
pub use store::assignments::{
    ASSIGNMENT_KIND, AckAssignmentStop, AssignmentClaimRecord, AssignmentOffer, AssignmentPhase,
    AssignmentSpec, CancelAssignment, CancelOutcome, ClaimAssignment, ClaimReceipt, CommitStart,
    CommitStartReceipt, DEFAULT_CLAIM_TTL_MS, FinishAssignment, PullWait, RemoteAttempt,
    RemoteAttemptPhase, RemoteReservation, StopAckReceipt, parse_assignment,
};
pub use store::attachments::{AttachmentLimits, AttachmentUpload};
pub use store::autonomy::AutonomyDecisionRecord;
pub use store::issue_threads::IssueThreadLink;
pub use store::partitions::{
    GroupLease, PartitionError, PartitionMessage, PublishOutcome, TopicRecord,
};
pub use store::peers::{Denied, PeerDenied, PeerGrant, valid_peer};
pub use store::pr_feedback::{
    DEFAULT_MAX_AUTO_SENDS, DEFAULT_POLL_INTERVAL_SECS, FeedbackKind, FeedbackStatus,
    MAX_AUTO_SENDS_CAP, MAX_POLL_INTERVAL_SECS, MIN_POLL_INTERVAL_SECS, PrFeedbackItem,
    PrFeedbackWatch, PrState,
};
pub use store::results::{
    AcceptRemoteResult, AckRemoteResult, AckResultReceipt, DEFAULT_OUTBOX_TTL_MS,
    PublishRemoteResult, PublishedResultReceipt, RESULT_KIND, RemoteMailboxMessage,
    RemoteMessageKind, RemoteResultPhase, RemoteResultSpec, ResultAcceptance, ResultReceiptRecord,
    parse_remote_result, sha256_hex,
};
pub use store::schedules::{
    CreateSchedule, OccurrenceRecord, OccurrenceStatus, ReserveOutcome, ScheduleError,
    ScheduleRecord,
};
pub use store::{RequestOutcome, RequestReconcileReport, Store, state_db_path};
pub use store::{ThreadAttempt, ThreadError, ThreadRecord};
pub use transport::{
    OwnedSocket, current_uid, default_runtime_dir, ensure_owned_dir, session_dir, sessions_dir,
    socket_path,
};

/// Conditional resource projection failures.
pub use store::{Receipt, ResourceCommand, ResourceError};
pub mod validation;
