//! The ACP translator against an agent that runs in another process.
use poimen_domain::thread::{AgentEvent, Ending, ItemKind};
use poimen_providers::acp::{Acp, Fault};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const AGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/fake-agent/acp"
);
const SECRET: &str = "sk-synthetic";

struct Outcome {
    events: Vec<AgentEvent>,
    /// The prompt was sent.
    prompted: bool,
    fault: Option<Fault>,
}
impl Outcome {
    fn text(&self, wanted: ItemKind) -> String {
        let mut open = vec![];
        let mut out = String::new();
        for event in &self.events {
            match event {
                AgentEvent::Open { item, kind, .. } if *kind == wanted => open.push(item),
                AgentEvent::Text { item, text } if open.contains(&item) => out.push_str(text),
                _ => {}
            }
        }
        out
    }
    fn ending(&self) -> Option<Ending> {
        self.events.iter().find_map(|e| match e {
            AgentEvent::EndTurn(ending) => Some(*ending),
            _ => None,
        })
    }
}

fn run(scenario: &str) -> Outcome {
    let mut child = Command::new(AGENT)
        .arg(scenario)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut put = |line: &str| {
        // An agent that has just ended cannot read. Its output says so.
        let _ = writeln!(input, "{line}");
    };
    let (mut acp, first) = Acp::start("/work", "ask");
    put(&first);
    let mut done = Outcome {
        events: vec![],
        prompted: false,
        fault: None,
    };
    for line in BufReader::new(child.stdout.take().unwrap()).split(b'\n') {
        match acp.receive(&line.unwrap()) {
            Ok(step) => {
                step.send.iter().for_each(|line| put(line));
                done.events.extend(step.events);
            }
            Err(fault) => {
                done.events.extend(fault.events());
                done.fault = Some(fault);
                break;
            }
        }
        if done.ending().is_some() {
            break;
        }
        if acp.ready() {
            put(&acp.prompt("world").unwrap());
            done.prompted = true;
        }
        if scenario == "cancel" {
            acp.cancel().iter().for_each(|line| put(line));
        }
        if let Some(AgentEvent::Ask { item, .. }) = done.events.last()
            && let Some(line) = acp.answer(item, Some(&"yes".into()))
        {
            put(&line);
        }
    }
    let _ = child.kill();
    let log = child.wait_with_output().unwrap().stderr;
    let log = String::from_utf8_lossy(&log);
    assert!(!log.contains("Traceback"), "{scenario}: {log}");
    if done.ending().is_none() {
        done.events.extend(Fault::Ended.events());
        done.fault = Some(Fault::Ended);
    }
    done
}

#[test]
fn a_turn_with_text_and_a_tool_ends_well() {
    let turn = run("complete");
    assert_eq!(turn.fault, None);
    assert_eq!(turn.ending(), Some(Ending::Done));
    assert_eq!(turn.text(ItemKind::AgentMessage), "Hello worldDone.");
    assert_eq!(turn.text(ItemKind::ToolCall), "echo hi");
    assert_eq!(turn.text(ItemKind::ToolResult), "hi\n");
    assert_eq!(
        turn.events[0],
        AgentEvent::ProviderSession("fake-session".into())
    );
}

#[test]
fn only_a_confirmed_cancellation_ends_as_cancelled() {
    assert_eq!(run("cancel").ending(), Some(Ending::Cancelled));
}

#[test]
fn nothing_is_asked_before_the_version_and_the_mode_are_confirmed() {
    for (scenario, fault) in [
        ("version", Fault::Version),
        ("no_modes", Fault::Mode),
        ("mode_refused", Fault::Mode),
        ("exit_in_initialize", Fault::Ended),
        ("exit_in_new", Fault::Ended),
        ("exit_in_set_mode", Fault::Ended),
    ] {
        let turn = run(scenario);
        assert!(!turn.prompted, "{scenario}");
        assert_eq!(turn.fault, Some(fault), "{scenario}");
        assert_eq!(turn.ending(), Some(Ending::Failed), "{scenario}");
    }
}

#[test]
fn an_agent_that_breaks_the_protocol_or_stops_early_never_completes() {
    for (scenario, fault) in [
        ("garbage", Some(Fault::Message)),
        ("unknown", Some(Fault::Message)),
        ("unknown_request", Some(Fault::Message)),
        ("changes_mode", Some(Fault::Mode)),
        ("exit_in_prompt", Some(Fault::Ended)),
        ("exit_in_turn", Some(Fault::Ended)),
        ("limit", None),
        ("secret", None),
    ] {
        let turn = run(scenario);
        assert!(turn.prompted, "{scenario}");
        assert_eq!(turn.fault, fault, "{scenario}");
        assert_eq!(turn.ending(), Some(Ending::Failed), "{scenario}");
        assert_ne!(turn.text(ItemKind::Error), "", "{scenario}");
        let all = format!("{:?} {:?}", turn.events, turn.fault);
        assert!(!all.contains(SECRET), "{scenario}: {all}");
    }
}

#[test]
fn files_and_terminals_are_refused_and_a_permission_gets_its_answer() {
    let files = run("files");
    assert_eq!(files.ending(), Some(Ending::Done));
    assert_eq!(
        files.text(ItemKind::Request),
        "fs/read_text_fileterminal/create"
    );
    assert!(files.events.iter().any(|e| matches!(e,
        AgentEvent::Close { item, ending: Ending::Failed } if item.starts_with("request"))));
    let asked = run("permission");
    assert_eq!(asked.ending(), Some(Ending::Done));
    assert!(asked.text(ItemKind::AgentMessage).starts_with("<yes>"));
}
