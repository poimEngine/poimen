//! Conversations of the real agents with a model that was not real. Whatever Poimen said
//! then, it has to say again. `certify.py --record` makes them.
use poimen_domain::thread::{AgentEvent, Ending, ItemKind};
use poimen_providers::acp::{Acp, Fault};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

#[derive(Default)]
struct Talk {
    endings: Vec<Ending>,
    said: String,
    results: String,
    fault: Option<Fault>,
}

/// One for each process of the agent.
fn replay(name: &str) -> Vec<Talk> {
    let dir = "../../tests/fixtures/real-agents/recorded";
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(dir)
        .join(format!("{name}.log"));
    let text = std::fs::read_to_string(file).unwrap();
    let lines: Vec<(&str, Value)> = text
        .lines()
        .map(|l| l.split_once(' ').unwrap())
        .map(|(who, l)| (who, serde_json::from_str(l).unwrap()))
        .collect();
    let starts = lines.chunk_by(|_, (_, next)| next["method"] != "initialize");
    starts.map(|talk| one(name, talk)).collect()
}

fn one(name: &str, lines: &[(&str, Value)]) -> Talk {
    let mode = |(_, l): &(&str, Value)| l["params"]["modeId"].as_str().map(str::to_owned);
    let (mut acp, first) = Acp::start("/lab/work", &lines.iter().find_map(mode).unwrap());
    let allowed = ["plan", "default", "acceptEdits", "bypassPermissions"];
    acp.allow(allowed.map(str::to_owned).into());
    let mut out = Talk::default();
    let mut pending = VecDeque::from([first]);
    let (mut asked, mut kinds) = (BTreeMap::new(), BTreeMap::new());
    for (who, line) in lines {
        if *who == "agent" {
            // It goes on for a moment after Poimen has given up on it.
            if out.fault.is_some() {
                continue;
            }
            let step = match acp.receive(line.to_string().as_bytes()) {
                Ok(step) => step,
                Err(fault) => {
                    out.fault = Some(fault);
                    continue;
                }
            };
            pending.extend(step.send);
            for event in step.events {
                match event {
                    AgentEvent::Ask { item, .. } => {
                        asked.insert(line["id"].to_string(), item);
                    }
                    AgentEvent::Open { item, kind, .. } => {
                        kinds.insert(item, kind);
                    }
                    AgentEvent::Text { item, text } => match kinds.get(&item) {
                        Some(ItemKind::AgentMessage) => out.said += &text,
                        Some(ItemKind::ToolResult) => out.results += &text,
                        _ => {}
                    },
                    AgentEvent::EndTurn(ending) => out.endings.push(ending),
                    _ => {}
                }
            }
            continue;
        }
        // Either it was already on its way or the user did something.
        if pending.is_empty() {
            let word = |value: &Value| value.as_str().unwrap().to_owned();
            let params = &line["params"];
            let next: Vec<String> = match line["method"].as_str() {
                Some("session/prompt") => acp
                    .prompt(&word(&params["prompt"][0]["text"]))
                    .into_iter()
                    .collect(),
                Some("session/set_mode") => acp
                    .set_mode(&word(&params["modeId"]))
                    .unwrap()
                    .into_iter()
                    .collect(),
                Some("session/cancel") => acp.cancel(),
                None => {
                    let option = &line["result"]["outcome"]["optionId"];
                    let item = &asked[&line["id"].to_string()];
                    acp.answer(item, Some(option)).into_iter().collect()
                }
                other => panic!("{name}: {other:?}"),
            };
            pending.extend(next);
        }
        let sent = pending.pop_front();
        let sent = sent.unwrap_or_else(|| panic!("{name}: Poimen would not say {line}"));
        let sent: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent, *line, "{name}");
    }
    assert!(pending.is_empty(), "{name}: {pending:?}");
    out
}

#[test]
fn both_agents_ask_run_stop_and_go_on() {
    use Ending::{Cancelled, Done};
    for (agent, rejected) in [("claude", Done), ("codex", Cancelled)] {
        for (name, endings) in [
            ("tool_and_permission", vec![Done, rejected]),
            ("interruption", vec![Cancelled, Done]),
            ("change_of_mode", vec![Done, rejected]),
            ("recovery", vec![Done]),
        ] {
            let name = format!("{agent}-{name}");
            let talks = replay(&name);
            assert_eq!(talks.len(), 1, "{name}");
            assert_eq!(talks[0].fault, None, "{name}");
            assert_eq!(talks[0].endings, endings, "{name}");
            assert!(talks[0].said.contains("Done."), "{name}");
        }
        let talk = replay(&format!("{agent}-tool_and_permission")).remove(0);
        assert!(talk.results.contains("out-put"), "{agent}");
    }
}

#[test]
fn a_plan_that_the_user_accepts_changes_the_mode_within_the_limits() {
    let [good, bad] = &replay("claude-plan")[..] else {
        panic!()
    };
    assert_eq!((good.fault, &*good.endings), (None, &[Ending::Done; 2][..]));
    assert_eq!(bad.fault, Some(Fault::Mode));
}
