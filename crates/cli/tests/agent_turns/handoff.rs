use super::*;
use poimen_protocol::v2::threads::{HandoffPlan, HandoffSubmit};

fn close(d: &Daemon, thread: Uuid) {
    d.call(Operation::ThreadClose { thread });
    until("the old agent stayed", || !d.info(thread).agent);
}

fn preview(d: &Daemon, thread: Uuid, vendor: &str) -> Result<HandoffPlan, String> {
    let Reply::ThreadHandoff { handoff } = d.try_call(Operation::ThreadHandoff {
        thread,
        vendor: vendor.into(),
        submit: None,
    })?
    else {
        panic!()
    };
    Ok(handoff)
}

fn send(plan: &HandoffPlan, request_id: Uuid, text: &str) -> Operation {
    Operation::ThreadHandoff {
        thread: plan.thread,
        vendor: plan.vendor.clone(),
        submit: Some(HandoffSubmit {
            request_id,
            confirm: plan.confirm.clone(),
            text: text.into(),
        }),
    }
}

#[test]
fn cli_sends_only_the_edit_and_does_not_resume_the_old_session() {
    let mut d = Daemon::start("handoff-cli");
    let (t, _) = d.turn("complete");
    assert_eq!(preview(&d, t, "resumable").unwrap_err(), "agent_open");
    close(&d, t);
    let id = t.to_string();
    let mut args = vec!["thread", "handoff", &id, "--vendor", "resumable"];
    let result = d.run(&args);
    assert!(result.status.success(), "{result:?}");
    let out: Value = serde_json::from_slice(&result.stdout).unwrap();
    let plan = &out["handoff"];
    assert_eq!(plan["from"], "complete");
    assert!(plan["context"].as_str().unwrap().contains("world"));
    assert!(!d.info(t).agent);
    let request = Uuid::now_v7().to_string();
    args.extend([
        "--confirm",
        plan["confirm"].as_str().unwrap(),
        "--request-id",
        &request,
        "--",
        "edited",
    ]);
    let sent = d.run(&args);
    assert!(sent.status.success(), "{sent:?}");
    until("new agent did not reply", || d.endings(t).len() == 2);
    let text = d.text(t, ItemKind::AgentMessage);
    assert!(text.contains("[new] Hello edited"), "{text}");
    assert_eq!(text.matches("world").count(), 1);
    close(&d, t);
    d.crash(Duration::ZERO);
    let again = d.run(&args);
    assert!(again.status.success(), "{again:?}");
    assert!(!d.info(t).agent);
    assert_eq!(d.endings(t).len(), 2);
    assert_eq!(d.info(t).vendor.as_deref(), Some("resumable"));
    let Reply::ThreadUsage { usage } = d.call(Operation::ThreadUsage { thread: t }) else {
        panic!()
    };
    assert_eq!(
        usage
            .turns
            .iter()
            .map(|t| t.vendor.as_deref())
            .collect::<Vec<_>>(),
        [Some("complete"), Some("resumable")]
    );
}

#[test]
fn fork_and_fallback_summary_cannot_reintroduce_withheld_context() {
    let d = Daemon::start("handoff-fork");
    let (source, _) = d.turn("resumable");
    let out = d.run(&["thread", "fork", &source.to_string()]);
    assert!(out.status.success(), "{out:?}");
    let fork: Value = serde_json::from_slice(&out.stdout).unwrap();
    let t = fork["thread"]["thread"].as_str().unwrap().parse().unwrap();
    let p = preview(&d, t, "complete").unwrap();
    assert!(p.context.contains("world"));
    assert_eq!(d.message(send(&p, Uuid::now_v7(), "edited")), "working");
    until("first answer missing", || d.endings(t).len() == 1);
    assert!(!d.text(t, ItemKind::AgentMessage).contains("world"));
    close(&d, t);
    assert_eq!(d.send(t, "complete", "second"), "working");
    until("second answer missing", || d.endings(t).len() == 2);
    let said = d.text(t, ItemKind::AgentMessage);
    assert!(!said.contains("world"), "{said}");
    assert!(said.contains("edited") && said.contains("second"));
    assert_eq!(d.info(source).vendor.as_deref(), Some("resumable"));
    close(&d, t);
    let next = preview(&d, t, "resumable").unwrap();
    assert!(!next.context.contains("world"));
}

