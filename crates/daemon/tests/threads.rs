//! Conversations in the durable store.
use poimen_daemon::{Store, ThreadError, state_db_path};
use poimen_domain::{
    session::SessionId,
    thread::{
        AgentEvent, Ask, Choice, ChoiceKind, Ending, ItemKind, MAX_TOOL_RESULT, ThreadChange,
        ThreadEvent,
    },
    topology::MachineId,
};
use poimen_protocol::v2::threads::{RequestAnswer, SentMessage};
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
        .create_thread(&me(), ws, uid, title, Path::new("/work"), None, None)
        .unwrap();
    uid
}
/// A thread with an agent process and a turn in progress.
fn working(store: &mut Store, n: u64) -> (Uuid, Uuid) {
    let thread = thread(store, "a chat");
    let attempt = store
        .open_thread_attempt(thread, SessionId::new(n), None)
        .unwrap();
    store
        .send_to_thread(
            &me(),
            thread,
            Uuid::now_v7(),
            "hello",
            Some("fake"),
            true,
            QUOTA,
        )
        .unwrap();
    (thread, attempt)
}
fn send(
    store: &mut Store,
    thread: Uuid,
    uid: Uuid,
    text: &str,
) -> Result<(SentMessage, bool), ThreadError> {
    store.send_to_thread(&me(), thread, uid, text, None, true, QUOTA)
}
fn waiting(store: &Store, thread: Uuid) -> Vec<String> {
    let queue = store.thread_queue(thread, 0).unwrap().messages.into_iter();
    queue.map(|m| m.text).collect()
}
fn finish(store: &mut Store, attempt: Uuid, seq: u64, ending: Ending) {
    let end = vec![AgentEvent::EndTurn(ending)];
    store
        .apply_agent_frame(&me(), attempt, seq, end, None)
        .unwrap();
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
fn ask(item: &str, detail: &str) -> AgentEvent {
    let choice = |id: &str, kind| Choice {
        id: id.into(),
        name: id.into(),
        kind,
    };
    let options = vec![
        choice("never", ChoiceKind::RejectAlways),
        choice("yes", ChoiceKind::AllowOnce),
        choice("no", ChoiceKind::RejectOnce),
    ];
    AgentEvent::Ask {
        item: item.into(),
        of: None,
        ask: Ask::Permission {
            title: detail.into(),
            detail: detail.into(),
            omitted: 0,
            options,
        },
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
    let apply = |s: &mut Store, seq, events| s.apply_agent_frame(&me(), attempt, seq, events, None);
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
            .apply_agent_frame(&me(), attempt, seq, events, None)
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
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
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
    let more = store.apply_agent_frame(&me(), attempt, 2, more, None);
    assert!(matches!(more, Err(ThreadError::Invalid)));
}

#[test]
fn a_thread_has_one_active_turn_and_one_live_process() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    assert!(!send(&mut store, thread, Uuid::now_v7(), "again").unwrap().1);
    let waiting = store.thread(thread).unwrap();
    assert_eq!((waiting.queued, waiting.paused), (1, false));
    let second = store.open_thread_attempt(thread, SessionId::new(2), None);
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
    let late = store.apply_agent_frame(&me(), attempt, 1, vec![], None);
    assert!(matches!(late, Err(ThreadError::Conflict)));
    let next = store
        .open_thread_attempt(thread, SessionId::new(2), None)
        .unwrap();
    assert_eq!(store.thread_attempt(next).unwrap().processed, 0);
    store
        .send_to_thread(
            &me(),
            thread,
            Uuid::now_v7(),
            "again",
            Some("fake"),
            true,
            QUOTA,
        )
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
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
    assert!(store.threads_usage().unwrap() > quota);
    let events = vec![text("m1", "the end"), AgentEvent::EndTurn(Ending::Done)];
    store
        .apply_agent_frame(&me(), attempt, 2, events, None)
        .unwrap();
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    drop(store);

    let mut store = dir.open();
    let other = self::thread(&mut store, "other");
    let turn = |s: &mut Store| {
        s.send_to_thread(
            &me(),
            other,
            Uuid::now_v7(),
            "hi",
            Some("fake"),
            true,
            quota,
        )
    };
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
                .apply_agent_frame(&me(), attempt, seq, events, None)
                .unwrap();
        }
    }
    assert!(matches!(
        store.delete_thread(&me(), thread),
        Err(ThreadError::Conflict)
    ));
    let end = vec![
        ask("last", "FORGETCOMMAND"),
        AgentEvent::EndTurn(Ending::Done),
    ];
    store
        .apply_agent_frame(&me(), attempt, 401, end, None)
        .unwrap();
    // The process could still have text of this thread in its own log.
    assert!(store.delete_thread(&me(), thread).is_err());
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    assert!(
        ["TEXT", "TITLE", "COMMAND"]
            .iter()
            .all(|w| dir.holds(&format!("FORGET{w}")))
    );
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
    let again = store.create_thread(&me(), ws, thread, "new", Path::new("/work"), None, None);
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
        let new = store.apply_agent_frame(&me(), attempt, seq, events, None);
        assert!(new.unwrap());
    }
}

