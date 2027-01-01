//! Box-and-arrow diagram layout, tree fallback, and graph editing helpers for Flow v2 patterns (#556).
//!
//! Topics are visually distinguished by frame shape (`╔═══╗` double-line in Unicode,
//! `====` / `< ... >` angled frame in ASCII) and `#` prefix without relying on color.

use poimen_domain::flow::{Connection, Flow, Relation, VERSION_V3};

/// Total selectable items in the diagram: agents `0..nodes.len()`, then topics `nodes.len()..`.
pub fn len(flow: &Flow) -> usize {
    flow.nodes.len() + flow.topics.len()
}

pub fn is_topic(flow: &Flow, idx: usize) -> bool {
    idx >= flow.nodes.len() && idx < len(flow)
}

pub fn label(flow: &Flow, idx: usize) -> String {
    if let Some(n) = flow.nodes.get(idx) {
        let star = if n.start { "*" } else { "" };
        format!("{star}{} x{}", n.id, n.effective_replicas())
    } else if let Some(t) = flow.topics.get(idx.saturating_sub(flow.nodes.len())) {
        format!("#{}", t.name)
    } else {
        String::new()
    }
}

fn relation_route(relation: &Relation) -> (&str, &str, String) {
    match relation {
        Relation::Feeds(c) | Relation::Delegates(c) => {
            let kind = if matches!(relation, Relation::Feeds(_)) {
                "feeds"
            } else {
                "delegates"
            };
            (
                &c.from,
                &c.to,
                format!("{kind}: {}.{} -> {}.{}", c.from, c.output, c.to, c.input),
            )
        }
        Relation::Reports { from, to, output } => {
            (from, to, format!("reports: {from}.{output} -> {to}"))
        }
        Relation::Consults {
            from,
            to,
            request_output,
            reply_output,
            ..
        } => (
            from,
            to,
            format!("consults: {from}.{request_output} <-> {to}.{reply_output}"),
        ),
    }
}

/// Connect or disconnect an agent and a topic.
/// - `agent -> topic` toggles `agent.publishes`.
/// - `topic -> agent` toggles `agent.consumes`.
/// - For v1 DAGs (`agent -> agent`), toggles a directed edge.
pub fn toggle_connection(flow: &mut Flow, from: usize, to: usize) -> Result<String, String> {
    let n = flow.nodes.len();
    if from == to {
        return Err("Cannot connect a node to itself".into());
    }
    match (from < n, to < n) {
        (true, false) => {
            let topic = flow
                .topics
                .get(to - n)
                .ok_or_else(|| "Topic not found".to_owned())?
                .name
                .clone();
            let node = &mut flow.nodes[from];
            if node.publishes.contains(&topic) {
                node.publishes.retain(|t| t != &topic);
                Ok(format!("Disconnected {} --pub--> #{topic}", node.id))
            } else {
                node.publishes.push(topic.clone());
                Ok(format!("Connected {} --pub--> #{topic}", node.id))
            }
        }
        (false, true) => {
            let topic = flow
                .topics
                .get(from - n)
                .ok_or_else(|| "Topic not found".to_owned())?
                .name
                .clone();
            let node = &mut flow.nodes[to];
            if node.consumes.contains(&topic) {
                node.consumes.retain(|t| t != &topic);
                Ok(format!("Disconnected #{topic} --sub--> {}", node.id))
            } else {
                node.consumes.push(topic.clone());
                Ok(format!("Connected #{topic} --sub--> {}", node.id))
            }
        }
        (true, true) if !flow.is_event_driven() => {
            let from_id = flow.nodes[from].id.clone();
            let to_id = flow.nodes[to].id.clone();
            if flow
                .edges
                .iter()
                .any(|e| e.from == from_id && e.to == to_id)
            {
                flow.edges.retain(|e| !(e.from == from_id && e.to == to_id));
                Ok(format!("Disconnected {from_id} --> {to_id}"))
            } else {
                flow.edges.push(poimen_domain::flow::Edge {
                    from: from_id.clone(),
                    to: to_id.clone(),
                    input: "in".into(),
                });
                Ok(format!("Connected {from_id} --> {to_id}"))
            }
        }
        _ => Err(
            "Connect an agent and a topic (agent->topic publishes, topic->agent consumes)".into(),
        ),
    }
}

