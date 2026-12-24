//! Session changes that reach a plugin, from the real journal to the real process (#177).
use poimen_config::plugins::{Permission, Plugin};
use poimen_daemon::{
    Store,
    plugins::{Failure, Host, Limits, MAX_PENDING, Subscription},
    state_db_path,
    watch::{Error, Frame, Page, Reader, Scope, Source},
};
use poimen_domain::{
    resource::{Mutation, Resource, Spec, Status},
    topology::{MachineId, WorkspaceId},
};
use serde_json::json;
use std::{fs, path::PathBuf, time::Duration};

const RELAXED: Limits = Limits {
    start: Duration::from_secs(10),
    call: Duration::from_secs(10),
};
const AVISO: &str = include_str!("../../../tests/fixtures/plugins/aviso/main.lua");

fn plugin(code: &str, permissions: &[Permission]) -> Plugin {
    Plugin {
        id: "aviso".into(),
        version: "1.0.0".into(),
        permissions: permissions.iter().copied().collect(),
        manifest: String::new(),
        code: code.into(),
    }
}

const BOTH: [Permission; 2] = [Permission::SessionsRead, Permission::UiNotify];

fn host(code: &str, permissions: &[Permission]) -> Host {
    let exe = env!("CARGO_BIN_EXE_poimen").as_ref();
    Host::start(exe, &plugin(code, permissions), RELAXED).unwrap()
}

struct Journal {
    dir: PathBuf,
    store: Store,
}

impl Journal {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("plugin-events-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        Self { dir, store }
    }

    fn session(&mut self) -> Resource {
        self.create("Session", MachineId::local(), 1)
    }

    fn create(&mut self, kind: &str, owner: MachineId, workspace: u64) -> Resource {
        // Nothing of this may reach a plugin.
        let spec = Spec::from_iter([("cwd".to_string(), json!("/secret/path token=abc"))]);
        let ws = WorkspaceId::new(workspace);
        let row = self
            .store
            .create_resource(kind.into(), owner, ws, "s".into(), spec)
            .unwrap();
        self.phase(row, "Running")
    }

    fn phase(&mut self, row: Resource, phase: &str) -> Resource {
        let owner = MachineId::parse(&row.owner_machine).unwrap();
        let status = Status {
            phase: phase.into(),
            reason: "PTY text".into(),
            observed_generation: row.generation,
            updated_at: row.status.updated_at + 1,
            ..row.status
        };
        let change = Mutation::Observe(status);
        self.store
            .change_resource(row.uid, &owner, row.resource_version, change)
            .unwrap()
            .0
    }

    /// A subscription that has already read the list.
    fn follow(&self) -> (Subscription, Reader) {
        let local = MachineId::local().to_string();
        let mut sub = Subscription::new(&plugin(AVISO, &BOTH), &local, "w1").unwrap();
        let mut reader = self.store.watch_reader(sub.scope().clone()).unwrap();
        drain(&mut sub, &mut reader);
        (sub, reader)
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(state_db_path(&self.dir).parent().unwrap());
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn drain(sub: &mut Subscription, source: &mut impl Source) {
    for _ in 0..2000 {
        if !sub.poll(source).unwrap() {
            return;
        }
    }
    panic!("the view does not converge");
}

fn notices(sub: &mut Subscription, host: &mut Host) -> Vec<String> {
    let mut out = Vec::new();
    while sub.pending() > 0 {
        out.extend(sub.deliver(host).unwrap());
    }
    out
}

#[test]
fn the_documented_example_gives_one_notice_per_exit() {
    let mut j = Journal::new();
    let old = j.session();
    j.phase(old, "Exited");
    let first = j.session();
    let (mut sub, mut reader) = j.follow();
    let second = j.session();
    let first = j.phase(first, "Exited");
    // A later change of an exited session is not another exit.
    j.phase(first.clone(), "Exited");
    let second = j.phase(second, "Exited");
    drain(&mut sub, &mut reader);
    let mut h = host(AVISO, &BOTH);
    let text = |r: &Resource| format!("Terminó la sesión {}", r.uid);
    assert_eq!(notices(&mut sub, &mut h), [text(&first), text(&second)]);
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 0);
}

#[test]
fn the_plugin_only_gets_the_key_the_uid_and_the_phase() {
    let mut j = Journal::new();
    let s = j.session();
    let (mut sub, mut reader) = j.follow();
    j.phase(s.clone(), "Exited");
    drain(&mut sub, &mut reader);
    let mut h = host(
        "poimen.on('session.exited', function(e)
           local t = {}
           for k, v in pairs(e) do t[#t + 1] = k .. '=' .. v end
           table.sort(t)
           poimen.notify(table.concat(t, ' '))
         end)",
        &BOTH,
    );
    let all = notices(&mut sub, &mut h);
    let [text] = all.as_slice() else {
        panic!("{all:?}")
    };
    let rest = text.strip_prefix("key=").unwrap();
    let (key, rest) = rest.split_once(' ').unwrap();
    assert!(key.len() == 48 && key.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(rest, format!("phase=Exited uid={}", s.uid));
}

#[test]
fn other_kinds_workspaces_and_machines_are_not_events() {
    let mut j = Journal::new();
    let remote = MachineId::parse("other-machine").unwrap();
    let rows = [
        j.create("Task", MachineId::local(), 1),
        j.create("Session", MachineId::local(), 2),
        j.create("Session", remote, 1),
    ];
    let (mut sub, mut reader) = j.follow();
    for row in rows {
        j.phase(row, "Exited");
    }
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 0);
}

/// Repeats earlier frames, or fails, before going on with the real reader.
struct Faulty<'a> {
    reader: &'a mut Reader,
    replay: Vec<Frame>,
    fail: Option<Error>,
}