#[test]
fn a_killed_daemon_never_leaves_half_a_frame() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let first = vec![open("m1", ItemKind::AgentMessage)];
    store
        .apply_agent_frame(&me(), attempt, 1, first, None)
        .unwrap();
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
        ask("PRIVATE-ask", "PRIVATE"),
        AgentEvent::EndTurn(Ending::Done),
    ];
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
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
            "DROP TABLE thread_requests; DROP TABLE thread_messages; DROP TABLE thread_queues;
             DROP TABLE thread_events; DROP TABLE thread_items; DROP TABLE thread_connections;
             DROP TABLE thread_attempts;
             DROP TABLE threads; DROP INDEX one_unfinished_turn;",
        )
        .unwrap();
    // The index of the first version, which knew one phase less.
    dir.db()
        .execute_batch(
            "CREATE UNIQUE INDEX one_active_turn ON resources(target)
             WHERE kind='Turn' AND phase='working'
             AND json_extract(spec,'$.poimen_thread')='v1';",
        )
        .unwrap();
    let mut store = dir.open();
    let old_index = "SELECT count(*) FROM sqlite_master WHERE name='one_active_turn'";
    let left: u32 = dir.db().query_row(old_index, [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
    assert_eq!(store.resource(old.uid).unwrap(), old);
    let (thread, _) = working(&mut store, 1);
    assert_eq!(said(&all(&store, thread, 0), "user"), "hello");
}

#[test]
fn a_queue_is_edited_only_by_who_saw_it_and_survives_a_restart() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let ids = [(); 4].map(|_| Uuid::now_v7());
    for (n, uid) in ids.into_iter().enumerate() {
        let (sent, now) = send(&mut store, thread, uid, &format!("SECRET{n}")).unwrap();
        assert_eq!((&*sent.state, sent.ahead, now), ("queued", n as u32, false));
    }
    let edit =
        |s: &mut Store, version, text| s.edit_message(&me(), thread, ids[1], version, text, QUOTA);
    assert_eq!(edit(&mut store, 1, "SECRETnew").unwrap().version, 2);
    // The reply was lost, and then another client comes late.
    assert_eq!(edit(&mut store, 1, "SECRETnew").unwrap().version, 2);
    let late = edit(&mut store, 1, "SECREThidden");
    assert!(matches!(late, Err(ThreadError::Conflict)));
    // The original order is still the same one.
    assert!(!send(&mut store, thread, ids[1], "SECRET1").unwrap().1);
    let seen = store.thread_queue(thread, 0).unwrap().version;
    for _ in 0..2 {
        let removed = store.remove_message(&me(), thread, ids[0]).unwrap();
        assert_eq!(removed.state, "removed");
    }
    assert_eq!(
        send(&mut store, thread, ids[0], "SECRET0").unwrap().0.state,
        "removed"
    );
    let clear = store.clear_queue(&me(), thread, seen);
    assert!(matches!(clear, Err(ThreadError::Conflict)));
    drop(store);

    let mut store = dir.open();
    assert_eq!(waiting(&store, thread), ["SECRETnew", "SECRET2", "SECRET3"]);
    finish(&mut store, attempt, 1, Ending::Done);
    // Whoever comes before the next one starts does not overtake it.
    let hasty = Uuid::now_v7();
    assert!(!send(&mut store, thread, hasty, "SECRET4").unwrap().1);
    let next = store.next_message(&me(), thread, QUOTA).unwrap();
    assert_eq!(next.as_deref(), Some("SECRETnew"));
    // Only the turn in progress can be corrected.
    let correct = |s: &mut Store, turn| {
        s.correct_turn(
            &me(),
            thread,
            turn,
            Uuid::now_v7(),
            "SECRETfix",
            QUOTA,
            None,
        )
    };
    assert!(matches!(
        correct(&mut store, ids[2]),
        Err(ThreadError::Conflict)
    ));
    assert_eq!(correct(&mut store, ids[1]).unwrap().state, "delivering");
    assert!(store.next_message(&me(), thread, QUOTA).unwrap().is_none());
    let started = store.remove_message(&me(), thread, ids[1]);
    assert!(matches!(started, Err(ThreadError::Conflict)));
    assert!(matches!(
        edit(&mut store, 2, "x"),
        Err(ThreadError::Conflict)
    ));
    let seen = store.thread_queue(thread, 0).unwrap().version;
    store.clear_queue(&me(), thread, seen).unwrap();
    store.clear_queue(&me(), thread, seen).unwrap();
    assert!(waiting(&store, thread).is_empty());
    // Only the text of the turns still counts, and none of it is a resource.
    let bytes = store.thread(thread).unwrap().bytes;
    let count = |sql: &str| -> u64 { dir.db().query_row(sql, [], |r| r.get(0)).unwrap() };
    let kept = "SELECT sum(length(CAST(change AS BLOB))+160) FROM thread_events";
    assert_eq!(bytes, count(kept));
    assert_eq!(
        count("SELECT count(*) FROM event_log WHERE instr(body,'SECRET')>0"),
        0
    );
    finish(&mut store, attempt, 2, Ending::Done);
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    store.delete_thread(&me(), thread).unwrap();
    assert!(!dir.holds("SECRET"));
}

