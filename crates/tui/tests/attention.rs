//! Unseen attention shared between clients (#71).
use poimen_domain::session::SessionId;
use poimen_protocol::StateInfo;
use poimen_tui::activity::{ActivityTracker, AgentActivity};
use std::time::Instant;

fn waiting(t: &mut ActivityTracker, id: SessionId, focused: bool) -> AgentActivity {
    t.observe(id, &StateInfo::Running, None, true, focused, Instant::now())
}

#[test]
fn an_agent_that_starts_waiting_is_news_once() {
    let mut t = ActivityTracker::default();
    let id = SessionId::new(1);
    assert_eq!(waiting(&mut t, id, false), AgentActivity::Waiting);
    assert!(t.unseen_sessions().contains(&id));
    assert_eq!(t.take_entered(), [id]);
    // Still waiting is not new.
    waiting(&mut t, id, false);
    assert!(t.take_entered().is_empty());
    assert_eq!(t.next_attention_session(None), Some(id));
}

#[test]
fn a_look_from_another_client_clears_it_but_an_older_one_does_not() {
    let mut t = ActivityTracker::default();
    let id = SessionId::new(1);
    waiting(&mut t, id, false);
    // A look from long before it started waiting was at something else.
    assert!(!t.apply_seen(id, 1));
    assert!(t.unseen_sessions().contains(&id));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // A look a moment before this client noticed counts: the other client noticed first.
    assert!(t.apply_seen(id, now - 1_000));
    assert!(t.unseen_sessions().is_empty());
    // This client did not look, so it tells the daemon nothing.
    assert!(t.take_seen_here().is_empty());
}

#[test]
fn looking_here_is_told_to_the_daemon_once() {
    let mut t = ActivityTracker::default();
    let (a, b) = (SessionId::new(1), SessionId::new(2));
    waiting(&mut t, a, false);
    waiting(&mut t, b, false);
    // Focusing a waiting terminal is a look, and so is jumping to it.
    waiting(&mut t, a, true);
    t.mark_seen(b);
    t.mark_seen(b);
    assert_eq!(t.take_seen_here(), [a, b]);
    assert!(t.take_seen_here().is_empty());
    assert_eq!(t.unseen_count(), 0);
    // A terminal that never needed attention is not reported as seen.
    t.mark_seen(SessionId::new(3));
    assert!(t.take_seen_here().is_empty());
}
