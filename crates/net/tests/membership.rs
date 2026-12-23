//! The membership rules (#241): who signs, how a machine joins, and what a peer refuses.
#![cfg(feature = "iroh")]
use iroh::SecretKey;
use poimen_net::membership::{
    Authority, INVITE_TTL_SECS, Invitation, JoinError, Membership, Outcome, Registry, Reject,
    RevokeError, Signed, pairing_code,
};
use std::sync::{Arc, Barrier};

const NOW: u64 = 1_800_000_000;

fn id(key: &SecretKey) -> String {
    key.public().to_string()
}

fn network() -> (Authority, SecretKey, Signed) {
    let key = SecretKey::generate();
    let copy = SecretKey::from_bytes(&key.to_bytes());
    let (authority, first) = Authority::create(key, "net-1").unwrap();
    (authority, copy, first)
}

/// Re-sign any body with `key`, to forge lists the authority would never publish.
fn forged(key: &SecretKey, body: &Membership) -> Signed {
    let payload = serde_json::to_string(body).unwrap();
    let mut message = b"poimen/membership/v1\0".to_vec();
    message.extend_from_slice(payload.as_bytes());
    let signature: String = key
        .sign(&message)
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Signed { payload, signature }
}

fn body(signed: &Signed) -> Membership {
    serde_json::from_str(&signed.payload).unwrap()
}

#[test]
fn a_machine_joins_with_an_invitation_and_follows_the_list() {
    let (authority, _, first) = network();
    let me = SecretKey::generate();
    let invite = authority.invite(&id(&me), NOW).unwrap();
    assert_eq!(Invitation::decode(&invite.encode()), Some(invite.clone()));
    let joined = authority.join(&invite.token, &id(&me), NOW + 10).unwrap();
    let mut registry = Registry::join(&first, &invite.authority, &invite.network_id).unwrap();
    assert_eq!(registry.epoch(), 1);
    assert!(!registry.is_member(&id(&me)));
    assert_eq!(registry.accept(&joined), Ok(Outcome::Updated));
    assert_eq!(registry.epoch(), 2);
    assert!(registry.is_member(&id(&me)) && registry.is_member(&invite.authority));
    assert_eq!(registry.accept(&joined), Ok(Outcome::Same));
}

#[test]
fn an_invitation_works_once_even_when_two_joins_race() {
    for _ in 0..100 {
        let (authority, _, _) = network();
        let authority = Arc::new(authority);
        let member = id(&SecretKey::generate());
        let invite = authority.invite(&member, NOW).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (authority, barrier, token) =
                    (authority.clone(), barrier.clone(), invite.token.clone());
                let member = member.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    authority.join(&token, &member, NOW + 1)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ok = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, 1, "{results:?}");
        assert!(results.contains(&Err(JoinError::UnknownOrUsed)));
        assert_eq!(authority.members().len(), 2);
    }
}

#[test]
fn expired_unknown_and_reused_invitations_are_refused() {
    let (authority, _, _) = network();
    let a = id(&SecretKey::generate());
    let invite = authority.invite(&a, NOW).unwrap();
    // Valid until the second before it expires; at the expiry it is gone.
    assert_eq!(
        authority.join(&invite.token, &a, NOW + INVITE_TTL_SECS),
        Err(JoinError::Expired)
    );
    assert_eq!(
        authority.join(&invite.token, &a, NOW + 1),
        Err(JoinError::UnknownOrUsed)
    );
    assert_eq!(
        authority.join("not-a-token", &a, NOW),
        Err(JoinError::UnknownOrUsed)
    );
    let fresh = authority.invite(&a, NOW).unwrap();
    assert!(
        authority
            .join(&fresh.token, &a, NOW + INVITE_TTL_SECS - 1)
            .is_ok()
    );
    assert_eq!(
        authority.join(&fresh.token, &id(&SecretKey::generate()), NOW),
        Err(JoinError::UnknownOrUsed)
    );
    // An invitation is for one machine: another key is refused and does not burn it.
    let (alice, mallory) = (id(&SecretKey::generate()), id(&SecretKey::generate()));
    let mine = authority.invite(&alice, NOW).unwrap();
    assert_eq!(
        authority.join(&mine.token, &mallory, NOW),
        Err(JoinError::InvalidMember)
    );
    assert!(authority.join(&mine.token, &alice, NOW).is_ok());
}