#[test]
fn a_paused_queue_waits_for_who_saw_the_pause() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let first = store.active_turn(thread).unwrap().unwrap();
    send(&mut store, thread, Uuid::now_v7(), "a").unwrap();
    let before = store.thread_queue(thread, 0).unwrap().version;
    let sent = store
        .cancel_turn(&me(), thread, first, false, None)
        .unwrap();
    assert_eq!(sent.state, "cancel_pending");
    let info = store.thread(thread).unwrap();
    assert_eq!(info.resource.status.phase, "cancel_pending");
    let correct =
        |s: &mut Store, turn| s.correct_turn(&me(), thread, turn, Uuid::now_v7(), "x", QUOTA, None);
    assert!(matches!(
        correct(&mut store, first),
        Err(ThreadError::Conflict)
    ));
    // It had already finished: the user still asked to stop.
    finish(&mut store, attempt, 1, Ending::Done);
    let again = store
        .cancel_turn(&me(), thread, first, false, None)
        .unwrap();
    assert_eq!(again.state, "done");
    assert!(store.next_message(&me(), thread, QUOTA).unwrap().is_none());
    let queue = store.thread_queue(thread, 0).unwrap();
    assert!(queue.paused);
    let resume = |s: &mut Store, version, quota| s.resume_queue(&me(), thread, version, quota);
    let old = resume(&mut store, before, QUOTA);
    assert!(matches!(old, Err(ThreadError::Conflict)));
    let full = resume(&mut store, queue.version, 1);
    assert!(matches!(full, Err(ThreadError::QuotaExceeded)));
    resume(&mut store, queue.version, QUOTA).unwrap();
    resume(&mut store, queue.version, QUOTA).unwrap();
    // Without space nothing starts, and it does not try again on its own.
    assert!(store.next_message(&me(), thread, 1).unwrap().is_none());
    assert!(store.next_message(&me(), thread, QUOTA).unwrap().is_none());
    // Everything that waits stops at a restart.
    let version = store.thread_queue(thread, 0).unwrap().version;
    resume(&mut store, version, QUOTA).unwrap();
    store.pause_queues(&me()).unwrap();
    assert!(store.thread(thread).unwrap().paused);
    // Emptying it is also a way out.
    let version = store.thread_queue(thread, 0).unwrap().version;
    store.clear_queue(&me(), thread, version).unwrap();
    assert!(!store.thread(thread).unwrap().paused);
}

#[test]
fn a_full_queue_is_read_in_pages() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, _) = working(&mut store, 1);
    let text = "x".repeat(20 * 1024);
    for _ in 0..50 {
        send(&mut store, thread, Uuid::now_v7(), &text).unwrap();
    }
    let more = send(&mut store, thread, Uuid::now_v7(), "x");
    assert!(matches!(more, Err(ThreadError::QueueFull)));
    let (mut after, mut places) = (0, vec![]);
    loop {
        let page = store.thread_queue(thread, after).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() < 64 * 1024 - 128);
        places.extend(page.messages.iter().map(|m| m.place));
        let Some(next) = page.next else { break };
        after = next;
    }
    assert!(places.len() == 50 && places.is_sorted());
    // The longest message still fits one page.
    let other = self::thread(&mut store, "other");
    let long = "\u{1}".repeat(10 * 1024 - 1);
    let sent = store.send_to_thread(&me(), other, Uuid::now_v7(), &long, Some("v"), false, QUOTA);
    assert_eq!(sent.unwrap().0.state, "queued");
    assert_eq!(waiting(&store, other), [long]);
}

