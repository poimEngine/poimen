use poimen_domain::session::SessionId;
use poimen_domain::topology::{
    MachineId, POIMEN_ENV_VARS, POIMEN_ENV_VERSION, PaneContext, PaneId, TabId, Topology,
    TopologyCounters, TopologyError, WorkspaceId,
};

#[test]
fn ids_format_and_parse_strictly() {
    let w: WorkspaceId = "w1".parse().unwrap();
    assert_eq!(w.to_string(), "w1");
    assert_eq!(w.number(), 1);

    let t: TabId = "w1:t2".parse().unwrap();
    assert_eq!(t.to_string(), "w1:t2");
    assert_eq!(t.workspace(), w);
    assert_eq!(t.number(), 2);

    let p: PaneId = "w1:p7".parse().unwrap();
    assert_eq!(p.to_string(), "w1:p7");
    assert_eq!(p.workspace(), w);
    assert_eq!(p.number(), 7);

    let m: MachineId = "dev-box_01.local".parse().unwrap();
    assert_eq!(m.as_str(), "dev-box_01.local");

    for bad_ws in ["", "w", "w0", "w01", "w-1", "x1", "w1:t1"] {
        assert!(bad_ws.parse::<WorkspaceId>().is_err(), "{bad_ws}");
    }
    for bad_tab in ["", "t1", "w1:t0", "w1:t01", "w1:p1", "w0:t1"] {
        assert!(bad_tab.parse::<TabId>().is_err(), "{bad_tab}");
    }
    for bad_pane in ["", "p1", "w1:p0", "w1:p01", "w1:t1", "w1:p-2"] {
        assert!(bad_pane.parse::<PaneId>().is_err(), "{bad_pane}");
    }
    for bad_machine in ["", "-lead", "has space", "bad/slash"] {
        assert!(bad_machine.parse::<MachineId>().is_err(), "{bad_machine}");
    }
}

#[test]
fn topology_never_reuses_closed_ids_and_validates_targets() {
    let mut topo = Topology::new(MachineId::local(), TopologyCounters::default());

    let p1 = topo.allocate_pane(None, None, SessionId::new(1)).unwrap();
    assert_eq!(p1.workspace.to_string(), "w1");
    assert_eq!(p1.tab.to_string(), "w1:t1");
    assert_eq!(p1.pane.to_string(), "w1:p1");

    // Closing p1 must never allow w1:p1 to be reused.
    assert_eq!(topo.close_pane(p1.pane), Some(SessionId::new(1)));
    assert!(topo.location_for_session(SessionId::new(1)).is_none());

    let p2 = topo.allocate_pane(None, None, SessionId::new(2)).unwrap();
    assert_eq!(p2.workspace.to_string(), "w1");
    assert_eq!(p2.tab.to_string(), "w1:t1");
    assert_eq!(p2.pane.to_string(), "w1:p2");

    // Second workspace and mismatched tab rejection.
    let w2 = topo.allocate_workspace();
    assert_eq!(w2.to_string(), "w2");
    assert_eq!(
        topo.allocate_pane(Some(w2), Some(p2.tab), SessionId::new(3)),
        Err(TopologyError::WorkspaceTabMismatch {
            workspace: w2,
            tab: p2.tab,
        })
    );
    let p3 = topo
        .allocate_pane(Some(w2), None, SessionId::new(3))
        .unwrap();
    assert_eq!(p3.workspace.to_string(), "w2");
    assert_eq!(p3.tab.to_string(), "w2:t2");
    assert_eq!(p3.pane.to_string(), "w2:p3");
}

#[test]
fn pane_context_emits_exact_poimen_env_vars() {
    let ctx = PaneContext::new(
        MachineId::local(),
        "w1".parse().unwrap(),
        "w1:t1".parse().unwrap(),
        "w1:p4".parse().unwrap(),
        "/run/user/1000/poimen/daemon.sock",
    );
    let pairs = ctx.to_env_pairs();
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
    assert_eq!(keys, POIMEN_ENV_VARS);
    assert_eq!(pairs[0], ("POIMEN_ENV", POIMEN_ENV_VERSION.to_string()));
    assert_eq!(pairs[1], ("POIMEN_MACHINE_ID", "local".to_string()));
    assert_eq!(pairs[2], ("POIMEN_WORKSPACE_ID", "w1".to_string()));
    assert_eq!(pairs[3], ("POIMEN_TAB_ID", "w1:t1".to_string()));
    assert_eq!(pairs[4], ("POIMEN_PANE_ID", "w1:p4".to_string()));
    assert_eq!(
        pairs[5],
        (
            "POIMEN_SOCKET",
            "/run/user/1000/poimen/daemon.sock".to_string()
        )
    );
}

#[test]
fn closing_never_orphans_live_panes_or_recycles_ids() {
    let mut topology = Topology::new(MachineId::local(), Default::default());
    let (ws, tab) = topology.ensure_default_target();
    let sibling = topology.allocate_tab(ws).unwrap();
    let session = SessionId::new(1);
    let loc = topology
        .allocate_pane(Some(ws), Some(tab), session)
        .unwrap();
    assert!(!topology.close_empty(ws, None));
    assert!(!topology.close_empty(ws, Some(tab)));
    assert!(topology.close_empty(ws, Some(sibling)));
    assert_eq!(topology.location_for_session(session), Some(loc));
    topology.close_pane(loc.pane);
    assert!(topology.close_empty(ws, Some(tab)));
    assert!(topology.workspaces()[&ws].is_empty());
    assert!(topology.close_empty(ws, None));
    let (new_ws, new_tab) = topology.ensure_default_target();
    assert!(new_ws > ws && new_tab.number() > sibling.number());
}
