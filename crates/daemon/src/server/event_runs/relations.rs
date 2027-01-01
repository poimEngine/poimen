use poimen_domain::flow::{Activation, DeliveryEvent, Node, OutputPort, RelationshipPlan};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(in crate::server) struct Route {
    pub topic: String,
    pub source: OutputPort,
    pub destination: String,
    pub input: String,
    pub kind: &'static str,
    pub request: Option<String>,
    pub limit: Option<u32>,
    pub timeout_secs: Option<u64>,
}

pub(in crate::server) fn routes(plan: RelationshipPlan) -> Vec<Route> {
    let mut routes = Vec::new();
    for (node, activation) in plan.activation {
        if let Activation::Inputs(inputs) = activation {
            for (input, delivery) in inputs {
                let kind = match delivery.event {
                    DeliveryEvent::TaskAssigned => "delegation",
                    DeliveryEvent::OutputAccepted => "feed",
                };
                routes.push(Route {
                    topic: format!("input-{}", routes.len()),
                    source: delivery.source,
                    destination: node.clone(),
                    input,
                    kind,
                    request: None,
                    limit: None,
                    timeout_secs: None,
                });
            }
        }
    }
    for (_, report) in plan.reports {
        routes.push(Route {
            topic: format!("report-{}", routes.len()),
            source: report.result,
            destination: report.owner,
            input: "report".into(),
            kind: "report",
            request: None,
            limit: Some(1),
            timeout_secs: None,
        });
    }
    for turn in plan.consultations {
        let request = format!("consult-{}", routes.len());
        routes.push(Route {
            topic: request.clone(),
            destination: turn.reply.node.clone(),
            input: "consultation".into(),
            kind: "request",
            source: turn.request.clone(),
            request: None,
            limit: Some(turn.max_iterations),
            timeout_secs: Some(turn.timeout_secs),
        });
        routes.push(Route {
            topic: format!("reply-{}", routes.len()),
            destination: turn.request.node,
            input: "reply".into(),
            kind: "reply",
            source: turn.reply,
            request: Some(request),
            limit: Some(turn.max_iterations),
            timeout_secs: Some(turn.timeout_secs),
        });
    }
    routes
}

pub(super) fn connect(node: &mut Node, coordinator: &str, routes: &[Route]) {
    node.start = node.id == coordinator;
    for route in routes {
        if route.source.node == node.id {
            node.publishes.push(route.topic.clone());
        }
        if route.destination == node.id {
            node.consumes.push(route.topic.clone());
        }
    }
}
