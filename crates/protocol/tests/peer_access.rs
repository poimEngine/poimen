use poimen_protocol::{PeerGrantInfo, PeerQuotaInfo, RequestBody, ResponseBody};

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
            reads: true,
            terminals: Some(poimen_protocol::terminal::Access::Write),
        }],
        epoch: 3,
        changed: 1,
        ssh: vec!["b".repeat(64)],
        quotas: vec![],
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

#[test]
fn terminal_access_travels_and_an_older_listing_still_reads() {
    use poimen_protocol::terminal::Access;
    let set = RequestBody::PeerTerminals {
        peer: "a".repeat(64),
        workspace: "w1".into(),
        access: Some(Access::Observe),
    };
    assert!(matches!(
        round(&set),
        RequestBody::PeerTerminals {
            access: Some(Access::Observe),
            ..
        }
    ));
    let off = RequestBody::PeerTerminals {
        peer: "a".repeat(64),
        workspace: "w1".into(),
        access: None,
    };
    assert!(matches!(
        round(&off),
        RequestBody::PeerTerminals { access: None, .. }
    ));
    // A daemon that predates terminals lists `peer`, `workspace` and `kinds` only: that is a read grant.
    let old: PeerGrantInfo =
        serde_json::from_str(r#"{"peer":"p","workspace":"w1","kinds":["Task"]}"#).unwrap();
    assert!(old.reads && old.terminals.is_none());
    // A listing with no terminal access does not mention the field at all.
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("terminals"), "{text}");
}

#[test]
fn the_daemon_and_the_network_helper_understand_each_other() {
    use poimen_protocol::netd::{FromNetd, NetdConfig, ToNetd};
    use poimen_protocol::v2;
    let start = ToNetd::Start {
        config: NetdConfig {
            key_path: "/s/mesh.key".into(),
            state_path: "/s/mesh-network.json".into(),
            relays: vec!["https://r.example.com".into()],
            relay_ca: None,
            allowed: vec!["a".repeat(64)],
            port: Some(7000),
            bind: None,
            advertise: Vec::new(),
            announce_secs: None,
            door: None,
            client_door: None,
        },
    };
    assert!(matches!(round(&start), ToNetd::Start { config } if config.port == Some(7000)));
    let call = ToNetd::Call {
        id: 9,
        request: RequestBody::MeshFleet,
    };
    assert!(matches!(
        round(&call),
        ToNetd::Call {
            id: 9,
            request: RequestBody::MeshFleet
        }
    ));
    let served = ToNetd::Served {
        id: 4,
        reply: v2::Reply::Error {
            code: "forbidden".into(),
            message: "no".into(),
            decision: None,
        },
    };
    assert!(matches!(round(&served), ToNetd::Served { id: 4, .. }));
    let ready = FromNetd::Ready {
        id: "b".repeat(64),
        listen: vec!["127.0.0.1:1".into()],
    };
    assert!(matches!(round(&ready), FromNetd::Ready { listen, .. } if listen.len() == 1));
    let reply = FromNetd::Reply {
        id: 9,
        body: ResponseBody::MeshFleet { rows: vec![] },
    };
    assert!(matches!(
        round(&reply),
        FromNetd::Reply {
            id: 9,
            body: ResponseBody::MeshFleet { .. }
        }
    ));
    // Unknown fields in the start message are refused: the helper does not guess.
    let bad = r#"{"type":"start","config":{"key_path":"k","state_path":"s","relays":[],"allowed":[],"port":null,"announce_secs":null,"admin":true}}"#;
    assert!(serde_json::from_str::<ToNetd>(bad).is_err());
}

#[test]
fn ssh_access_travels_and_an_answer_without_it_still_reads() {
    for allow in [true, false] {
        let set = RequestBody::PeerSsh {
            peer: "a".repeat(64),
            allow,
        };
        assert!(matches!(round(&set), RequestBody::PeerSsh { allow: a, .. } if a == allow));
    }
    // A daemon that predates SSH does not mention the list, and an empty one is not written.
    let old: ResponseBody =
        serde_json::from_str(r#"{"type":"peer_access","grants":[],"epoch":1,"changed":0}"#)
            .unwrap();
    assert!(matches!(old, ResponseBody::PeerAccess { ref ssh, .. } if ssh.is_empty()));
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("ssh"), "{text}");
}

#[test]
fn peer_quota_travels_and_older_answers_default_to_zero() {
    let set = RequestBody::PeerQuota {
        peer: "a".repeat(64),
        memory_mib: 1024,
        max_sessions: 2,
    };
    assert!(matches!(
        round(&set),
        RequestBody::PeerQuota {
            memory_mib: 1024,
            max_sessions: 2,
            ..
        }
    ));
    let off = RequestBody::PeerQuota {
        peer: "a".repeat(64),
        memory_mib: 0,
        max_sessions: 0,
    };
    assert!(matches!(
        round(&off),
        RequestBody::PeerQuota {
            memory_mib: 0,
            max_sessions: 0,
            ..
        }
    ));
    let answer = ResponseBody::PeerAccess {
        grants: vec![],
        epoch: 5,
        changed: 1,
        ssh: vec![],
        quotas: vec![PeerQuotaInfo {
            peer: "a".repeat(64),
            memory_mib: 512,
            max_sessions: 1,
        }],
    };
    assert!(matches!(
        round(&answer),
        ResponseBody::PeerAccess { ref quotas, .. }
            if quotas.len() == 1 && quotas[0].memory_mib == 512 && quotas[0].max_sessions == 1
    ));
    // An answer from an older daemon without `quotas` reads as zero quota, and empty omits it.
    let old: ResponseBody =
        serde_json::from_str(r#"{"type":"peer_access","grants":[],"epoch":1,"changed":0}"#)
            .unwrap();
    assert!(matches!(old, ResponseBody::PeerAccess { ref quotas, .. } if quotas.is_empty()));
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("quotas"), "{text}");
}
