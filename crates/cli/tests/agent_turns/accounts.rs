//! #474: a thread keeps the account chosen when its vendor was chosen.
use super::*;
use std::os::unix::fs::DirBuilderExt;

/// Two `claude` accounts and one `codex` account, with their own profiles.
fn accounts(d: &Daemon, default: &str, unlinked: Option<&str>) {
    let mut out = String::from("schema_version = 1\n");
    for (id, provider, alias) in [
        ("id-a", "claude", "a"),
        ("id-b", "claude", "b"),
        ("id-c", "codex", "c"),
    ] {
        let dir = d.root.join(format!("profile-{alias}"));
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
        out += &format!(
            "[[account]]\nid = {id:?}\nprovider = {provider:?}\nalias = {alias:?}\naccess = \"subscription\"\nprofile = {:?}\ndefault = {}\n",
            dir.display().to_string(),
            alias == default || alias == "c",
        );
        if unlinked == Some(alias) {
            out += "unlinked_ms = 1\n";
        }
    }
    let file = d.root.join(".config/poimen/accounts.toml");
    fs::write(&file, out).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Send one message with `vendor` and return the profile the agent reported.
fn reply(d: &Daemon, thread: Uuid, vendor: &str) -> String {
    let turns = d.endings(thread).len() + 1;
    assert_eq!(d.send(thread, vendor, "hi"), "working");
    until("the agent did not reply", || {
        d.endings(thread).len() == turns
    });
    let text = d.text(thread, ItemKind::AgentMessage);
    let start = text.rfind("profile:").expect("no profile reply");
    text[start..].split('|').next().unwrap().to_string()
}

fn create(d: &Daemon, account: Option<&str>) -> Result<Uuid, String> {
    let request_id = Uuid::now_v7();
    d.try_call(Operation::ThreadCreate {
        workspace: "w1".into(),
        request_id,
        title: "accounts".into(),
        cwd: GitPath::new(d.root.as_os_str().as_encoded_bytes()),
        role: None,
        mode: None,
        account: account.map(str::to_owned),
    })?;
    Ok(request_id)
}

#[test]
fn each_thread_runs_with_its_own_account_and_keeps_it() {
    let mut d = Daemon::start("accounts");
    d.configure(&format!(
        "[vendors.claude]\ncommand = {AGENT:?}\nargs = [\"whoami\"]\nacp_mode = \"ask\"\n\
         [vendors.plain]\ncommand = {AGENT:?}\nargs = [\"whoami\"]\nacp_mode = \"ask\""
    ));
    let root = d.root.clone();
    let profile = |alias: &str| {
        format!(
            "profile:{}",
            root.join(format!("profile-{alias}")).display()
        )
    };

    // Without accounts.toml nothing changes.
    let t0 = d.thread();
    assert_eq!(reply(&d, t0, "claude"), "profile:none");
    assert_eq!(d.info(t0).account, None);

    accounts(&d, "a", None);
    // Explicit choice, shown before the first message, used by the process.
    let tb = create(&d, Some("b")).unwrap();
    assert_eq!(d.info(tb).account.unwrap().alias.as_deref(), Some("b"));
    let Reply::ThreadAccess { access } = d.call(Operation::ThreadAccess {
        thread: tb,
        vendor: Some("claude".into()),
    }) else {
        panic!()
    };
    assert_eq!(access.account.unwrap().id, "id-b");
    // A and B run at the same time, each with its own profile.
    let ta = d.thread();
    assert_eq!(d.send(tb, "claude", "hi"), "working");
    assert_eq!(d.send(ta, "claude", "hi"), "working");
    until("both replied", || {
        d.endings(tb).len() == 1 && d.endings(ta).len() == 1
    });
    assert!(
        d.text(tb, ItemKind::AgentMessage)
            .contains(&format!("{}|", profile("b")))
    );
    assert!(
        d.text(ta, ItemKind::AgentMessage)
            .contains(&format!("{}|", profile("a")))
    );
    assert_eq!(d.info(ta).account.unwrap().id, "id-a");

    // A new default only affects new work: a fork of A keeps A.
    accounts(&d, "b", None);
    let fork = Uuid::now_v7();
    d.call(Operation::ThreadFork {
        thread: ta,
        request_id: fork,
        turn: None,
        title: String::new(),
        worktree: false,
    });
    assert_eq!(d.info(fork).account.unwrap().id, "id-a");
    assert_eq!(reply(&d, fork, "claude"), profile("a"));
    // Reopening A after its agent closed, and after a daemon restart, keeps A.
    d.call(Operation::ThreadClose { thread: ta });
    until("the agent stayed", || !d.info(ta).agent);
    assert_eq!(reply(&d, ta, "claude"), profile("a"));
    d.crash(Duration::from_millis(200));
    d.call(Operation::ThreadClose { thread: ta });
    until("the agent stayed", || !d.info(ta).agent);
    assert_eq!(reply(&d, ta, "claude"), profile("a"));
    let fresh = d.thread();
    assert_eq!(reply(&d, fresh, "claude"), profile("b"));

    // A vendor without accounts runs as before.
    let tp = d.thread();
    assert_eq!(reply(&d, tp, "plain"), "profile:none");

    // Another provider's account is refused, never swapped.
    let tc = create(&d, Some("c")).unwrap();
    assert_eq!(
        d.message(send_op(tc, "claude")),
        "account_provider_mismatch"
    );
    assert_eq!(create(&d, Some("nobody")).unwrap_err(), "account_not_found");

    // Unlinking A blocks A's threads with a fixable reason instead of using B.
    accounts(&d, "b", Some("a"));
    let fork2 = Uuid::now_v7();
    d.call(Operation::ThreadFork {
        thread: ta,
        request_id: fork2,
        turn: None,
        title: String::new(),
        worktree: false,
    });
    assert_eq!(d.message(send_op(fork2, "claude")), "account_unavailable");
}

fn send_op(thread: Uuid, vendor: &str) -> Operation {
    Operation::ThreadSend {
        thread,
        request_id: Uuid::now_v7(),
        text: "hi".into(),
        vendor: Some(vendor.into()),
    }
}

#[test]
fn unlinking_account_blocks_queued_messages_instead_of_switching_to_new_default() {
    let d = Daemon::start("accounts-queue");
    d.configure(&format!(
        "[vendors.claude]\ncommand = {AGENT:?}\nargs = [\"whoami_steps\"]\nacp_mode = \"ask\""
    ));
    let profile = |alias: &str| {
        format!(
            "profile:{}",
            d.root.join(format!("profile-{alias}")).display()
        )
    };

    accounts(&d, "a", None);
    let ta = create(&d, Some("a")).unwrap();
    assert_eq!(d.send(ta, "claude", "step1"), "working");
    // Queue a second message while turn 1 is still running on account A.
    assert_eq!(d.send(ta, "claude", "step2"), "queued");
    assert_eq!(d.waiting(ta), vec!["step2"]);

    // Switch default A -> B and unlink A before the queued message can start.
    accounts(&d, "b", Some("a"));
    d.step("step1");
    until("turn 1 finishes", || d.endings(ta).len() == 1);
    until("queue pauses for unlinked account", || d.queue(ta).paused);

    let q = d.queue(ta);
    assert!(q.paused);
    assert!(d.info(ta).paused);
    assert_eq!(d.waiting(ta), vec!["step2"]);
    assert_eq!(d.endings(ta).len(), 1, "queued turn must not run on B");
    assert_eq!(
        d.message(send_op(ta, "claude")),
        "account_unavailable",
        "sending while A is unlinked must report account_unavailable"
    );

    // Reconnect A (keeping B as default), close the live agent so a fresh process
    // is launched, resume the queue, and verify step2 runs with A (never B).
    accounts(&d, "b", None);
    d.call(Operation::ThreadClose { thread: ta });
    until("old agent closed", || !d.info(ta).agent);
    d.resume(ta);
    d.step("step2");
    until("queued turn completes on reconnected A", || {
        d.endings(ta).len() == 2
    });
    let text = d.text(ta, ItemKind::AgentMessage);
    assert!(
        text.contains(&format!("{}|<step2>", profile("a"))),
        "step2 must use reconnected account A, got: {text}"
    );
    assert!(
        !text.contains(&profile("b")),
        "thread must never switch to default account B, got: {text}"
    );
}

#[test]
fn native_threads_retain_the_registry_owner_across_adapter_names() {
    let d = Daemon::start("native-billing");
    accounts(&d, "a", None);
    let file = d.root.join(".config/poimen/accounts.toml");
    let registry = fs::read_to_string(&file).unwrap().replacen(
        "access = \"subscription\"",
        "access = \"api_key\"",
        1,
    );
    fs::write(file, registry).unwrap();
    d.configure(&format!("[vendors.codex-acp]\ncommand = {AGENT:?}\nargs = [\"native_codex\"]\n[vendors.claude-api-acp]\ncommand = {AGENT:?}\nargs = [\"native_claude\"]"));
    for (alias, backend, provider) in [
        ("a", "claude-api-acp", "claude"),
        ("c", "codex-acp", "codex"),
    ] {
        let thread = create(&d, Some(alias)).unwrap();
        let expected = format!(
            "profile:{}",
            d.root.join(format!("profile-{alias}")).display()
        );
        assert_eq!(reply(&d, thread, backend), expected);
        assert_eq!(d.info(thread).account.unwrap().provider, provider);
    }
    let rejected = create(&d, Some("b")).unwrap();
    assert_eq!(
        d.message(send_op(rejected, "claude-api-acp")),
        "claude_api_account_required"
    );
}