pub fn remove(flow: &mut Flow, idx: usize) -> Option<String> {
    if idx < flow.nodes.len() {
        let removed = flow.nodes.remove(idx);
        flow.edges
            .retain(|e| e.from != removed.id && e.to != removed.id);
        flow.relations.retain(|r| {
            let (from, to, _) = relation_route(r);
            from != removed.id && to != removed.id
        });
        if flow.coordinator == removed.id {
            flow.coordinator = flow.nodes.first().map(|n| n.id.clone()).unwrap_or_default();
        }
        Some(removed.id)
    } else if idx < len(flow) {
        let removed = flow.topics.remove(idx - flow.nodes.len());
        for node in &mut flow.nodes {
            node.publishes.retain(|t| t != &removed.name);
            node.consumes.retain(|t| t != &removed.name);
        }
        Some(format!("#{}", removed.name))
    } else {
        None
    }
}

pub fn rename(flow: &mut Flow, idx: usize, new_name: &str) -> Result<(), String> {
    poimen_config::validate_slug(new_name)?;
    if idx < flow.nodes.len() {
        if flow
            .nodes
            .iter()
            .enumerate()
            .any(|(j, n)| j != idx && n.id == new_name)
        {
            return Err(format!("Agent name {new_name:?} already used"));
        }
        let old = std::mem::replace(&mut flow.nodes[idx].id, new_name.to_owned());
        if flow.coordinator == old {
            flow.coordinator = new_name.to_owned();
        }
        for r in &mut flow.relations {
            let (from, to) = match r {
                Relation::Delegates(c) | Relation::Feeds(c) => (&mut c.from, &mut c.to),
                Relation::Reports { from, to, .. } | Relation::Consults { from, to, .. } => {
                    (from, to)
                }
            };
            for endpoint in [from, to] {
                if *endpoint == old {
                    *endpoint = new_name.to_owned();
                }
            }
        }
        for edge in &mut flow.edges {
            if edge.from == old {
                edge.from = new_name.to_owned();
            }
            if edge.to == old {
                edge.to = new_name.to_owned();
            }
        }
    } else if idx < len(flow) {
        let t_idx = idx - flow.nodes.len();
        if flow
            .topics
            .iter()
            .enumerate()
            .any(|(j, t)| j != t_idx && t.name == new_name)
        {
            return Err(format!("Topic name {new_name:?} already used"));
        }
        let old = std::mem::replace(&mut flow.topics[t_idx].name, new_name.to_owned());
        for node in &mut flow.nodes {
            for t in node.publishes.iter_mut().chain(&mut node.consumes) {
                if *t == old {
                    *t = new_name.to_owned();
                }
            }
        }
    }
    Ok(())
}

/// Logical route rows `[publisher_opt, topic_opt, consumer_opt]` (or `[from, None, to]` for DAG).
pub fn routes(flow: &Flow) -> Vec<[Option<usize>; 3]> {
    let mut rows = Vec::new();
    for (ti, topic) in flow.topics.iter().enumerate() {
        let send: Vec<usize> = flow
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.publishes.contains(&topic.name))
            .map(|(i, _)| i)
            .collect();
        let recv: Vec<usize> = flow
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.consumes.contains(&topic.name))
            .map(|(i, _)| i)
            .collect();
        let count = send.len().max(recv.len()).max(1);
        for j in 0..count {
            rows.push([
                send.get(j).copied(),
                Some(flow.nodes.len() + ti),
                recv.get(j).copied(),
            ]);
        }
    }
    for e in &flow.edges {
        let idx = |id: &str| flow.nodes.iter().position(|n| n.id == id);
        rows.push([idx(&e.from), None, idx(&e.to)]);
    }
    for r in &flow.relations {
        let (from, to, _) = relation_route(r);
        let index = |id: &str| flow.nodes.iter().position(|n| n.id == id);
        rows.push([index(from), None, index(to)]);
    }
    for i in 0..flow.nodes.len() {
        if !rows.iter().any(|r| r.contains(&Some(i))) {
            rows.push([Some(i), None, None]);
        }
    }
    rows
}

