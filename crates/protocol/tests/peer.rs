use poimen_protocol::peer::*;
use poimen_protocol::v2::{self, Operation, Selector, Uuid};

fn offer(versions: &[u32], caps: &[&str], max_frame: u32) -> Offer {
    Offer {
        versions: versions.to_vec(),
        capabilities: caps.iter().map(|c| c.to_string()).collect(),
        max_frame,
    }
}

/// Cover the growing local catalog without exceeding the 64-name wire limit.
/// Include the read-only set in each offer so every negotiation can succeed.
fn greedy_offers() -> Vec<Offer> {
    let mut extra = vec!["holder_write", "terminate"];
    for name in v2::CAPABILITIES {
        if !PEER_CAPABILITIES.contains(name) {
            extra.push(name);
        }
    }
    extra
        .chunks(64 - PEER_CAPABILITIES.len())
        .map(|chunk| {
            let mut caps = PEER_CAPABILITIES.to_vec();
            caps.extend_from_slice(chunk);
            offer(&[1], &caps, MAX_PEER_FRAME)
        })
        .collect()
}

#[test]
fn two_default_builds_agree_on_read_only_observation() {
    let a = negotiate(&Offer::local(), &Offer::local()).unwrap();
    assert_eq!(a.version, 1);
    assert_eq!(a.capabilities.len(), PEER_CAPABILITIES.len());
    assert!(a.ignored.is_empty());
    assert_eq!(a.max_frame, MAX_PEER_FRAME);
}

#[test]
fn asking_for_more_enables_nothing_and_is_reported() {
    let mut want: Vec<String> = PEER_CAPABILITIES.iter().map(|c| c.to_string()).collect();
    want.sort();
    for remote in greedy_offers() {
        let mut a = negotiate(&Offer::local(), &remote).unwrap();
        a.capabilities.sort();
        assert_eq!(a.capabilities, want);
        for c in remote.capabilities {
            if !want.contains(&c) {
                assert!(a.ignored.contains(&c), "{c} not reported");
            }
        }
    }
}

#[test]
fn a_local_offer_with_extra_operations_still_cannot_enable_them() {
    // Even if a bug put `apply` in the local offer, the allow list decides.
    let mut local = Offer::local();
    local.capabilities.push("apply".into());
    let remote = offer(&[1], &["watch", "apply"], MAX_PEER_FRAME);
    let a = negotiate(&local, &remote).unwrap();
    assert!(!a.capabilities.iter().any(|c| c == "apply"));
    let only = offer(&[1], &["apply"], MAX_PEER_FRAME);
    assert_eq!(
        negotiate(&local, &only),
        Err(Rejection::NoCommonCapabilities {
            ignored: vec!["apply".into()]
        })
    );
}

#[test]
fn an_incompatible_version_is_diagnosed_with_both_lists() {
    let remote = offer(&[2, 3], PEER_CAPABILITIES, MAX_PEER_FRAME);
    assert_eq!(
        negotiate(&Offer::local(), &remote),
        Err(Rejection::NoCommonVersion {
            local: vec![1],
            remote: vec![2, 3]
        })
    );
    let local = offer(&[1, 2], PEER_CAPABILITIES, MAX_PEER_FRAME);
    assert_eq!(negotiate(&local, &remote).unwrap().version, 2);
}

#[test]
fn the_frame_limit_is_the_smaller_one_within_bounds() {
    let small = offer(&[1], PEER_CAPABILITIES, 4096);
    assert_eq!(negotiate(&Offer::local(), &small).unwrap().max_frame, 4096);
    let huge = offer(&[1], PEER_CAPABILITIES, u32::MAX);
    assert_eq!(
        negotiate(&Offer::local(), &huge).unwrap().max_frame,
        MAX_PEER_FRAME
    );
    let tiny = offer(&[1], PEER_CAPABILITIES, 512);
    assert_eq!(
        negotiate(&Offer::local(), &tiny),
        Err(Rejection::FrameLimitTooSmall {
            remote: 512,
            minimum: MIN_PEER_FRAME
        })
    );
}

