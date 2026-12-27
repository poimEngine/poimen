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

#[test]
fn partition_routing_and_fenced_lease_acks_are_deterministic() {
    use poimen_domain::bus::{
        PartitionAckRejection, PartitionLeaseState, partition_for_key, route_partition,
        validate_partition_ack, validate_topic_slug,
    };

    assert!(validate_topic_slug("build-jobs.v1").is_ok());
    assert!(validate_topic_slug("").is_err());
    assert!(validate_topic_slug("bad space").is_err());

    let p = partition_for_key("subtask-alpha", 8).unwrap();
    assert_eq!(route_partition(Some("subtask-alpha"), 8, 0), Some(p));
    assert_eq!(route_partition(Some("subtask-alpha"), 8, 99), Some(p));
    assert_eq!(route_partition(None, 4, 0), Some(0));
    assert_eq!(route_partition(None, 4, 1), Some(1));
    assert_eq!(route_partition(None, 4, 5), Some(1));
    assert_eq!(route_partition(None, 0, 0), None);

    let lease = PartitionLeaseState {
        consumer: "worker-2".into(),
        lease_generation: 2,
        committed_offset: 3,
    };
    assert_eq!(
        validate_partition_ack(&lease, "worker-1", 1, 4, 5),
        Err(PartitionAckRejection::StaleGeneration {
            expected: 2,
            got: 1
        })
    );
    assert_eq!(
        validate_partition_ack(&lease, "worker-1", 2, 4, 5),
        Err(PartitionAckRejection::WrongConsumer {
            expected: "worker-2".into(),
            got: "worker-1".into()
        })
    );
    assert_eq!(
        validate_partition_ack(&lease, "worker-2", 2, 6, 5),
        Err(PartitionAckRejection::OffsetBeyondHead { latest: 5, got: 6 })
    );
    // Monotonic & idempotent ack: acking offset 2 keeps committed_offset = 3; acking 5 advances to 5.
    assert_eq!(validate_partition_ack(&lease, "worker-2", 2, 2, 5), Ok(3));
    assert_eq!(validate_partition_ack(&lease, "worker-2", 2, 5, 5), Ok(5));
}
