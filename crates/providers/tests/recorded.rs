//! Conversations of the real agents with a model that was not real. Whatever Poimen said
//! then, it has to say again. `certify.py --record` makes them.
use poimen_domain::thread::{AgentEvent, Ending, ItemKind, Usage};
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
    usage: Vec<Usage>,
    limits: Vec<Option<i64>>,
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
                    AgentEvent::Limit { resets_at_ms } => out.limits.push(resets_at_ms),
                    AgentEvent::Usage(usage) => out.usage.push(usage),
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

#[test]
fn usage_keeps_what_each_agent_reports_and_nothing_else() {
    let claude = replay("claude-recovery").remove(0);
    let last = |talk: &Talk, f: fn(&Usage) -> bool| talk.usage.iter().rev().find(|u| f(u)).cloned();
    let window = last(&claude, |u| u.session_cost.is_some()).unwrap();
    assert_eq!(window.session_cost.as_deref(), Some("0.00042"));
    assert_eq!(window.currency.as_deref(), Some("USD"));
    assert_eq!(window.model.as_deref(), Some("claude-opus-5-6"));
    assert_eq!(
        (window.context_used, window.context_size),
        (Some(15), Some(1_000_000))
    );
    assert_eq!(window.account.as_deref(), Some("Anthropic API key"));
    let turn = last(&claude, |u| u.total_tokens.is_some()).unwrap();
    assert_eq!(
        (turn.input_tokens, turn.output_tokens, turn.total_tokens),
        (Some(20), Some(10), Some(30))
    );
    // Claude does not report thought tokens: unknown, not zero.
    assert_eq!(turn.thought_tokens, None);

    let codex = replay("codex-recovery").remove(0);
    let turn = last(&codex, |u| u.total_tokens.is_some()).unwrap();
    assert_eq!(turn.thought_tokens, Some(0));
    // Codex names neither its model nor a cost.
    assert!(
        codex
            .usage
            .iter()
            .all(|u| u.model.is_none() && u.session_cost.is_none())
    );
}

#[test]
fn a_usage_limit_is_told_and_only_codex_says_when_it_ends() {
    use poimen_providers::acp::iso_ms;
    // At the first call of a turn and in the middle of one, after a tool.
    for talk in replay("claude-limit") {
        assert_eq!(talk.fault, None);
        assert_eq!(talk.endings, [Ending::Failed]);
        // Claude names the kind of error, but not when the limit ends.
        assert_eq!(talk.limits, [None]);
    }
    let log = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/real-agents/recorded/codex-limit.log"
    ))
    .unwrap();
    let resets: Vec<i64> = log
        .lines()
        .filter(|l| l.contains("\"exceeded\""))
        .filter_map(|l| {
            l.split("\"resetsAt\": \"")
                .nth(1)?
                .split('"')
                .next()
                .and_then(iso_ms)
        })
        .collect();
    let talks = replay("codex-limit");
    assert_eq!(talks.len(), 2);
    for (talk, reset) in talks.iter().zip(&resets) {
        assert_eq!(talk.fault, None);
        assert_eq!(talk.endings, [Ending::Failed]);
        assert_eq!(talk.limits, [Some(*reset)]);
    }
}
