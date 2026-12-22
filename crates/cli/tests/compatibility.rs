//! Exercise the supported beta's public types without a private policy.
use poimen_config::{Config, ValidationMode};
use poimen_protocol::{
    HelloResponse, RESOLVE_PANE, ResponseBody, SUPPORTED_VERSIONS,
    holder::{
        HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, MAX_REVISION_WAIT_MS,
        WAIT_REVISION,
    },
};
use poimen_sdk::{
    CommunityGovernor, ResourceGovernor, ValidationHeadroom, ValidationPlan, ValidationReason,
};
use serde_json::{Value, from_str, from_value};

fn baseline() -> Value {
    from_str(include_str!("../../../tests/fixtures/compat/v1.json")).unwrap()
}

#[test]
fn existing_toml_and_community_policy_remain_strict() {
    let old = include_str!("../../../tests/fixtures/compat/legacy.toml");
    let config = Config::parse(old, "legacy.toml").unwrap();
    assert_eq!(config.session.max_concurrent, 5);
    assert_eq!(config.validation, ValidationMode::Strict);
    let governor = CommunityGovernor { max_concurrent: 5 };
    let policy = &baseline()["policy"];
    assert_eq!(policy["name"], governor.name());
    let memory = ValidationHeadroom {
        host_bytes: from_value(policy["host_bytes"].clone()).unwrap(),
        ancestor_bytes: from_value(policy["ancestor_bytes"].clone()).unwrap(),
        budget_bytes: from_value(policy["budget_bytes"].clone()).unwrap(),
    };
    assert_eq!(memory.host_bytes, Some(8_u64 << 30));
    assert_eq!(memory.usable_bytes(), None);
    assert_eq!(
        governor.adaptive_validation(memory),
        ValidationPlan::strict(ValidationReason::CommunityFallback)
    );
}

#[test]
fn legacy_hello_and_holder_revision_preserve_the_wire_contract() {
    let data = baseline();
    let hello: HelloResponse = from_value(data["daemon"].clone()).unwrap();
    assert!(matches!(
        hello.response.body,
        ResponseBody::HelloOk { version: 1 }
    ));
    assert!(hello.capabilities.is_empty());
    assert!(SUPPORTED_VERSIONS.contains(&1));
    assert_eq!(data["lookup"], RESOLVE_PANE);
    let old: HolderResponse = from_value(data["holder"].clone()).unwrap();
    let new: HelloResponse<HolderResponse> = from_value(data["holder"].clone()).unwrap();
    assert_eq!(new.response, old);
    assert_eq!(new.capabilities, [WAIT_REVISION]);
    assert_eq!(data["deadline_ms"], MAX_REVISION_WAIT_MS);
    let request: HolderRequest = from_value(data["wait"].clone()).unwrap();
    assert_eq!(
        request.body,
        HolderRequestBody::WaitRevision {
            after: Some(4_294_967_297),
            timeout_ms: MAX_REVISION_WAIT_MS
        }
    );
    let reply: HolderResponse = from_value(data["answer"].clone()).unwrap();
    assert_eq!(reply.id, request.id);
    assert_eq!(
        reply.body,
        HolderResponseBody::Revision {
            revision: 4_294_967_298,
            exited: false
        }
    );
    assert_eq!(serde_json::to_value(request).unwrap(), data["wait"]);
    assert_eq!(serde_json::to_value(reply).unwrap(), data["answer"]);
}
