use poimen_domain::lifecycle::{Action, Execution, Fault, Node, Phase, Plan, WaitFor};
use uuid::Uuid;

fn id(number: u128) -> Uuid {
    Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0000 | number)
}

fn queued() -> Execution {
    Execution::create(Plan {
        task_uid: id(1),
        run_uid: id(2),
        goal: "one".into(),
        input_revision: "r1".into(),
        nodes: vec![Node {
            uid: id(3),
            name: "compute".into(),
            format: "report".into(),
        }],
        dependencies: vec![],
    })
    .unwrap()
}

#[test]
fn waiting_keeps_the_reason_and_requires_resume_before_launch() {
    for (reason, label) in [
        (WaitFor::Evidence, "evidence"),
        (WaitFor::Capacity, "capacity"),
        (WaitFor::Operator, "operator"),
    ] {
        let waiting = || {
            queued()
                .advance(Action::Begin)
                .unwrap()
                .advance(Action::Wait(reason))
                .unwrap()
        };
        assert_eq!(waiting().records[&id(2)].reason, label);
        let start = Action::Start {
            node_uid: id(3),
            attempt_uid: id(4),
        };
        assert_eq!(
            waiting().advance(start.clone()).unwrap_err(),
            Fault::InvalidTransition
        );
        let run = waiting()
            .advance(Action::Resume)
            .unwrap()
            .advance(start)
            .unwrap();
        assert_eq!(run.records[&id(4)].phase, Phase::Working);
        assert_eq!(
            run.advance(Action::Fail).unwrap_err(),
            Fault::InvalidTransition
        );
    }
}

#[test]
fn cancelled_before_start_is_terminal_without_a_stop_ack() {
    for forbidden in [
        Action::Begin,
        Action::Finish,
        Action::Resume,
        Action::StopConfirmed { attempt_uid: id(4) },
    ] {
        let run = queued().advance(Action::Cancel).unwrap();
        assert!(
            run.records
                .values()
                .all(|r| r.phase == Phase::Cancelled && r.finalizer().is_none())
        );
        assert_eq!(
            run.advance(forbidden).unwrap_err(),
            Fault::InvalidTransition
        );
    }
}
