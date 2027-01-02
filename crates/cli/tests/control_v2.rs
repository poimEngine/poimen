//! Exercise the real authenticated daemon, including mixed client generations.
use poimen_local::{Envelope, ListenerKey, write_request};
use poimen_protocol::v2::threads;
use poimen_protocol::{
    HelloResponse, Request, RequestBody, Response, ResponseBody, SessionInfo, SessionTopology,
    StateInfo, read_frame, v2, write_frame,
};
use poimen_sdk::{ControlClient, ControlError, PoimenClient, SessionId, control::*};
use std::{
    fs,
    io::Write,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x0199_0402_0000_7000_8000_0000_0000_0000 + n)
}
fn apply() -> Operation {
    Operation::Apply {
        workspace: "w1".into(),
        request_id: id(1),
        plan: Plan {
            task_uid: id(2),
            run_uid: id(3),
            goal: "test".into(),
            input_revision: "abc".into(),
            nodes: vec![Node {
                uid: id(4),
                name: "measure".into(),
                format: "json".into(),
            }],
            dependencies: vec![],
        },
    }
}
fn cancel(version: u64) -> Operation {
    Operation::Cancel {
        workspace: "w1".into(),
        request_id: id(5),
        run_uid: id(3),
        expected_version: version,
    }
}
fn selector() -> Selector {
    Selector {
        workspace: "w1".into(),
        kind: Some("Run".into()),
        ..Default::default()
    }
}
fn list() -> Operation {
    Operation::ListResources {
        selector: selector(),
        continuation: None,
    }
}
fn watch(cursor: &str, wait_ms: u32) -> Operation {
    Operation::Watch {
        selector: selector(),
        cursor: cursor.into(),
        watch_id: id(6),
        wait_ms,
    }
}
fn call(client: &mut ControlClient, op: Operation) -> Reply {
    client.call_until(op, deadline()).unwrap()
}
/// The next change of a run. The daemon publishes the phase of the terminal when it can, and that
/// only moves the cursor of this selection.
fn next_change(client: &mut ControlClient, mut cursor: String, wait_ms: u32) -> Option<Frame> {
    loop {
        match call(client, watch(&cursor, wait_ms)) {
            Reply::Watched { frame: Some(frame) } if matches!(frame.change, Change::Bookmark) => {
                cursor = frame.cursor
            }
            Reply::Watched { frame } => return frame,
            other => panic!("{other:?}"),
        }
    }
}
fn rejected(client: &mut ControlClient, op: Operation, expected: &str) {
    let error = client.call_until(op, deadline()).unwrap_err();
    assert!(
        matches!(&error,ControlError::Rejected{code,..} if code==expected),
        "{error}"
    );
}

