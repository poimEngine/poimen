use poimen_domain::session::SessionId;
use poimen_protocol::holder::*;
use poimen_protocol::{ErrorCode, ExitInfo, MAX_FRAME_LEN, read_frame, write_frame};
use serde_json::Value;
use std::{fs, io::Cursor, path::PathBuf};

fn requests() -> Vec<(&'static str, HolderRequest)> {
    let r = |id, body| HolderRequest { id, body };
    vec![
        (
            "holder-req-hello",
            r(
                1,
                HolderRequestBody::Hello {
                    versions: vec![1],
                    session: SessionId::new(7),
                },
            ),
        ),
        (
            "holder-req-wait-revision",
            r(
                10,
                HolderRequestBody::WaitRevision {
                    after: Some(7),
                    timeout_ms: 250,
                },
            ),
        ),
        ("holder-req-status", r(2, HolderRequestBody::Status)),
        (
            "holder-req-write",
            r(
                3,
                HolderRequestBody::Write {
                    input_seq: 5,
                    data: b"ls -la\r\x1b[A\xff".to_vec(),
                    grant_id: None,
                },
            ),
        ),
        (
            "holder-req-resize",
            r(
                4,
                HolderRequestBody::Resize {
                    rows: 40,
                    cols: 132,
                },
            ),
        ),
        ("holder-req-terminate", r(5, HolderRequestBody::Terminate)),
        ("holder-req-snapshot", r(6, HolderRequestBody::Snapshot)),
        ("holder-req-screen", r(9, HolderRequestBody::Screen)),
        (
            "holder-req-screen-at",
            r(13, HolderRequestBody::ScreenAt { scroll: 40 }),
        ),
        (
            "holder-req-find-history",
            r(
                14,
                HolderRequestBody::FindHistory {
                    pattern: "error|warn".into(),
                    max: 500,
                },
            ),
        ),
        (
            "holder-req-subscribe",
            r(7, HolderRequestBody::Subscribe { from: Some(1024) }),
        ),
        (
            "holder-req-subscribe-latest",
            r(8, HolderRequestBody::Subscribe { from: None }),
        ),
        (
            "holder-req-read-frame",
            r(
                11,
                HolderRequestBody::ReadFrame {
                    seq: 7,
                    offset: 32768,
                    wait_ms: 10_000,
                },
            ),
        ),
        (
            "holder-req-confirm-frames",
            r(12, HolderRequestBody::ConfirmFrames { seq: 7 }),
        ),
        (
            "holder-req-write-frame",
            r(
                13,
                HolderRequestBody::WriteFrame {
                    input_seq: 6,
                    offset: 0,
                    data: b"{\"id\":1}".to_vec(),
                    last: true,
                },
            ),
        ),
        (
            "holder-req-frame-status",
            r(14, HolderRequestBody::FrameStatus),
        ),
    ]
}

