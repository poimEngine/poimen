//! Daemon handlers for PR CI/review feedback watching and draft delivery (P72 / #345).
//!
//! Strictly operator-only (blocked from agent panes in `allowed_for_pane`).

use super::{Shared, err, lock};
use crate::controllers::pr_feedback::{
    PrPollDecision, data_age_ms, decide_poll, ingest_poll_snapshot, send_prepared_draft,
};
use crate::git::fetch_pr_feedback_via_gh;
use crate::store::pr_feedback::{
    DEFAULT_MAX_AUTO_SENDS, DEFAULT_POLL_INTERVAL_SECS, PrFeedbackItem, PrFeedbackWatch,
};
use poimen_protocol::{
    ErrorCode, PrFeedbackItemInfo, PrFeedbackWatchInfo, RequestBody, ResponseBody,
};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const DEFAULT_THREAD_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_thread_uid(raw: &str) -> Result<Uuid, (ErrorCode, String)> {
    Uuid::parse_str(raw.trim()).map_err(|_| {
        (
            ErrorCode::InvalidRequest,
            format!("invalid thread_uid {raw:?}"),
        )
    })
}

fn watch_info(w: &PrFeedbackWatch) -> PrFeedbackWatchInfo {
    PrFeedbackWatchInfo {
        thread_uid: w.thread_uid.to_string(),
        pr_url: w.pr_url.clone(),
        pr_state: w.pr_state.as_str().into(),
        auto_send: w.auto_send,
        max_auto_sends: w.max_auto_sends,
        auto_sends_used: w.auto_sends_used,
        poll_interval_secs: w.poll_interval_secs,
        last_polled_at_ms: w.last_polled_at_ms,
        rate_limit_remaining: w.rate_limit_remaining,
        rate_limit_reset_at_ms: w.rate_limit_reset_at_ms,
    }
}

fn item_info(i: &PrFeedbackItem) -> PrFeedbackItemInfo {
    PrFeedbackItemInfo {
        dedup_key: i.dedup_key.clone(),
        kind: i.kind.as_str().into(),
        source_author: i.source_author.clone(),
        title: i.title.clone(),
        status: i.status.as_str().into(),
        observed_at_ms: i.observed_at_ms,
        draft_message: i.draft_message.clone(),
        delivered_message_uid: i.delivered_message_uid.clone(),
    }
}

fn decision_label(d: &PrPollDecision) -> String {
    match d {
        PrPollDecision::Fetch { .. } => "ready".into(),
        PrPollDecision::SkipClosed { pr_state } => format!("stopped_closed:{}", pr_state.as_str()),
        PrPollDecision::SkipRateLimited { retry_after_ms } => {
            format!("rate_limited:retry_after_ms={retry_after_ms}")
        }
        PrPollDecision::SkipNotDue { next_poll_in_ms } => {
            format!("not_due:next_poll_in_ms={next_poll_in_ms}")
        }
    }
}

fn build_status(shared: &Shared, thread_uid: Uuid) -> ResponseBody {
    let now = now_ms();
    let store = lock(&shared.store);
    let watch = match store.pr_feedback_watch(thread_uid) {
        Ok(Some(w)) => w,
        Ok(None) => {
            return err(
                ErrorCode::InvalidState,
                format!("no PR feedback watch registered for thread {thread_uid}"),
            );
        }
        Err(e) => return err(ErrorCode::Internal, format!("store error: {e}")),
    };
    let items = match store.list_pr_feedback_items(thread_uid) {
        Ok(list) => list,
        Err(e) => return err(ErrorCode::Internal, format!("store error: {e}")),
    };
    let decision = decide_poll(&watch, now);
    ResponseBody::PrFeedbackStatus {
        data_age_ms: data_age_ms(&watch, now),
        poll_decision: decision_label(&decision),
        watch: watch_info(&watch),
        items: items.iter().map(item_info).collect(),
    }
}

