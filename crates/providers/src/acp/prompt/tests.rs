use super::*;

fn session(caps: Value) -> Acp {
    let (mut acp, _) = Acp::start("/work", "ask");
    for result in [
        json!({"protocolVersion":1, "agentCapabilities":{"promptCapabilities":caps}}),
        json!({"sessionId":"s","modes":{"currentModeId":"ask","availableModes":[{"id":"ask"}]}}),
        json!({}),
    ] {
        let response = json!({"id":acp.request, "result":result});
        acp.receive(response.to_string().as_bytes()).unwrap();
    }
    assert!(acp.ready());
    acp
}

fn file(data: &[u8]) -> PromptFile {
    PromptFile {
        uid: Uuid::from_u128(42),
        data: data.to_vec(),
    }
}

// One synthetic pixel per format. These fixtures have no filename or supplied MIME type.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR42mOoBwAAgQCAfhwpxwAAAABJRU5ErkJggg==";
const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAAAf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AH//Z";
const GIF: &str = "R0lGODdhAQABAIEAAH9/fwAAAAAAAAAAACwAAAAAAQABAAAIBAABBAQAOw==";
const WEBP: &str = "UklGRiQAAABXRUJQVlA4IBgAAABQAQCdASoBAAEAAUAmJaQABHQAAP4AAAA=";

#[test]
fn detects_image_type_and_embeds_exact_bytes() {
    for (encoded, mime) in [
        (PNG, "image/png"),
        (JPEG, "image/jpeg"),
        (GIF, "image/gif"),
        (WEBP, "image/webp"),
    ] {
        let mut acp = session(json!({"image":true}));
        let image = file(&STANDARD.decode(encoded).unwrap());
        let line = acp.prompt_with_attachments("read", &[image], 4096).unwrap();
        let data: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            data["params"]["prompt"],
            json!([
                {"type":"text","text":"read"},
                {"type":"image","mimeType":mime,"data":encoded}
            ])
        );
        assert!(acp.in_turn());
        assert!(!serde_json::to_string(&acp).unwrap().contains(encoded));
    }
}

#[test]
fn unsupported_image_leaves_entire_prompt_unsent() {
    for flag in [json!(false), json!("true"), Value::Null] {
        let mut acp = session(json!({"embeddedContext":true,"image":flag}));
        let before = serde_json::to_value(&acp).unwrap();
        let image = file(&STANDARD.decode(PNG).unwrap());
        assert_eq!(
            acp.prompt_with_attachments("read", &[file(b"first"), image], 4096),
            Err(PromptError::ImageUnsupported)
        );
        assert_eq!(serde_json::to_value(&acp).unwrap(), before);
        assert!(acp.prompt("retry").is_some());
    }
}

#[test]
fn capabilities_survive_restart_and_default_to_denied() {
    let acp = session(json!({"embeddedContext":true}));
    let mut snapshot = serde_json::to_value(acp).unwrap();
    let mut restored: Acp = serde_json::from_value(snapshot.clone()).unwrap();
    let text = "línea\n\"otra\"";
    let line = restored
        .prompt_with_attachments("read", &[file(text.as_bytes())], 4096)
        .unwrap();
    let data: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        data["params"]["prompt"][1],
        json!({
            "type":"resource","resource":{"mimeType":"text/plain","text":text,
            "uri":"urn:uuid:00000000-0000-0000-0000-00000000002a"}
        })
    );
    snapshot.as_object_mut().unwrap().remove("attachments");
    let mut legacy: Acp = serde_json::from_value(snapshot).unwrap();
    assert_eq!(
        legacy.prompt_with_attachments("read", &[file(b"file")], 4096),
        Err(PromptError::EmbeddedContextUnsupported)
    );
    assert!(legacy.prompt("text only").is_some());
}

#[test]
fn refuses_invalid_content_without_falling_back_to_text() {
    let mut acp = session(json!({"image":true, "embeddedContext":true}));
    let mut png = STANDARD.decode(PNG).unwrap();
    png.pop();
    for invalid in [png.as_slice(), b"ab\0cd", b"\xff", b""] {
        assert_eq!(
            acp.prompt_with_attachments("read", &[file(invalid)], 4096),
            Err(PromptError::InvalidAttachment)
        );
        assert!(acp.ready());
    }
}

#[test]
fn encoded_limit_is_exact_and_failure_does_not_consume_request() {
    let mut acp = session(json!({"image":true}));
    let files = [file(&STANDARD.decode(PNG).unwrap())];
    let expected = acp
        .clone()
        .prompt_with_attachments("read", &files, 4096)
        .unwrap();
    assert_eq!(
        acp.prompt_with_attachments("read", &files, expected.len() - 1),
        Err(PromptError::TooLarge)
    );
    assert_eq!(
        acp.prompt_with_attachments("read", &files, expected.len()),
        Ok(expected)
    );
    assert_eq!(
        acp.prompt_with_attachments("again", &files, 4096),
        Err(PromptError::NotReady)
    );
}