fn responses() -> Vec<(&'static str, HolderResponse)> {
    let r = |id, body| HolderResponse { id, body };
    let status = HolderStatus {
        history: None,
        child_pid: 4242,
        rows: 24,
        cols: 80,
        output_offset: 9000,
        last_input_seq: 5,
        exit: None,
        rss_bytes: None,
        drain: None,
        cgroup_memory_bytes: None,
        scrollback_bytes: None,
        descendant_count: None,
        cleanup_capability: None,
        activity: None,
    };
    vec![
        (
            "holder-res-hello-ok",
            r(
                1,
                HolderResponseBody::HelloOk {
                    version: 1,
                    child_pid: 4242,
                },
            ),
        ),
        (
            "holder-res-revision",
            r(
                10,
                HolderResponseBody::Revision {
                    revision: 8,
                    exited: false,
                },
            ),
        ),
        (
            "holder-res-status",
            r(2, HolderResponseBody::Status { status }),
        ),
        ("holder-res-done", r(4, HolderResponseBody::Done)),
        (
            "holder-res-frame",
            r(
                11,
                HolderResponseBody::Frame {
                    seq: 7,
                    kind: FrameKind::Complete,
                    size: 32770,
                    offset: 32768,
                    data: b"\xff}".to_vec(),
                },
            ),
        ),
        (
            "holder-res-frames",
            r(
                14,
                HolderResponseBody::Frames {
                    first_seq: 7,
                    next_seq: 9,
                    pending_bytes: 40000,
                    stall: Some(FrameStall::Full),
                    closed: false,
                },
            ),
        ),
        ("holder-res-duplicate", r(3, HolderResponseBody::Duplicate)),
        (
            "holder-res-snapshot",
            r(
                6,
                HolderResponseBody::Snapshot {
                    offset: 512,
                    data: b"$ \x1b[0m".to_vec(),
                },
            ),
        ),
        (
            "holder-res-screen",
            r(
                9,
                HolderResponseBody::Screen {
                    screen: ScreenSnapshot {
                        seq: 12,
                        output_offset: 1024,
                        rows: 2,
                        cols: 20,
                        cursor_row: 0,
                        cursor_col: 7,
                        cursor_visible: true,
                        alt_screen: false,
                        mouse_reporting: false,
                        mouse_sgr: false,
                        lines: vec![
                            ScreenRow {
                                runs: vec![
                                    ScreenRun {
                                        text: "$ ".into(),
                                        fg: ScreenColor::Rgb {
                                            r: 80,
                                            g: 200,
                                            b: 120,
                                        },
                                        bg: ScreenColor::Default,
                                        flags: SCREEN_FLAG_BOLD,
                                    },
                                    ScreenRun {
                                        text: "hello".into(),
                                        fg: ScreenColor::Default,
                                        bg: ScreenColor::Default,
                                        flags: 0,
                                    },
                                ],
                            },
                            ScreenRow { runs: Vec::new() },
                        ],
                    },
                },
            ),
        ),
        (
            "holder-res-history",
            r(
                13,
                HolderResponseBody::History {
                    screen: ScreenSnapshot {
                        seq: 12,
                        output_offset: 1024,
                        rows: 1,
                        cols: 20,
                        cursor_row: 0,
                        cursor_col: 0,
                        cursor_visible: false,
                        alt_screen: false,
                        mouse_reporting: false,
                        mouse_sgr: false,
                        lines: vec![ScreenRow {
                            runs: vec![ScreenRun {
                                text: "old line".into(),
                                fg: ScreenColor::Default,
                                bg: ScreenColor::Default,
                                flags: 0,
                            }],
                        }],
                    },
                    scroll: 40,
                    history_lines: 900,
                },
            ),
        ),
        (
            "holder-res-history-matches",
            r(
                14,
                HolderResponseBody::HistoryMatches {
                    lines: vec![-812, -3, 0],
                    history_lines: 900,
                },
            ),
        ),
        (
            "holder-res-output",
            r(
                0,
                HolderResponseBody::Output {
                    offset: 9000,
                    data: vec![0, 1, 2, 255],
                },
            ),
        ),
        (
            "holder-res-exited",
            r(
                0,
                HolderResponseBody::Exited {
                    exit: ExitInfo::Code(0),
                    drain: None,
                },
            ),
        ),
        (
            "holder-res-exited-drain",
            r(
                0,
                HolderResponseBody::Exited {
                    exit: ExitInfo::Code(3),
                    drain: Some(DrainInfo {
                        outcome: DrainOutcome::HeldOpen,
                        bytes_after_exit: 4096,
                    }),
                },
            ),
        ),
        (
            "holder-res-error",
            r(
                1,
                HolderResponseBody::Error {
                    code: ErrorCode::UnknownSession,
                    message: "this holder serves s7, not s9".into(),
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
    let mut buf = Vec::new();
    write_frame(&mut buf, msg).unwrap();
    assert_eq!(&read_frame::<_, T>(&mut Cursor::new(buf)).unwrap(), msg);
}

#[test]
fn every_holder_message_matches_its_fixture_and_round_trips() {
    for (n, m) in requests() {
        check(n, &m);
    }
    for (n, m) in responses() {
        check(n, &m);
    }
}

#[test]
fn every_byte_value_survives_the_encoding() {
    let all: Vec<u8> = (0..=255).collect();
    let msg = HolderRequest {
        id: 1,
        body: HolderRequestBody::Write {
            input_seq: 1,
            data: all.clone(),
            grant_id: None,
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &msg).unwrap();
    let back: HolderRequest = read_frame(&mut Cursor::new(buf)).unwrap();
    assert_eq!(
        back.body,
        HolderRequestBody::Write {
            input_seq: 1,
            data: all,
            grant_id: None,
        }
    );
}

#[test]
fn a_maximum_chunk_always_fits_in_one_frame() {
    let chunk = vec![0xffu8; MAX_CHUNK_BYTES];
    let msg = HolderResponse {
        id: 0,
        body: HolderResponseBody::Output {
            offset: u64::MAX,
            data: chunk,
        },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &msg).expect("32 KiB of worst-case bytes must fit under MAX_FRAME_LEN");
    assert!(buf.len() - 4 <= MAX_FRAME_LEN);
}

#[test]
fn malformed_holder_messages_are_rejected() {
    for bad in [
        r#"{"id":1,"type":"write","input_seq":1,"data":"not base64!!"}"#,
        r#"{"id":1,"type":"hello","versions":[1],"session":"banana"}"#,
        r#"{"id":1,"type":"write","data":"AA=="}"#,
        r#"{"id":1,"type":"detonate"}"#,
    ] {
        assert!(serde_json::from_str::<HolderRequest>(bad).is_err(), "{bad}");
    }
}

#[test]
fn holder_status_telemetry_fields_round_trip() {
    let status = HolderStatus {
        history: None,
        child_pid: 4242,
        rows: 24,
        cols: 80,
        output_offset: 1024,
        last_input_seq: 3,
        exit: None,
        rss_bytes: Some(12 * 1024 * 1024),
        drain: None,
        cgroup_memory_bytes: Some(14 * 1024 * 1024),
        scrollback_bytes: Some(64 * 1024),
        descendant_count: Some(2),
        cleanup_capability: Some(HolderCleanupCapability::ProcessGroupLimited {
            reason: "cgroup v2 unavailable".to_string(),
        }),
        activity: None,
    };
    let msg = HolderResponse {
        id: 7,
        body: HolderResponseBody::Status { status },
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &msg).unwrap();
    let back: HolderResponse = read_frame(&mut Cursor::new(buf)).unwrap();
    assert_eq!(back, msg);
}

#[test]
fn memory_requests_are_additive_and_a_legacy_status_has_no_history() {
    use poimen_protocol::holder::{HistoryAction, HolderRequest, HolderRequestBody, HolderStatus};
    let status: HolderStatus = serde_json::from_str(
        r#"{"child_pid":5,"rows":24,"cols":80,"output_offset":1,"last_input_seq":0,"exit":null}"#,
    )
    .unwrap();
    assert!(status.history.is_none());
    for body in [
        HolderRequestBody::RestoreHistory,
        HolderRequestBody::ReclaimHistory {
            generation: 10,
            revision: 33,
            action: HistoryAction::Spill,
        },
        HolderRequestBody::ReclaimHistory {
            generation: 11,
            revision: 33,
            action: HistoryAction::Compact {
                target_bytes: 65536,
            },
        },
    ] {
        let req = HolderRequest { id: 9, body };
        let raw = serde_json::to_vec(&req).unwrap();
        assert_eq!(serde_json::from_slice::<HolderRequest>(&raw).unwrap(), req);
    }
    assert!(
        serde_json::from_str::<HolderRequest>(
            r#"{"id":2,"type":"reclaim_history","revision":1,"action":{"kind":"spill"}}"#
        )
        .is_err()
    );
}