/// Move right along a connected route (`l` / `Right` / `Tab`).
pub fn step_right(flow: &Flow, current: usize) -> usize {
    let total = len(flow);
    if total == 0 {
        return 0;
    }
    for row in routes(flow) {
        if row[0] == Some(current)
            && let Some(next) = row[1].or(row[2])
        {
            return next;
        }
        if row[1] == Some(current)
            && let Some(next) = row[2]
        {
            return next;
        }
    }
    (current + 1) % total
}

/// Move left along a connected route (`h` / `Left`), returning `None` if already at a leftmost node.
pub fn step_left(flow: &Flow, current: usize) -> Option<usize> {
    for row in routes(flow) {
        if row[2] == Some(current)
            && let Some(prev) = row[1].or(row[0])
        {
            return Some(prev);
        }
        if row[1] == Some(current)
            && let Some(prev) = row[0]
        {
            return Some(prev);
        }
    }
    None
}

/// Rendered diagram lines + the vertical line range of the selected element for auto-scroll.
pub struct RenderedDiagram {
    pub lines: Vec<String>,
    pub selected_row_range: Option<(usize, usize)>,
}

fn pad_clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for ch in text.chars() {
        if count >= width {
            break;
        }
        out.push(ch);
        count += 1;
    }
    while count < width {
        out.push(' ');
        count += 1;
    }
    out
}

fn agent_box(
    flow: &Flow,
    idx: usize,
    selected: bool,
    is_source: bool,
    box_w: usize,
    ascii: bool,
    live_state: Option<&str>,
) -> [String; 4] {
    let n = &flow.nodes[idx];
    let inner = box_w.saturating_sub(2);
    let star = if n.start {
        if ascii { "*" } else { "★" }
    } else {
        " "
    };
    let coord = if flow.coordinator == n.id { " [C]" } else { "" };
    let mark = if is_source {
        if ascii { "+" } else { "⊕" }
    } else if selected {
        if ascii { ">" } else { "▶" }
    } else {
        " "
    };
    let line1 = pad_clip(&format!("{mark}{star}{}{coord}", n.id), inner);
    let mult = if ascii { "x" } else { "×" };
    let state_suffix = live_state.map(|s| format!(" [{s}]")).unwrap_or_default();
    let line2 = pad_clip(
        &format!(" {} {mult}{}{state_suffix}", n.role, n.effective_replicas()),
        inner,
    );
    if ascii {
        let h = if selected { "=" } else { "-" };
        let c = if selected { "#" } else { "+" };
        let v = "|";
        let bar = h.repeat(inner);
        [
            format!("{c}{bar}{c}"),
            format!("{v}{line1}{v}"),
            format!("{v}{line2}{v}"),
            format!("{c}{bar}{c}"),
        ]
    } else if selected {
        let bar = "━".repeat(inner);
        [
            format!("┏{bar}┓"),
            format!("┃{line1}┃"),
            format!("┃{line2}┃"),
            format!("┗{bar}┛"),
        ]
    } else {
        let bar = "─".repeat(inner);
        [
            format!("┌{bar}┐"),
            format!("│{line1}│"),
            format!("│{line2}│"),
            format!("└{bar}┘"),
        ]
    }
}

fn topic_box(
    flow: &Flow,
    idx: usize,
    selected: bool,
    is_source: bool,
    box_w: usize,
    ascii: bool,
) -> [String; 4] {
    let t = &flow.topics[idx - flow.nodes.len()];
    let inner = box_w.saturating_sub(2);
    let mark = if is_source {
        if ascii { "+" } else { "⊕" }
    } else if selected {
        if ascii { ">" } else { "◈" }
    } else {
        " "
    };
    let line1 = pad_clip(&format!("{mark}#{}", t.name), inner);
    let cap = t
        .max_messages
        .map(|m| format!(" max:{m}"))
        .unwrap_or_default();
    let line2 = pad_clip(&format!(" topic p:{}{cap}", t.partitions), inner);
    if ascii {
        // Distinct double-bar & angled wall shape (< ... >) so topics stand out without color.
        let bar = "=".repeat(inner);
        let l = "<";
        let r = ">";
        let cap_ch = if selected { "*" } else { "=" };
        [
            format!("{cap_ch}{bar}{cap_ch}"),
            format!("{l}{line1}{r}"),
            format!("{l}{line2}{r}"),
            format!("{cap_ch}{bar}{cap_ch}"),
        ]
    } else {
        // Distinct double-line frame (╔═══╗ / ║...║ / ╚═══╝) for topics without color reliance.
        let bar = "═".repeat(inner);
        [
            format!("╔{bar}╗"),
            format!("║{line1}║"),
            format!("║{line2}║"),
            format!("╚{bar}╝"),
        ]
    }
}