impl Source for Faulty<'_> {
    fn list(&mut self, scope: &Scope, token: Option<&str>) -> Result<Page, Error> {
        self.reader.list(scope, token)
    }
    fn watch(&mut self, scope: &Scope, cursor: &str) -> Result<Option<Frame>, Error> {
        if let Some(e) = self.fail.take() {
            return Err(e);
        }
        if !self.replay.is_empty() {
            return Ok(Some(self.replay.remove(0)));
        }
        self.reader.watch(scope, cursor)
    }
}

#[test]
fn repeated_changes_and_disconnections_do_not_repeat_an_event() {
    let mut j = Journal::new();
    let (mut sub, mut reader) = j.follow();
    // The same frames, read apart, to give them again later.
    let mut frames = Vec::new();
    let start = match reader.list(sub.scope(), None).unwrap().next {
        poimen_daemon::watch::Next::Watch(c) => c,
        next => panic!("{next:?}"),
    };
    let s = j.session();
    j.phase(s, "Exited");
    let mut cursor = start;
    while let Some(f) = reader.watch(sub.scope(), &cursor).unwrap() {
        cursor = f.cursor.clone();
        frames.push(f);
    }
    assert_eq!(frames.len(), 3, "created, running and exited");
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 1);

    let mut faulty = Faulty {
        reader: &mut reader,
        replay: frames,
        fail: Some(Error::Storage),
    };
    assert_eq!(sub.poll(&mut faulty), Err(Error::Storage));
    drain(&mut sub, &mut faulty);
    assert_eq!(sub.pending(), 1);

    // A new reader goes on from the same place, and new changes still arrive.
    let s = j.session();
    j.phase(s, "Exited");
    let mut reader = j.store.watch_reader(sub.scope().clone()).unwrap();
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 2);
}

#[test]
fn a_full_queue_or_a_lost_cursor_starts_again_without_old_exits() {
    let mut j = Journal::new();
    let running: Vec<_> = (0..=MAX_PENDING).map(|_| j.session()).collect();
    let next = j.session();
    let after_loss = j.session();
    let (mut sub, mut reader) = j.follow();
    let mut running = running.into_iter();
    for row in running.by_ref().take(MAX_PENDING) {
        j.phase(row, "Exited");
    }
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), MAX_PENDING);
    j.phase(running.next().unwrap(), "Exited");
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 0);

    j.phase(next, "Exited");
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 1);

    let mut lost = Faulty {
        reader: &mut reader,
        replay: vec![],
        fail: Some(Error::CursorExpired),
    };
    drain(&mut sub, &mut lost);
    assert_eq!(sub.pending(), 0);
    j.phase(after_loss, "Exited");
    drain(&mut sub, &mut reader);
    assert_eq!(sub.pending(), 1);
}

#[test]
fn each_permission_is_required() {
    let local = MachineId::local().to_string();
    for permissions in [&[][..], &[Permission::UiNotify]] {
        assert!(Subscription::new(&plugin(AVISO, permissions), &local, "w1").is_none());
    }
    let mut h = host(AVISO, &[Permission::SessionsRead]);
    let e = h.call("session.exited", &json!({ "uid": "s1" }));
    assert!(matches!(&e, Err(Failure::Plugin(t)) if t.contains("ui.notify")));
    assert!(h.failure().is_some());
}

#[test]
fn a_notice_is_one_short_plain_line_per_event() {
    let ask = |body: &str| {
        let code = format!("poimen.on('session.exited', function() {body} end)");
        host(&code, &BOTH).call("session.exited", &json!({}))
    };
    let clean = ask("poimen.notify('\\27[31mrojo\\7 \\u{202e}fin\\notra')");
    assert_eq!(clean, Ok(Some("[31mrojo fin".into())));
    let long = ask("poimen.notify(string.rep('ñ', 1000 * 1000))");
    assert_eq!(long, Ok(Some("ñ".repeat(256))));
    assert_eq!(ask("poimen.notify('\\27')"), Ok(None));
    assert_eq!(ask("local x = 1"), Ok(None));
    let twice = ask("poimen.notify('a') poimen.notify('b')");
    assert!(matches!(twice, Err(Failure::Plugin(t)) if t.contains("one notice")));

    let exe = env!("CARGO_BIN_EXE_poimen").as_ref();
    let early = Host::start(exe, &plugin("poimen.notify('a')", &BOTH), RELAXED);
    assert!(matches!(early.err(), Some(Failure::Plugin(t)) if t.contains("inside an event")));
}
