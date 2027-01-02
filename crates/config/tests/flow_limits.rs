use poimen_config::{FlowLimits, Source, explain_key, resolve};

#[test]
fn an_older_document_keeps_eager_scheduling() {
    let result = resolve(Some(("schema_version = 1", "user")), None).unwrap();
    assert_eq!(result.config.flow, FlowLimits::default());
    assert!(!result.config.flow.demand_driven);
    for key in FlowLimits::KEYS {
        assert_eq!(explain_key(&result, key).unwrap().1, &Source::Default);
    }
}

#[test]
fn project_limits_overlay_the_user_field_by_field() {
    let user = "schema_version = 1\n[flow]\nmax_ready = 100\nmax_turns = 24\ndemand_driven = true";
    let project = "schema_version = 1\n[flow]\nmax_ready = 2\ndemand_driven = false";
    let result = resolve(Some((user, "u")), Some((project, "p"))).unwrap();
    assert_eq!(result.config.flow.max_ready, 2);
    assert!(!result.config.flow.demand_driven);
    assert_eq!(
        explain_key(&result, "flow.max_turns").unwrap(),
        ("24".into(), &Source::User("u".into()))
    );
    assert_eq!(
        explain_key(&result, "flow.max_ready").unwrap().1,
        &Source::Project("p".into())
    );
}

#[test]
fn errors_identify_the_offending_field_and_scope() {
    for (field, value, project) in [
        ("max_ready", "0", false),
        ("stream_buffer_bytes", "1023", false),
        ("artifact_quota_bytes", "1099511627777", false),
        ("max_attempts", "4", true),
        ("demand_driven", "true", true),
    ] {
        let document = format!("schema_version = 1\n[flow]\n{field} = {value}");
        let file = Some((document.as_str(), "bad.toml"));
        let error = if project {
            resolve(None, file)
        } else {
            resolve(file, None)
        }
        .unwrap_err();
        assert_eq!(error.key, Some(format!("flow.{field}")));
        assert_eq!(error.file, "bad.toml");
    }
}

#[test]
fn retry_limits_tighten_only_explicit_or_opted_in_legacy_plans() {
    let doc = include_bytes!("../../../tests/fixtures/flows/review.json");
    let mut flow = poimen_domain::flow::Flow::from_json(doc).unwrap();
    flow.max_attempts = Some(8);
    flow.nodes[0].max_attempts = Some(6);
    let legacy = FlowLimits::default();
    legacy.bound_attempts(&mut flow, false);
    assert_eq!(flow.max_attempts, Some(8));
    assert_eq!(legacy.topic_lifetime(false), None);
    let limits = resolve(
        Some((
            "schema_version = 1\n[flow]\nmax_attempts = 2\ntopic_ttl_secs = 12",
            "u",
        )),
        None,
    )
    .unwrap()
    .config
    .flow;
    limits.bound_attempts(&mut flow, false);
    assert_eq!(flow.max_attempts, Some(2));
    assert_eq!(flow.nodes[0].max_attempts, Some(2));
    assert_eq!(limits.topic_lifetime(false), Some(12));
}
