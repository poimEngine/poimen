//! Going on with an earlier provider session (P66): only when the agent
//! declares the capability and confirms it.
use poimen_domain::thread::{AgentEvent, ItemKind};
use poimen_providers::acp::{Acp, Origin};
use serde_json::{Value, json};

fn reply(id: u64, result: Value) -> Vec<u8> {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
        .to_string()
        .into_bytes()
}

fn method(line: &str) -> (String, Value) {
    let v: Value = serde_json::from_str(line).unwrap();
    (v["method"].as_str().unwrap().into(), v["params"].clone())
}

/// Answer each request of Poimen: `initialize` with `capabilities`, the
/// continuation with `session` (a result, or an error code), `session/new` and
/// the mode. Returns what Poimen sent and every event.
fn talk(
    origin: Origin,
    capabilities: Value,
    session: Result<Value, i64>,
) -> (Acp, Vec<(String, Value)>, Vec<AgentEvent>) {
    let (mut acp, first) = Acp::start_from("/w", "ask", origin);
    acp.summarise();
    let mut pending = vec![first];
    let (mut sent, mut events) = (vec![], vec![]);
    let modes = json!({"availableModes": [{"id": "ask"}]});
    while let Some(line) = pending.pop() {
        let request: Value = serde_json::from_str(&line).unwrap();
        let id = request["id"].as_u64().unwrap();
        let (name, params) = method(&line);
        let answer = match name.as_str() {
            "initialize" => reply(
                id,
                json!({"protocolVersion": 1,
                "agentCapabilities": {"sessionCapabilities": capabilities}}),
            ),
            "session/resume" | "session/fork" => match &session {
                Ok(result) => reply(id, result.clone()),
                Err(code) => json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": code, "message": "gone"}})
                .to_string()
                .into_bytes(),
            },
            "session/new" => reply(id, json!({"sessionId": "new-session", "modes": modes})),
            _ => reply(id, json!({})),
        };
        sent.push((name, params));
        let step = acp.receive(&answer).unwrap();
        pending.extend(step.send);
        events.extend(step.events);
    }
    assert!(acp.ready());
    (acp, sent, events)
}

fn noticed(events: &[AgentEvent]) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            AgentEvent::Open {
                kind: ItemKind::Notice,
                ..
            }
        )
    })
}

#[test]
fn a_declared_resume_keeps_the_session_and_says_nothing() {
    let modes = json!({"modes": {"availableModes": [{"id": "ask"}]}});
    let (acp, sent, events) = talk(
        Origin::Resume("old".into()),
        json!({"resume": {}}),
        Ok(modes),
    );
    assert_eq!(sent[1].0, "session/resume");
    assert_eq!(sent[1].1["sessionId"], "old");
    assert_eq!(sent[1].1["cwd"], "/w");
    assert!(acp.continued());
    assert!(events.contains(&AgentEvent::ProviderSession("old".into())));
    assert!(!noticed(&events));
}

#[test]
fn without_the_capability_or_with_a_refusal_it_starts_anew_and_tells() {
    let modes = json!({"modes": {"availableModes": [{"id": "ask"}]}});
    let undeclared = talk(Origin::Resume("old".into()), json!({}), Ok(json!({})));
    let refused = talk(
        Origin::Resume("old".into()),
        json!({"resume": {}}),
        Err(-32002),
    );
    for (acp, sent, events) in [undeclared, refused] {
        assert!(sent.iter().any(|(m, _)| m == "session/new"), "{sent:?}");
        assert!(!acp.continued());
        assert!(events.contains(&AgentEvent::ProviderSession("new-session".into())));
        assert!(noticed(&events));
    }
    // A fork is never sent to an agent that did not declare it.
    let (_, sent, _) = talk(Origin::Fork("src".into()), json!({"resume": {}}), Ok(modes));
    assert!(sent.iter().all(|(m, _)| m != "session/fork"));
}

#[test]
fn a_fork_takes_the_new_session_of_the_agent() {
    let forked = json!({"sessionId": "forked", "modes": {"availableModes": [{"id": "ask"}]}});
    let (acp, sent, events) = talk(Origin::Fork("src".into()), json!({"fork": {}}), Ok(forked));
    assert_eq!(
        (sent[1].0.as_str(), &sent[1].1["sessionId"]),
        ("session/fork", &json!("src"))
    );
    assert!(acp.continued());
    assert!(events.contains(&AgentEvent::ProviderSession("forked".into())));
    assert!(!noticed(&events));
}
