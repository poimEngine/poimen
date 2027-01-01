//! #474: a thread keeps the account chosen when its vendor was chosen.
use super::*;
use std::os::unix::fs::DirBuilderExt;

/// Two `claude` accounts and one `codex` account, with their own profiles.
fn accounts(d: &Daemon, default: &str, unlinked: Option<&str>) {
    fixture_accounts(d, default, unlinked, "subscription");
}

fn fixture_accounts(d: &Daemon, default: &str, unlinked: Option<&str>, claude_access: &str) {
    let mut out = String::from("schema_version = 1\n");
    for (id, provider, alias) in [
        ("id-a", "claude", "a"),
        ("id-b", "claude", "b"),
        ("id-c", "codex", "c"),
    ] {
        let dir = d.root.join(format!("profile-{alias}"));
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
        let access = if provider == "claude" {
            claude_access
        } else {
            "subscription"
        };
        out += &format!(
            "[[account]]\nid = {id:?}\nprovider = {provider:?}\nalias = {alias:?}\naccess = {access:?}\nprofile = {:?}\ndefault = {}\n",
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

/// Send actual terminal escape sequences through the TUI and check each recipient
/// independently, using a real shell and the repository's offline ACP fixture.
#[test]
fn native_chat_split_routes_input_and_transfers_only_reviewed_context() {
    let d = Daemon::start("split-accounts");
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("python3"))
        .find(|path| path.is_file())
        .expect("python3 for the offline ACP fixture");
    d.configure(&format!(
        "[vendors.claude-api-acp]\ncommand = {python:?}\nargs = [{AGENT:?}, \"native_split\"]\ndefault_model = \"fixture-model\"\nacp_mode = \"ask\""
    ));
    fixture_accounts(&d, "a", None, "api_key");
    let original = create(&d, Some("a")).unwrap();
    let other = create(&d, Some("b")).unwrap();
    assert!(d.run(&["start", "--", "/bin/sh", "-i"]).status.success());

    const FOCUS: &str = "\x1b[17~";
    const DETACH: &str = "\x1b[18~";
    const REOPEN: &str = "\x1b[19~";
    const ACCOUNTS: &str = "\x1b[20~";
    let mut tui = Tui::with_width(&d, &["--ascii"], 144);
    tui.see("[RW]");
    tui.press("marker=survived; echo SHELL_READY\r");
    tui.see("SHELL_READY");
    tui.press("\x1c:accounts\r");
    tui.see("Cuentas y uso");
    tui.press("t");
    tui.see("Threads for id-a");
    tui.see("[ready]");
    tui.press("\ri");
    tui.see("Enter send");
    tui.press("chat-only");
    tui.see("chat-only");
    assert!(tui.screen.text().contains("SHELL_READY"));
    tui.press(FOCUS);
    tui.see(">Shell");
    let side_by_side = d.root.join("beside");
    tui.press(&format!("printf beside > {}\r", side_by_side.display()));
    until("focused shell received the command beside chat", || {
        fs::read_to_string(&side_by_side).is_ok_and(|s| s == "beside")
    });
    assert!(tui.screen.text().contains("chat-only"));
    assert!(d.changes(original).is_empty());
    tui.press(FOCUS);
    tui.see(">Chat");
    tui.press(DETACH);
    tui.see(">Shell");
    let receipt = d.root.join("receipt");
    tui.press(&format!(
        "printf '%s' \"$marker\" > {}\r",
        receipt.display()
    ));
    until("the same shell handled the command", || {
        fs::read_to_string(&receipt).is_ok_and(|s| s == "survived")
    });
    tui.press(REOPEN);
    tui.see("chat-only");
    tui.press(FOCUS);
    tui.see(">Shell");
    tui.press(DETACH);
    tui.see(">Chat");
    let unknown_model = d.root.join("profile-a/unknown-model");
    fs::write(&unknown_model, "").unwrap();
    tui.press("-sent\r");
    tui.see("model_unavailable");
    assert!(d.changes(original).is_empty());
    fs::remove_file(unknown_model).unwrap();
    let wrong_billing = d.root.join("profile-a/wrong-billing");
    fs::write(&wrong_billing, "").unwrap();
    tui.press("\r");
    tui.see("claude_api_auth_required");
    assert!(d.changes(original).is_empty());
    fs::remove_file(wrong_billing).unwrap();
    tui.press("\r");
    until("one turn on account A", || d.endings(original).len() == 1);
    assert_eq!(d.text(original, ItemKind::UserMessage), "chat-only-sent");
    assert!(
        d.text(original, ItemKind::AgentMessage)
            .contains("profile-a")
    );
    assert!(d.changes(other).is_empty());

    // The daemon can finish before the chat has painted the response.
    tui.see("profile-a");
    tui.press(ACCOUNTS);
    tui.see("Cuentas y uso");
    tui.press("jx");
    tui.see("Transfer to id-b");
    tui.press("discarded text");
    tui.escape("chat-only-sent");
    assert_eq!(
        d.one(&["list", "w1"])["page"]["threads"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    tui.press(ACCOUNTS);
    tui.see("Cuentas y uso");
    tui.press("jx");
    tui.see("Transfer to id-b");
    tui.press("approved summary");
    tui.see("approved summary");
    let threads = || {
        d.one(&["list", "w1"])["page"]["threads"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert_eq!(threads().len(), 2);
    tui.press("\x13");
    tui.see("claude-api-acp@b");
    let linked = threads()
        .into_iter()
        .find(|t| t["title"] == format!("Continued from {original}"))
        .unwrap();
    let destination = linked["thread"].as_str().unwrap().parse().unwrap();
    assert_eq!(d.info(destination).account.unwrap().id, "id-b");
    assert!(d.changes(destination).is_empty());
    tui.press("\r");
    until("one turn on account B", || {
        d.endings(destination).len() == 1
    });
    assert_eq!(
        d.text(destination, ItemKind::UserMessage),
        "approved summary"
    );
    assert!(
        d.text(destination, ItemKind::AgentMessage)
            .contains("profile-b")
    );
    assert_eq!(d.text(original, ItemKind::UserMessage), "chat-only-sent");
    tui.escape("B open source thread");
    tui.press("r");
    tui.see("New conversation title");
    tui.press("Follow-up\r");
    until("#591 renamed the destination", || {
        d.info(destination).title == "Follow-up"
    });
    tui.press(REOPEN);
    tui.see(">Shell");
    tui.press(&format!(
        "printf '%s' \"$marker\" >> {}\r",
        receipt.display()
    ));
    until("shell state survived its detach", || {
        fs::read_to_string(&receipt).is_ok_and(|s| s == "survivedsurvived")
    });
    tui.pty.kill().unwrap();

    // The same bound thread can be selected in a fresh, narrow terminal.
    let mut narrow = Tui::with_width(&d, &["--ascii"], 64);
    narrow.see("[RW]");
    narrow.press("\x1c:accounts\r");
    narrow.see("Cuentas y uso");
    narrow.press("t");
    narrow.see("[ready]");
    narrow.press("\r");
    narrow.see("chat-only-sent");
    narrow.press(FOCUS);
    narrow.see(">Shell");
    assert!(!narrow.screen.text().contains("chat-only-sent"));
    narrow.press(FOCUS);
    narrow.see("chat-only-sent");
    narrow.press(ACCOUNTS);
    narrow.see("Cuentas y uso");
    narrow.press("jt");
    narrow.see("Follow-up");
    narrow.press("\r");
    narrow.see("approved summary");
    narrow.press("B");
    narrow.see("chat-only-sent");
    assert!(!narrow.screen.text().contains("approved summary"));
    narrow.pty.kill().unwrap();
}

#[test]
fn canvas_proposal_contacts_only_the_reviewed_assistant_and_applies_to_draft() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use poimen_tui::patterns_studio::{PatternsStudio, StudioEffect};
    let d = Daemon::start("canvas-proposal");
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .expect("Python for the offline ACP fixture")
        .canonicalize()
        .unwrap();
    d.configure(&format!(
        "[vendors.codex-acp]\ncommand={python:?}\nargs=[{AGENT:?},'canvas_proposal']"
    ));
    accounts(&d, "a", None);
    let config = d.root.join(".config");
    let config_file = config.join("poimen/config.toml");
    let raw = fs::read_to_string(&config_file).unwrap();
    let cfg = poimen_config::resolve(Some((&raw, "config.toml")), None)
        .unwrap()
        .config;
    let dir = d.root.join(".poimen/patterns");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let src = include_str!("../../../../tests/fixtures/flows/review.toml");
    let path = dir.join("review.toml");
    fs::write(&path, src).unwrap();
    let socket = d.root.join("run/daemon.sock");
    let starts = d.root.join("canvas-adapter-starts");
    for _ in 0..10 {
        let mut browser =
            PatternsStudio::connected(&config, &d.root, &cfg, &socket, "w1".into()).unwrap();
        browser.reload_patterns(Some("review")).unwrap();
        browser.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    assert!(!starts.exists());
    assert!(
        poimen_sdk::PoimenClient::connect(&socket)
            .unwrap()
            .list_sessions()
            .unwrap()
            .is_empty()
    );
    let mut s = PatternsStudio::open(&config, &d.root, &cfg).unwrap();
    s.attach_library(&socket, "w1".into()).unwrap();
    s.reload_patterns(Some("review")).unwrap();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    s.handle_key(key(KeyCode::Char('P')));
    s.handle_key(key(KeyCode::Right)); // explicitly pick the single eligible assistant
    s.handle_key(key(KeyCode::Tab));
    for c in "Add a read-only Codex reviewer after implementation".chars() {
        s.handle_key(key(KeyCode::Char(c)));
    }
    s.handle_key(key(KeyCode::Enter));
    let log = d.root.join("canvas-proposal-received");
    assert!(!log.exists());
    assert!(!starts.exists());
    let StudioEffect::AskAssistant(req) = s.handle_key(key(KeyCode::Char('S'))) else {
        panic!("{} {:?}", s.notice, s.form)
    };
    assert_eq!(req.account, "id-c");
    assert_eq!(req.vendor, "codex-acp");
    s.start_proposal(req, socket.clone(), "w1".into());
    until("assistant response", || s.poll_proposal());
    assert!(s.notice.contains("Review the diff"), "{}", s.notice);
    s.handle_key(key(KeyCode::Char('A')));
    assert!(s.dirty, "{}", s.notice);
    assert_eq!(
        s.current_pattern().unwrap().flow.nodes.last().unwrap().id,
        "second-review"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), src);
    let received = fs::read_to_string(log).unwrap();
    assert!(received.starts_with(d.root.join("profile-c").to_str().unwrap()));
    assert_eq!(received.lines().count(), 1);
    assert_eq!(fs::read_to_string(starts).unwrap().lines().count(), 1);
    // A second workspace client indexes an external edit while the reviewed
    // proposal remains based on the older revision.
    s.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(s.draft.as_ref().unwrap().source(), src);
    let base = received.split_whitespace().last().unwrap();
    let patch = serde_json::json!({"base": base, "operations": [
        {"op":"add_reader", "id":"another-review", "role":"reviewer", "vendor":"codex", "output":"text"},
        {"op":"feed","from":"patch","to":"another-review","input":"changes"}
    ]});
    s.review_proposal(&patch.to_string()).unwrap();
    fs::write(&path, format!("# concurrent edit\n{src}")).unwrap();
    let mut second = PatternsStudio::open(&config, &d.root, &cfg).unwrap();
    second.attach_library(&socket, "w1".into()).unwrap();
    s.handle_key(key(KeyCode::Char('A')));
    assert!(s.notice.contains("Stale library revision"), "{}", s.notice);
    assert_eq!(s.draft.as_ref().unwrap().source(), src);
    let mut client = poimen_sdk::PoimenClient::connect(&socket).unwrap();
    let body = client
        .call(poimen_protocol::RequestBody::EventRun {
            action: poimen_protocol::coordination::EventRunAction::List {
                workspace: Some("w1".parse().unwrap()),
            },
        })
        .unwrap();
    assert!(
        matches!(body,poimen_protocol::ResponseBody::EventRun {data} if data["runs"]==serde_json::json!([]))
    );
}

#[test]
fn canvas_recovers_incomplete_source_after_the_tui_process_exits() {
    let d = Daemon::start("canvas-reattach");
    let library = d.root.join(".config/poimen/patterns");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&library)
        .unwrap();
    let path = library.join("aaa-reattach.toml");
    let source = include_str!("../../../../tests/fixtures/flows/review.toml");
    fs::write(&path, source).unwrap();
    assert!(
        d.run(&[
            "start",
            "--",
            "/bin/sh",
            "-c",
            "echo canvas-shell; exec cat"
        ])
        .status
        .success()
    );
    let open = || {
        let mut tui = Tui::open(&d, &["--ascii"]);
        tui.see("canvas-shell");
        tui.press("\x1c:patterns\r");
        tui.see("Patterns Studio");
        tui
    };
    let mut first = open();
    first.see("aaa-reattach");
    first.press("mi!");
    first.see("Stale preview");
    let checkpoints = d.root.join(".config/poimen/canvas-drafts");
    until("private canvas checkpoint", || {
        fs::read_dir(&checkpoints).is_ok_and(|rows| {
            rows.flatten().any(|row| {
                row.path().extension().is_some_and(|ext| ext == "json")
                    && fs::read_to_string(row.path()).is_ok_and(|text| text.contains("!version"))
            })
        })
    });
    first.pty.kill().unwrap();
    let mut reopened = open();
    reopened.see("Stale preview");
    reopened.press("m");
    reopened.see("!version");
    assert_eq!(fs::read_to_string(path).unwrap(), source);
    assert_eq!(
        poimen_sdk::PoimenClient::connect(&d.root.join("run/daemon.sock"))
            .unwrap()
            .list_sessions()
            .unwrap()
            .len(),
        1
    );
    reopened.pty.kill().unwrap();
}