#[test]
fn note_block_follows_user_text_and_respects_budget() {
    let mut acp = session(json!({"embeddedContext":true}));
    let line = acp
        .prompt_with_note_and_attachments("hello", Some("role guide"), &[file(b"ctx")], 4096)
        .unwrap();
    let data: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        data["params"]["prompt"][0],
        json!({"type":"text","text":"hello"})
    );
    assert_eq!(
        data["params"]["prompt"][1],
        json!({"type":"text","text":"role guide"})
    );
    assert_eq!(data["params"]["prompt"][2]["type"], "resource");

    let mut tight = session(json!({}));
    assert_eq!(
        tight.prompt_with_note_and_attachments("hello", Some("role guide"), &[], 10),
        Err(PromptError::TooLarge)
    );
    assert!(tight.ready());
}

#[test]
fn a_native_chat_requires_the_registered_billing_before_and_during_the_turn() {
    use crate::acp::{Fault, NativeBilling};
    let subscription = |kind: &str| {
        json!({"method":"_auth/status_update",
        "params":{"authStatus":{"kind":kind,"label":"private account"}}})
    };
    let claude = |kind: &str| {
        json!({"method":"auth/status_update",
        "params":{"state":"authenticated","accounts":[{"active":true,"label": if kind == "external" { "AWS Bedrock" } else { "private account" },
        "_meta":{"claudeCode":{"kind":kind}}}]}})
    };

    for (billing, valid, invalid) in [
        (
            NativeBilling::CodexSubscription,
            subscription("account"),
            subscription("api_key"),
        ),
        (
            NativeBilling::CodexApi,
            subscription("api_key"),
            subscription("account"),
        ),
        (NativeBilling::ClaudeApi, claude("api_key"), claude("oauth")),
        (
            NativeBilling::ClaudeCloud,
            claude("external"),
            claude("api_key"),
        ),
    ] {
        let mut acp = session(json!({}));
        acp.require_billing(billing);
        for state in [None, Some(&invalid)] {
            if let Some(state) = state {
                acp.receive(state.to_string().as_bytes()).unwrap();
            }
            assert_eq!(
                acp.prompt_with_attachments("private input", &[], 1024),
                Err(PromptError::BillingMismatch)
            );
        }
        acp.receive(valid.to_string().as_bytes()).unwrap();
        assert!(acp.prompt("permitted turn").is_some());
        assert_eq!(
            acp.receive(invalid.to_string().as_bytes()),
            Err(Fault::SignIn)
        );
        assert!(
            !serde_json::to_string(&acp)
                .unwrap()
                .contains("private account")
        );
    }
}

#[test]
fn an_explicit_model_requires_confirmation_and_cannot_drift() {
    use crate::acp::Fault;
    let options = |current: &str| {
        json!([{"id":"engine","category":"model","type":"select","currentValue":current,
        "options":[{"group":"Group","options":[{"value":"approved"},{"value":"other"}]}]}])
    };
    let setup = |model: &str| {
        let (mut acp, _) = Acp::start("/work", "ask");
        acp.require_model(model.to_owned()).unwrap();
        let initialized = json!({"id":acp.request,"result":{"protocolVersion":1}});
        acp.receive(initialized.to_string().as_bytes()).unwrap();
        acp
    };
    let open = |acp: &mut Acp| {
        let session = json!({"id":acp.request,"result":{"sessionId":"s","modes":{"availableModes":[{"id":"ask"}]},
            "configOptions":options("other")}});
        acp.receive(session.to_string().as_bytes())
    };
    let confirm = |acp: &mut Acp, result: Value| {
        let response = json!({"id":acp.request,"result":result});
        acp.receive(response.to_string().as_bytes())
    };
    let mut missing = setup("missing");
    assert_eq!(open(&mut missing), Err(Fault::Model));
    let mut rejected = setup("approved");
    let action = open(&mut rejected).unwrap();
    let outgoing: Value = serde_json::from_str(&action.send[0]).unwrap();
    assert_eq!(outgoing["method"], "session/set_config_option");
    assert_eq!(
        outgoing["params"],
        json!({"sessionId":"s","configId":"engine","value":"approved"})
    );
    assert!(rejected.prompt("early").is_none());
    assert_eq!(
        confirm(&mut rejected, json!({"configOptions":options("other")})),
        Err(Fault::Model)
    );
    let mut approved = setup("approved");
    open(&mut approved).unwrap();
    confirm(&mut approved, json!({"configOptions":options("approved")})).unwrap();
    assert!(approved.prompt("early").is_none());
    confirm(&mut approved, json!({})).unwrap();
    assert!(approved.prompt("go").is_some());
    let update = json!({"method":"session/update","params":{"sessionId":"s","update":{
        "sessionUpdate":"config_option_update","configOptions":options("other")}}});
    assert_eq!(
        approved.receive(update.to_string().as_bytes()),
        Err(Fault::Model)
    );
}
