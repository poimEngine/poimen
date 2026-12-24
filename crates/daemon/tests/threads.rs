//! Conversations in the durable store.
use poimen_daemon::{Store, ThreadError, state_db_path};
use poimen_domain::{
    session::SessionId,
    thread::{AgentEvent, Ending, ItemKind, MAX_TOOL_RESULT, ThreadChange, ThreadEvent},
    topology::MachineId,
};
use rusqlite::Connection;
use std::{fs, path::Path, path::PathBuf};
use uuid::Uuid;

const QUOTA: u64 = 1 << 30;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("thr-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
    fn db(&self) -> Connection {
        Connection::open(state_db_path(&self.0)).unwrap()
    }
    /// Whether any file of the store holds `text`.
    fn holds(&self, text: &str) -> bool {
        let dir = state_db_path(&self.0).parent().unwrap().to_owned();
        ["state.db", "state.db-wal", "state.db-shm"]
            .iter()
            .filter_map(|name| fs::read(dir.join(name)).ok())
            .any(|bytes| bytes.windows(text.len()).any(|w| w == text.as_bytes()))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(state_db_path(&self.0).parent().unwrap());
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn me() -> MachineId {
    MachineId::local()
}
fn thread(store: &mut Store, title: &str) -> Uuid {
    let uid = Uuid::now_v7();
    let ws = "w1".parse().unwrap();
    store
        .create_thread(&me(), ws, uid, title, Path::new("/work"))
        .unwrap();
    uid
}
/// A thread with an agent process and a turn in progress.
fn working(store: &mut Store, n: u64) -> (Uuid, Uuid) {
    let thread = thread(store, "a chat");
    let attempt = store
        .open_thread_attempt(thread, SessionId::new(n))
        .unwrap();
    store
        .begin_turn(&me(), thread, Uuid::now_v7(), "hello", QUOTA)
        .unwrap();
    (thread, attempt)
}
fn open(item: &str, kind: ItemKind) -> AgentEvent {
    AgentEvent::Open {
        item: item.into(),
        kind,
        of: None,
    }
}
fn text(item: &str, text: &str) -> AgentEvent {
    AgentEvent::Text {
        item: item.into(),
        text: text.into(),
    }
}
fn all(store: &Store, thread: Uuid, mut after: u64) -> Vec<ThreadEvent> {
    let mut events = Vec::new();
    loop {
        let page = store.thread_events(thread, after).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() < 64 * 1024 - 256);
        let Some(last) = page.last() else {
            return events;
        };
        after = last.seq;
        events.extend(page);
    }
}
fn said(events: &[ThreadEvent], name: &str) -> String {
    events
        .iter()
        .filter_map(|e| match &e.change {
            ThreadChange::ItemText { item, text } if item == name => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn frames_apply_once_and_in_order_across_restarts() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 7);
    let first = vec![
        AgentEvent::ProviderSession("provider-1".into()),
        open("m1", ItemKind::AgentMessage),
        text("m1", "one "),
    ];
    let apply = |s: &mut Store, seq, events| s.apply_agent_frame(&me(), attempt, seq, events);
    assert!(apply(&mut store, 1, first.clone()).unwrap());
    let before = all(&store, thread, 0);
    assert!(!apply(&mut store, 1, first.clone()).unwrap());
    assert!(matches!(
        apply(&mut store, 3, vec![text("m1", "three")]),
        Err(ThreadError::Gap { expected: 2 })
    ));
    // A bad event rejects its whole frame, and the frame can come again.
    let bad = vec![text("m1", "lost"), text("nobody", "x")];
    assert!(matches!(
        apply(&mut store, 2, bad),
        Err(ThreadError::Invalid)
    ));
    assert_eq!(all(&store, thread, 0), before);
    drop(store);

    let mut store = dir.open();
    assert!(!apply(&mut store, 1, first).unwrap());
    assert!(apply(&mut store, 2, vec![text("m1", "two")]).unwrap());
    assert!(apply(&mut store, 3, vec![]).unwrap());
    let done = vec![AgentEvent::EndTurn(Ending::Done)];
    assert!(apply(&mut store, 4, done).unwrap());
    let events = all(&store, thread, 0);
    assert_eq!(said(&events, "m1"), "one two");
    assert_eq!(said(&events, "user"), "hello");
    // No gaps, and the open item ended with its turn.
    assert!(events.iter().zip(1..).all(|(e, n)| e.seq == n));
    let close = ThreadChange::ItemClosed {
        item: "m1".into(),
        ending: Ending::Done,
    };
    assert_eq!(events[events.len() - 2].change, close);
    let state = store.thread_attempt(attempt).unwrap();
    assert_eq!(state.processed, 4);
    assert_eq!(state.provider_session.as_deref(), Some("provider-1"));
    assert_ne!(state.provider_session.unwrap(), thread.to_string());
}

#[test]
fn a_reader_continues_from_its_cursor_inside_a_message() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let mut full = String::new();
    let mut seen = String::new();
    let mut cursor = 0;
    for seq in 1..=60u64 {
        let part = format!("part {seq} é€😀\u{1}\n");
        let mut events = vec![text("m1", &part)];
        if seq == 1 {
            events.insert(0, open("m1", ItemKind::AgentMessage));
        }
        store
            .apply_agent_frame(&me(), attempt, seq, events)
            .unwrap();
        full += &part;
        // It reads now and then, always from where it stopped.
        if seq % 13 == 0 {
            let new = all(&store, thread, cursor);
            seen += &said(&new, "m1");
            cursor = new.last().unwrap().seq;
        }
    }
    seen += &said(&all(&store, thread, cursor), "m1");
    assert_eq!(seen, full);
    let end = store.thread(thread).unwrap().seq;
    assert!(store.thread_events(thread, end).unwrap().is_empty());
    assert!(matches!(
        store.thread_events(thread, end + 1),
        Err(ThreadError::CursorExpired)
    ));
}

#[test]
fn a_long_message_is_paged_and_a_long_tool_result_is_cut() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    // The worst case once escaped: every byte takes six.
    let long = "\u{1}".repeat(300_000) + &"é€😀 text\n".repeat(400_000);
    let result = "é".repeat(MAX_TOOL_RESULT) + "THE END";
    let events = vec![
        open("m1", ItemKind::AgentMessage),
        text("m1", &long),
        open("t1", ItemKind::ToolCall),
        AgentEvent::Open {
            item: "r1".into(),
            kind: ItemKind::ToolResult,
            of: Some("t1".into()),
        },
        text("r1", &result),
    ];
    store.apply_agent_frame(&me(), attempt, 1, events).unwrap();
    let events = all(&store, thread, 0);
    assert!(said(&events, "m1") == long);
    let kept = said(&events, "r1");
    assert!(kept.len() <= MAX_TOOL_RESULT && kept.ends_with("THE END"));
    let omitted = events.iter().find_map(|e| match e.change {
        ThreadChange::ItemOmitted { bytes, .. } => Some(bytes),
        _ => None,
    });
    assert_eq!(kept.len() as u64 + omitted.unwrap(), result.len() as u64);
    // A second part would go after the end that was kept.
    let more = vec![text("r1", "more")];
    let more = store.apply_agent_frame(&me(), attempt, 2, more);
    assert!(matches!(more, Err(ThreadError::Invalid)));
}