#[test]
fn an_answer_is_saved_once_and_survives_a_restart() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let before = store.thread(thread).unwrap();
    let events = vec![ask("a", "one"), ask("b", "two"), ask("c", "three")];
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
    let asked = store.thread(thread).unwrap();
    assert_eq!(asked.requests, 3);
    // Whoever watches the resources finds out.
    assert!(asked.resource.resource_version > before.resource.resource_version);
    let list = |store: &Store, resolved| store.thread_requests(None, resolved, 0).unwrap().requests;
    let all = list(&store, false);
    let id = Uuid::now_v7();
    let say = |store: &mut Store, n: usize, id, answer: &RequestAnswer, waits: bool| {
        let state = |_: &_| waits.then(|| "state".into());
        store.answer_request(&me(), thread, all[n].request, id, answer, "me", state)
    };
    let option = |id: &str| RequestAnswer::Option { id: id.into() };
    // Nobody would get it.
    let gone = say(&mut store, 0, id, &option("yes"), false);
    assert!(matches!(gone, Err(ThreadError::Conflict)));
    let (first, new) = say(&mut store, 0, id, &option("yes"), true).unwrap();
    assert!(new && first.state == "answered");
    drop(store);
    let mut store = dir.open();
    // The same order, also when the agent is gone.
    let again = say(&mut store, 0, id, &option("yes"), false).unwrap();
    assert_eq!(again, (first.clone(), false));
    for (id, answer) in [(id, option("no")), (Uuid::now_v7(), option("yes"))] {
        let other = say(&mut store, 0, id, &answer, true);
        assert!(
            matches!(other, Err(ThreadError::Answered(d)) if Some(&d) == first.decision.as_ref())
        );
    }
    // A rejection never becomes one that the agent remembers.
    let (no, _) = say(&mut store, 1, Uuid::now_v7(), &RequestAnswer::Reject, true).unwrap();
    assert_eq!(no.decision.unwrap().option.as_deref(), Some("no"));
    assert_eq!(list(&store, false), all[2..]);
    // Its turn ends well without it, and it does not look approved.
    finish(&mut store, attempt, 2, Ending::Done);
    let late = say(&mut store, 2, Uuid::now_v7(), &option("yes"), true);
    assert!(matches!(late, Err(ThreadError::Conflict)));
    let states: Vec<_> = list(&store, true).into_iter().map(|r| r.state).collect();
    assert_eq!(states, ["answered", "answered", "cancelled"]);
    let after = all[1].place;
    let rest = store.thread_requests(Some(thread), true, after).unwrap();
    assert_eq!(rest.requests.len(), 1);
    let ends: Vec<_> = self::all(&store, thread, 0)
        .into_iter()
        .filter_map(|e| match e.change {
            ThreadChange::ItemClosed { item, ending } if item != "user" => Some(ending),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [Ending::Done, Ending::Failed, Ending::Cancelled]);
    assert_eq!(store.thread(thread).unwrap().requests, 0);
}

#[test]
fn long_requests_are_read_in_pages() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (_, attempt) = working(&mut store, 1);
    let long = "x".repeat(20 * 1024);
    let events = (0..5).map(|n| ask(&format!("a{n}"), &long)).collect();
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
    let (mut seen, mut after) = (0, 0);
    loop {
        let page = store.thread_requests(None, false, after).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() < 64 * 1024);
        assert!(page.requests.iter().all(|r| r.place > after));
        seen += page.requests.len();
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(seen, 5);
}

#[test]
fn an_answer_is_unconfirmed_when_the_agent_is_lost_without_a_proof() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let say = |item: &str| AgentEvent::Text {
        item: item.into(),
        text: "x".into(),
    };
    let close = |item: &str| AgentEvent::Close {
        item: item.into(),
        ending: Ending::Done,
    };
    for (n, after, state) in [
        // It could have said this before it read the answer.
        (1, vec![say("words")], "unconfirmed"),
        (2, vec![close("tool:b")], "unconfirmed"),
        (3, vec![close("tool:a")], "answered"),
        (4, vec![AgentEvent::EndTurn(Ending::Failed)], "answered"),
    ] {
        let (thread, attempt) = working(&mut store, n);
        let AgentEvent::Ask { item, ask, .. } = ask("ask", "rm") else {
            panic!()
        };
        let of = Some("tool:a".into());
        let events = vec![
            open("words", ItemKind::AgentMessage),
            open("tool:a", ItemKind::ToolCall),
            open("tool:b", ItemKind::ToolCall),
            AgentEvent::Ask { item, of, ask },
        ];
        store
            .apply_agent_frame(&me(), attempt, 1, events, None)
            .unwrap();
        let request = store.thread_requests(Some(thread), false, 0).unwrap();
        let (request, id) = (request.requests[0].request, Uuid::now_v7());
        let answer = RequestAnswer::Reject;
        let decide = |store: &mut Store, id| {
            let state = |_: &_| Some("state".into());
            store.answer_request(&me(), thread, request, id, &answer, "me", state)
        };
        let (first, _) = decide(&mut store, id).unwrap();
        store
            .apply_agent_frame(&me(), attempt, 2, after, None)
            .unwrap();
        store.interrupt_thread(&me(), thread, vec![]).unwrap();
        // It stays decided, and nobody decides again.
        let (now, new) = decide(&mut store, id).unwrap();
        assert_eq!((&*now.state, new), (state, false), "{n}");
        assert_eq!(now.decision, first.decision);
        let other = decide(&mut store, Uuid::now_v7());
        assert!(matches!(other, Err(ThreadError::Answered(_))));
    }
}