#[test]
fn a_bad_request_does_not_burn_the_invitation() {
    let (authority, _, _) = network();
    let ok = id(&SecretKey::generate());
    let invite = authority.invite(&ok, NOW).unwrap();
    assert_eq!(
        authority.join(&invite.token, "short", NOW),
        Err(JoinError::InvalidMember)
    );
    assert_eq!(
        authority.invite("short", NOW),
        Err(JoinError::InvalidMember)
    );
    // An invitation for the authority itself: it is a member already and the token stays valid.
    let own = authority.invite(&invite.authority, NOW).unwrap();
    assert_eq!(
        authority.join(&own.token, &invite.authority, NOW),
        Err(JoinError::AlreadyMember)
    );
    assert!(authority.join(&invite.token, &ok, NOW).is_ok());
}

#[test]
fn the_authority_keeps_only_a_hash_of_open_invitations() {
    let (authority, key, _) = network();
    let member = id(&SecretKey::generate());
    let invite = authority.invite(&member, NOW).unwrap();
    let state = serde_json::to_string(&authority.state()).unwrap();
    assert!(
        !state.contains(&invite.token),
        "the token is stored in the clear"
    );
    assert_eq!(authority.state().invites.len(), 1);
    // A restored authority honours the invitation it handed out, and a different key cannot take over.
    let restored = Authority::restore(key, authority.state()).unwrap();
    assert!(restored.join(&invite.token, &member, NOW).is_ok());
    let other = Authority::restore(SecretKey::generate(), authority.state());
    assert_eq!(other.err(), Some(Reject::WrongAuthority));
}

#[test]
fn a_revoked_machine_is_refused_by_every_peer_without_the_authority() {
    let (authority, _, first) = network();
    let (bob, carol) = (SecretKey::generate(), SecretKey::generate());
    let invite = authority.invite(&id(&bob), NOW).unwrap();
    let l2 = authority.join(&invite.token, &id(&bob), NOW).unwrap();
    let l3 = authority
        .join(
            &authority.invite(&id(&carol), NOW).unwrap().token,
            &id(&carol),
            NOW,
        )
        .unwrap();
    let mut b = Registry::join(&first, &invite.authority, "net-1").unwrap();
    let mut c = Registry::join(&first, &invite.authority, "net-1").unwrap();
    for list in [&l2, &l3] {
        b.accept(list).unwrap();
        c.accept(list).unwrap();
    }
    assert!(c.is_member(&id(&bob)));

    // The authority removes Bob and then goes away. Bob never sees the new list.
    let l4 = authority.revoke(&id(&bob)).unwrap();
    drop(authority);
    assert_eq!(b.latest(), &l3);
    // Carol got it before the authority left; from here on only the signature counts.
    assert_eq!(c.accept(&l4), Ok(Outcome::Updated));
    assert!(!c.is_member(&id(&bob)));
    // Carol can pass it on to anyone, and nobody can bring Bob back.
    let mut d = Registry::join(&first, &invite.authority, "net-1").unwrap();
    assert_eq!(d.accept(c.latest()), Ok(Outcome::Updated));
    assert!(!d.is_member(&id(&bob)) && d.is_member(&id(&carol)));
    assert_eq!(body(&l4).revoked, vec![id(&bob)]);
}

#[test]
fn peers_reject_rollbacks_conflicts_and_lists_that_unrevoke() {
    let (authority, key, first) = network();
    let authority_id = id(&key);
    let (bob, carol) = (id(&SecretKey::generate()), id(&SecretKey::generate()));
    let l2 = authority
        .join(&authority.invite(&bob, NOW).unwrap().token, &bob, NOW)
        .unwrap();
    let l3 = authority
        .join(&authority.invite(&carol, NOW).unwrap().token, &carol, NOW)
        .unwrap();
    let l4 = authority.revoke(&bob).unwrap();
    let mut peer = Registry::join(&first, &authority_id, "net-1").unwrap();
    peer.accept(&l4).unwrap(); // epochs may skip ahead
    assert_eq!(peer.epoch(), 4);

    // An older list never replaces a newer one.
    for old in [&l2, &l3, &first] {
        assert!(
            matches!(peer.accept(old), Err(Reject::Rollback { have: 4, .. })),
            "{old:?}"
        );
    }
    assert!(peer.is_member(&carol) && !peer.is_member(&bob));

    // The same epoch with other content is a conflict (a signed list the authority should never make).
    let mut other = body(&l4);
    other.members.retain(|m| m != &carol);
    assert_eq!(
        peer.accept(&forged(&key, &other)),
        Err(Reject::Conflict { epoch: 4 })
    );

    // A later list that drops Bob from `revoked` would let him back in.
    let mut back = body(&l4);
    back.epoch = 9;
    back.revoked.clear();
    back.members.push(bob.clone());
    back.members.sort();
    assert_eq!(
        peer.accept(&forged(&key, &back)),
        Err(Reject::Unrevoked(bob.clone()))
    );
    assert_eq!(peer.epoch(), 4);
}