#[test]
fn a_thread_has_one_active_turn_and_one_live_process() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let again = store.begin_turn(&me(), thread, Uuid::now_v7(), "again", QUOTA);
    assert!(matches!(again, Err(ThreadError::Conflict)));
    let second = store.open_thread_attempt(thread, SessionId::new(2));
    assert!(matches!(second, Err(ThreadError::Conflict)));
    assert_eq!(
        store.thread(thread).unwrap().resource.status.phase,
        "working"
    );
    // Losing the process fails the turn, and the conversation goes on.
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    let status = store.thread(thread).unwrap().resource.status;
    assert_eq!((&*status.phase, &*status.reason), ("idle", "failed"));
    let late = store.apply_agent_frame(&me(), attempt, 1, vec![]);
    assert!(matches!(late, Err(ThreadError::Conflict)));
    let next = store
        .open_thread_attempt(thread, SessionId::new(2))
        .unwrap();
    assert_eq!(store.thread_attempt(next).unwrap().processed, 0);
    store
        .begin_turn(&me(), thread, Uuid::now_v7(), "again", QUOTA)
        .unwrap();
}

#[test]
fn a_full_quota_stops_new_turns_but_not_the_current_one() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let quota = store.threads_usage().unwrap() + 1_000;
    let events = vec![
        open("m1", ItemKind::AgentMessage),
        text("m1", &"x".repeat(5_000)),
    ];
    store.apply_agent_frame(&me(), attempt, 1, events).unwrap();
    assert!(store.threads_usage().unwrap() > quota);
    let events = vec![text("m1", "the end"), AgentEvent::EndTurn(Ending::Done)];
    store.apply_agent_frame(&me(), attempt, 2, events).unwrap();
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    drop(store);

    let mut store = dir.open();
    let other = self::thread(&mut store, "other");
    let turn = |s: &mut Store| s.begin_turn(&me(), other, Uuid::now_v7(), "hi", quota);
    assert!(matches!(turn(&mut store), Err(ThreadError::QuotaExceeded)));
    assert!(said(&all(&store, thread, 0), "m1").ends_with("the end"));
    store.delete_thread(&me(), thread).unwrap();
    turn(&mut store).unwrap();
}