struct Daemon {
    root: PathBuf,
    child: Child,
}
impl Daemon {
    fn command(root: &Path) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .current_dir(root)
            .arg("--runtime-dir")
            .arg(root.join("run"));
        cmd
    }
    fn run(&self, args: &[&str]) {
        let out = Self::command(&self.root).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    fn spawn(root: &Path) -> Child {
        Self::command(root)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn socket(&self) -> PathBuf {
        self.root.join("run/daemon.sock")
    }
    fn ready(&self) {
        let end = deadline();
        while UnixStream::connect(self.socket()).is_err() {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn start() -> Self {
        let root = std::env::temp_dir().join(format!("v2-{}", Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let daemon = Self {
            child: Self::spawn(&root),
            root,
        };
        daemon.ready();
        daemon.run(&["workspace", "new"]);
        daemon
    }
    fn restart(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.child = Self::spawn(&self.root);
        self.ready();
    }
    fn client(&self) -> ControlClient {
        let c = ControlClient::connect_until(&self.socket(), deadline()).unwrap();
        assert_eq!(c.protocol_version(), 2);
        c
    }
    fn raw(&self) -> UnixStream {
        let mut conn = UnixStream::connect(self.socket()).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write_request(
            &mut conn,
            &Request {
                id: 1,
                body: RequestBody::Hello {
                    versions: vec![2, 1],
                },
            },
        )
        .unwrap();
        let hello: HelloResponse = read_frame(&mut conn).unwrap();
        assert!(matches!(
            hello.response.body,
            ResponseBody::HelloOk { version: 2 }
        ));
        assert_eq!(hello.capabilities, v2::CAPABILITIES);
        conn
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = Self::command(&self.root).args(["stop", "s1"]).output();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn empty_cursor(c: &mut ControlClient) -> String {
    let Reply::Resources {
        page: Page {
            items,
            next: Next::Watch(cursor),
        },
    } = call(c, list())
    else {
        panic!()
    };
    assert!(items.is_empty());
    cursor
}

#[test]
fn legacy_and_resource_clients_share_a_daemon_and_replay_after_restart() {
    let mut daemon = Daemon::start();
    daemon.run(&["start", "--workspace", "w1", "--", "/bin/sh"]);
    let mut legacy = PoimenClient::connect(&daemon.socket()).unwrap();
    assert_eq!(legacy.protocol_version(), 1);
    let mut observer = daemon.client();
    let mut writer = daemon.client();
    assert!(
        matches!(call(&mut writer,Operation::ResolvePane{pane:"w1:p1".into()}),Reply::Panel{session,..} if session=="s1")
    );
    assert_eq!(legacy.list_sessions().unwrap().len(), 1);
    let first = empty_cursor(&mut observer);
    let cursor = first.clone();
    let waiter = thread::spawn(move || next_change(&mut observer, cursor, 3500));
    thread::sleep(Duration::from_millis(80));
    assert!(matches!(
        call(&mut writer, apply()),
        Reply::Committed {
            resource_version: 1,
            ..
        }
    ));
    let (resource, after) = match waiter.join().unwrap() {
        Some(Frame {
            change: Change::Added { resource },
            cursor,
        }) => (resource, cursor),
        other => panic!("{other:?}"),
    };
    assert_eq!(resource.uid, id(3));
    assert_eq!(resource.status.phase, "queued");
    drop(writer);
    daemon.restart();
    let mut writer = daemon.client();
    assert!(matches!(
        call(&mut writer, apply()),
        Reply::Committed {
            resource_version: 1,
            ..
        }
    ));
    let replay = next_change(&mut writer, first, 0).unwrap();
    assert_eq!(replay.cursor, after);
    let late = next_change(&mut writer, after.clone(), 0);
    assert!(late.is_none(), "{late:?}");
    rejected(&mut writer, cancel(9), "conflict");
    assert!(matches!(
        call(&mut writer, cancel(1)),
        Reply::Committed {
            resource_version: 2,
            ..
        }
    ));
    assert!(matches!(
        call(&mut writer, cancel(1)),
        Reply::Committed {
            resource_version: 2,
            ..
        }
    ));
    let get = Operation::GetResource {
        workspace: "w1".into(),
        uid: id(3),
    };
    assert!(
        matches!(call(&mut writer,get),Reply::Resource{resource} if resource.status.phase=="cancelled")
    );
    assert!(matches!(
        next_change(&mut writer, after.clone(), 0),
        Some(Frame {
            change: Change::Modified { .. },
            ..
        })
    ));
    let mut wrong = watch(&after, 0);
    if let Operation::Watch { selector, .. } = &mut wrong {
        selector.kind = Some("Node".into());
    }
    rejected(&mut writer, wrong, "cursor_expired");
}

#[test]
fn cancelling_a_wait_leaves_the_run_and_cursor_intact() {
    let daemon = Daemon::start();
    let mut observer = daemon.client();
    let mut writer = daemon.client();
    call(&mut writer, apply());
    let Reply::Resources {
        page: Page {
            next: Next::Watch(cursor),
            ..
        },
    } = call(&mut observer, list())
    else {
        panic!()
    };
    let waiter =
        thread::spawn(move || rejected(&mut observer, watch(&cursor, 4000), "watch_cancelled"));
    let end = deadline();
    while matches!(
        call(
            &mut writer,
            Operation::CancelWatch {
                workspace: "w1".into(),
                watch_id: id(6)
            }
        ),
        Reply::WatchCancelled { found: false }
    ) {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    waiter.join().unwrap();
    let get = Operation::GetResource {
        workspace: "w1".into(),
        uid: id(3),
    };
    assert!(
        matches!(call(&mut writer,get),Reply::Resource{resource} if resource.resource_version==1)
    );
}

#[test]
fn invalid_extensions_expiry_and_oversize_are_side_effect_free() {
    let daemon = Daemon::start();
    let mut conn = daemon.raw();
    let mut c = daemon.client();
    let before = empty_cursor(&mut c);
    assert!(matches!(
        c.call_until(apply(), Instant::now()),
        Err(ControlError::DeadlineExpired)
    ));
    let expired = v2::Request {
        id: 2,
        deadline_ms: 0,
        operation: apply(),
    };
    let mut unknown = serde_json::to_value(&expired).unwrap();
    unknown["operation"]["method"] = "unknown".into();
    let mut extra = serde_json::to_value(&expired).unwrap();
    extra["operation"]["owner"] = "other".into();
    for (req, expected) in [
        (unknown, "unsupported_capability"),
        (extra, "invalid_request"),
        (serde_json::to_value(expired).unwrap(), "deadline_expired"),
    ] {
        write_frame(&mut conn, &req).unwrap();
        let reply: v2::Response = read_frame(&mut conn).unwrap();
        assert_eq!(reply.id, 2);
        assert!(matches!(reply.result,Reply::Error{code,..} if code==expected));
    }
    // Send only the length. The receiver must not wait for or allocate the body.
    conn.write_all(&65_537u32.to_be_bytes()).unwrap();
    let reply: v2::Response = read_frame(&mut conn).unwrap();
    assert_eq!(reply.id, 0);
    assert!(matches!(reply.result,Reply::Error{code,..} if code=="frame_too_large"));
    assert_eq!(empty_cursor(&mut c), before);
    call(&mut c, apply());
    rejected(
        &mut c,
        Operation::Cancel {
            workspace: "w1".into(),
            request_id: id(1),
            run_uid: id(3),
            expected_version: 1,
        },
        "idempotency_conflict",
    );
}

#[test]
fn older_daemon_or_missing_capability_receives_no_incompatible_request() {
    for version in [1, 2] {
        let path = std::env::temp_dir().join(format!("old-{}", Uuid::now_v7()));
        let server = UnixListener::bind(&path).unwrap();
        let auth = ListenerKey::publish(&path).unwrap();
        let peer = thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let hello: Envelope<Request> = read_frame(&mut stream).unwrap();
            assert!(auth.accepts(&hello));
            assert!(matches!(hello.request.body,RequestBody::Hello{versions} if versions==[2,1]));
            write_frame(
                &mut stream,
                &Response {
                    id: 1,
                    body: ResponseBody::HelloOk { version },
                },
            )
            .unwrap();
            if version == 1 {
                let next: Request = read_frame(&mut stream).unwrap();
                assert!(matches!(next.body, RequestBody::List));
                let info = SessionInfo {
                    id: SessionId::new(1),
                    owner: 1000,
                    state: StateInfo::Running,
                    attached_clients: 0,
                    topology: Some(SessionTopology {
                        machine: "local".parse().unwrap(),
                        workspace: "w1".parse().unwrap(),
                        tab: "w1:t1".parse().unwrap(),
                        pane: "w1:p1".parse().unwrap(),
                    }),
                    seen_at_ms: None,
                    drain: None,
                    activity: None,
                };
                write_frame(
                    &mut stream,
                    &Response {
                        id: next.id,
                        body: ResponseBody::Sessions {
                            sessions: vec![info],
                        },
                    },
                )
                .unwrap();
            }
            assert!(matches!(
                read_frame::<_, serde_json::Value>(&mut stream),
                Err(poimen_protocol::FrameError::Closed)
            ));
        });
        let mut c = ControlClient::connect_until(&path, deadline()).unwrap();
        assert_eq!(c.protocol_version(), version);
        let start = Operation::PatternStart {
            request_id: id(7),
            workspace: "w1".into(),
            cwd: "/work/project".into(),
            input_revision: "base".into(),
            goal: "review".into(),
            flow: poimen_domain::flow::Flow::from_json(include_bytes!(
                "../../../tests/fixtures/flows/review.json"
            ))
            .unwrap(),
        };
        let answer = Operation::WorkAnswer {
            workspace: "w1".into(),
            request_id: id(89),
            question_uid: id(90),
            text: "private".into(),
        };
        let denied = c.call_until(answer, deadline()).unwrap_err();
        assert!(matches!(
            (version, denied),
            (
                1,
                ControlError::UnsupportedVersion {
                    method: "work_answer",
                    ..
                }
            ) | (2, ControlError::MissingCapability("work_answer"))
        ));
        let rejected = c.call_until(start, deadline()).unwrap_err();
        assert!(matches!(
            (version, rejected),
            (
                1,
                ControlError::UnsupportedVersion {
                    method: "pattern_start",
                    ..
                }
            ) | (2, ControlError::MissingCapability("pattern_start"))
        ));
        let err = c.call_until(apply(), deadline()).unwrap_err();
        if version == 1 {
            assert!(matches!(
                err,
                ControlError::UnsupportedVersion {
                    negotiated: 1,
                    method: "apply"
                }
            ));
            assert!(
                matches!(call(&mut c,Operation::ResolvePane{pane:"w1:p1".into()}),Reply::Panel{session,..} if session=="s1")
            );
        } else {
            assert!(matches!(err, ControlError::MissingCapability("apply")));
        }
        drop(c);
        peer.join().unwrap();
        fs::remove_file(path.with_extension("auth")).unwrap();
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn managed_panel_is_read_only_even_if_environment_claims_another_workspace() {
    let Some(socket) = std::env::var_os("POIMEN_V2_TEST_SOCKET") else {
        let d = Daemon::start();
        d.run(&["workspace", "new"]);
        let mut writer = d.client();
        call(&mut writer, apply());
        d.run(&[
            "start",
            "--workspace",
            "w1",
            "--",
            "/usr/bin/env",
            "POIMEN_WORKSPACE_ID=w2",
            &format!("POIMEN_V2_TEST_SOCKET={}", d.socket().display()),
            std::env::current_exe().unwrap().to_str().unwrap(),
            "--exact",
            "managed_panel_is_read_only_even_if_environment_claims_another_workspace",
            "--nocapture",
        ]);
        let end = deadline();
        while !d.root.join("read-only").exists() {
            assert!(Instant::now() < end, "managed check did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        let get = Operation::GetResource {
            workspace: "w1".into(),
            uid: id(3),
        };
        assert!(
            matches!(call(&mut writer,get),Reply::Resource{resource} if resource.status.phase=="queued")
        );
        return;
    };
    let path = Path::new(&socket);
    let mut c = ControlClient::connect_until(path, deadline()).unwrap();
    assert!(!c.supports("cancel") && !c.supports("apply"));
    assert!(matches!(call(&mut c,list()),Reply::Resources{page} if page.items.len()==1));
    rejected(
        &mut c,
        Operation::GetResource {
            workspace: "w2".into(),
            uid: id(3),
        },
        "forbidden",
    );
    let mut stream = UnixStream::connect(path).unwrap();
    write_request(
        &mut stream,
        &Request {
            id: 1,
            body: RequestBody::Hello { versions: vec![2] },
        },
    )
    .unwrap();
    let _: HelloResponse = read_frame(&mut stream).unwrap();
    let deadline_ms = poimen_local::deadline::monotonic_ms().unwrap() + 1000;
    write_frame(
        &mut stream,
        &v2::Request {
            id: 2,
            deadline_ms,
            operation: cancel(1),
        },
    )
    .unwrap();
    let response: v2::Response = read_frame(&mut stream).unwrap();
    assert!(matches!(response.result,Reply::Error{code,..} if code=="unsupported_capability"));
    fs::write(
        path.parent().unwrap().parent().unwrap().join("read-only"),
        "ok",
    )
    .unwrap();
}

#[test]
fn frozen_list_pages_keep_the_cut_and_bind_the_continuation() {
    let daemon = Daemon::start();
    let mut reader = daemon.client();
    let mut writer = daemon.client();
    let Operation::Apply { mut plan, .. } = apply() else {
        panic!()
    };
    plan.nodes = (10..115)
        .map(|i| Node {
            uid: id(i),
            name: format!("node-{i}"),
            format: "json".into(),
        })
        .collect();
    let op = Operation::Apply {
        workspace: "w1".into(),
        request_id: id(1),
        plan,
    };
    call(&mut writer, op);
    let page = |continuation| Operation::ListResources {
        selector: Selector {
            workspace: "w1".into(),
            ..Default::default()
        },
        continuation,
    };
    let Reply::Resources {
        page: Page {
            items,
            next: Next::Continue(token),
        },
    } = call(&mut reader, page(None))
    else {
        panic!()
    };
    assert!(items.len() <= 100);
    rejected(&mut writer, page(Some(token.clone())), "cursor_expired");
    call(&mut writer, cancel(1));
    let Reply::Resources {
        page: Page {
            items: rest,
            next: Next::Watch(cursor),
        },
    } = call(&mut reader, page(Some(token)))
    else {
        panic!()
    };
    assert_eq!(items.len() + rest.len(), 107);
    assert!(
        items
            .iter()
            .chain(&rest)
            .all(|row| row.resource_version == 1)
    );
    let mut next = watch(&cursor, 0);
    if let Operation::Watch { selector, .. } = &mut next {
        selector.kind = None;
    }
    assert!(matches!(
        call(&mut reader, next),
        Reply::Watched {
            frame: Some(Frame {
                change: Change::Modified { .. },
                ..
            })
        }
    ));
}

#[test]
fn cli_reports_negotiated_methods_and_consumes_every_page_before_watching() {
    let d = Daemon::start();
    let cli = |args: &[&str]| {
        let out = Daemon::command(&d.root).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let parse = |raw: &str| serde_json::from_str::<serde_json::Value>(raw).unwrap();
    let caps = parse(&cli(&["control", "capabilities"]));
    assert_eq!(caps["version"], 2);
    assert_eq!(caps["capabilities"], serde_json::json!(v2::CAPABILITIES));
    let mut c = d.client();
    let Operation::Apply { mut plan, .. } = apply() else {
        panic!()
    };
    plan.nodes = (10..115)
        .map(|i| Node {
            uid: id(i),
            name: format!("node-{i}"),
            format: "json".into(),
        })
        .collect();
    call(
        &mut c,
        Operation::Apply {
            workspace: "w1".into(),
            request_id: id(1),
            plan,
        },
    );
    let raw = cli(&["control", "list", "w1"]);
    let pages: Vec<_> = raw.lines().map(parse).collect();
    assert!(pages.len() >= 2);
    assert_eq!(
        pages
            .iter()
            .map(|p| p["page"]["items"].as_array().unwrap().len())
            .sum::<usize>(),
        107
    );
    let cursor = pages.last().unwrap()["page"]["next"]["watch"]
        .as_str()
        .unwrap();
    let get = parse(&cli(&["control", "get", "w1", &id(3).to_string()]));
    assert_eq!(get["resource"]["status"]["phase"], "queued");
    call(&mut c, cancel(1));
    let event = parse(&cli(&["control", "watch", "w1", cursor]));
    assert_eq!(event["frame"]["change"]["op"], "modified");
    assert_ne!(event["frame"]["cursor"], cursor);
}

#[test]
fn managed_v1_socket_filters_workspace_and_refuses_foreign_sessions() {
    use poimen_protocol::{ErrorCode, PageCursor, RequestBody::*};
    const TEST: &str = "managed_v1_socket_filters_workspace_and_refuses_foreign_sessions";
    let Some(socket) = std::env::var_os("POIMEN_SCOPE_TEST") else {
        let d = Daemon::start();
        d.run(&["workspace", "new"]);
        d.run(&[
            "agent",
            "start",
            "--workspace",
            "w2",
            "--name",
            "outside",
            "--",
            "/bin/sleep",
            "30",
        ]);
        let mut operator = PoimenClient::connect(&d.socket()).unwrap();
        for ws in ["w1", "w2"] {
            assert!(matches!(
                operator
                    .call(SetLabel {
                        target: ws.into(),
                        label: Some(ws.into())
                    })
                    .unwrap(),
                ResponseBody::LabelSet { .. }
            ));
        }
        let scope = format!("POIMEN_SCOPE_TEST={}", d.socket().display());
        d.run(&[
            "agent",
            "start",
            "--workspace",
            "w1",
            "--name",
            "inside",
            "--",
            "/usr/bin/env",
            &scope,
            std::env::current_exe().unwrap().to_str().unwrap(),
            "--exact",
            TEST,
            "--nocapture",
        ]);
        let end = deadline();
        while !d.root.join("scoped").exists() {
            assert!(Instant::now() < end, "panel policy failed");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(operator.call(Inspect{session:SessionId::new(1)}).unwrap(),
            ResponseBody::Info{info} if info.state==StateInfo::Running)
        );
        assert!(
            matches!(operator.call(List).unwrap(), ResponseBody::Sessions{sessions} if sessions.len()==2)
        );
        return;
    };
    let path = Path::new(&socket);
    let mut client = PoimenClient::connect(path).unwrap();
    let w1 = "w1".parse().unwrap();
    let w2 = "w2".parse().unwrap();
    let foreign = SessionId::new(1);
    for request in [
        Stop { session: foreign },
        Inspect { session: foreign },
        Attach { session: foreign },
        Detach { session: foreign },
        ListAccess { session: foreign },
        ListAgents {
            workspace: Some(w2),
        },
        CreateWorkspace,
        CreateTab { workspace: w2 },
        Create {
            workspace: Some(w2),
            tab: None,
            program: "/usr/bin/true".into(),
            cwd: None,
            args: vec![],
            extra_env: Default::default(),
            request_id: None,
        },
    ] {
        let reply = client.call(request).unwrap();
        assert!(
            matches!(
                reply,
                ResponseBody::Error {
                    code: ErrorCode::PermissionDenied,
                    ..
                }
            ),
            "{reply:?}"
        );
    }
    for request in [
        List,
        ListAfter {
            cursor: PageCursor {
                after: 1,
                through: 2,
            },
        },
    ] {
        assert!(
            matches!(client.call(request).unwrap(),ResponseBody::Sessions{sessions}
            if sessions.len()==1 && sessions[0].topology.as_ref().unwrap().workspace==w1)
        );
    }
    assert!(
        matches!(client.call(ListTopology{cursor:None}).unwrap(),ResponseBody::Topology{entries,..}
        if !entries.is_empty() && entries.iter().all(|e|e.workspace==w1))
    );
    assert!(
        matches!(client.call(ListLabels).unwrap(),ResponseBody::Labels{labels}
        if labels.len()==1 && labels.contains_key("w1"))
    );
    assert!(
        matches!(client.call(ListAgents{workspace:None}).unwrap(),ResponseBody::Agents{agents}
        if agents.len()==1 && agents[0].name=="inside")
    );
    fs::write(
        path.parent().unwrap().parent().unwrap().join("scoped"),
        "ok",
    )
    .unwrap();
}

#[test]
fn ordinary_panel_creates_in_its_own_workspace_by_default() {
    use poimen_protocol::{ErrorCode, RequestBody::*};
    const TEST: &str = "ordinary_panel_creates_in_its_own_workspace_by_default";
    let Some(socket) = std::env::var_os("POIMEN_CREATE_SCOPE_TEST") else {
        let d = Daemon::start();
        d.run(&["workspace", "new"]);
        let scope = format!("POIMEN_CREATE_SCOPE_TEST={}", d.socket().display());
        d.run(&[
            "start",
            "--workspace",
            "w2",
            "--",
            "/usr/bin/env",
            &scope,
            std::env::current_exe().unwrap().to_str().unwrap(),
            "--exact",
            TEST,
            "--nocapture",
        ]);
        let end = deadline();
        while !d.root.join("created").exists() {
            assert!(
                Instant::now() < end,
                "implicit creation escaped the workspace"
            );
            thread::sleep(Duration::from_millis(20));
        }
        return;
    };
    let path = Path::new(&socket);
    let mut client = PoimenClient::connect(path).unwrap();
    let create = |workspace, tab| Create {
        workspace,
        tab,
        program: "/usr/bin/true".into(),
        cwd: None,
        args: vec![],
        extra_env: Default::default(),
        request_id: None,
    };
    for request in [
        create(Some("w1".parse().unwrap()), None),
        create(None, Some("w1:t1".parse().unwrap())),
    ] {
        assert!(matches!(
            client.call(request).unwrap(),
            ResponseBody::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ));
    }
    assert!(
        matches!(client.call(create(None,None)).unwrap(),ResponseBody::Created{info}
        if info.topology.as_ref().unwrap().workspace.to_string()=="w2")
    );
    fs::write(
        path.parent().unwrap().parent().unwrap().join("created"),
        "ok",
    )
    .unwrap();
}

#[test]
fn setsid_inside_a_panel_does_not_make_the_client_an_operator() {
    use poimen_protocol::{ErrorCode, RequestBody::*};
    const TEST: &str = "setsid_inside_a_panel_does_not_make_the_client_an_operator";
    let Some(socket) = std::env::var_os("POIMEN_SETSID_TEST") else {
        let d = Daemon::start();
        d.run(&["workspace", "new"]);
        d.run(&["start", "--workspace", "w2", "--", "/bin/sleep", "30"]);
        let scope = format!("POIMEN_SETSID_TEST={}", d.socket().display());
        // This leaves the PTY's session but stays a child of its shell.
        d.run(&[
            "start",
            "--workspace",
            "w1",
            "--",
            "/usr/bin/env",
            &scope,
            "/usr/bin/perl",
            "-MPOSIX",
            "-e",
            "if (fork) { wait; exit } setsid; exec @ARGV",
            std::env::current_exe().unwrap().to_str().unwrap(),
            "--exact",
            TEST,
            "--nocapture",
        ]);
        let end = deadline();
        while !d.root.join("confined").exists() {
            assert!(Instant::now() < end, "client never ran");
            thread::sleep(Duration::from_millis(20));
        }
        let verdict = fs::read_to_string(d.root.join("confined")).unwrap();
        assert_eq!(verdict, "ok", "setsid client was not confined");
        d.run(&["stop", "s1"]);
        return;
    };
    let path = Path::new(&socket);
    let mut client = PoimenClient::connect(path).unwrap();
    // An operator would stop the session in w2; a confined client is refused.
    let reply = client
        .call(Stop {
            session: SessionId::new(1),
        })
        .unwrap();
    let confined = matches!(
        reply,
        ResponseBody::Error {
            code: ErrorCode::PermissionDenied,
            ..
        }
    );
    if confined {
        let run = path.parent().unwrap();
        // Both the caller's own holder and its sibling must keep the owner
        // controls private. Exercise the real credential and wire format.
        for n in [1, 2] {
            use poimen_protocol::holder::{
                HolderRequest, HolderRequestBody as H, HolderResponse, HolderResponseBody as R,
            };
            let mut socket =
                UnixStream::connect(run.join(format!("sessions/s{n}/holder.sock"))).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut id = 0;
            let mut call = |body| {
                id += 1;
                write_request(&mut socket, &HolderRequest { id, body }).unwrap();
                let response: HolderResponse = read_frame(&mut socket).unwrap();
                assert_eq!(response.id, id);
                response.body
            };
            assert!(matches!(
                call(H::Hello {
                    versions: vec![1],
                    session: SessionId::new(n)
                }),
                R::HelloOk { .. }
            ));
            for op in [
                H::Resize { rows: 25, cols: 81 },
                H::Write {
                    input_seq: 1,
                    data: vec![b'x'],
                    grant_id: None,
                },
                H::RestoreHistory,
                H::Terminate,
            ] {
                assert!(matches!(
                    call(op),
                    R::Error {
                        code: ErrorCode::PermissionDenied,
                        ..
                    }
                ));
            }
            assert!(matches!(call(H::Status), R::Status { .. }));
        }
    }
    let verdict = if confined {
        "ok".into()
    } else {
        format!("{reply:?}")
    };
    fs::write(
        path.parent().unwrap().parent().unwrap().join("confined"),
        verdict,
    )
    .unwrap();
}

#[test]
fn operator_must_register_the_actual_session_of_a_live_pane() {
    use poimen_protocol::ErrorCode;
    let d = Daemon::start();
    for _ in 0..2 {
        d.run(&["start", "--workspace", "w1", "--", "/bin/sleep", "15"]);
    }
    let mut operator = PoimenClient::connect(&d.socket()).unwrap();
    let ResponseBody::Info { info } = operator
        .call(RequestBody::Inspect {
            session: SessionId::new(1),
        })
        .unwrap()
    else {
        panic!("missing session")
    };
    let topo = info.topology.unwrap();
    let register = |n| RequestBody::RegisterAgent {
        name: "worker".into(),
        session: SessionId::new(n),
        workspace: topo.workspace,
        pane: topo.pane,
        provider: None,
        role: None,
        model: None,
        worktree_path: None,
    };
    for n in [2, 99] {
        assert!(matches!(
            operator.call(register(n)).unwrap(),
            ResponseBody::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ));
    }
    assert!(matches!(
        operator.call(register(1)).unwrap(),
        ResponseBody::AgentRegistered { .. }
    ));
    d.run(&["stop", "s2"]);
}

fn info(reply: Reply) -> threads::ThreadInfo {
    let Reply::Thread { thread } = reply else {
        panic!("{reply:?}")
    };
    thread
}
fn events(c: &mut ControlClient, thread: Uuid, after: u64, wait_ms: u32) -> threads::ThreadEvents {
    let read = Operation::ThreadRead {
        thread,
        after,
        wait_ms,
    };
    let Reply::ThreadEvents { page } = call(c, read) else {
        panic!()
    };
    page
}
fn create(thread: Uuid, title: &str) -> Operation {
    Operation::ThreadCreate {
        workspace: "w1".into(),
        request_id: thread,
        title: title.into(),
        cwd: v2::git::GitPath::new(b"/work"),
        role: None,
        mode: None,
        account: None,
    }
}
/// Every resource of the workspace, and where to watch from.
fn everything(c: &mut ControlClient, kind: Option<&str>) -> (Vec<Resource>, Selector, String) {
    let selector = Selector {
        workspace: "w1".into(),
        kind: kind.map(str::to_owned),
        ..Default::default()
    };
    let op = Operation::ListResources {
        selector: selector.clone(),
        continuation: None,
    };
    let Reply::Resources { page } = call(c, op) else {
        panic!()
    };
    let Next::Watch(cursor) = page.next else {
        panic!()
    };
    (page.items, selector, cursor)
}

/// Stands for the agent of the next issue. Alone, it does nothing.
#[test]
fn thread_seeder() {
    use poimen_daemon::Store;
    use poimen_domain::thread::{AgentEvent, Ending, ItemKind};
    let Some(run) = std::env::var_os("POIMEN_TEST_SEED") else {
        return;
    };
    let me = std::env::var("POIMEN_TEST_OWNER").unwrap();
    let me = &poimen_sdk::MachineId::parse(&me).unwrap();
    let mut store = Store::open(Path::new(&run)).unwrap();
    let attempt = store
        .open_thread_attempt(id(40), SessionId::new(9), None)
        .unwrap();
    store
        .send_to_thread(
            me,
            id(40),
            id(41),
            "SECRETQUESTION",
            Some("fake"),
            true,
            u64::MAX,
        )
        .unwrap();
    let frame = vec![
        AgentEvent::Open {
            item: "m1".into(),
            kind: ItemKind::AgentMessage,
            of: None,
        },
        AgentEvent::Text {
            item: "m1".into(),
            text: "0123456789".repeat(20_000),
        },
        AgentEvent::EndTurn(Ending::Done),
    ];
    store
        .apply_agent_frame(me, attempt, 1, frame, None)
        .unwrap();
    store.interrupt_thread(me, id(40), vec![]).unwrap();
}

#[test]
fn a_conversation_is_created_read_in_pages_followed_and_deleted() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let thread = id(40);
    let made = info(call(&mut c, create(thread, "SECRETTITLE")));
    assert_eq!((made.thread, &*made.title), (thread, "SECRETTITLE"));
    // A lost reply is repeated without a second conversation.
    assert_eq!(info(call(&mut c, create(thread, "SECRETTITLE"))), made);
    rejected(&mut c, create(id(42), "two\nlines"), "invalid_request");
    let owner = everything(&mut c, None).0[0].owner_machine.clone();
    drop(c);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let seeded = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "thread_seeder"])
        .env("POIMEN_TEST_SEED", d.root.join("run"))
        .env("POIMEN_TEST_OWNER", owner)
        .env("XDG_STATE_HOME", d.root.join("state"))
        .output()
        .unwrap();
    assert!(seeded.status.success(), "{seeded:?}");
    d.child = Daemon::spawn(&d.root);
    d.ready();

    // Each page comes from another connection, as after a disconnection.
    let (mut text, mut after) = (String::new(), 0);
    let last = loop {
        let page = events(&mut d.client(), thread, after, 0);
        for event in &page.events {
            if let threads::ThreadChange::ItemText { item, text: part } = &event.change
                && item == "m1"
            {
                text += part;
            }
        }
        after = page.events.last().unwrap().seq;
        if after == page.last {
            break after;
        }
    };
    assert_eq!(text, "0123456789".repeat(20_000));
    let mut c = d.client();
    let read = |after, wait_ms| Operation::ThreadRead {
        thread,
        after,
        wait_ms,
    };
    rejected(&mut c, read(last + 1, 0), "cursor_expired");
    rejected(&mut c, read(last, v2::MAX_WAIT_MS + 1), "invalid_request");
    assert!(events(&mut c, thread, last, 50).events.is_empty());

    // The resources say that something happened, never what.
    let (rows, selector, cursor) = everything(&mut c, None);
    let kinds: Vec<_> = rows.iter().map(|r| &*r.kind).collect();
    // The turn that ended raises a notice for every client (P62).
    assert_eq!(kinds, ["Thread", "Turn", "Attention"]);
    assert_eq!(rows[2].spec["reason"], "done");
    assert!(!serde_json::to_string(&rows).unwrap().contains("SECRET"));
    assert_eq!(rows[1].spec["target"], serde_json::json!(thread));
    let rename = Operation::ThreadRename {
        thread,
        title: "SECRETNAME".into(),
    };
    assert_eq!(info(call(&mut d.client(), rename)).title, "SECRETNAME");
    let watch = Operation::Watch {
        selector,
        cursor,
        watch_id: id(6),
        wait_ms: 1000,
    };
    let Reply::Watched { frame: Some(frame) } = call(&mut c, watch) else {
        panic!()
    };
    assert!(matches!(&frame.change, Change::Modified { resource } if resource.uid == thread));
    assert!(!serde_json::to_string(&frame).unwrap().contains("SECRET"));

    // A reader that waits gets the event that arrives meanwhile.
    let socket = d.socket();
    let waiting = thread::spawn(move || {
        let mut c = ControlClient::connect_until(&socket, deadline()).unwrap();
        events(&mut c, thread, last, 4000)
    });
    thread::sleep(Duration::from_millis(200));
    let insert = "import sqlite3,sys; c=sqlite3.connect(sys.argv[1])
c.execute('UPDATE threads SET seq=seq+1')
c.execute('INSERT INTO thread_events SELECT uid,seq,uid,? FROM threads',('{\"op\":\"turn_started\"}',))
c.commit()";
    let files = fs::read_dir(d.root.join("state/poimen/instances")).unwrap();
    let state = files.last().unwrap().unwrap().path().join("state.db");
    let done = Command::new("python3")
        .args(["-c", insert])
        .arg(&state)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    let started = Instant::now();
    let second = info(call(&mut c, create(id(43), "")));
    let page = waiting.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!((page.last, page.events[0].seq), (last + 1, last + 1));

    let list = |workspace: Option<&str>, before| Operation::ThreadList {
        workspace: workspace.map(str::to_owned),
        before,
    };
    let Reply::Threads { page } = call(&mut c, list(Some("w1"), None)) else {
        panic!()
    };
    let titles: Vec<_> = page.threads.iter().map(|t| &*t.title).collect();
    assert_eq!(titles, ["", "SECRETNAME"]);
    assert_eq!(page.storage.quota, 256 << 20);
    assert!(page.storage.used > 200_000 && !page.storage.nearly_full);
    let Reply::Threads { page } = call(&mut c, list(None, Some(second.thread))) else {
        panic!()
    };
    assert_eq!(page.threads.len(), 1);

    let delete = Operation::ThreadDelete { thread };
    assert!(matches!(call(&mut c, delete), Reply::ThreadDeleted { .. }));
    rejected(&mut c, Operation::ThreadGet { thread }, "not_found");
    rejected(&mut c, read(0, 0), "not_found");
    let (rows, ..) = everything(&mut c, None);
    assert_eq!(rows.len(), 1);
    for name in ["state.db", "state.db-wal"] {
        let bytes = fs::read(state.with_file_name(name)).unwrap_or_default();
        for word in ["SECRET", "0123456789012345"] {
            assert!(!bytes.windows(word.len()).any(|w| w == word.as_bytes()));
        }
    }
}

#[test]
fn an_agent_never_sees_a_conversation() {
    let name = "an_agent_never_sees_a_conversation";
    let Some(socket) = std::env::var_os("POIMEN_V2_TEST_SOCKET") else {
        let d = Daemon::start();
        let mut operator = d.client();
        call(&mut operator, create(id(40), "private"));
        call(&mut operator, apply());
        let env = format!("POIMEN_V2_TEST_SOCKET={}", d.socket().display());
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap();
        let shell = ["start", "--workspace", "w1", "--", "/usr/bin/env"];
        d.run(&[&shell[..], &[&env, exe, "--exact", name, "--nocapture"]].concat());
        let end = deadline();
        while !d.root.join("agent-done").exists() {
            assert!(Instant::now() < end, "the agent did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        // The operator sees it, so the agent had something to miss.
        assert_eq!(everything(&mut operator, Some("Thread")).0.len(), 1);
        return;
    };
    let path = Path::new(&socket);
    let mut c = ControlClient::connect_until(path, deadline()).unwrap();
    for method in v2::CAPABILITIES.iter().filter(|m| {
        ["thread_", "attachment_", "attention_", "fanout_"]
            .iter()
            .any(|p| m.starts_with(p))
    }) {
        assert!(!c.supports(method));
    }
    assert!(everything(&mut c, Some("Thread")).0.is_empty());
    let (rows, ..) = everything(&mut c, None);
    assert!(rows.len() == 3 && rows.iter().all(|r| r.kind != "Thread"));
    let get = Operation::GetResource {
        workspace: "w1".into(),
        uid: id(40),
    };
    rejected(&mut c, get, "not_found");
    // It sends the request even though the method was not offered.
    let mut stream = UnixStream::connect(path).unwrap();
    let hello = RequestBody::Hello { versions: vec![2] };
    write_request(&mut stream, &Request { id: 1, body: hello }).unwrap();
    let _: HelloResponse = read_frame(&mut stream).unwrap();
    let request = v2::Request {
        id: 2,
        deadline_ms: poimen_local::deadline::monotonic_ms().unwrap() + 1000,
        operation: Operation::ThreadGet { thread: id(40) },
    };
    write_frame(&mut stream, &request).unwrap();
    let response: v2::Response = read_frame(&mut stream).unwrap();
    assert!(matches!(response.result, Reply::Error{code,..} if code=="unsupported_capability"));
    fs::write(
        path.parent().unwrap().parent().unwrap().join("agent-done"),
        "ok",
    )
    .unwrap();
}