#[test]
fn preview_expires_and_later_summaries_start_at_the_handoff() {
    let d = Daemon::start("handoff-recheck");
    let (t, _) = d.turn("resumable");
    close(&d, t);
    let p = preview(&d, t, "complete").unwrap();
    assert_eq!(d.send(t, "resumable", "private"), "working");
    until("old vendor stalled", || d.endings(t).len() == 2);
    close(&d, t);
    assert_eq!(d.message(send(&p, Uuid::now_v7(), "edited")), "conflict");
    assert_eq!(d.send(t, "complete", "bypass"), "conflict");
    let p = preview(&d, t, "complete").unwrap();
    assert!(p.context.contains("private"));
    let id = Uuid::now_v7();
    assert_eq!(d.message(send(&p, id, "edited")), "working");
    until("handoff stalled", || d.endings(t).len() == 3);
    close(&d, t);
    assert_eq!(d.message(send(&p, id, "different")), "conflict");
    let next = preview(&d, t, "resumable").unwrap();
    assert!(next.context.contains("edited"));
    assert!(!next.context.contains("private"));
    assert_eq!(d.send(t, "complete", "follow up"), "working");
    until("fallback stalled", || d.endings(t).len() == 4);
    let said = d.text(t, ItemKind::AgentMessage);
    assert_eq!(said.matches("private").count(), 1, "{said}");
}

#[test]
fn pending_messages_and_incompatible_modes_block_a_switch() {
    let d = Daemon::start("handoff-queue");
    let t = d.thread_with(None, Some(PermissionMode::Edit)).unwrap();
    assert_eq!(d.send(t, "modes", "first"), "working");
    assert_eq!(preview(&d, t, "complete").unwrap_err(), "turn_active");
    assert_eq!(d.send(t, "modes", "second"), "queued");
    close(&d, t);
    assert_eq!(preview(&d, t, "complete").unwrap_err(), "queue_not_empty");
    assert_eq!(d.waiting(t), ["second"]);
    d.call(Operation::ThreadQueueClear {
        thread: t,
        version: d.queue(t).version,
    });
    assert_eq!(preview(&d, t, "modes_ask").unwrap_err(), "mode_unavailable");
    assert_eq!(preview(&d, t, "modes_slow").unwrap().mode, "write");
    assert_eq!(d.info(t).vendor.as_deref(), Some("modes"));
}

#[test]
fn profile_switch_preserves_each_turn_identity_and_pins_the_reviewed_command() {
    let d = Daemon::start("handoff-profile");
    let profiles = |dest: &str| {
        d.configure(&format!(
            "[vendors.source]\ncommand = {AGENT:?}\nargs = [\"profile_a\"]\nacp_mode = \"ask\"\n\
         [vendors.target]\ncommand = {AGENT:?}\nargs = [{dest:?}]\nacp_mode = \"ask\""
        ))
    };
    profiles("profile_b");
    let (t, _) = d.turn("source");
    close(&d, t);
    let p = preview(&d, t, "target").unwrap();
    profiles("profile_a");
    let id = Uuid::now_v7();
    assert_eq!(d.message(send(&p, id, "approved")), "conflict");
    assert_eq!(d.info(t).vendor.as_deref(), Some("source"));
    profiles("profile_b");
    assert_eq!(d.message(send(&p, id, "approved")), "working");
    until("missing profile reply", || d.endings(t).len() == 2);
    let Reply::ThreadUsage { usage } = d.call(Operation::ThreadUsage { thread: t }) else {
        panic!()
    };
    assert_eq!(usage.turns.len(), 2);
    for (row, (vendor, profile)) in usage
        .turns
        .iter()
        .zip([("source", "profile_a"), ("target", "profile_b")])
    {
        assert_eq!(row.vendor.as_deref(), Some(vendor));
        assert_eq!(
            row.usage.account.as_ref().unwrap(),
            &format!("account-{profile}")
        );
        assert_eq!(
            row.usage.model.as_ref().unwrap(),
            &format!("model-{profile}")
        );
    }
}