#[test]
fn deleting_a_thread_leaves_no_text_in_the_files() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let (other, other_attempt) = working(&mut store, 2);
    store
        .rename_thread(&me(), thread, "FORGETFIRSTTITLE")
        .unwrap();
    store.rename_thread(&me(), thread, "FORGETTITLE").unwrap();
    // Both threads share pages, with rows of many sizes.
    for seq in 1..=400u64 {
        for (attempt, word) in [(attempt, "FORGETTEXT"), (other_attempt, "KEEPTEXT")] {
            let item = format!("{word}-{seq}");
            let body = word.repeat(1 + (seq * 37 % 900) as usize);
            let events = vec![open(&item, ItemKind::AgentMessage), text(&item, &body)];
            store
                .apply_agent_frame(&me(), attempt, seq, events)
                .unwrap();
        }
    }
    assert!(matches!(
        store.delete_thread(&me(), thread),
        Err(ThreadError::Conflict)
    ));
    let end = vec![AgentEvent::EndTurn(Ending::Done)];
    store.apply_agent_frame(&me(), attempt, 401, end).unwrap();
    // The process could still have text of this thread in its own log.
    assert!(store.delete_thread(&me(), thread).is_err());
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    assert!(dir.holds("FORGETTEXT") && dir.holds("FORGETTITLE"));
    let kept = all(&store, other, 0);

    store.delete_thread(&me(), thread).unwrap();
    assert!(!dir.holds("FORGET"));
    assert!(dir.holds("KEEPTEXT"));
    assert_eq!(all(&store, other, 0), kept);
    drop(store);
    let mut store = dir.open();
    assert!(matches!(store.thread(thread), Err(ThreadError::Missing)));
    store.delete_thread(&me(), thread).unwrap();
    assert!(!dir.holds("FORGET"));
    // Its UID never names another thread.
    let ws = "w1".parse().unwrap();
    let again = store.create_thread(&me(), ws, thread, "new", Path::new("/work"));
    assert!(matches!(again, Err(ThreadError::Conflict)));
    let missing = store.delete_thread(&me(), Uuid::now_v7());
    assert!(matches!(missing, Err(ThreadError::Missing)));
}

#[test]
fn a_deletion_interrupted_before_the_log_is_emptied_is_completed() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let gone = thread(&mut store, "FORGETTITLE");
    // A reader with an open snapshot keeps the log in use.
    let reader = dir.db();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM threads;")
        .unwrap();
    assert!(matches!(
        store.delete_thread(&me(), gone),
        Err(ThreadError::Busy)
    ));
    assert!(dir.holds("FORGETTITLE"));
    // What a daemon killed now would leave.
    let state = state_db_path(&dir.0);
    let log = state.with_extension("db-wal");
    let killed = (fs::read(&state).unwrap(), fs::read(&log).unwrap());
    drop(reader);
    store.delete_thread(&me(), gone).unwrap();
    assert!(!dir.holds("FORGETTITLE"));
    drop(store);
    fs::write(&state, killed.0).unwrap();
    fs::write(&log, killed.1).unwrap();
    assert!(dir.holds("FORGETTITLE"));
    let store = dir.open();
    assert!(!dir.holds("FORGETTITLE"));
    assert!(matches!(store.thread(gone), Err(ThreadError::Missing)));
}