fn blank_box(box_w: usize) -> [String; 4] {
    let sp = " ".repeat(box_w);
    [sp.clone(), sp.clone(), sp.clone(), sp]
}

fn arrow_segment(label: &str, ascii: bool) -> [String; 4] {
    let mid = if ascii {
        format!("-{label}-->")
    } else {
        format!("─{label}──▶")
    };
    let mid_len = mid.chars().count();
    let empty = " ".repeat(mid_len);
    [empty.clone(), mid, empty.clone(), empty]
}

/// Render a real Flow into a 2D box-and-arrow diagram that adapts cleanly to both 80×24 and 140×40.
pub fn render_diagram(
    flow: &Flow,
    selected: usize,
    connect_source: Option<usize>,
    available_width: usize,
    ascii: bool,
    node_states: &std::collections::BTreeMap<String, String>,
) -> RenderedDiagram {
    let rows = routes(flow);
    let mut lines = Vec::new();
    let mut selected_row_range: Option<(usize, usize)> = None;

    // Legend header explaining non-color shapes.
    let legend = if ascii {
        "Legend: +---+ Agent (* starter, [C] coord)   <=== #topic ===> Topic   --pub/sub--> Flow"
    } else {
        "Legend: ┌───┐ Agent (★ starter, [C] coord)   ╔═══╗ #topic Topic   ──pub/sub──▶ Flow"
    };
    lines.push(legend.to_owned());
    lines.push(String::new());

    if rows.is_empty() {
        lines.push("  (empty pattern — press 'a' to add an agent or 'T' to add a topic)".into());
        return RenderedDiagram {
            lines,
            selected_row_range: None,
        };
    }

    // Choose compact vs spacious box width based on available width (fits 3 columns even at 80 cols).
    let box_w = if available_width >= 90 {
        22
    } else if available_width >= 68 {
        17
    } else {
        14
    };
    let pub_arrow = arrow_segment("pub", ascii);
    let sub_arrow = arrow_segment("sub", ascii);
    let dag_arrow = arrow_segment("dep", ascii);
    let blank_arrow = " ".repeat(pub_arrow[1].chars().count());

    for row in &rows {
        let start_y = lines.len();
        let has_selected = row.contains(&Some(selected));

        let left = match row[0] {
            Some(i) => agent_box(
                flow,
                i,
                i == selected,
                connect_source == Some(i),
                box_w,
                ascii,
                node_states.get(&flow.nodes[i].id).map(String::as_str),
            ),
            None => blank_box(box_w),
        };
        let mid = match row[1] {
            Some(i) => topic_box(
                flow,
                i,
                i == selected,
                connect_source == Some(i),
                box_w,
                ascii,
            ),
            None => blank_box(box_w),
        };
        let right = match row[2] {
            Some(i) => agent_box(
                flow,
                i,
                i == selected,
                connect_source == Some(i),
                box_w,
                ascii,
                node_states.get(&flow.nodes[i].id).map(String::as_str),
            ),
            None => blank_box(box_w),
        };

        let a1 = if row[0].is_some() && row[1].is_some() {
            &pub_arrow
        } else if row[0].is_some() && row[1].is_none() && row[2].is_some() {
            &dag_arrow
        } else {
            &[
                blank_arrow.clone(),
                blank_arrow.clone(),
                blank_arrow.clone(),
                blank_arrow.clone(),
            ]
        };
        let a2 = if row[1].is_some() && row[2].is_some() {
            &sub_arrow
        } else {
            &[
                blank_arrow.clone(),
                blank_arrow.clone(),
                blank_arrow.clone(),
                blank_arrow.clone(),
            ]
        };

        for r in 0..4 {
            if row[1].is_none() && row[2].is_some() {
                // Direct DAG edge: left --dep--> right
                lines.push(format!("{}{}{}", left[r], a1[r], right[r]));
            } else if row[1].is_none() && row[2].is_none() {
                // Isolated agent
                lines.push(left[r].clone());
            } else {
                lines.push(format!(
                    "{}{}{}{}{}",
                    left[r], a1[r], mid[r], a2[r], right[r]
                ));
            }
        }
        let end_y = lines.len().saturating_sub(1);
        if has_selected && selected_row_range.is_none() {
            selected_row_range = Some((start_y, end_y));
        }
        lines.push(String::new());
    }

    RenderedDiagram {
        lines,
        selected_row_range,
    }
}