#[test]
fn peers_reject_forgeries_and_malformed_lists() {
    let (authority, key, first) = network();
    let authority_id = id(&key);
    let mut peer = Registry::join(&first, &authority_id, "net-1").unwrap();
    let newcomer = id(&SecretKey::generate());
    let good = authority
        .join(
            &authority.invite(&newcomer, NOW).unwrap().token,
            &newcomer,
            NOW,
        )
        .unwrap();

    // Another key signing the authority's list, or the text changed after signing.
    let stranger = SecretKey::generate();
    assert_eq!(
        peer.accept(&forged(&stranger, &body(&good))),
        Err(Reject::BadSignature)
    );
    let mut tampered = good.clone();
    tampered.payload = tampered.payload.replace("\"epoch\":2", "\"epoch\":3");
    assert_eq!(peer.accept(&tampered), Err(Reject::BadSignature));
    let mut cut = good.clone();
    cut.signature.truncate(10);
    assert_eq!(peer.accept(&cut), Err(Reject::BadSignature));

    // A list claiming another network, another authority, or a shape the rules forbid.
    let mut wrong_net = body(&good);
    wrong_net.network_id = "net-2".into();
    assert_eq!(
        peer.accept(&forged(&key, &wrong_net)),
        Err(Reject::WrongNetwork)
    );
    let mut wrong_auth = body(&good);
    let usurper = id(&SecretKey::generate());
    wrong_auth.authority = usurper.clone();
    wrong_auth.members.push(usurper);
    wrong_auth.members.sort();
    assert_eq!(
        peer.accept(&forged(&key, &wrong_auth)),
        Err(Reject::WrongAuthority)
    );
    let cases: Vec<Membership> = {
        let base = body(&good);
        let mut v = vec![];
        let mut m = base.clone();
        m.version = 2;
        v.push(m);
        let mut m = base.clone();
        m.epoch = 0;
        v.push(m);
        let mut m = base.clone();
        m.members.reverse();
        v.push(m);
        let mut m = base.clone();
        m.members.push(m.members[0].clone());
        v.push(m);
        let mut m = base.clone();
        m.members.push("XYZ".into());
        v.push(m);
        let mut m = base.clone();
        m.members.retain(|x| x != &m.authority.clone());
        v.push(m);
        let mut m = base.clone();
        m.revoked.push(m.members[0].clone());
        v.push(m);
        v
    };
    for (i, case) in cases.iter().enumerate() {
        assert!(
            matches!(peer.accept(&forged(&key, case)), Err(Reject::Malformed(_))),
            "case {i}: {case:?}"
        );
    }
    // Unknown fields are refused too.
    let extra = Signed {
        payload: good
            .payload
            .replace("\"epoch\":2", "\"epoch\":2,\"admin\":true"),
        signature: good.signature.clone(),
    };
    assert!(peer.accept(&extra).is_err());
    assert_eq!(peer.epoch(), 1);
}

#[test]
fn the_authority_cannot_revoke_itself_and_revoked_ids_cannot_rejoin() {
    let (authority, key, _) = network();
    assert_eq!(authority.revoke(&id(&key)), Err(RevokeError::Authority));
    assert_eq!(authority.revoke("nope"), Err(RevokeError::InvalidMember));
    let bob = id(&SecretKey::generate());
    authority
        .join(&authority.invite(&bob, NOW).unwrap().token, &bob, NOW)
        .unwrap();
    authority.revoke(&bob).unwrap();
    // A removed machine is not even invited again.
    assert_eq!(authority.invite(&bob, NOW), Err(JoinError::Revoked));
    // Revoking an id that never joined still records it: it can never be invited later.
    let ghost = id(&SecretKey::generate());
    assert!(authority.revoke(&ghost).is_ok());
    assert_eq!(authority.invite(&ghost, NOW), Err(JoinError::Revoked));
    // An invitation made before the removal stops working too.
    let late = id(&SecretKey::generate());
    let early = authority.invite(&late, NOW).unwrap();
    authority.revoke(&late).unwrap();
    assert_eq!(
        authority.join(&early.token, &late, NOW),
        Err(JoinError::Revoked)
    );
}

#[test]
fn state_survives_a_restart_and_a_stored_list_is_checked_again() {
    let (authority, key, first) = network();
    let authority_id = id(&key);
    let newcomer = id(&SecretKey::generate());
    let l2 = authority
        .join(
            &authority.invite(&newcomer, NOW).unwrap().token,
            &newcomer,
            NOW,
        )
        .unwrap();
    let mut registry = Registry::join(&first, &authority_id, "net-1").unwrap();
    registry.accept(&l2).unwrap();
    let stored = serde_json::to_string(&registry).unwrap();
    let back: Registry = serde_json::from_str(&stored).unwrap();
    let back = back.restore().unwrap();
    assert_eq!(back.epoch(), 2);

    // Tampering with the stored file is caught on restore.
    let broken = stored.replace("\"epoch\\\":2", "\"epoch\\\":7");
    let bad: Registry = serde_json::from_str(&broken).unwrap();
    assert_eq!(bad.restore().err(), Some(Reject::BadSignature));

    let revived = Authority::restore(key, authority.state()).unwrap();
    assert_eq!(revived.members(), authority.members());
    assert_eq!(revived.current().payload, authority.current().payload);
}

