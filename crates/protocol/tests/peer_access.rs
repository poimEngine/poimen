use poimen_protocol::{PeerGrantInfo, RequestBody, ResponseBody};

fn round<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> T {
    serde_json::from_str(&serde_json::to_string(v).unwrap()).unwrap()
}

#[test]
fn peer_access_messages_round_trip() {
    let grant = RequestBody::PeerGrant {
        peer: "a".repeat(64),
        workspace: "w1".into(),
        kinds: vec!["Task".into()],
    };
    assert!(matches!(round(&grant), RequestBody::PeerGrant { kinds, .. } if kinds == ["Task"]));
    let revoke = RequestBody::PeerRevoke {
        peer: "a".repeat(64),
        workspace: None,
    };
    assert!(matches!(
        round(&revoke),
        RequestBody::PeerRevoke {
            workspace: None,
            ..
        }
    ));
    assert!(matches!(
        round(&RequestBody::PeerGrants { peer: None }),
        RequestBody::PeerGrants { peer: None }
    ));
    let answer = ResponseBody::PeerAccess {
        grants: vec![PeerGrantInfo {
            peer: "a".repeat(64),
            workspace: "w1".into(),
            kinds: vec![],
        }],
        epoch: 3,
        changed: 1,
    };
    assert!(matches!(
        round(&answer),
        ResponseBody::PeerAccess {
            epoch: 3,
            changed: 1,
            ..
        }
    ));
}
