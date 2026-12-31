//! A new provider starts with one explicit operator message. The preview
//! never starts a process, closes an agent or consumes a queued message.
use super::*;
use poimen_protocol::v2::{
    Reply,
    threads::{HandoffPlan, HandoffSubmit},
};

pub(in crate::server) fn handoff(
    shared: &Arc<Shared>,
    thread: Uuid,
    vendor: &str,
    submit: Option<HandoffSubmit>,
    deadline: u64,
) -> Result<Reply, &'static str> {
    let owner = owner(shared);
    let live = lock(&shared.conversations);
    let record = {
        let store = lock(&shared.store);
        if let Some(s) = &submit {
            check_text(&s.text)?;
            if s.text.trim().is_empty() {
                return Err("invalid_request");
            }
            if let Some(message) = store
                .sent_handoff(thread, s.request_id, vendor, &s.confirm, &s.text)
                .map_err(|e| e.code())?
            {
                return Ok(Reply::ThreadMessage { message });
            }
        }
        if store
            .flow_chat_model(thread)
            .map_err(|e| e.code())?
            .is_some()
        {
            return Err("conflict");
        }
        let record = store.thread(thread).map_err(|e| e.code())?;
        if store.active_turn(thread).map_err(|e| e.code())?.is_some() {
            return Err("turn_active");
        }
        if record.queued != 0 {
            return Err("queue_not_empty");
        }
        record
    };
    if live.contains_key(&thread) || record.agent {
        return Err("agent_open");
    }
    if !free(shared, &live, thread)? {
        return Err("busy");
    }
    let from = record.vendor.as_deref().ok_or("vendor_required")?;
    if from == vendor {
        return Err("same_vendor");
    }
    let target = agent(shared, &record, vendor)?;
    let context = lock(&shared.store)
        .handoff_context(thread)
        .map_err(|e| e.code())?;
    let mut handoff = HandoffPlan {
        thread,
        from: from.into(),
        vendor: vendor.into(),
        mode: target.mode.clone(),
        context,
        warning: concat!(
            "New ACP session in the same folder. Only the text you submit is sent. ",
            "No attachments or prior session. Permissions and capabilities are checked again. ",
            "A scheduled continuation will be cancelled."
        )
        .into(),
        confirm: String::new(),
    };
    // Bind the profile's actual invocation without exposing command arguments.
    let binding = serde_json::to_vec(&(
        &handoff,
        record.seq,
        record.mode,
        record.role,
        record.limit,
        &target.program,
        &target.args,
        &target.allowed,
    ))
    .map_err(|_| "internal")?;
    handoff.confirm = format!("{:x}", Sha256::digest(binding));
    crate::server::control::check(deadline)?;
    let Some(s) = submit else {
        if serde_json::to_vec(&handoff).map_err(|_| "internal")?.len() > 60 * 1024 {
            return Err("message_too_large");
        }
        return Ok(Reply::ThreadHandoff { handoff });
    };
    if handoff.confirm != s.confirm {
        return Err("conflict");
    }
    let (message, started) = lock(&shared.store)
        .send_with_files(
            &owner,
            thread,
            s.request_id,
            &s.text,
            Some(vendor),
            true,
            shared.threads_quota,
            None,
            Some(&s.confirm),
            target.account.as_deref(),
        )
        .map_err(|e| e.code())?;
    if started {
        run(shared, live, thread, s.text, Ok(target));
    }
    shared.control.signal();
    Ok(Reply::ThreadMessage { message })
}
