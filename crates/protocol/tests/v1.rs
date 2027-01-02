use poimen_domain::session::SessionId;
use poimen_protocol::*;
use serde_json::Value;
use std::{fs, io::Cursor, path::PathBuf};

fn sid(n: u64) -> SessionId {
    SessionId::new(n)
}

fn info(state: StateInfo) -> SessionInfo {
    SessionInfo {
        id: sid(7),
        owner: 1000,
        state,
        attached_clients: 1,
        topology: None,
        seen_at_ms: None,
        drain: None,
        activity: None,
    }
}

fn requests() -> Vec<(&'static str, Request)> {
    let r = |id, body| Request { id, body };
    vec![
        ("req-hello", r(1, RequestBody::Hello { versions: vec![1] })),
        (
            "req-create",
            r(
                2,
                RequestBody::Create {
                    program: "/bin/bash".into(),
                    args: vec!["-i".into(), "a b".into()],
                    cwd: Some("/tmp".into()),
                    workspace: None,
                    tab: None,
                    request_id: None,
                    extra_env: Default::default(),
                },
            ),
        ),
        (
            "req-list-topology",
            r(11, RequestBody::ListTopology { cursor: None }),
        ),
        ("req-list", r(3, RequestBody::List)),
        (
            "req-resolve-pane",
            r(
                12,
                RequestBody::ResolvePane {
                    pane: "w1:p2".parse().unwrap(),
                },
            ),
        ),
        (
            "req-list-after",
            r(
                9,
                RequestBody::ListAfter {
                    cursor: PageCursor {
                        after: 7,
                        through: 20,
                    },
                },
            ),
        ),
        (
            "req-read-messages-after",
            r(
                10,
                RequestBody::ReadMessagesAfter {
                    workspace: "w1".parse().unwrap(),
                    pane: "w1:p2".parse().unwrap(),
                    unread_only: true,
                    limit: Some(3),
                    cursor: PageCursor {
                        after: 12,
                        through: 23,
                    },
                },
            ),
        ),
        (
            "req-inspect",
            r(4, RequestBody::Inspect { session: sid(7) }),
        ),
        ("req-attach", r(5, RequestBody::Attach { session: sid(7) })),
        ("req-detach", r(6, RequestBody::Detach { session: sid(7) })),
        ("req-stop", r(7, RequestBody::Stop { session: sid(7) })),
        (
            "req-mark-seen",
            r(8, RequestBody::MarkSeen { session: sid(7) }),
        ),
    ]
}

fn responses() -> Vec<(&'static str, Response)> {
    let r = |id, body| Response { id, body };
    vec![
        (
            "res-topology",
            r(
                11,
                ResponseBody::Topology {
                    entries: vec![
                        TopologyEntry {
                            workspace: "w1".parse().unwrap(),
                            tab: None,
                        },
                        TopologyEntry {
                            workspace: "w2".parse().unwrap(),
                            tab: None,
                        },
                        TopologyEntry {
                            workspace: "w2".parse().unwrap(),
                            tab: Some("w2:t1".parse().unwrap()),
                        },
                    ],
                    next: None,
                },
            ),
        ),
        ("res-hello-ok", r(1, ResponseBody::HelloOk { version: 1 })),
        (
            "res-created",
            r(
                2,
                ResponseBody::Created {
                    info: info(StateInfo::Running),
                },
            ),
        ),
        (
            "res-sessions",
            r(
                3,
                ResponseBody::Sessions {
                    sessions: vec![
                        info(StateInfo::Starting),
                        info(StateInfo::Exited {
                            status: ExitInfo::Code(0),
                        }),
                    ],
                },
            ),
        ),
        (
            "res-sessions-page",
            r(
                3,
                ResponseBody::SessionsPage {
                    sessions: vec![info(StateInfo::Running)],
                    cursor: PageCursor {
                        after: 7,
                        through: 20,
                    },
                },
            ),
        ),
        (
            "res-messages-page",
            r(
                8,
                ResponseBody::MessagesPage {
                    messages: vec![AgentMessageInfo {
                        id: "m12".into(),
                        workspace: "w1".parse().unwrap(),
                        from: "w1:p1".parse().unwrap(),
                        to: Some("w1:p2".parse().unwrap()),
                        kind: MessageKindInfo::Brief,
                        payload: "ready".into(),
                        created_at_ms: 42,
                        acked: false,
                    }],
                    cursor: PageCursor {
                        after: 12,
                        through: 23,
                    },
                },
            ),
        ),
        (
            "res-info",
            r(
                4,
                ResponseBody::Info {
                    info: info(StateInfo::Terminated {
                        status: ExitInfo::Signal(9),
                    }),
                },
            ),
        ),
        (
            "res-attached",
            r(
                5,
                ResponseBody::Attached {
                    info: info(StateInfo::Running),
                },
            ),
        ),
        ("res-detached", r(6, ResponseBody::Detached)),
        (
            "res-seen",
            r(
                8,
                ResponseBody::Seen {
                    at_ms: 1_798_000_000_000,
                },
            ),
        ),
        (
            "res-stopping",
            r(
                7,
                ResponseBody::Stopping {
                    info: info(StateInfo::Stopping),
                },
            ),
        ),
        (
            "res-error",
            r(
                8,
                ResponseBody::Error {
                    code: ErrorCode::UnknownSession,
                    message: "no session s9".into(),
                },
            ),
        ),
    ]
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/protocol")
        .join(format!("{name}.json"))
}

