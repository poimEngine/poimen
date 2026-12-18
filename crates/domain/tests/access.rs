use poimen_domain::access::{AccessDenied, AccessRole, ActorId, GrantId, SessionAccess};
use poimen_domain::session::SessionId;

#[test]
fn observer_can_read_but_cannot_write_and_revocation_denies_both() {
    let s1 = SessionId::new(1);
    let s2 = SessionId::new(2);
    let mut table = SessionAccess::new(s1);

    let obs = table.insert_grant(
        GrantId::new(1),
        ActorId::parse("agent:observer").unwrap(),
        AccessRole::Observer,
    );
    let wrt = table.insert_grant(
        GrantId::new(2),
        ActorId::parse("agent:writer").unwrap(),
        AccessRole::Writer,
    );

    assert_eq!(obs.id.to_string(), "g1");
    assert_eq!("g2".parse::<GrantId>().unwrap(), wrt.id);
    assert!("g0".parse::<GrantId>().is_err());
    assert!("g01".parse::<GrantId>().is_err());

    assert_eq!(table.check_observe(obs.id, s1), Ok(()));
    assert_eq!(
        table.check_write(obs.id, s1),
        Err(AccessDenied::ObserverCannotWrite)
    );

    assert_eq!(table.check_observe(wrt.id, s1), Ok(()));
    assert_eq!(table.check_write(wrt.id, s1), Ok(()));
    assert_eq!(
        table.check_write(wrt.id, s2),
        Err(AccessDenied::WrongSession)
    );

    // Revoking immediately blocks both observation and writing; second revoke returns false.
    assert!(table.revoke(wrt.id));
    assert!(!table.revoke(wrt.id));
    assert_eq!(table.check_write(wrt.id, s1), Err(AccessDenied::Revoked));
    assert_eq!(table.check_observe(wrt.id, s1), Err(AccessDenied::Revoked));
    assert_eq!(
        table.check_write(GrantId::new(99), s1),
        Err(AccessDenied::UnknownGrant)
    );
}