#[test]
fn an_open_invitation_needs_approval_and_is_spent_only_by_the_machine_approved() {
    let (authority, _, _) = network();
    let invite = authority.invite_open(NOW);
    assert!(invite.is_open());
    assert_eq!(Invitation::decode(&invite.encode()), Some(invite.clone()));
    let (bob, mallory) = (id(&SecretKey::generate()), id(&SecretKey::generate()));
    // Asking changes nothing and can be repeated, by different machines.
    assert_eq!(authority.request(&invite.token, &bob, NOW + 1), Ok(()));
    assert_eq!(authority.request(&invite.token, &mallory, NOW + 1), Ok(()));
    assert_eq!(authority.members().len(), 1);
    // Only approving adds a machine, and it spends the invitation: the other cannot follow.
    assert!(authority.join(&invite.token, &bob, NOW + 2).is_ok());
    assert_eq!(
        authority.request(&invite.token, &mallory, NOW + 3),
        Err(JoinError::UnknownOrUsed)
    );
    assert_eq!(
        authority.join(&invite.token, &mallory, NOW + 3),
        Err(JoinError::UnknownOrUsed)
    );
    assert!(authority.members().contains(&bob) && !authority.members().contains(&mallory));
}

#[test]
fn a_request_is_checked_like_a_join_without_spending_anything() {
    let (authority, key, _) = network();
    let bob = id(&SecretKey::generate());
    let open = authority.invite_open(NOW);
    assert_eq!(
        authority.request("nope", &bob, NOW),
        Err(JoinError::UnknownOrUsed)
    );
    assert_eq!(
        authority.request(&open.token, "short", NOW),
        Err(JoinError::InvalidMember)
    );
    assert_eq!(
        authority.request(&open.token, &id(&key), NOW),
        Err(JoinError::AlreadyMember)
    );
    // Expired invitations are gone.
    assert_eq!(
        authority.request(&open.token, &bob, NOW + INVITE_TTL_SECS),
        Err(JoinError::Expired)
    );
    assert_eq!(
        authority.request(&open.token, &bob, NOW),
        Err(JoinError::UnknownOrUsed)
    );
    // A removed machine cannot even ask, and an invitation made for one key is not a request path.
    let gone = id(&SecretKey::generate());
    authority.revoke(&gone).unwrap();
    let again = authority.invite_open(NOW);
    assert_eq!(
        authority.request(&again.token, &gone, NOW),
        Err(JoinError::Revoked)
    );
    let bound = authority.invite(&bob, NOW).unwrap();
    assert_eq!(
        authority.request(&bound.token, &bob, NOW),
        Err(JoinError::InvalidMember)
    );
    // An id-bound invitation still refuses another key, open ones are not confused with it.
    assert_eq!(
        authority.join(&bound.token, &gone, NOW),
        Err(JoinError::InvalidMember)
    );
}

#[test]
fn the_pairing_code_depends_on_the_secret_the_authority_and_the_machine() {
    let (token, authority, bob) = ("t".repeat(64), "a".repeat(64), "b".repeat(64));
    let code = pairing_code(&token, &authority, &bob);
    assert_eq!(code, pairing_code(&token, &authority, &bob));
    assert_eq!(code.len(), 7);
    assert!(
        code.bytes().enumerate().all(|(i, b)| if i == 3 {
            b == b'-'
        } else {
            b.is_ascii_digit()
        }),
        "{code}"
    );
    // Someone with the line but another key, or another invitation, gets another code.
    assert_ne!(code, pairing_code(&token, &authority, &"c".repeat(64)));
    assert_ne!(code, pairing_code(&"u".repeat(64), &authority, &bob));
    assert_ne!(code, pairing_code(&token, &"d".repeat(64), &bob));
    // Fields cannot slide into each other.
    assert_ne!(pairing_code("ab", "c", &bob), pairing_code("a", "bc", &bob));
    // The codes spread over the range: a thousand machines do not give a thousand-way collision.
    let distinct: std::collections::BTreeSet<String> = (0..1000)
        .map(|i| pairing_code(&token, &authority, &format!("{i:064}")))
        .collect();
    assert!(distinct.len() > 900, "{}", distinct.len());
}