#[test]
fn an_interruption_cancels_requests_before_the_agent_confirms_it() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let turn = store.active_turn(thread).unwrap().unwrap();
    store
        .apply_agent_frame(&me(), attempt, 1, vec![ask("a", "one")], Some("state"))
        .unwrap();
    let asked = store.thread_requests(None, false, 0).unwrap().requests;
    let (from, seq, state) = store.saved_connection(thread).unwrap().unwrap();
    assert_eq!((from, seq, &*state), (attempt, 1, "state"));
    let order = Some("order");
    store
        .cancel_turn(&me(), thread, turn, false, order)
        .unwrap();
    assert_eq!(store.active_turn(thread).unwrap(), Some(turn));
    // A new daemon repeats the order, and not the message.
    let (_, _, state) = store.saved_connection(thread).unwrap().unwrap();
    assert_eq!(Some(&*state), order);
    assert_eq!(store.active_message(thread).unwrap(), None);
    let id = Uuid::now_v7();
    let answer = RequestAnswer::Reject;
    let state = |_: &_| Some("state".into());
    let late = store.answer_request(&me(), thread, asked[0].request, id, &answer, "me", state);
    assert!(matches!(late, Err(ThreadError::Conflict)));
}

#[test]
fn an_agent_that_is_gone_leaves_nothing_of_its_connection() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let left = || -> u32 {
        let count = "SELECT count(*) FROM thread_connections";
        dir.db().query_row(count, [], |r| r.get(0)).unwrap()
    };
    store
        .apply_agent_frame(&me(), attempt, 1, vec![ask("a", "one")], Some("state"))
        .unwrap();
    assert_eq!(left(), 1);
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    assert_eq!(left(), 0);
}

#[test]
fn usage_is_kept_per_turn_and_never_counted_twice() {
    use poimen_domain::thread::Usage;
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 9);
    let window = Usage {
        model: Some("MODEL-P68".into()),
        context_used: Some(15),
        context_size: Some(1000),
        session_cost: Some("0.1".into()),
        currency: Some("USD".into()),
        ..Usage::default()
    };
    let tokens = Usage {
        input_tokens: Some(20),
        output_tokens: Some(10),
        thought_tokens: Some(1),
        total_tokens: Some(31),
        ..Usage::default()
    };
    let apply = |s: &mut Store, seq, events| s.apply_agent_frame(&me(), attempt, seq, events, None);
    apply(&mut store, 1, vec![AgentEvent::Usage(window.clone())]).unwrap();
    apply(&mut store, 2, vec![AgentEvent::Usage(tokens.clone())]).unwrap();
    // A frame that comes again, and the same report in a new frame after a recovery.
    assert!(!apply(&mut store, 2, vec![AgentEvent::Usage(tokens.clone())]).unwrap());
    apply(&mut store, 3, vec![AgentEvent::Usage(tokens.clone())]).unwrap();
    finish(&mut store, attempt, 4, Ending::Done);

    // The second turn does not report thought tokens and the session costs more.
    assert!(send(&mut store, thread, Uuid::now_v7(), "again").unwrap().1);
    let later = Usage {
        model: Some("MODEL-P68".into()),
        input_tokens: Some(5),
        output_tokens: Some(5),
        total_tokens: Some(10),
        session_cost: Some("0.3".into()),
        currency: Some("USD".into()),
        ..Usage::default()
    };
    apply(&mut store, 5, vec![AgentEvent::Usage(later)]).unwrap();
    finish(&mut store, attempt, 6, Ending::Done);

    let usage = store.thread_usage(thread).unwrap();
    assert_eq!(usage.turns.len(), 2);
    let first = &usage.turns[0].usage;
    assert_eq!(
        (first.input_tokens, first.context_used),
        (Some(20), Some(15))
    );
    assert_eq!(first.model.as_deref(), Some("MODEL-P68"));
    assert_eq!(usage.turns[0].vendor.as_deref(), Some("fake"));
    let [total] = &usage.totals[..] else {
        panic!("{:?}", usage.totals)
    };
    assert_eq!(total.turns, 2);
    assert_eq!(total.usage.input_tokens, Some(25));
    assert_eq!(total.usage.total_tokens, Some(41));
    // One turn did not say it: unknown, not 1.
    assert_eq!(total.usage.thought_tokens, None);
    // The windows are never added up; the cost is the last of the session.
    assert_eq!(total.usage.context_used, None);
    assert_eq!(total.usage.session_cost.as_deref(), Some("0.3"));
    assert_eq!(total.usage.currency.as_deref(), Some("USD"));

    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    store.delete_thread(&me(), thread).unwrap();
    assert!(store.thread_usage(thread).is_err());
    assert!(!dir.holds("MODEL-P68"), "the usage rows go with the thread");
}