fn check<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
    name: &str,
    msg: &T,
) {
    let value = serde_json::to_value(msg).unwrap();
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::write(
            fixture(name),
            serde_json::to_string_pretty(&value).unwrap() + "\n",
        )
        .unwrap();
    }
    let on_disk: Value = serde_json::from_str(
        &fs::read_to_string(fixture(name))
            .unwrap_or_else(|_| panic!("missing fixture {name}; run with UPDATE_FIXTURES=1")),
    )
    .unwrap();
    assert_eq!(value, on_disk, "{name}: wire form changed");
    assert_eq!(
        &serde_json::from_value::<T>(on_disk).unwrap(),
        msg,
        "{name}: round trip"
    );
    // And through the framing layer.
    let mut buf = Vec::new();
    write_frame(&mut buf, msg).unwrap();
    assert_eq!(&read_frame::<_, T>(&mut Cursor::new(buf)).unwrap(), msg);
}

#[test]
fn every_v1_message_matches_its_fixture_and_round_trips() {
    for (n, m) in requests() {
        check(n, &m);
    }
    for (n, m) in responses() {
        check(n, &m);
    }
}

#[test]
fn oversized_frames_are_rejected_before_allocating() {
    // Header claims 1 GiB; the stream holds nothing else. Must fail on the length alone.
    let mut r = Cursor::new((1u32 << 30).to_be_bytes().to_vec());
    assert!(
        matches!(read_frame::<_, Request>(&mut r), Err(FrameError::TooLarge(n)) if n == 1 << 30)
    );
    let big = Request {
        id: 1,
        body: RequestBody::Create {
            program: "x".repeat(MAX_FRAME_LEN),
            args: vec![],
            cwd: None,
            workspace: None,
            tab: None,
            request_id: None,
            extra_env: Default::default(),
        },
    };
    assert!(matches!(
        write_frame(&mut Vec::new(), &big),
        Err(FrameError::TooLarge(_))
    ));
}