#[test]
fn malformed_offers_are_refused() {
    let caps = PEER_CAPABILITIES;
    let many: Vec<u32> = (1..=17).collect();
    let sixty_five: Vec<String> = (0..65)
        .map(|i| format!("op_{}", "a".repeat(i % 3)))
        .collect();
    let cases = [
        offer(&[], caps, MAX_PEER_FRAME),
        offer(&many, caps, MAX_PEER_FRAME),
        offer(&[1], &["List_Resources"], MAX_PEER_FRAME),
        offer(&[1], &[""], MAX_PEER_FRAME),
        offer(&[1], &["bad name"], MAX_PEER_FRAME),
        Offer {
            versions: vec![1],
            capabilities: sixty_five,
            max_frame: MAX_PEER_FRAME,
        },
        Offer {
            versions: vec![1],
            capabilities: vec!["a".repeat(65)],
            max_frame: MAX_PEER_FRAME,
        },
    ];
    for bad in cases {
        assert!(
            matches!(
                negotiate(&Offer::local(), &bad),
                Err(Rejection::Malformed { .. })
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn the_peer_list_is_read_only_and_never_names_the_holder_protocol() {
    for c in PEER_CAPABILITIES {
        assert!(v2::CAPABILITIES.contains(c), "{c} is not a v2 operation");
        // `cancel_watch` only ends a read subscription; `cancel` stops a run.
        assert!(
            !["apply", "cancel", "resolve_pane"].contains(c),
            "{c} is not read-only"
        );
        assert!(
            !c.starts_with("pattern_") && !c.starts_with("work_"),
            "{c} is not read-only"
        );
    }
    // Wire names of `holder::HolderRequestBody`: none may be offered to a peer.
    for holder in [
        "hello",
        "status",
        "wait_revision",
        "reclaim_history",
        "restore_history",
        "write",
        "terminal_reply",
        "grant_access",
        "revoke_access",
        "resize",
        "terminate",
        "snapshot",
        "screen",
        "subscribe",
    ] {
        assert!(
            !PEER_CAPABILITIES.contains(&holder),
            "holder operation {holder} offered"
        );
    }
}

#[test]
fn the_gate_lets_through_only_what_was_agreed() {
    let a = negotiate(&Offer::local(), &Offer::local()).unwrap();
    let list = Operation::ListResources {
        selector: Selector {
            workspace: "w1".into(),
            ..Default::default()
        },
        continuation: None,
    };
    assert_eq!(a.gate(&list), Ok(()));
    let cancel = Operation::Cancel {
        workspace: "w1".into(),
        request_id: Uuid::nil(),
        run_uid: Uuid::nil(),
        expected_version: 1,
    };
    assert_eq!(
        a.gate(&cancel),
        Err(Rejection::NotAllowed {
            capability: "cancel".into()
        })
    );
    let pane = Operation::ResolvePane {
        pane: "w1:p1".into(),
    };
    assert!(matches!(a.gate(&pane), Err(Rejection::NotAllowed { .. })));
}

#[test]
fn messages_round_trip_and_unknown_fields_are_refused() {
    let hello = PeerMessage::Hello {
        offer: Offer::local(),
    };
    let text = serde_json::to_string(&hello).unwrap();
    assert!(text.len() < 1024);
    assert!(matches!(
        serde_json::from_str(&text),
        Ok(PeerMessage::Hello { .. })
    ));
    let rejected = PeerMessage::Rejected {
        rejection: Rejection::NoCommonVersion {
            local: vec![1],
            remote: vec![9],
        },
    };
    let back: PeerMessage =
        serde_json::from_str(&serde_json::to_string(&rejected).unwrap()).unwrap();
    assert!(matches!(
        back,
        PeerMessage::Rejected {
            rejection: Rejection::NoCommonVersion { .. }
        }
    ));
    let extra = r#"{"type":"hello","offer":{"versions":[1],"capabilities":[],"max_frame":2048,"admin":true}}"#;
    assert!(serde_json::from_str::<PeerMessage>(extra).is_err());
}

#[test]
fn every_rejection_survives_the_wire() {
    for rejection in [
        Rejection::NoCommonVersion {
            local: vec![1],
            remote: vec![2],
        },
        Rejection::FrameLimitTooSmall {
            remote: 1,
            minimum: MIN_PEER_FRAME,
        },
        Rejection::NoCommonCapabilities {
            ignored: vec!["apply".into()],
        },
        Rejection::Malformed { detail: "x".into() },
        Rejection::NotAllowed {
            capability: "cancel".into(),
        },
    ] {
        let text = serde_json::to_string(&PeerMessage::Rejected {
            rejection: rejection.clone(),
        })
        .unwrap();
        match serde_json::from_str::<PeerMessage>(&text).unwrap() {
            PeerMessage::Rejected { rejection: back } => assert_eq!(back, rejection),
            other => panic!("{other:?}"),
        }
    }
}