/// Tree fallback view (compact indented list of agents, topics, and wiring) for narrow terminals.
pub fn render_tree(
    flow: &Flow,
    selected: usize,
    connect_source: Option<usize>,
    ascii: bool,
) -> RenderedDiagram {
    let mut lines = Vec::new();
    let mut selected_row_range: Option<(usize, usize)> = None;
    let branch = if ascii { "|-" } else { "├─" };
    let last_branch = if ascii { "`-" } else { "└─" };

    lines.push(format!(
        "Pattern Tree ({}, coordinator: {})",
        flow.kind
            .unwrap_or(poimen_domain::flow::FlowKind::Dag)
            .as_str(),
        flow.coordinator
    ));
    lines.push("Agents:".into());
    for (i, n) in flow.nodes.iter().enumerate() {
        let start_y = lines.len();
        let is_sel = i == selected;
        let is_src = connect_source == Some(i);
        let mark = if is_src {
            "+"
        } else if is_sel {
            ">"
        } else {
            " "
        };
        let b = if i + 1 == flow.nodes.len() {
            last_branch
        } else {
            branch
        };
        let star = if n.start {
            if ascii { "* " } else { "★ " }
        } else {
            ""
        };
        let coord = if flow.coordinator == n.id {
            " [coord]"
        } else {
            ""
        };
        let mult = if ascii { "x" } else { "×" };
        lines.push(format!(
            "{mark} {b} {star}{} (role: {}, {mult}{}, group: {}){coord}",
            n.id,
            n.role,
            n.effective_replicas(),
            n.effective_consumer_group()
        ));
        for edge in flow.edges.iter().filter(|e| e.from == n.id) {
            lines.push(format!(
                "     {}.out -> {}.{}",
                edge.from, edge.to, edge.input
            ));
        }
        for r in &flow.relations {
            let (from, _, label) = relation_route(r);
            if from == n.id {
                lines.push(format!("     {label}"));
            }
        }
        if !n.publishes.is_empty() {
            let arrow = if ascii { "pub ->" } else { "pub →" };
            lines.push(format!(
                "     {arrow} {}",
                n.publishes
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !n.consumes.is_empty() {
            let arrow = if ascii { "sub <-" } else { "sub ←" };
            lines.push(format!(
                "     {arrow} {}",
                n.consumes
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if is_sel {
            selected_row_range = Some((start_y, lines.len().saturating_sub(1)));
        }
    }

    lines.push(String::new());
    lines.push("Topics:".into());
    for (ti, t) in flow.topics.iter().enumerate() {
        let idx = flow.nodes.len() + ti;
        let start_y = lines.len();
        let is_sel = idx == selected;
        let is_src = connect_source == Some(idx);
        let mark = if is_src {
            "+"
        } else if is_sel {
            ">"
        } else {
            " "
        };
        let b = if ti + 1 == flow.topics.len() {
            last_branch
        } else {
            branch
        };
        let cap = t
            .max_messages
            .map(|m| format!(", max_messages: {m}"))
            .unwrap_or_default();
        lines.push(format!(
            "{mark} {b} <#{} (partitions: {}{cap})>",
            t.name, t.partitions
        ));
        if is_sel {
            selected_row_range = Some((start_y, start_y));
        }
    }

    RenderedDiagram {
        lines,
        selected_row_range,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagram_and_tree_distinguish_topics_without_color_in_unicode_and_ascii() {
        let flow = poimen_config::catalog::builtin_typed_templates()["orchestrator-worker"].clone();
        let empty = std::collections::BTreeMap::new();
        let uni = render_diagram(&flow, 0, None, 100, false, &empty);
        let joined_uni = uni.lines.join("\n");
        assert!(
            joined_uni.contains("╔"),
            "expected double-line topic box:\n{joined_uni}"
        );
        assert!(
            joined_uni.contains("─pub──▶"),
            "expected pub arrow:\n{joined_uni}"
        );
        assert!(
            joined_uni.contains("─sub──▶"),
            "expected sub arrow:\n{joined_uni}"
        );
        assert!(uni.selected_row_range.is_some());

        let asc = render_diagram(&flow, 2, None, 78, true, &empty);
        let joined_asc = asc.lines.join("\n");
        assert!(
            joined_asc.is_ascii(),
            "ASCII diagram contained non-ASCII:\n{joined_asc}"
        );
        assert!(
            joined_asc.contains("<"),
            "expected angled topic frame:\n{joined_asc}"
        );
        assert!(
            joined_asc.contains("-pub-->"),
            "expected ASCII pub arrow:\n{joined_asc}"
        );
        assert!(asc.selected_row_range.is_some());
    }

    #[test]
    fn graph_edits_preserve_wiring_and_navigation() {
        let mut f =
            poimen_config::catalog::builtin_typed_templates()["orchestrator-worker"].clone();
        assert_eq!(step_right(&f, 0), 2);
        assert_eq!(step_right(&f, 2), 1);
        assert_eq!(step_left(&f, 1), Some(2));
        rename(&mut f, 2, "jobs").unwrap();
        assert_eq!(f.nodes[1].consumes, ["jobs"]);
        assert!(toggle_connection(&mut f, 0, 1).is_err());
        toggle_connection(&mut f, 2, 1).unwrap();
        assert!(f.nodes[1].consumes.is_empty());
        toggle_connection(&mut f, 2, 1).unwrap();
        assert_eq!(f.nodes[1].consumes, ["jobs"]);
        remove(&mut f, 2);
        assert!(f.nodes[0].publishes.is_empty());
    }
}

use poimen_domain::flow::{Edge, Input, Position};
use std::collections::BTreeMap;

/// A node has one typed output. A dependency addresses one named target input.
pub fn wire_port(flow: &mut Flow, from: usize, to: usize, port: &str) -> Result<String, String> {
    wire_output(flow, from, to, "result", port)
}

pub fn wire_output(
    flow: &mut Flow,
    from: usize,
    to: usize,
    output: &str,
    port: &str,
) -> Result<String, String> {
    if from == to {
        return Err("Select a different target".into());
    }
    poimen_config::validate_slug(port)?;
    let src = flow.nodes.get(from).ok_or("Missing source")?;
    let dst = flow.nodes.get(to).ok_or("Missing target")?;
    if flow.version == VERSION_V3 {
        let format = if output == "result" {
            &src.output
        } else {
            &src.outputs
                .iter()
                .find(|p| p.name == output)
                .ok_or("Unknown output port")?
                .format
        }
        .clone();
        let feed = Connection {
            from: src.id.clone(),
            output: output.into(),
            to: dst.id.clone(),
            input: port.into(),
        };
        let label = format!("{}.{} -> {}.{}", src.id, output, dst.id, port);
        if let Some(i) = flow
            .relations
            .iter()
            .position(|r| matches!(r, Relation::Feeds(c) | Relation::Delegates(c) if c == &feed))
        {
            flow.relations.remove(i);
            return Ok(format!("Disconnected {label}"));
        }
        if flow.relations.iter().any(|r| matches!(r, Relation::Feeds(c) | Relation::Delegates(c) if c.to==dst.id && c.input==port)) {
            return Err("Input already has a producer".into());
        }
        if let Some(input) = dst.inputs.iter().find(|i| i.name == port) {
            if input.format != format {
                return Err(format!(
                    "Port expects {}, source produces {format}",
                    input.format
                ));
            }
        } else {
            flow.nodes[to].inputs.push(Input {
                name: port.into(),
                format,
            });
        }
        flow.relations.push(Relation::Feeds(feed));
        return Ok(format!("Connected {label}"));
    }
    let edge = Edge {
        from: src.id.clone(),
        to: dst.id.clone(),
        input: port.to_owned(),
    };
    let route = format!("{}.out -> {}.{}", src.id, dst.id, port);
    if let Some(i) = flow.edges.iter().position(|e| e == &edge) {
        flow.edges.remove(i);
        return Ok(format!("Disconnected {route}"));
    }
    if flow
        .edges
        .iter()
        .any(|e| e.to == dst.id && (e.input == port || e.from == src.id))
    {
        return Err("Input or dependency is already connected".into());
    }
    let format = src.output.clone();
    if let Some(input) = dst.inputs.iter().find(|i| i.name == port) {
        if input.format != format {
            return Err(format!(
                "Port expects {}, source produces {format}",
                input.format
            ));
        }
    } else {
        flow.nodes[to].inputs.push(Input {
            name: port.to_owned(),
            format,
        });
    }
    flow.edges.push(edge);
    Ok(format!("Connected {route}"))
}

pub fn position(flow: &Flow, index: usize) -> Position {
    flow.nodes
        .get(index)
        .and_then(|n| n.position.clone())
        .unwrap_or(Position {
            x: 2 + (index as i32 % 3) * 24,
            y: 2 + (index as i32 / 3) * 6,
        })
}

struct CanvasLink {
    from: usize,
    to: usize,
    label: String,
}

/// Retained graph coordinates and incidence lists. Selection and panning reuse this layout.
#[derive(Default)]
pub struct CanvasLayout {
    points: Vec<Position>,
    labels: Vec<String>,
    links: Vec<CanvasLink>,
    incident: Vec<Vec<usize>>,
}

impl CanvasLayout {
    pub fn new(flow: &Flow) -> Self {
        let count = len(flow);
        let mut layout = Self {
            points: (0..count).map(|i| position(flow, i)).collect(),
            labels: flow
                .nodes
                .iter()
                .map(|n| n.id.clone())
                .chain(flow.topics.iter().map(|t| format!("#{}", t.name)))
                .collect(),
            links: Vec::new(),
            incident: vec![Vec::new(); count],
        };
        let nodes: BTreeMap<_, _> = flow
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), i))
            .collect();
        let topics: BTreeMap<_, _> = flow
            .topics
            .iter()
            .enumerate()
            .map(|(i, t)| (t.name.as_str(), flow.nodes.len() + i))
            .collect();
        let mut link = |from: usize, to: usize, label: String| {
            let idx = layout.links.len();
            layout.incident[from].push(idx);
            layout.incident[to].push(idx);
            layout.links.push(CanvasLink { from, to, label });
        };
        for r in &flow.relations {
            let (from, to, label) = relation_route(r);
            if let (Some(&a), Some(&b)) = (nodes.get(from), nodes.get(to)) {
                link(a, b, label);
            }
        }
        for e in &flow.edges {
            if let (Some(&a), Some(&b)) = (nodes.get(e.from.as_str()), nodes.get(e.to.as_str())) {
                link(a, b, format!("{}.out -> {}.{}", e.from, e.to, e.input));
            }
        }
        for (i, n) in flow.nodes.iter().enumerate() {
            for t in &n.publishes {
                if let Some(&j) = topics.get(t.as_str()) {
                    link(i, j, format!("{}.pub -> #{t}", n.id));
                }
            }
            for t in &n.consumes {
                if let Some(&j) = topics.get(t.as_str()) {
                    link(j, i, format!("#{t} -> {}.sub", n.id));
                }
            }
        }
        layout
    }

    pub fn ports(&self, index: usize) -> impl Iterator<Item = &str> {
        self.incident
            .get(index)
            .into_iter()
            .flatten()
            .map(|i| self.links[*i].label.as_str())
    }
}

pub struct Viewport {
    origin: (f64, f64),
    scale: f64,
    size: (u16, u16),
    background: Option<Vec<String>>,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            origin: (0., 0.),
            scale: 1.,
            size: (80, 16),
            background: None,
        }
    }
}

impl Viewport {
    pub fn invalidate(&mut self) {
        self.background = None;
    }
    pub fn pan(&mut self, dx: i32, dy: i32) {
        self.origin.0 += f64::from(dx) / self.scale;
        self.origin.1 += f64::from(dy) / self.scale;
        self.invalidate();
    }
    pub fn zoom(&mut self, factor: f64) {
        self.scale = (self.scale * factor).clamp(1e-10, 8.);
        self.invalidate();
    }
    pub fn fit(&mut self, layout: &CanvasLayout) {
        let Some(first) = layout.points.first() else {
            return;
        };
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (first.x, first.x, first.y, first.y);
        for p in &layout.points {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        self.scale = (f64::from(self.size.0.saturating_sub(18).max(1))
            / (f64::from(max_x) - f64::from(min_x)).max(1.))
        .min(
            f64::from(self.size.1.saturating_sub(3).max(1))
                / (f64::from(max_y) - f64::from(min_y)).max(1.),
        )
        .min(1.);
        self.origin = (
            f64::from(min_x) - 1. / self.scale,
            f64::from(min_y) - 1. / self.scale,
        );
        self.invalidate();
    }

    fn screen(&self, p: &Position) -> (i64, i64) {
        (
            ((f64::from(p.x) - self.origin.0) * self.scale).round() as i64,
            ((f64::from(p.y) - self.origin.1) * self.scale).round() as i64,
        )
    }

    pub fn paint(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        area: ratatui::layout::Rect,
        layout: &CanvasLayout,
        selected: usize,
        source: Option<usize>,
    ) {
        use ratatui::style::{Modifier, Style};
        if self.size != (area.width, area.height) {
            self.size = (area.width, area.height);
            self.invalidate();
        }
        let w = i64::from(area.width);
        let h = i64::from(area.height);
        if self.background.is_none() {
            let mut grid: Vec<Vec<u8>> = (0..h)
                .map(|y| {
                    (0..w)
                        .map(|x| if x % 3 == 0 && y % 2 == 0 { b'.' } else { b' ' })
                        .collect()
                })
                .collect();
            let mut put = |x: i64, y: i64, b: u8| {
                if (0..w).contains(&x) && (0..h).contains(&y) {
                    grid[y as usize][x as usize] = b;
                }
            };
            for link in &layout.links {
                let (x, y) = self.screen(&layout.points[link.from]);
                let (tx, ty) = self.screen(&layout.points[link.to]);
                // Clip before iterating. Coordinates in imported documents can span all of i32.
                if (0..h).contains(&y) {
                    for cx in x.min(tx).max(0)..=x.max(tx).min(w - 1) {
                        put(cx, y, b'-');
                    }
                }
                if (0..w).contains(&tx) {
                    for cy in y.min(ty).max(0)..=y.max(ty).min(h - 1) {
                        put(tx, cy, b'|');
                    }
                }
                if y == ty {
                    put(tx - (tx - x).signum(), ty, if tx > x { b'>' } else { b'<' });
                } else {
                    put(tx, ty - (ty - y).signum(), if ty > y { b'v' } else { b'^' });
                }
            }
            for (i, label) in layout.labels.iter().enumerate() {
                let (x, y) = self.screen(&layout.points[i]);
                for (j, b) in format!("[{label}]").bytes().take(18).enumerate() {
                    put(x + j as i64, y, b);
                }
            }
            self.background = Some(
                grid.into_iter()
                    .map(|row| String::from_utf8_lossy(&row).into_owned())
                    .collect(),
            );
        }
        for (y, row) in self.background.as_ref().unwrap().iter().enumerate() {
            frame
                .buffer_mut()
                .set_string(area.x, area.y + y as u16, row, Style::default());
        }
        for (idx, mark) in [(source, "+"), (Some(selected), ">")] {
            if let Some(p) = idx.and_then(|i| layout.points.get(i)) {
                let (x, y) = self.screen(p);
                if (0..w).contains(&x) && (0..h).contains(&y) {
                    frame.buffer_mut().set_string(
                        area.x + x as u16,
                        area.y + y as u16,
                        mark,
                        Style::default().add_modifier(Modifier::REVERSED),
                    );
                }
            }
        }
    }
}