#[test]
fn closed_truncated_and_malformed_streams_fail_cleanly() {
    assert!(matches!(
        read_frame::<_, Request>(&mut Cursor::new(vec![])),
        Err(FrameError::Closed)
    ));
    let mut cut = 10u32.to_be_bytes().to_vec();
    cut.extend_from_slice(b"{\"id\"");
    assert!(matches!(
        read_frame::<_, Request>(&mut Cursor::new(cut)),
        Err(FrameError::Io(_))
    ));
    for bad in [
        &b"not json"[..],
        br#"{"id":1,"type":"launch_missiles"}"#,
        br#"{"id":1,"type":"inspect","session":"banana"}"#,
        br#"{"type":"list"}"#,
    ] {
        let mut f = (bad.len() as u32).to_be_bytes().to_vec();
        f.extend_from_slice(bad);
        assert!(
            matches!(
                read_frame::<_, Request>(&mut Cursor::new(f)),
                Err(FrameError::Json(_))
            ),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn version_negotiation_is_deterministic() {
    assert_eq!(negotiate(&[1]), Some(1));
    assert_eq!(
        negotiate(&[3, 2, 1]),
        Some(1),
        "highest common version wins"
    );
    assert_eq!(negotiate(&[2, 3]), None);
    assert_eq!(negotiate(&[]), None);
}

#[test]
fn topology_fields_round_trip_and_reject_bad_ids() {
    let req = Request {
        id: 10,
        body: RequestBody::Create {
            program: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            workspace: Some("w1".parse().unwrap()),
            tab: Some("w1:t2".parse().unwrap()),
            request_id: Some("req-001".into()),
            extra_env: Default::default(),
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &req).unwrap();
    assert_eq!(
        read_frame::<_, Request>(&mut Cursor::new(buf)).unwrap(),
        req
    );

    let res = Response {
        id: 10,
        body: ResponseBody::Created {
            info: SessionInfo {
                id: sid(1),
                owner: 1000,
                state: StateInfo::Running,
                attached_clients: 0,
                topology: Some(SessionTopology {
                    machine: "local".parse().unwrap(),
                    workspace: "w1".parse().unwrap(),
                    tab: "w1:t2".parse().unwrap(),
                    pane: "w1:p3".parse().unwrap(),
                }),
                seen_at_ms: None,
                drain: None,
                activity: None,
            },
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &res).unwrap();
    assert_eq!(
        read_frame::<_, Response>(&mut Cursor::new(buf)).unwrap(),
        res
    );

    let bad =
        br#"{"id":1,"type":"create","program":"/bin/sh","args":[],"cwd":null,"workspace":"w01"}"#;
    let mut f = (bad.len() as u32).to_be_bytes().to_vec();
    f.extend_from_slice(bad);
    assert!(matches!(
        read_frame::<_, Request>(&mut Cursor::new(f)),
        Err(FrameError::Json(_))
    ));

    let grant_req = Request {
        id: 11,
        body: RequestBody::GrantAccess {
            session: sid(1),
            actor: "agent:w1:p2".into(),
            role: AccessRoleInfo::Observer,
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &grant_req).unwrap();
    assert_eq!(
        read_frame::<_, Request>(&mut Cursor::new(buf)).unwrap(),
        grant_req
    );

    let msg_req = Request {
        id: 12,
        body: RequestBody::SendMessage {
            workspace: "w1".parse().unwrap(),
            from: "w1:p1".parse().unwrap(),
            to: Some("w1:p2".parse().unwrap()),
            kind: MessageKindInfo::Brief,
            payload: "implement tests".into(),
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &msg_req).unwrap();
    assert_eq!(
        read_frame::<_, Request>(&mut Cursor::new(buf)).unwrap(),
        msg_req
    );
}

#[test]
fn old_and_current_hello_decoders_interoperate() {
    let old = include_str!("../../../tests/fixtures/protocol/res-hello-ok.json");
    let new = include_str!("../../../tests/fixtures/protocol/res-hello-capabilities.json");
    let legacy: Response = serde_json::from_str(old).unwrap();
    let hello: HelloResponse = serde_json::from_str(new).unwrap();
    assert_eq!(hello.capabilities, [RESOLVE_PANE]);
    assert_eq!(hello.response, legacy);
    assert_eq!(serde_json::from_str::<Response>(new).unwrap(), legacy);
    assert!(
        serde_json::from_str::<HelloResponse>(old)
            .unwrap()
            .capabilities
            .is_empty()
    );
    assert_eq!(
        serde_json::to_value(hello).unwrap(),
        serde_json::from_str::<Value>(new).unwrap()
    );
}