#[test]
fn a_fork_keeps_its_origin_and_the_next_process_knows_how_to_begin() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 11);
    let events = vec![
        AgentEvent::ProviderSession("provider-9".into()),
        open("m1", ItemKind::AgentMessage),
        text("m1", "answer one"),
    ];
    store
        .apply_agent_frame(&me(), attempt, 1, events, None)
        .unwrap();
    finish(&mut store, attempt, 2, Ending::Done);
    let turn = store.thread_events(thread, 0).unwrap()[0].turn;

    // Its own next process resumes, with a summary in case it cannot.
    let next = store.continuation(thread).unwrap();
    assert_eq!(next.resume.as_deref(), Some("provider-9"));
    let summary = next.summary.unwrap();
    assert!(summary.contains("User: hello") && summary.contains("Agent: answer one"));

    let cwd = Path::new("/tmp");
    let fork = Uuid::now_v7();
    let record = store
        .fork_thread(&me(), thread, fork, Some(turn), "f", cwd)
        .unwrap();
    assert_eq!(record.origin.as_ref().unwrap().thread, thread);
    assert_eq!(record.vendor.as_deref(), Some("fake"));
    // The same request again is the same fork; another source is a conflict.
    assert_eq!(
        store
            .fork_thread(&me(), thread, fork, Some(turn), "f", cwd)
            .unwrap()
            .origin,
        record.origin
    );
    let (other, _) = working(&mut store, 12);
    assert!(matches!(
        store.fork_thread(&me(), other, fork, None, "f", cwd),
        Err(ThreadError::Conflict)
    ));
    // Only a turn of the source that is over.
    assert!(matches!(
        store.fork_thread(&me(), other, Uuid::now_v7(), Some(turn), "f", cwd),
        Err(ThreadError::Invalid)
    ));
    // The fork begins as a copy of the provider session of its source.
    let next = store.continuation(fork).unwrap();
    assert_eq!(
        (next.resume, next.fork.as_deref()),
        (None, Some("provider-9"))
    );
    assert!(next.summary.unwrap().contains("answer one"));
}

#[test]
fn a_failed_checkpoint_is_kept_and_told_in_the_turn_without_ending_it() {
    use poimen_protocol::v2::threads::TurnCheckpoint;
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, _attempt) = working(&mut store, 13);
    let turn = store.active_turn(thread).unwrap().unwrap();
    let point = TurnCheckpoint {
        turn,
        edge: "start".into(),
        state: "failed".into(),
        refname: None,
        commit: None,
        detail: Some("Git failed".into()),
        at_ms: 1,
    };
    store.record_checkpoint(thread, turn, &point).unwrap();
    // Recording it again replaces it.
    store.record_checkpoint(thread, turn, &point).unwrap();
    assert_eq!(store.thread_checkpoints(thread).unwrap(), [point]);
    store
        .notice(&me(), thread, "checkpoint", "No checkpoint at the start")
        .unwrap();
    let events = all(&store, thread, 0);
    assert!(events.iter().any(|e| matches!(
        &e.change,
        ThreadChange::ItemOpened {
            kind: ItemKind::Notice,
            ..
        }
    )));
    assert_eq!(said(&events, "checkpoint"), "No checkpoint at the start");
    // The turn goes on.
    assert_eq!(store.active_turn(thread).unwrap(), Some(turn));
}

#[test]
fn a_usage_limit_goes_on_once_only_with_a_time_and_the_operator() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 21);
    let turn = store.active_turn(thread).unwrap().unwrap();
    let limit = |at| vec![AgentEvent::Limit { resets_at_ms: at }];
    // Claude names the kind of error but not the time: never scheduled.
    store
        .apply_agent_frame(&me(), attempt, 1, limit(None), None)
        .unwrap();
    assert!(matches!(
        store.schedule_after_limit(thread, "go on", 0),
        Err(ThreadError::Invalid)
    ));
    // Told again with a time, for the same turn.
    store
        .apply_agent_frame(&me(), attempt, 2, limit(Some(5_000)), None)
        .unwrap();
    // A time that has already come is not a reason to wait.
    assert!(matches!(
        store.schedule_after_limit(thread, "go on", 6_000),
        Err(ThreadError::Invalid)
    ));
    let scheduled = store.schedule_after_limit(thread, "go on", 1_000).unwrap();
    assert_eq!(
        (scheduled.state.as_str(), scheduled.message.as_deref()),
        ("scheduled", Some("go on"))
    );
    // The same again is the same; another text is a conflict.
    assert_eq!(
        store.schedule_after_limit(thread, "go on", 1_000).unwrap(),
        scheduled
    );
    assert!(matches!(
        store.schedule_after_limit(thread, "other", 1_000),
        Err(ThreadError::Conflict)
    ));
    // A second notice of that turn keeps it scheduled.
    store
        .apply_agent_frame(&me(), attempt, 3, limit(Some(5_000)), None)
        .unwrap();
    assert_eq!(
        store.thread_limit(thread).unwrap().unwrap().state,
        "scheduled"
    );
    assert!(store.due_continuations(4_999).unwrap().is_empty());
    assert_eq!(store.due_continuations(5_000).unwrap().len(), 1);
    assert!(store.continued_after_limit(thread, turn).unwrap());
    assert!(
        !store.continued_after_limit(thread, turn).unwrap(),
        "it went on twice"
    );
    assert!(store.due_continuations(9_000).unwrap().is_empty());
    finish(&mut store, attempt, 4, Ending::Failed);
    assert!(store.thread(thread).unwrap().limit.is_none());

    // A cancelled one never goes.
    let (other, attempt) = working(&mut store, 22);
    store
        .apply_agent_frame(&me(), attempt, 1, limit(Some(5_000)), None)
        .unwrap();
    store.schedule_after_limit(other, "go on", 1_000).unwrap();
    store.cancel_continuation(other).unwrap();
    assert!(store.due_continuations(9_000).unwrap().is_empty());
}

