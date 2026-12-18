use poimen_domain::bus::{
    BusError, MAX_MESSAGE_PAYLOAD_BYTES, MessageId, MessageKind, WaitId, validate_message_scope,
    validate_payload, validate_request_id, validate_wait_scope,
};
use poimen_domain::topology::{PaneId, WorkspaceId};

#[test]
fn bus_ids_and_kinds_parse_strictly() {
    let mid: MessageId = "m42".parse().unwrap();
    assert_eq!(mid.to_string(), "m42");
    assert_eq!(mid.number(), 42);

    let wid: WaitId = "wait7".parse().unwrap();
    assert_eq!(wid.to_string(), "wait7");
    assert_eq!(wid.number(), 7);

    for bad in ["", "m0", "m01", "x1"] {
        assert!(bad.parse::<MessageId>().is_err(), "{bad}");
    }
    for bad in ["", "wait0", "wait01", "w1"] {
        assert!(bad.parse::<WaitId>().is_err(), "{bad}");
    }
    for kind in [
        MessageKind::Brief,
        MessageKind::Update,
        MessageKind::Deliverable,
        MessageKind::Question,
        MessageKind::System,
    ] {
        assert_eq!(MessageKind::parse(kind.as_str()), Some(kind));
    }
}

#[test]
fn payload_scope_and_request_id_invariants_are_enforced() {
    let w1: WorkspaceId = "w1".parse().unwrap();
    let w2: WorkspaceId = "w2".parse().unwrap();
    let p1: PaneId = "w1:p1".parse().unwrap();
    let p2: PaneId = "w1:p2".parse().unwrap();
    let foreign: PaneId = "w2:p3".parse().unwrap();

    assert_eq!(validate_payload(""), Err(BusError::EmptyPayload));
    assert!(validate_payload("hello agent").is_ok());
    let oversized = "x".repeat(MAX_MESSAGE_PAYLOAD_BYTES + 1);
    assert!(matches!(
        validate_payload(&oversized),
        Err(BusError::PayloadTooLarge { .. })
    ));

    assert!(validate_message_scope(w1, p1, Some(p2)).is_ok());
    assert!(validate_message_scope(w1, p1, None).is_ok());
    assert_eq!(
        validate_message_scope(w1, p1, Some(foreign)),
        Err(BusError::CrossWorkspaceScope {
            expected: w1,
            got: w2
        })
    );
    assert_eq!(
        validate_wait_scope(w1, p1, &[]),
        Err(BusError::EmptyAwaitedList)
    );
    assert_eq!(
        validate_wait_scope(w1, p1, &[p2, foreign]),
        Err(BusError::CrossWorkspaceScope {
            expected: w1,
            got: w2
        })
    );
    assert!(validate_wait_scope(w1, p1, &[p2]).is_ok());

    assert!(validate_request_id("req-abc-123").is_ok());
    assert!(validate_request_id("").is_err());
    assert!(validate_request_id("has space").is_err());
}
