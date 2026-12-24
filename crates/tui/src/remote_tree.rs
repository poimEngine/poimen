//! The sidebar's remote part: which machines of the network are online and which terminals each
//! one lets this machine open. Asking is slow (it crosses the network), so it happens off the
//! drawing thread: a ticket is taken from the daemon, the question is asked in a thread, and the
//! answer is picked up on a later turn of the loop.
use crate::layout::{RemoteListing, RemoteMachine, RemoteTree};
use crate::workspace_tree::TreeRow;
use poimen_protocol::FleetRowInfo;
use poimen_protocol::terminal::{Access, Listed};
use std::collections::BTreeSet;
use std::sync::mpsc;

/// The rows the sidebar adds below the local tree.
pub fn rows(tree: &RemoteTree) -> Vec<TreeRow> {
    let mut out = Vec::new();
    if tree.hidden {
        return out;
    }
    for m in &tree.machines {
        let collapsed = tree.collapsed.contains(&m.id);
        out.push(TreeRow::Machine {
            id: m.id.clone(),
            status: status(m),
            collapsed,
        });
        if collapsed {
            continue;
        }
        if let RemoteListing::Ready(terminals) = &m.listing {
            for t in terminals {
                out.push(TreeRow::RemotePane {
                    machine: m.id.clone(),
                    target: t.target.clone(),
                    workspace: t.workspace.clone(),
                    pane: t.pane.clone(),
                    write: t.access == Access::Write,
                });
            }
        }
    }
    out
}

/// What follows the machine's name, short because the sidebar is narrow (20 columns at 80): how
/// many terminals it lets this one open, or why there is no count yet. The route and the latency
/// belong to the status bar.
fn status(m: &RemoteMachine) -> String {
    match &m.listing {
        RemoteListing::Loading => "...".into(),
        RemoteListing::Ready(t) if t.is_empty() => "none".into(),
        RemoteListing::Ready(t) => t.len().to_string(),
        RemoteListing::Failed(why) => why.clone(),
    }
}

/// Keep one entry per online machine, in fleet order, with what was already known about it.
pub fn follow_fleet(tree: &mut RemoteTree, fleet: &[FleetRowInfo]) -> bool {
    let next: Vec<RemoteMachine> = fleet
        .iter()
        .filter(|r| r.state == "online")
        .map(|r| RemoteMachine {
            id: r.id.clone(),
            via: r.transport.clone(),
            rtt_ms: r.rtt_ms,
            listing: tree
                .machines
                .iter()
                .find(|m| m.id == r.id)
                .map_or(RemoteListing::Loading, |m| m.listing.clone()),
        })
        .collect();
    let live: BTreeSet<&String> = next.iter().map(|m| &m.id).collect();
    tree.collapsed.retain(|id| live.contains(id));
    let changed = next != tree.machines;
    tree.machines = next;
    changed
}

/// The answer to one question, from the thread that asked.
pub type Answer = (String, Result<Vec<Listed>, String>);

/// Take what came back and put it in the tree. Returns whether anything changed.
pub fn apply(tree: &mut RemoteTree, answers: &mpsc::Receiver<Answer>) -> bool {
    let mut changed = false;
    while let Ok((id, result)) = answers.try_recv() {
        let Some(m) = tree.machines.iter_mut().find(|m| m.id == id) else {
            continue;
        };
        let listing = match result {
            Ok(t) => RemoteListing::Ready(t),
            Err(why) => RemoteListing::Failed(short(&why)),
        };
        if m.listing != listing {
            m.listing = listing;
            changed = true;
        }
    }
    changed
}

/// One line is all the sidebar has for a reason.
fn short(why: &str) -> String {
    let first = why.lines().next().unwrap_or("").trim();
    if first.chars().count() > 40 {
        let cut: String = first.chars().take(39).collect();
        format!("{cut}~")
    } else {
        first.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(id: &str, state: &str) -> FleetRowInfo {
        FleetRowInfo {
            id: id.into(),
            state: state.into(),
            transport: Some("direct".into()),
            rtt_ms: Some(25),
            age_secs: Some(1),
            sessions: None,
            mem_total_mib: None,
            mem_available_mib: None,
        }
    }

    fn listed(target: &str, access: Access) -> Listed {
        Listed {
            target: target.into(),
            workspace: "w1".into(),
            tab: "w1:t1".into(),
            pane: "w1:p1".into(),
            access,
        }
    }

    #[test]
    fn only_online_machines_appear_and_keep_what_was_known() {
        let mut t = RemoteTree::default();
        assert!(follow_fleet(
            &mut t,
            &[fleet("aaaa", "online"), fleet("bbbb", "offline")]
        ));
        assert_eq!(t.machines.len(), 1);
        t.machines[0].listing = RemoteListing::Ready(vec![listed("s1", Access::Observe)]);
        t.collapsed.insert("aaaa".into());
        t.collapsed.insert("gone".into());
        // The same fleet again changes nothing and keeps the listing.
        assert!(!follow_fleet(
            &mut t,
            &[fleet("aaaa", "online"), fleet("bbbb", "offline")]
        ));
        assert!(matches!(t.machines[0].listing, RemoteListing::Ready(_)));
        // A machine that left takes its fold with it.
        assert!(follow_fleet(&mut t, &[fleet("bbbb", "online")]));
        assert!(t.collapsed.is_empty());
        assert!(matches!(t.machines[0].listing, RemoteListing::Loading));
    }

    #[test]
    fn rows_show_the_machine_then_its_terminals_unless_folded() {
        let mut t = RemoteTree::default();
        follow_fleet(&mut t, &[fleet("aaaa", "online")]);
        t.machines[0].listing = RemoteListing::Ready(vec![
            listed("s1", Access::Observe),
            listed("s2", Access::Write),
        ]);
        let r = rows(&t);
        assert_eq!(r.len(), 3);
        assert!(
            matches!(&r[0], TreeRow::Machine { status, collapsed: false, .. }
            if status == "2")
        );
        assert!(
            matches!(&r[1], TreeRow::RemotePane { target, write: false, .. } if target == "s1")
        );
        assert!(matches!(&r[2], TreeRow::RemotePane { target, write: true, .. } if target == "s2"));
        t.collapsed.insert("aaaa".into());
        assert_eq!(rows(&t).len(), 1);
    }

    #[test]
    fn answers_land_on_their_machine_and_a_reason_stays_one_short_line() {
        let mut t = RemoteTree::default();
        follow_fleet(&mut t, &[fleet("aaaa", "online")]);
        let (tx, rx) = mpsc::channel();
        tx.send(("zzzz".to_string(), Ok(vec![]))).unwrap();
        assert!(!apply(&mut t, &rx));
        tx.send((
            "aaaa".to_string(),
            Err(format!("{}\nsecond line", "x".repeat(80))),
        ))
        .unwrap();
        assert!(apply(&mut t, &rx));
        let RemoteListing::Failed(why) = &t.machines[0].listing else {
            panic!("not failed")
        };
        assert_eq!(why.chars().count(), 40);
        assert!(!why.contains('\n'));
        // The same answer again is not a change, so nothing is redrawn.
        tx.send((
            "aaaa".to_string(),
            Err(format!("{}\nsecond line", "x".repeat(80))),
        ))
        .unwrap();
        assert!(!apply(&mut t, &rx));
    }
}
