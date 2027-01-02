//! Exercise the real CLI and SDK against independent v1 peers.
use poimen_local::{Envelope, ListenerKey};
use poimen_protocol::{
    ErrorCode, HelloResponse, RESOLVE_PANE, Request, RequestBody, Response, ResponseBody,
    SessionInfo, SessionTopology, StateInfo, read_frame, write_frame,
};
use poimen_sdk::{PoimenClient, SdkError, SessionId};
use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

fn entry(i: u64) -> SessionInfo {
    SessionInfo {
        id: SessionId::new(i),
        owner: 1000,
        state: StateInfo::Running,
        attached_clients: 0,
        topology: Some(SessionTopology {
            machine: "local".parse().unwrap(),
            workspace: "w1".parse().unwrap(),
            tab: "w1:t1".parse().unwrap(),
            pane: format!("w1:p{i}").parse().unwrap(),
        }),
        seen_at_ms: None,
        drain: None,
        activity: None,
    }
}

fn fixture(
    advertise: bool,
    client: impl FnOnce(&std::path::Path),
    script: impl FnOnce(&mut UnixStream) + Send + 'static,
) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "resolve-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    let socket = root.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let key = ListenerKey::publish(&socket).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let hello: Envelope<Request> = read_frame(&mut stream).unwrap();
        assert!(key.accepts(&hello));
        assert!(matches!(hello.request.body, RequestBody::Hello { .. }));
        let response = Response {
            id: hello.request.id,
            body: ResponseBody::HelloOk { version: 1 },
        };
        if advertise {
            write_frame(
                &mut stream,
                &HelloResponse {
                    response,
                    capabilities: vec![
                        RESOLVE_PANE.into(),
                        poimen_protocol::coordination::COORDINATION.into(),
                    ],
                },
            )
            .unwrap();
        } else {
            write_frame(&mut stream, &response).unwrap();
        }
        script(&mut stream);
        assert!(matches!(
            read_frame::<_, Request>(&mut stream),
            Err(poimen_protocol::FrameError::Closed)
        ));
    });
    client(&socket);
    server.join().unwrap();
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn one_connection_many_direct_lookups_and_no_list() {
    fixture(
        true,
        |sock| {
            let mut client = PoimenClient::connect(sock).unwrap();
            for n in 1..=128 {
                let info = client
                    .resolve_pane(format!("w1:p{n}").parse().unwrap())
                    .unwrap();
                assert_eq!(info.id, SessionId::new(n));
            }
        },
        |stream| {
            for n in 1..=128 {
                let request: Request = read_frame(stream).unwrap();
                assert_eq!(request.id, n + 1);
                assert_eq!(
                    request.body,
                    RequestBody::ResolvePane {
                        pane: format!("w1:p{n}").parse().unwrap()
                    }
                );
                write_frame(
                    stream,
                    &Response {
                        id: request.id,
                        body: ResponseBody::Info { info: entry(n) },
                    },
                )
                .unwrap();
            }
        },
    )
}

#[test]
fn old_daemon_uses_the_existing_connection_and_filters_closed_panes() {
    fixture(
        false,
        |sock| {
            let mut client = PoimenClient::connect(sock).unwrap();
            assert_eq!(
                client.resolve_pane("w1:p2".parse().unwrap()).unwrap().id,
                SessionId::new(2)
            );
            assert!(matches!(
                client.resolve_pane("w1:p1".parse().unwrap()),
                Err(SdkError::Daemon {
                    code: ErrorCode::UnknownSession,
                    ..
                })
            ));
        },
        |stream| {
            for _ in 0..2 {
                let request: Request = read_frame(stream).unwrap();
                assert_eq!(request.body, RequestBody::List);
                let mut closed = entry(1);
                closed.state = StateInfo::Failed;
                write_frame(
                    stream,
                    &Response {
                        id: request.id,
                        body: ResponseBody::Sessions {
                            sessions: vec![closed, entry(2)],
                        },
                    },
                )
                .unwrap();
            }
        },
    )
}

#[test]
fn denial_or_unsupported_operation_never_retries_with_list() {
    for code in [ErrorCode::PermissionDenied, ErrorCode::UnsupportedVersion] {
        fixture(
            true,
            |sock| {
                let mut client = PoimenClient::connect(sock).unwrap();
                let error = client.resolve_pane("w1:p2".parse().unwrap()).unwrap_err();
                assert!(
                    matches!(error,SdkError::Daemon{code:actual,message} if actual==code && message=="test refusal")
                );
            },
            move |stream| {
                let req: Request = read_frame(stream).unwrap();
                assert!(matches!(req.body, RequestBody::ResolvePane { .. }));
                write_frame(
                    stream,
                    &Response {
                        id: req.id,
                        body: ResponseBody::Error {
                            code,
                            message: "test refusal".into(),
                        },
                    },
                )
                .unwrap();
            },
        );
    }
}

#[test]
fn cli_direct_lookup_preserves_a_permission_denial() {
    fixture(
        true,
        |sock| {
            let out = Command::new(env!("CARGO_BIN_EXE_poimen"))
                .arg("--runtime-dir")
                .arg(sock.parent().unwrap())
                .args(["pane", "resolve", "w1:p2"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1));
            let error: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(error["error"]["code"], "permission_denied");
        },
        |stream| {
            let req: Request = read_frame(stream).unwrap();
            assert!(matches!(req.body, RequestBody::ResolvePane { .. }));
            write_frame(
                stream,
                &Response {
                    id: req.id,
                    body: ResponseBody::Error {
                        code: ErrorCode::PermissionDenied,
                        message: "test refusal".into(),
                    },
                },
            )
            .unwrap();
        },
    )
}

#[test]
fn mismatched_panel_reply_is_never_used() {
    fixture(
        true,
        |sock| {
            let mut client = PoimenClient::connect(sock).unwrap();
            assert!(matches!(
                client.resolve_pane("w1:p2".parse().unwrap()),
                Err(SdkError::UnexpectedResponse(_))
            ));
        },
        |stream| {
            let req: Request = read_frame(stream).unwrap();
            write_frame(
                stream,
                &Response {
                    id: req.id,
                    body: ResponseBody::Info { info: entry(1) },
                },
            )
            .unwrap();
        },
    )
}

#[test]
fn legacy_peer_never_receives_unnegotiated_coordination() {
    fixture(
        false,
        |sock| {
            let mut client = PoimenClient::connect(sock).unwrap();
            let result = client.call(RequestBody::Coordinate {
                action: poimen_protocol::coordination::Coordination::Identity {},
            });
            assert!(matches!(
                result,
                Err(SdkError::Daemon {
                    code: ErrorCode::UnsupportedVersion,
                    ..
                })
            ));
        },
        |_| {},
    );
}

#[test]
fn coordination_only_peer_never_receives_evidence_requests() {
    fixture(
        true,
        |sock| {
            let mut client = PoimenClient::connect(sock).unwrap();
            assert!(client.supports(poimen_protocol::coordination::COORDINATION));
            let result = client.call(RequestBody::Coordinate {
                action: poimen_protocol::coordination::Coordination::Expect {
                    target: "worker".into(),
                    key: "test".into(),
                    input_revision: "r1".into(),
                    format: "text".into(),
                    timeout_ms: 0,
                },
            });
            assert!(matches!(
                result,
                Err(SdkError::Daemon {
                    code: ErrorCode::UnsupportedVersion,
                    ..
                })
            ));
        },
        |_| {},
    );
}