/// Each process reports the running cost of its provider session.
fn cost_after_reopening(first: Option<&str>, second: Option<&str>) -> String {
    use poimen_domain::thread::Usage;
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, one) = working(&mut store, 1);
    let report = |store: &mut Store, attempt, session: Option<&str>, amount: &str| {
        let mut events = vec![];
        if let Some(id) = session {
            events.push(AgentEvent::ProviderSession(id.into()));
        }
        events.push(AgentEvent::Usage(Usage {
            account: Some("team".into()),
            model: Some("example".into()),
            total_tokens: Some(12),
            session_cost: Some(amount.into()),
            currency: Some("USD".into()),
            ..Usage::default()
        }));
        store
            .apply_agent_frame(&me(), attempt, 1, events, None)
            .unwrap();
        finish(store, attempt, 2, Ending::Done);
    };
    report(&mut store, one, first, "0.1");
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    assert_eq!(store.continuation(thread).unwrap().resume.as_deref(), first);
    let two = store
        .open_thread_attempt(thread, SessionId::new(2), None)
        .unwrap();
    assert!(send(&mut store, thread, Uuid::now_v7(), "next").unwrap().1);
    report(&mut store, two, second, "0.3");

    drop(store);
    let usage = dir.open().thread_usage(thread).unwrap();
    assert_eq!(usage.turns.len(), 2);
    assert_eq!(usage.totals.len(), 1);
    let total = &usage.totals[0].usage;
    assert_eq!(total.total_tokens, Some(24));
    assert_eq!(total.currency.as_deref(), Some("USD"));
    total.session_cost.clone().unwrap()
}

#[test]
fn a_resumed_provider_session_counts_only_its_latest_cost() {
    assert_eq!(cost_after_reopening(Some("same"), Some("same")), "0.3");
}

#[test]
fn distinct_or_unnamed_provider_sessions_keep_separate_costs() {
    assert_eq!(cost_after_reopening(Some("one"), Some("two")), "0.4");
    assert_eq!(cost_after_reopening(None, None), "0.4");
    assert_eq!(cost_after_reopening(Some("one"), None), "0.4");
}