pub(super) fn handle(shared: &Shared, request: RequestBody) -> ResponseBody {
    match request {
        RequestBody::PrFeedbackWatch {
            thread_uid,
            pr_url,
            poll_interval_secs,
        } => {
            let uid = match parse_thread_uid(&thread_uid) {
                Ok(u) => u,
                Err((c, m)) => return err(c, m),
            };
            let Some(parsed) = crate::git::link(&pr_url)
                .filter(|l| l.kind == poimen_protocol::v2::pulls::RepoLinkKind::PullRequest)
            else {
                return err(
                    ErrorCode::InvalidRequest,
                    format!("invalid pull request URL: {pr_url:?}"),
                );
            };
            let secs = poll_interval_secs.unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
            if let Err(e) = lock(&shared.store).watch_pr_feedback(uid, &parsed.url, secs) {
                return err(ErrorCode::InvalidRequest, e.to_string());
            }
            build_status(shared, uid)
        }
        RequestBody::PrFeedbackStatus { thread_uid } => {
            let uid = match parse_thread_uid(&thread_uid) {
                Ok(u) => u,
                Err((c, m)) => return err(c, m),
            };
            build_status(shared, uid)
        }
        RequestBody::PrFeedbackSetAutoSend {
            thread_uid,
            enabled,
            max_auto_sends,
        } => {
            let uid = match parse_thread_uid(&thread_uid) {
                Ok(u) => u,
                Err((c, m)) => return err(c, m),
            };
            let cap = max_auto_sends.unwrap_or(DEFAULT_MAX_AUTO_SENDS);
            if let Err(e) = lock(&shared.store).set_pr_feedback_auto_send(uid, enabled, cap) {
                return err(ErrorCode::InvalidRequest, e.to_string());
            }
            build_status(shared, uid)
        }
        RequestBody::PrFeedbackPoll { thread_uid } => {
            let uid = match parse_thread_uid(&thread_uid) {
                Ok(u) => u,
                Err((c, m)) => return err(c, m),
            };
            let now = now_ms();
            let (pr_url, decision) = {
                let store = lock(&shared.store);
                let watch = match store.pr_feedback_watch(uid) {
                    Ok(Some(w)) => w,
                    Ok(None) => {
                        return err(
                            ErrorCode::InvalidState,
                            format!("no PR feedback watch registered for thread {uid}"),
                        );
                    }
                    Err(e) => return err(ErrorCode::Internal, e.to_string()),
                };
                let dec = decide_poll(&watch, now);
                (watch.pr_url, dec)
            };
            if let PrPollDecision::Fetch { etag } = decision {
                let snapshot = match fetch_pr_feedback_via_gh(&pr_url, etag.as_deref(), now) {
                    Ok(s) => s,
                    Err(e) => return err(ErrorCode::Internal, e),
                };
                let mut store = lock(&shared.store);
                if let Err(e) = ingest_poll_snapshot(
                    &mut store,
                    uid,
                    &snapshot,
                    now_ms(),
                    DEFAULT_THREAD_QUOTA_BYTES,
                ) {
                    return err(ErrorCode::InvalidState, e);
                }
            }
            build_status(shared, uid)
        }
        RequestBody::PrFeedbackSendDraft {
            thread_uid,
            dedup_key,
        } => {
            let uid = match parse_thread_uid(&thread_uid) {
                Ok(u) => u,
                Err((c, m)) => return err(c, m),
            };
            let mut store = lock(&shared.store);
            match send_prepared_draft(&mut store, uid, &dedup_key, DEFAULT_THREAD_QUOTA_BYTES) {
                Ok(msg_uid) => ResponseBody::PrFeedbackDraftSent {
                    thread_uid: uid.to_string(),
                    dedup_key,
                    message_uid: msg_uid.to_string(),
                },
                Err(e) => err(ErrorCode::InvalidState, e),
            }
        }
        _ => err(ErrorCode::InvalidRequest, "unsupported pr feedback request"),
    }
}
