use poimen_providers::{Adapter, Event, State};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn exercise(program: &str, scenario: &str, expected: State) {
    let literal = r#"{"event":"completed"} ; $(ignored)"#;
    let launch = Adapter::Generic.launch(program.into(), vec![scenario.into(), literal.into()], "");
    let mut child = Command::new(launch.program)
        .args(launch.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut state = State::default();
    let mut output = vec![];
    for frame in BufReader::new(child.stdout.take().unwrap()).lines() {
        let event: Event = serde_json::from_str(&frame.unwrap()).unwrap();
        if let Some(text) = state.observe(event).unwrap() {
            output.push(text);
            if scenario == "cancel" {
                assert!(state.cancel());
                writeln!(child.stdin.take().unwrap(), "cancel").unwrap();
            }
        }
    }
    state.finish(child.wait().unwrap().success());
    assert_eq!(state, expected);
    assert_eq!(output, [literal]);
}

#[test]
fn offline_contract_v1() {
    let peer = std::env::var("POIMEN_CONFORMANCE_PEER").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/fake-agent/agent"
        )
        .into()
    });
    exercise(&peer, "complete", State::Completed);
    exercise(&peer, "cancel", State::Cancelled);
    exercise(&peer, "fail", State::Failed("scripted failure".into()));
}
