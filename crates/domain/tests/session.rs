use poimen_domain::session::*;

const OK: ExitStatus = ExitStatus::Code(0);

fn session() -> Session {
    Session::new(SessionId::new(1), Owner(1000))
}

fn running() -> Session {
    let mut s = session();
    s.apply(Event::Started).unwrap();
    s
}

#[test]
fn valid_transitions() {
    use Event::*;
    use State::*;
    let table = [
        (Starting, Started, Running),
        (Starting, StartFailed, Failed),
        (Running, ProcessExited(OK), Exited(OK)),
        (Running, TerminateRequested, Stopping),
        (
            Stopping,
            ProcessExited(ExitStatus::Signal(9)),
            Terminated(ExitStatus::Signal(9)),
        ),
        (Stopping, TerminateRequested, Stopping),
    ];
    for (from, event, to) in table {
        assert_eq!(from.next(event), Ok(to), "{from:?} + {event:?}");
    }
}

#[test]
fn invalid_transitions_are_rejected_and_leave_state_unchanged() {
    use Event::*;
    use State::*;
    let finals = [Exited(OK), Terminated(OK), Failed];
    let events = [Started, StartFailed, ProcessExited(OK), TerminateRequested];
    let mut cases: Vec<(State, Event)> = vec![
        (Starting, ProcessExited(OK)),
        (Starting, TerminateRequested),
        (Running, Started),
        (Running, StartFailed),
        (Stopping, Started),
        (Stopping, StartFailed),
    ];
    for f in finals {
        for e in events {
            cases.push((f.clone(), e));
        }
    }
    for (from, event) in cases {
        assert!(
            from.next(event).is_err(),
            "{from:?} + {event:?} should be invalid"
        );
    }
    let mut s = running();
    let before = s.clone();
    assert!(s.apply(Event::StartFailed).is_err());
    assert_eq!(s, before);
}

#[test]
fn exit_and_termination_are_different_outcomes() {
    let mut a = running();
    a.apply(Event::ProcessExited(OK)).unwrap();
    let mut b = running();
    b.apply(Event::TerminateRequested).unwrap();
    b.apply(Event::ProcessExited(OK)).unwrap();
    assert_eq!(*a.state(), State::Exited(OK));
    assert_eq!(*b.state(), State::Terminated(OK));
    assert!(a.state().is_final() && b.state().is_final());
}

#[test]
fn detaching_one_client_leaves_the_session_running() {
    let mut s = running();
    s.attach(ClientId(1)).unwrap();
    s.attach(ClientId(2)).unwrap();
    assert!(s.detach(ClientId(1)));
    assert_eq!(*s.state(), State::Running);
    assert_eq!(s.attached().collect::<Vec<_>>(), vec![ClientId(2)]);
    assert!(!s.detach(ClientId(1)), "detaching twice reports false");
    assert!(s.detach(ClientId(2)));
    assert_eq!(
        *s.state(),
        State::Running,
        "the last client leaving does not end the session"
    );
}

#[test]
fn only_a_running_session_accepts_clients_once() {
    let mut s = session();
    assert_eq!(
        s.attach(ClientId(1)),
        Err(AttachError::NotRunning(State::Starting))
    );
    s.apply(Event::Started).unwrap();
    s.attach(ClientId(1)).unwrap();
    assert_eq!(
        s.attach(ClientId(1)),
        Err(AttachError::AlreadyAttached(ClientId(1)))
    );
    s.apply(Event::TerminateRequested).unwrap();
    assert_eq!(
        s.attach(ClientId(2)),
        Err(AttachError::NotRunning(State::Stopping))
    );
}

#[test]
fn session_ids_have_exactly_one_spelling() {
    let id = SessionId::new(42);
    assert_eq!(id.to_string(), "s42");
    assert_eq!("s42".parse(), Ok(id));
    for bad in [
        "",
        "s",
        "42",
        "S42",
        "s-1",
        "s+1",
        "s042",
        "s4 2",
        "s99999999999999999999",
    ] {
        assert!(
            bad.parse::<SessionId>().is_err(),
            "{bad:?} should not parse"
        );
    }
    assert_eq!("s0".parse(), Ok(SessionId::new(0)));
}
