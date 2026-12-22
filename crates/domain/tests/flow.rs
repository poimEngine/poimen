use poimen_domain::flow::{Edge, Flow, Input, MAX_DOCUMENT_BYTES, Position};

const REVIEW: &[u8] = include_bytes!("../../../tests/fixtures/flows/review.json");
fn review() -> Flow {
    Flow::from_json(REVIEW).unwrap()
}

#[test]
fn round_trip_preserves_ids_positions_ports_and_branching() {
    let a = review();
    assert_eq!(a.nodes[1].position, Some(Position { x: 2, y: 0 }));
    assert_eq!(a.nodes[3].position, None);
    assert_eq!(a.nodes[3].inputs.len(), 2);
    assert_eq!(a.edges.len(), 4);
    assert_eq!(Flow::from_json(&a.to_json().unwrap()).unwrap(), a);
}

#[test]
fn invalid_references_name_the_offending_id() {
    for (field, expected) in [("from", "unknown producer"), ("to", "unknown consumer")] {
        let mut json: serde_json::Value = serde_json::from_slice(REVIEW).unwrap();
        json["edges"][0][field] = "absent".into();
        let error = Flow::from_json(&serde_json::to_vec(&json).unwrap()).unwrap_err();
        assert!(
            error.contains(expected) && error.contains("absent"),
            "{error}"
        );
    }
    let mut a = review();
    a.nodes.push(a.nodes[1].clone());
    assert_eq!(a.to_json().unwrap_err(), "duplicate node patch");
    let mut a = review();
    a.coordinator = "missing".into();
    assert!(a.validate().unwrap_err().contains("missing"));
}

#[test]
fn every_input_needs_one_distinct_compatible_producer() {
    let mut a = review();
    let last = a.edges.pop().unwrap();
    assert!(a.validate().unwrap_err().contains("review.tests"));
    a.edges.push(last.clone());
    a.edges.push(last);
    assert!(a.validate().unwrap_err().contains("already connected"));
    a.edges.pop();
    a.nodes[2].output = "patch/v1".into();
    assert!(a.validate().unwrap_err().contains("incompatible"));
    a.nodes[3].inputs[1].format = "patch/v1".into();
    a.edges[3].from = "patch".into();
    assert!(a.validate().unwrap_err().contains("duplicate dependency"));
}

#[test]
fn cycles_unsupported_versions_oversized_and_executable_fields_are_refused() {
    let mut a = review();
    a.nodes[0].inputs.push(Input {
        name: "back".into(),
        format: "review/v1".into(),
    });
    a.edges.push(Edge {
        from: "review".into(),
        to: "plan".into(),
        input: "back".into(),
    });
    assert!(a.validate().unwrap_err().contains("cycle"));
    a.version = 2;
    assert!(a.validate().unwrap_err().contains("version"));
    assert!(Flow::from_json(&vec![0; MAX_DOCUMENT_BYTES + 1]).is_err());
    let mut v: serde_json::Value = serde_json::from_slice(REVIEW).unwrap();
    v["nodes"][0]["command"] = "unexpected".into();
    assert!(
        Flow::from_json(&serde_json::to_vec(&v).unwrap())
            .unwrap_err()
            .contains("command")
    );
}