/// The notices of a thread, as every client lists them: reason and phase.
fn notices(dir: &Fixture, thread: Uuid) -> Vec<(String, String, String)> {
    let db = dir.db();
    let mut query = db
        .prepare(
            "SELECT uid,json_extract(spec,'$.reason'),phase FROM resources
             WHERE kind='Attention' AND target=?1 ORDER BY rowid",
        )
        .unwrap();
    query
        .query_map([thread.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_notice_is_raised_once_shared_and_withdrawn_when_resolved() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    let frame = vec![ask("a", "SECRET"), ask("b", "SECRET")];
    store
        .apply_agent_frame(&me(), attempt, 1, frame.clone(), None)
        .unwrap();
    let raised = notices(&dir, thread);
    let reasons: Vec<_> = raised
        .iter()
        .map(|(_, r, p)| (r.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        reasons,
        [("permission", "unread"), ("permission", "unread")]
    );
    // The same frame after a restart raises nothing new.
    drop(store);
    let mut store = dir.open();
    let _ = store.apply_agent_frame(&me(), attempt, 1, frame, None);
    assert_eq!(notices(&dir, thread), raised);
    // Read once for every client. Reading again changes nothing.
    let uid: Uuid = raised[0].0.parse().unwrap();
    let read = store.read_attention(&me(), uid).unwrap();
    assert_eq!(read.status.phase, "read");
    let again = store.read_attention(&me(), uid).unwrap();
    assert_eq!(again.resource_version, read.resource_version);
    assert_eq!(notices(&dir, thread)[0].2, "read");
    // The answer withdraws its notice, and it never comes back.
    let requests = store.thread_requests(None, false, 0).unwrap().requests;
    let state = |_: &_| Some("state".into());
    let yes = RequestAnswer::Option { id: "yes".into() };
    store
        .answer_request(
            &me(),
            thread,
            requests[0].request,
            Uuid::now_v7(),
            &yes,
            "me",
            state,
        )
        .unwrap();
    assert_eq!(notices(&dir, thread), raised[1..]);
    // The end of the turn cancels the other request and tells that it ended.
    finish(&mut store, attempt, 2, Ending::Done);
    let left: Vec<_> = notices(&dir, thread)
        .into_iter()
        .map(|(_, r, _)| r)
        .collect();
    assert_eq!(left, ["done"]);
    let retired = |uid: &str| -> bool {
        dir.db()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM retired_resources WHERE uid=?1)",
                [uid],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert!(raised.iter().all(|(uid, ..)| retired(uid)));
    // No text of the conversation is in a notice.
    let count: u32 = dir
        .db()
        .query_row(
            "SELECT count(*) FROM resources WHERE kind='Attention' AND instr(document,'SECRET')>0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    // A rebuilt projection has the same notices.
    let before = notices(&dir, thread);
    store.rebuild_projection().unwrap();
    assert_eq!(notices(&dir, thread), before);
    // A deleted thread takes its notices with it.
    store.interrupt_thread(&me(), thread, vec![]).unwrap();
    store.delete_thread(&me(), thread).unwrap();
    assert!(notices(&dir, thread).is_empty());
}

#[test]
fn a_failed_turn_is_noticed_and_a_cancelled_one_is_not() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (failed, attempt) = working(&mut store, 1);
    finish(&mut store, attempt, 1, Ending::Failed);
    let reasons: Vec<_> = notices(&dir, failed)
        .into_iter()
        .map(|(_, r, _)| r)
        .collect();
    assert_eq!(reasons, ["failed"]);
    let (cancelled, attempt) = working(&mut store, 2);
    finish(&mut store, attempt, 1, Ending::Cancelled);
    assert!(notices(&dir, cancelled).is_empty());
}

#[test]
fn a_new_turn_withdraws_what_the_last_one_said() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let (thread, attempt) = working(&mut store, 1);
    finish(&mut store, attempt, 1, Ending::Done);
    assert_eq!(notices(&dir, thread).len(), 1);
    let (_, started) = send(&mut store, thread, Uuid::now_v7(), "more").unwrap();
    assert!(started);
    assert!(notices(&dir, thread).is_empty());
}

#[test]
fn flow_turn_limits_survive_restart_and_do_not_count_idempotent_replays() {
    use poimen_protocol::v2::threads::PermissionMode;
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let chat = thread(&mut store, "flow reviewer");
    let run = Uuid::now_v7();
    let first = Uuid::now_v7();
    store
        .bind_flow_chat(chat, run, 2, 2048, "model-one", PermissionMode::Ask)
        .unwrap();
    assert!(matches!(
        store.bind_flow_chat(chat, run, 2, 2048, "model-one", PermissionMode::Full),
        Err(ThreadError::Conflict)
    ));
    assert!(matches!(
        store.set_thread_mode(&me(), chat, PermissionMode::Full),
        Err(ThreadError::AboveFlowCeiling)
    ));
    let accept = |store: &mut Store, id, text| {
        store.send_to_thread(&me(), chat, id, text, Some("fake"), true, QUOTA)
    };
    assert!(accept(&mut store, first, "review").unwrap().1);
    assert!(!accept(&mut store, first, "review").unwrap().1);
    assert_eq!(
        store.flow_chat_model(chat).unwrap().as_deref(),
        Some("model-one")
    );
    assert!(matches!(
        store.bind_flow_chat(chat, run, 2, 2048, "other", PermissionMode::Ask),
        Err(ThreadError::Conflict)
    ));
    drop(store);
    let mut store = fixture.open();
    store
        .bind_flow_chat(chat, run, 2, 2048, "model-one", PermissionMode::Ask)
        .unwrap();
    assert!(matches!(
        store.bind_flow_chat(chat, run, 3, 2048, "model-one", PermissionMode::Ask),
        Err(ThreadError::Conflict)
    ));
    assert!(matches!(
        store.bind_flow_chat(
            chat,
            Uuid::now_v7(),
            2,
            2048,
            "model-one",
            PermissionMode::Ask
        ),
        Err(ThreadError::Conflict)
    ));
    assert!(!accept(&mut store, Uuid::now_v7(), "correct").unwrap().1);
    assert!(matches!(
        accept(&mut store, Uuid::now_v7(), "third"),
        Err(ThreadError::FlowTurnLimit)
    ));
    assert!(!accept(&mut store, first, "review").unwrap().1);
    assert_eq!(waiting(&store, chat), ["correct"]);

    let other = thread(&mut store, "manual");
    store
        .send_to_thread(
            &me(),
            other,
            Uuid::now_v7(),
            "hello",
            Some("fake"),
            true,
            QUOTA,
        )
        .unwrap();
    assert!(matches!(
        store.bind_flow_chat(other, run, 2, 2048, "model-one", PermissionMode::Ask),
        Err(ThreadError::Conflict)
    ));
}