/// Applies frames until its parent kills it. Alone, it does nothing.
#[test]
fn killed_writer() {
    let Some(dir) = std::env::var_os("POIMEN_TEST_THREAD_DIR") else {
        return;
    };
    let attempt = std::env::var("POIMEN_TEST_THREAD_ATTEMPT").unwrap();
    let attempt = attempt.parse().unwrap();
    let mut store = Store::open(Path::new(&dir)).unwrap();
    for seq in store.thread_attempt(attempt).unwrap().processed + 1.. {
        let events = vec![text("m1", &format!("{seq} ")), text("m1", "and ")];
        let new = store.apply_agent_frame(&me(), attempt, seq, events);
        assert!(new.unwrap());
    }
}

#[test]
fn a_killed_daemon_never_leaves_half_a_frame() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let first = vec![open("m1", ItemKind::AgentMessage)];
    store.apply_agent_frame(&me(), attempt, 1, first).unwrap();
    drop(store);
    let mut last = 1;
    for round in 0..8 {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_writer"])
            .env("POIMEN_TEST_THREAD_DIR", &dir.0)
            .env("POIMEN_TEST_THREAD_ATTEMPT", attempt.to_string())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Only once it wrote something in this round.
        let db = dir.db();
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let applied = || -> u64 {
            let sql = "SELECT processed FROM thread_attempts";
            db.query_row(sql, [], |r| r.get(0)).unwrap_or(0)
        };
        while applied() <= last && std::time::Instant::now() < limit {
            std::thread::sleep(std::time::Duration::from_millis(2 + round));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        drop(db);
        let store = dir.open();
        let processed = store.thread_attempt(attempt).unwrap().processed;
        assert!(processed > last, "round {round}");
        last = processed;
        let expected: String = (2..=processed).map(|n| format!("{n} and ")).collect();
        assert_eq!(said(&all(&store, thread, 0), "m1"), expected);
    }
}

#[test]
fn no_text_reaches_the_resources_or_the_event_log() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    store.rename_thread(&me(), thread, "PRIVATE").unwrap();
    let events = vec![
        AgentEvent::ProviderSession("PRIVATE".into()),
        open("PRIVATE", ItemKind::AgentMessage),
        text("PRIVATE", "PRIVATE"),
        AgentEvent::EndTurn(Ending::Done),
    ];
    store.apply_agent_frame(&me(), attempt, 1, events).unwrap();
    let count = |sql: &str| -> u32 { dir.db().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM threads WHERE title='PRIVATE'"),
        1
    );
    for (table, columns) in [
        ("event_log", "body||row_key"),
        ("resources", "document"),
        ("changes", "coalesce(before_doc,'')||coalesce(after_doc,'')"),
    ] {
        let of = |word| {
            count(&format!(
                "SELECT count(*) FROM {table} WHERE instr({columns},'{word}')>0"
            ))
        };
        assert_eq!((of("PRIVATE"), of("/work")), (0, 0), "{table}");
        assert!(of("Turn") > 0, "{table}");
    }
    // Rebuilding the resources from the log leaves the conversation as it was.
    let before = (store.thread(thread).unwrap(), all(&store, thread, 0));
    store.rebuild_projection().unwrap();
    let after = (store.thread(thread).unwrap(), all(&store, thread, 0));
    assert_eq!(after, before);
}

#[test]
fn a_database_from_before_threads_gets_them_and_keeps_its_rows() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let old = store
        .create_resource(
            "Task".into(),
            me(),
            "w1".parse().unwrap(),
            "old".into(),
            Default::default(),
        )
        .unwrap();
    drop(store);
    dir.db()
        .execute_batch(
            "DROP TABLE thread_events; DROP TABLE thread_items; DROP TABLE thread_attempts;
             DROP TABLE threads; DROP INDEX one_active_turn;",
        )
        .unwrap();
    let mut store = dir.open();
    assert_eq!(store.resource(old.uid).unwrap(), old);
    let (thread, _) = working(&mut store, 1);
    assert_eq!(said(&all(&store, thread, 0), "user"), "hello");
}
