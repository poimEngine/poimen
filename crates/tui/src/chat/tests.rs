use super::*;
use poimen_domain::thread::Choice as Offered;
use poimen_protocol::v2::threads::{
    HandoffPlan, HandoffSubmit, RestoreEdge, RestorePlan, ThreadCheckpoints, ThreadLimit,
    TurnCheckpoint, TurnDiff,
};
use ratatui::{Terminal, backend::TestBackend};
use std::sync::mpsc::{Receiver, channel};

/// A chat whose orders stay here. Nothing answers at its socket.
/// The orders of the user. The reads of the mode are in `reads`.
struct Taken {
    all: Receiver<Order>,
    reads: std::cell::RefCell<Vec<Order>>,
}
impl Taken {
    fn try_recv(&self) -> Result<Order, std::sync::mpsc::TryRecvError> {
        loop {
            match self.all.try_recv()? {
                read @ Order::Access { .. } => self.reads.borrow_mut().push(read),
                order => return Ok(order),
            }
        }
    }
    /// Those since the last time.
    fn reads(&self) -> Vec<Order> {
        assert!(self.try_recv().is_err());
        self.reads.take()
    }
}
fn chat() -> (Chat, Taken) {
    let mut chat = Chat::new(Path::new("/nonexistent/poimen.sock"));
    let (orders, taken) = channel();
    chat.link.orders = orders;
    chat.open("w1".into(), "/".into(), &Default::default());
    chat.vendors = vec!["one".into(), "two".into()];
    let reads = Default::default();
    (chat, Taken { all: taken, reads })
}
fn info(thread: Uuid) -> ThreadInfo {
    ThreadInfo {
        thread,
        workspace: "w1".into(),
        title: String::new(),
        cwd: GitPath::new(b"/"),
        created_at_ms: 0,
        phase: "working".into(),
        reason: String::new(),
        last: 9,
        bytes: 0,
        vendor: Some("one".into()),
        queued: 0,
        paused: false,
        agent: true,
        steering: false,
        requests: 0,
        role: None,
        mode: None,
        forked_from: None,
        limit: None,
        account: None,
    }
}
fn press(chat: &mut Chat, keys: &str) {
    for c in keys.chars() {
        let code = match c {
            '\r' => KeyCode::Enter,
            '\t' => KeyCode::Tab,
            '\u{1b}' => KeyCode::Esc,
            c => KeyCode::Char(c),
        };
        assert_eq!(
            chat.key(KeyEvent::new(code, KeyModifiers::NONE)),
            After::Stay
        );
    }
}
fn control(chat: &mut Chat, c: char) -> After {
    chat.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}
fn screen(chat: &mut Chat) -> String {
    screen_at(chat, 80, 24)
}
fn screen_at(chat: &mut Chat, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let draw = |f: &mut ratatui::Frame<'_>| {
        draw(f, f.area(), chat, true, ratatui::style::Color::Blue, true)
    };
    terminal.draw(draw).unwrap();
    let cells = terminal
        .backend()
        .buffer()
        .content()
        .chunks(usize::from(width));
    let rows = cells.map(|row| row.iter().map(|c| c.symbol()).collect::<String>());
    rows.collect::<Vec<_>>().join("\n")
}
fn events(turn: Uuid, changes: Vec<ThreadChange>) -> Vec<ThreadEvent> {
    let all = changes.into_iter().enumerate();
    all.map(|(n, change)| ThreadEvent {
        seq: n as u64 + 1,
        turn,
        change,
    })
    .collect()
}
fn said(id: &str, kind: ItemKind, text: &str) -> Vec<ThreadChange> {
    vec![
        ThreadChange::ItemOpened {
            item: id.into(),
            kind,
            of: None,
        },
        ThreadChange::ItemText {
            item: id.into(),
            text: text.into(),
        },
        ThreadChange::ItemClosed {
            item: id.into(),
            ending: Ending::Done,
        },
    ]
}
fn news(chat: &mut Chat, turn: Uuid, changes: Vec<ThreadChange>, requests: Vec<ThreadRequest>) {
    let thread = chat.talk.as_ref().unwrap().thread;
    chat.apply(Update::Events {
        cut: false,
        events: events(turn, changes),
        info: Box::new(info(thread)),
        requests,
        queue: None,
        usage: None,
    });
}
fn permission(thread: Uuid, detail: &str) -> ThreadRequest {
    let option = |id: &str, name: &str, kind| Offered {
        id: id.into(),
        name: name.into(),
        kind,
    };
    ThreadRequest {
        thread,
        request: Uuid::now_v7(),
        place: 1,
        turn: Uuid::now_v7(),
        item: "ask".into(),
        asked_at_ms: 0,
        state: "pending".into(),
        ask: Ask::Permission {
            title: "Terminal\u{1b}[2J".into(),
            detail: detail.into(),
            omitted: 0,
            options: vec![
                option("yes", "Allow", ChoiceKind::AllowOnce),
                option("always", "Allow all", ChoiceKind::AllowAlways),
            ],
        },
        decision: None,
    }
}

#[test]
fn nothing_of_the_agent_obeys_and_the_screen_is_ascii() {
    let (mut chat, _orders) = chat();
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    let bad = "a\u{1b}]0;x\u{7}\u{9b}2J\u{7f}\u{202e}b";
    let mut all = vec![ThreadChange::TurnStarted];
    for (n, kind) in [
        ItemKind::UserMessage,
        ItemKind::AgentMessage,
        ItemKind::ReasoningSummary,
        ItemKind::ToolCall,
        ItemKind::ToolResult,
        ItemKind::Plan,
        ItemKind::Request,
        ItemKind::Error,
    ]
    .into_iter()
    .enumerate()
    {
        all.extend(said(&n.to_string(), kind, bad));
    }
    let mut asked = permission(thread, &format!("{bad}\nrm -rf"));
    if let Ask::Permission { options, .. } = &mut asked.ask {
        options[0].name = bad.into();
    }
    news(&mut chat, Uuid::now_v7(), all, vec![asked]);
    chat.talk.as_mut().unwrap().info.as_mut().unwrap().title = bad.into();
    chat.paste(bad);
    for keys in ["", "i", "\u{1b}a", "\u{1b}\u{1b}"] {
        press(&mut chat, keys);
        if chat.talk.is_none() {
            let mut one = info(thread);
            one.title = bad.into();
            one.vendor = Some(bad.into());
            chat.apply(Update::Threads(vec![one]));
        }
        chat.note = bad.into();
        let screen = screen(&mut chat);
        assert!(screen.contains("a ]0;x  2J b"), "{screen}");
        if keys.ends_with('a') {
            let rows = || screen.lines().map(str::trim_end);
            assert!(rows().any(|r| r == "a ]0;x  2J b"), "{screen}");
            assert!(rows().any(|r| r == "  1 a ]0;x  2J b"), "{screen}");
        }
        let plain = |c: char| c == '\n' || (' '..='~').contains(&c);
        assert!(screen.chars().all(plain), "{screen}");
    }
}

#[test]
fn a_permission_needs_a_choice_and_shows_every_word_first() {
    let (mut chat, orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Write);
    let detail: String = (0..40).map(|n| format!("line {n}\n")).collect();
    let asked = permission(thread, &detail);
    news(&mut chat, turn, vec![], vec![asked.clone()]);
    // While writing, no key answers.
    press(&mut chat, "a1x");
    assert!(screen(&mut chat).contains("The agent asks: Terminal [2J | Esc, then a to answer"));
    press(&mut chat, "\u{1b}a\r");
    assert_eq!(chat.note, "Choose an option first");
    chat.note.clear();
    let shown = screen(&mut chat);
    assert!(shown.contains("Allow all (the agent may remember it, even later)"));
    assert!(
        shown.contains("more lines") && !shown.contains("line 39"),
        "{shown}"
    );
    for _ in 0..60 {
        press(&mut chat, "j");
        screen(&mut chat);
    }
    let shown = screen(&mut chat);
    assert!(shown.contains("line 39") && !shown.contains("more lines"));
    // It stopped at the end.
    press(&mut chat, "k9");
    assert!(screen(&mut chat).contains("1 more lines"));
    press(&mut chat, "2");
    assert!(screen(&mut chat).contains("> 2 Allow all"));
    assert!(orders.try_recv().is_err());
    press(&mut chat, "1\r");
    let answer = |order| match order {
        Order::Answer {
            request, answer, ..
        } => (request, answer),
        other => panic!("{other:?}"),
    };
    let yes = RequestAnswer::Option { id: "yes".into() };
    assert_eq!(answer(orders.try_recv().unwrap()), (asked.request, yes));
    press(&mut chat, "ax\r");
    let no = (asked.request, RequestAnswer::Reject);
    assert_eq!(answer(orders.try_recv().unwrap()), no);
    // Somebody else answers it, and another one takes its place.
    press(&mut chat, "a1");
    let other = permission(thread, "other");
    news(&mut chat, turn, vec![], vec![other.clone()]);
    press(&mut chat, "\r");
    assert!(orders.try_recv().is_err());
    press(&mut chat, "a\t\t\t\r");
    let no = (other.request, RequestAnswer::Reject);
    assert_eq!(answer(orders.try_recv().unwrap()), no);
}

#[test]
fn a_message_is_written_in_lines_and_never_lost() {
    let (mut chat, orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Read);
    chat.paste("qq\n");
    assert!(chat.drafts.is_empty());
    press(&mut chat, "iuno");
    chat.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    control(&mut chat, 'j');
    chat.paste("dos\r\ntres");
    let text = "uno\n\ndos\ntres";
    // Before the conversation arrives it is not known who answers.
    press(&mut chat, "\r");
    assert!(orders.try_recv().is_err());
    news(&mut chat, turn, vec![ThreadChange::TurnStarted], vec![]);
    // It stays through a visit to the list.
    press(&mut chat, "\u{1b}\u{1b}");
    chat.enter(thread, Mode::Write);
    news(&mut chat, turn, vec![ThreadChange::TurnStarted], vec![]);
    assert!(screen(&mut chat).contains("tres"));
    press(&mut chat, "\r");
    let first = orders.try_recv().unwrap();
    let Order::Send {
        id,
        text: sent,
        vendor,
        ..
    } = &first
    else {
        panic!()
    };
    assert_eq!((&**sent, vendor.as_deref()), (text, Some("one")));
    // One at a time. If it fails, it comes back before what was written later.
    press(&mut chat, "new\r");
    assert!(orders.try_recv().is_err());
    chat.answered(first.clone(), Err("busy".into()));
    assert_eq!(chat.drafts[&thread].text, format!("{text}new"));
    assert!(screen(&mut chat).contains("Not sent: busy"));
    for _ in 0..3 {
        chat.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    // The same text is the same message, and another one is not.
    press(&mut chat, "\r");
    assert_eq!(orders.try_recv().unwrap(), first);
    chat.answered(first.clone(), Err("busy".into()));
    press(&mut chat, "!\r");
    let Order::Send { id: other, .. } = orders.try_recv().unwrap() else {
        panic!()
    };
    assert_ne!(&other, id);
    // Ctrl-C stops the turn that is on the screen, and Esc does not.
    press(&mut chat, "\u{1b}");
    assert!(orders.try_recv().is_err());
    assert_eq!(control(&mut chat, 'c'), After::Stay);
    assert_eq!(orders.try_recv().unwrap(), Order::Stop { thread, turn });
    chat.talk.as_mut().unwrap().info.as_mut().unwrap().phase = "idle".into();
    control(&mut chat, 'c');
    assert!(orders.try_recv().is_err());
    for mode in ['i', 'a', '?'] {
        press(&mut chat, &mode.to_string());
        assert_eq!(control(&mut chat, '\\'), After::Navigation);
        press(&mut chat, "\u{1b}");
    }
}

#[test]
fn a_draft_can_appear_before_the_turn_is_ready_to_stop() {
    let (mut chat, orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.apply(Update::Threads(vec![info(thread)]));
    press(&mut chat, "\ridraft");
    // The list already said "working", but the conversation has no turn ID yet.
    for metadata_only in [false, true] {
        if metadata_only {
            news(&mut chat, turn, vec![], vec![]);
        }
        control(&mut chat, 'c');
        let shown = screen(&mut chat);
        assert!(
            shown.contains("draft") && shown.contains("Loading conversation"),
            "{shown}"
        );
        assert!(!shown.contains("Enter queue") && !shown.contains("not working"));
        assert!(orders.try_recv().is_err());
    }

    news(&mut chat, turn, vec![ThreadChange::TurnStarted], vec![]);
    assert!(screen(&mut chat).contains("Enter queue"));
    // Never replay an early Ctrl-C against a turn the user had not seen.
    assert!(orders.try_recv().is_err());
    control(&mut chat, 'c');
    assert_eq!(orders.try_recv().unwrap(), Order::Stop { thread, turn });
    assert_eq!(chat.drafts[&thread].text, "draft");
}

#[test]
fn a_new_conversation_asks_who_answers() {
    let (mut chat, orders) = chat();
    chat.vendors.clear();
    press(&mut chat, "n");
    assert!(chat.note.contains("ACP adapter"));
    chat.vendors = vec!["one".into(), "two".into()];
    press(&mut chat, "nn");
    let new = orders.try_recv().unwrap();
    assert!(orders.try_recv().is_err());
    let Order::Create { id, .. } = new.clone() else {
        panic!()
    };
    chat.answered(new, Ok(()));
    press(&mut chat, "j\rhi");
    let mut empty = info(id);
    empty.vendor = None;
    chat.apply(Update::Events {
        cut: false,
        events: vec![],
        info: Box::new(empty),
        requests: vec![],
        queue: None,
        usage: None,
    });
    press(&mut chat, "\r");
    let Order::Send { vendor, thread, .. } = orders.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!((vendor.as_deref(), thread), (Some("two"), id));
    // Those that wait for the user go first.
    press(&mut chat, "\u{1b}\u{1b}");
    let mut asks = info(Uuid::now_v7());
    asks.requests = 1;
    asks.title = "second".into();
    chat.apply(Update::Threads(vec![info(id), asks]));
    let shown = screen(&mut chat);
    let place = |text: &str| shown.find(text).unwrap();
    assert!(place("[asks you]") < place("[working]"), "{shown}");
    assert!(place("second") < place("[working]"));
}

#[test]
fn a_tool_unfolds_and_the_oldest_text_is_forgotten() {
    let (mut chat, _orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Read);
    let mut all = said("t", ItemKind::ToolCall, "cargo test");
    all.extend(said("r", ItemKind::ToolResult, "first\nsecond\nthird"));
    news(&mut chat, turn, all, vec![]);
    let shown = screen(&mut chat);
    assert!(shown.contains("    Tool: cargo test") && !shown.contains("second"));
    assert!(shown.contains("[+] Result: first (+2 lines)"), "{shown}");
    press(&mut chat, "\r");
    assert!(screen(&mut chat).contains("[-] Result"));
    assert!(screen(&mut chat).contains("    third"));
    press(&mut chat, "k\r");
    assert!(!screen(&mut chat).contains("third"));
    let end = vec![ThreadChange::TurnEnded {
        ending: Ending::Cancelled,
    }];
    news(&mut chat, turn, end, vec![]);
    press(&mut chat, "g");
    let next = Uuid::now_v7();
    for n in 0..5 {
        let text = format!("{n}{}", "x ".repeat(KEPT / 8));
        let one = said(&n.to_string(), ItemKind::AgentMessage, &text);
        news(&mut chat, next, one, vec![]);
    }
    let talk = chat.talk.as_mut().unwrap();
    let kept: usize = talk.items.iter().map(|i| i.text.len()).sum();
    assert!(kept <= KEPT && kept > KEPT / 2 && talk.cut);
    assert_eq!(talk.spot, Some((0, 0)));
    let start = std::time::Instant::now();
    assert!(screen(&mut chat).contains("Older text: poimen thread read"));
    eprintln!("first draw {:?}", start.elapsed());
    let start = std::time::Instant::now();
    screen(&mut chat);
    eprintln!("next draw {:?}", start.elapsed());
    press(&mut chat, "G");
    let one = said("big", ItemKind::AgentMessage, &"é".repeat(KEPT));
    news(&mut chat, next, one, vec![]);
    let kept: usize = {
        let items = &chat.talk.as_ref().unwrap().items;
        items.iter().map(|i| i.text.len()).sum()
    };
    assert!(kept <= KEPT, "{kept}");
}

#[test]
fn what_waits_is_changed_and_only_the_message_that_was_asked_is_removed() {
    let (mut chat, orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Read);
    let message = |n: u64, text: &str| QueuedMessage {
        message: Uuid::from_u128(n.into()),
        place: n,
        version: n * 10,
        text: text.into(),
    };
    let wait = |chat: &mut Chat, messages: Vec<QueuedMessage>, paused| {
        let mut info = info(thread);
        info.steering = true;
        info.queued = messages.len() as u32;
        chat.apply(Update::Events {
            cut: false,
            events: events(turn, vec![ThreadChange::TurnStarted]),
            info: Box::new(info),
            requests: vec![],
            queue: (!messages.is_empty()).then_some(ThreadQueue {
                thread,
                version: 5,
                paused,
                messages,
                next: None,
            }),
            usage: None,
        });
    };
    wait(&mut chat, vec![], false);
    press(&mut chat, "Q");
    assert_eq!(chat.note, "Nothing waits in the queue");
    let all = vec![message(1, "one\u{1b}[2J"), message(2, "two\nlines")];
    wait(&mut chat, all, true);
    chat.note.clear();
    assert!(screen(&mut chat).contains("The queue is paused with 2 | Q to see it"));
    press(&mut chat, "Qr");
    assert_eq!(
        orders.try_recv().unwrap(),
        Order::Resume { thread, version: 5 }
    );
    assert!(screen(&mut chat).contains("> one [2J"));
    // The first one leaves between the question and the answer.
    press(&mut chat, "d");
    assert!(screen(&mut chat).contains("Remove this message for good?"));
    wait(&mut chat, vec![message(2, "two\nlines")], false);
    press(&mut chat, "y");
    let first = Uuid::from_u128(1);
    assert_eq!(
        orders.try_recv().unwrap(),
        Order::Remove {
            thread,
            message: first
        }
    );
    press(&mut chat, "dny");
    assert!(orders.try_recv().is_err());
    // The draft is another text, and it stays.
    press(&mut chat, "\u{1b}imine\u{1b}Qe!");
    assert!(screen(&mut chat).contains("Changing a waiting message"));
    chat.paste("?\n");
    press(&mut chat, "\r");
    let edit = orders.try_recv().unwrap();
    let text = "two\nlines!?\n".to_owned();
    let second = Uuid::from_u128(2);
    let want = Order::Edit {
        thread,
        message: second,
        version: 20,
        text,
    };
    assert_eq!(edit, want);
    // It was sent meanwhile, so the text is still there to use.
    chat.answered(want, Err("conflict".into()));
    assert!(screen(&mut chat).contains("lines!?") && chat.note.contains("Not changed"));
    chat.answered(edit, Ok(()));
    assert!(screen(&mut chat).contains("mine"));
    // A correction is for the turn on the screen, and never a message.
    press(&mut chat, "i");
    assert!(screen(&mut chat).contains("Ctrl-T correct now"));
    control(&mut chat, 't');
    let steer = orders.try_recv().unwrap();
    let Order::Steer { id, turn: to, .. } = &steer else {
        panic!()
    };
    assert_eq!(*to, turn);
    chat.answered(steer.clone(), Err("steering_unsupported".into()));
    assert_eq!(chat.note, "This agent takes no corrections");
    press(&mut chat, "\r");
    let Order::Send { id: new, text, .. } = orders.try_recv().unwrap() else {
        panic!()
    };
    assert!(new != *id && text == "mine");
    chat.sending.remove(&thread);
    chat.talk.as_mut().unwrap().info.as_mut().unwrap().phase = "idle".into();
    press(&mut chat, "late");
    control(&mut chat, 't');
    assert!(orders.try_recv().is_err() && chat.note.contains("not working"));
}

#[test]
fn a_question_is_answered_with_its_form() {
    let (mut chat, orders) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Read);
    let colors: Vec<_> = (0..30)
        .map(|n| serde_json::json!({"const": n.to_string()}))
        .collect();
    let mut asked = permission(thread, "");
    asked.ask = Ask::Question {
        message: "Which\u{1b}[2J?\n".repeat(30),
        schema: serde_json::json!({"properties": {
            "a": {"type": "string"}, "b": {"type": "string", "oneOf": colors},
        }, "required": ["b"]}),
    };
    news(&mut chat, turn, vec![], vec![asked.clone()]);
    press(&mut chat, "a");
    let shown = screen(&mut chat);
    assert!(
        shown.contains("The agent has a question") && !shown.contains("> :"),
        "{shown}"
    );
    // The cursor comes into sight when it moves, and the text stays reachable.
    press(&mut chat, "hi");
    assert!(screen(&mut chat).contains("> : hi_"));
    chat.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert!(screen(&mut chat).contains("Which [2J?"));
    chat.paste(" you\nthere");
    press(&mut chat, "\t");
    screen(&mut chat);
    // It stays while the user looks at something else.
    press(&mut chat, "\u{1b}");
    news(&mut chat, turn, vec![], vec![asked.clone()]);
    press(&mut chat, &format!("a{}\r", "\t".repeat(30)));
    assert!(chat.note.contains("b (required) is missing"));
    chat.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    press(&mut chat, " \r\r");
    let Order::Answer {
        answer, request, ..
    } = orders.try_recv().unwrap()
    else {
        panic!()
    };
    let content = serde_json::json!({"a": "hiyou there", "b": "29"});
    let content = content.as_object().unwrap().clone();
    assert_eq!(
        (request, answer),
        (asked.request, RequestAnswer::Form { content })
    );
    // When it is over, its words are gone.
    news(&mut chat, turn, vec![], vec![]);
    assert!(chat.talk.as_ref().unwrap().form.is_none());
}

fn access(thread: Uuid, available: &[PermissionMode]) -> ThreadAccess {
    ThreadAccess {
        thread,
        vendor: Some("one".into()),
        role: None,
        chosen: None,
        ceiling: PermissionMode::Full,
        limited_by: "none".into(),
        available: available.into(),
        mode: Some(PermissionMode::Ask),
        native: Some("default".into()),
        problem: None,
        current: None,
        account: None,
        applies: "next_turn".into(),
    }
}

#[test]
fn the_mode_is_chosen_from_what_the_agent_has_and_says_what_it_covers() {
    use PermissionMode::{Ask, Deny, Edit};
    let (mut chat, taken) = chat();
    let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
    chat.enter(thread, Mode::Read);
    news(&mut chat, turn, vec![ThreadChange::TurnStarted], vec![]);
    let vendor = Some("one".to_string());
    let read = Order::Access { thread, vendor };
    assert_eq!(taken.reads(), std::slice::from_ref(&read));
    // The same news again does not ask again.
    news(&mut chat, turn, vec![], vec![]);
    assert_eq!(taken.reads(), []);
    let mut now = access(thread, &[Deny, Ask, Edit]);
    now.current = Some("pl\u{1b}an".into());
    chat.apply(Update::Access(Box::new(now.clone())));
    assert!(screen(&mut chat).contains("| one | ask next, now pl an |"));
    // One that comes late, of the conversation before.
    let late = access(Uuid::now_v7(), &[Deny]);
    chat.apply(Update::Access(Box::new(late)));
    assert!(screen(&mut chat).contains("now pl an"));
    press(&mut chat, "M");
    assert_eq!(taken.reads(), [read]);
    let shown = screen(&mut chat);
    assert!(shown.contains("> * ask "), "{shown}");
    assert!(
        shown.contains("This one goes on in pl an: Ctrl-C stops"),
        "{shown}"
    );
    assert!(shown.contains("does not isolate your files"), "{shown}");
    assert!(!shown.contains("full access"), "{shown}");
    press(&mut chat, "jjj\r");
    let mode = Edit;
    assert_eq!(taken.try_recv().unwrap(), Order::Allow { thread, mode });
    chat.apply(Update::Answer(Order::Allow { thread, mode }, Ok(())));
    assert!(screen(&mut chat).contains("From the next turn on: edit"));
    // Who limits it, and a conversation that cannot go on.
    now.available = vec![Deny];
    (now.ceiling, now.limited_by) = (Ask, "role".into());
    (now.role, now.mode, now.native) = (Some("reader".into()), None, None);
    now.problem = Some("mode_unavailable".into());
    chat.apply(Update::Access(Box::new(now.clone())));
    let shown = screen(&mut chat);
    assert!(
        shown.contains("No message can be sent (mode_unavailable) | M to see why"),
        "{shown}"
    );
    press(&mut chat, "Mj");
    let shown = screen(&mut chat);
    assert!(
        shown.contains("The role reader of this conversation allows ask at most"),
        "{shown}"
    );
    // Nothing to choose: Enter does nothing.
    now.available = vec![];
    chat.apply(Update::Access(Box::new(now)));
    assert!(screen(&mut chat).contains("no mode that is allowed here"));
    press(&mut chat, "\r\u{1b}");
    assert!(taken.try_recv().is_err());
}

#[test]
fn usage_shows_each_provider_apart_and_says_what_is_unknown() {
    use poimen_domain::thread::Usage;
    use poimen_protocol::v2::threads::{ThreadUsage, TurnUsage, UsageTotal};
    let (mut chat, _orders) = chat();
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    press(&mut chat, "U");
    assert!(screen(&mut chat).contains("does not report usage yet"));
    let claude = Usage {
        account: Some("Anthropic API key".into()),
        model: Some("claude-opus-5-6".into()),
        input_tokens: Some(20),
        total_tokens: Some(30),
        session_cost: Some("0.00042".into()),
        currency: Some("USD".into()),
        ..Usage::default()
    };
    let turn = |vendor: &str, usage: Usage| TurnUsage {
        turn: Uuid::now_v7(),
        vendor: Some(vendor.into()),
        usage,
    };
    let window = Usage {
        context_used: Some(15),
        context_size: Some(1_000_000),
        ..claude.clone()
    };
    let usage = ThreadUsage {
        thread,
        turns: vec![turn("claude", window), turn("codex", Usage::default())],
        omitted: 0,
        totals: vec![
            UsageTotal {
                vendor: Some("claude".into()),
                turns: 1,
                usage: claude,
            },
            UsageTotal {
                vendor: Some("codex".into()),
                turns: 1,
                usage: Usage::default(),
            },
        ],
    };
    chat.apply(Update::Events {
        cut: false,
        events: vec![],
        info: Box::new(info(thread)),
        requests: vec![],
        queue: None,
        usage: Some(Box::new(usage)),
    });
    let shown = screen(&mut chat);
    assert!(
        shown.contains("claude | account Anthropic API key | model claude-opus-5-6 | 1 turn"),
        "{shown}"
    );
    assert!(shown.contains("in 20  out unknown  total 30"), "{shown}");
    assert!(shown.contains("spend   0.00042 USD"), "{shown}");
    assert!(shown.contains("context 15 of 1000000 tokens"), "{shown}");
    assert!(
        shown.contains("codex | account unknown | model unknown"),
        "{shown}"
    );
    // Never a combined percentage.
    assert!(!shown.contains('%'));
    press(&mut chat, "\u{1b}");
    assert!(!screen(&mut chat).contains("Usage, as the provider"));
}

#[test]
fn usage_scrolls_without_moving_the_conversation() {
    use poimen_domain::thread::Usage;
    use poimen_protocol::v2::threads::{ThreadUsage, UsageTotal};
    let (mut chat, _) = chat();
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    let totals = (1..=5)
        .map(|i| UsageTotal {
            vendor: Some("codex".into()),
            turns: 1,
            usage: Usage {
                account: Some(format!("user-{i}")),
                ..Default::default()
            },
        })
        .collect();
    chat.apply(Update::Events {
        cut: false,
        events: vec![],
        info: Box::new(info(thread)),
        requests: vec![],
        queue: None,
        usage: Some(Box::new(ThreadUsage {
            thread,
            turns: vec![],
            omitted: 0,
            totals,
        })),
    });
    press(&mut chat, "g");
    let spot = chat.talk.as_ref().unwrap().spot;
    press(&mut chat, "U");
    let first = screen(&mut chat);
    assert!(first.contains("1-20/32") && first.contains("user-1"));
    assert!(!first.contains("user-5"));
    press(&mut chat, "j");
    assert!(screen(&mut chat).contains("2-21/32"));
    chat.key(KeyCode::Up.into());
    assert!(screen(&mut chat).contains("1-20/32"));

    let wheel = |kind| {
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column: 8,
            row: 5,
            modifiers: KeyModifiers::NONE,
        })
    };
    chat.event(&wheel(MouseEventKind::ScrollDown));
    assert!(screen(&mut chat).contains("4-23/32"));
    chat.event(&wheel(MouseEventKind::ScrollUp));
    assert!(screen(&mut chat).contains("1-20/32"));

    chat.key(KeyCode::PageDown.into());
    let last = screen(&mut chat);
    assert!(last.contains("13-32/32") && last.contains("user-5"));
    assert!(last.contains("Quota windows") && last.contains("Read "));
    chat.key(KeyCode::PageUp.into());
    assert!(screen(&mut chat).contains("1-20/32"));
    press(&mut chat, "G");
    assert!(screen(&mut chat).contains("user-5"));
    // Resizing clamps the offset and long lines wrap instead of disappearing.
    let tall = screen_at(&mut chat, 80, 40);
    assert!(tall.contains("user-1") && tall.contains("user-5"));
    chat.key(KeyCode::End.into());
    assert!(screen_at(&mut chat, 40, 16).contains("user-5"));
    chat.key(KeyCode::Home.into());
    assert!(screen_at(&mut chat, 40, 16).contains("user-1"));

    press(&mut chat, "Gq");
    assert_eq!(chat.talk.as_ref().unwrap().spot, spot);
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
    press(&mut chat, "U");
    assert!(screen(&mut chat).contains("1-20/32"));
    press(&mut chat, "U");
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
}

fn point(turn: Uuid, edge: &str, state: &str) -> TurnCheckpoint {
    TurnCheckpoint {
        turn,
        edge: edge.into(),
        state: state.into(),
        refname: None,
        commit: None,
        detail: (state == "failed").then(|| "index.lock exists".into()),
        at_ms: 0,
    }
}
/// Two turns, and the cursor on the first one.
fn two_turns(chat: &mut Chat) -> (Uuid, Uuid, Uuid) {
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    news(
        chat,
        first,
        said("a", ItemKind::AgentMessage, "one"),
        vec![],
    );
    news(
        chat,
        second,
        said("b", ItemKind::AgentMessage, "two"),
        vec![],
    );
    press(chat, "g");
    (thread, first, second)
}
fn plan(thread: Uuid, source: Uuid, edge: RestoreEdge) -> RestorePlan {
    RestorePlan {
        thread,
        source,
        edge,
        write: vec!["src/main.rs".into()],
        remove: vec!["notes.txt".into()],
        staged: vec!["src/main.rs".into()],
        skipped: vec!["big.bin".into()],
        warning: "Files only. The conversation stays at its current turn.".into(),
        confirm: "abc123".into(),
        backup: None,
    }
}

#[test]
fn the_focused_turn_shows_its_diff_and_a_missing_checkpoint_blocks_restore() {
    let (mut chat, orders) = chat();
    let (thread, first, second) = two_turns(&mut chat);
    press(&mut chat, "d");
    assert_eq!(orders.try_recv(), Ok(Order::Checkpoints { thread }));
    let turn = first;
    assert_eq!(orders.try_recv(), Ok(Order::Diff { thread, turn }));
    assert!(screen(&mut chat).contains("Loading"));
    chat.apply(Update::Checkpoints(Box::new(ThreadCheckpoints {
        thread,
        backups: vec![],
        checkpoints: vec![
            point(first, "start", "failed"),
            point(first, "end", "saved"),
            point(second, "start", "saved"),
        ],
        omitted: 0,
    })));
    chat.apply(Update::Diff(Box::new(TurnDiff {
        thread,
        turn: first,
        stat: " src/main.rs | 1 +".into(),
        patch: "--- a/src/main.rs\n+++ b/src/main.rs\n+fn main() {}\u{1b}[2J".into(),
        cut: true,
    })));
    let shown = screen(&mut chat);
    assert!(
        shown.contains("before: failed (index.lock exists)"),
        "{shown}"
    );
    assert!(shown.contains("after: saved"), "{shown}");
    assert!(shown.contains("+fn main() {}"), "{shown}");
    assert!(shown.contains("[patch cut]"), "{shown}");
    assert!(!shown.contains('\u{1b}'));
    // Nothing to go back to before this turn.
    press(&mut chat, "r");
    assert!(orders.try_recv().is_err());
    assert!(screen(&mut chat).contains("No checkpoint before this turn"));
    press(&mut chat, "R");
    let edge = RestoreEdge::End;
    let preview = Order::Restore {
        thread,
        source: first,
        edge,
        confirm: None,
    };
    assert_eq!(orders.try_recv(), Ok(preview));
    // A diff that comes late for another turn does not replace this one.
    chat.apply(Update::Diff(Box::new(TurnDiff {
        thread,
        turn: second,
        stat: String::new(),
        patch: "+other".into(),
        cut: false,
    })));
    assert!(!screen(&mut chat).contains("+other"));
    press(&mut chat, "q");
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
}

#[test]
fn a_restore_shows_what_changes_and_runs_only_after_yes() {
    let (mut chat, orders) = chat();
    let (thread, first, _) = two_turns(&mut chat);
    press(&mut chat, "d");
    while orders.try_recv().is_ok() {}
    chat.apply(Update::Checkpoints(Box::new(ThreadCheckpoints {
        thread,
        backups: vec![],
        checkpoints: vec![point(first, "start", "saved")],
        omitted: 0,
    })));
    press(&mut chat, "r");
    let edge = RestoreEdge::Start;
    let ask = |confirm: Option<&str>| Order::Restore {
        thread,
        source: first,
        edge,
        confirm: confirm.map(Into::into),
    };
    assert_eq!(orders.try_recv(), Ok(ask(None)));
    chat.apply(Update::Restore(Box::new(plan(thread, first, edge))));
    let shown = screen(&mut chat);
    for words in [
        "Write  src/main.rs",
        "Remove notes.txt",
        "Staged src/main.rs",
        "Kept   big.bin",
        "current files are saved first",
        "conversation stays",
        "y restore",
    ] {
        assert!(shown.contains(words), "{words}\n{shown}");
    }
    // Any other key says no and nothing is sent.
    press(&mut chat, "n");
    assert!(orders.try_recv().is_err());
    assert!(matches!(
        chat.talk.as_ref().unwrap().mode,
        Mode::Turn { .. }
    ));
    press(&mut chat, "r");
    assert_eq!(orders.try_recv(), Ok(ask(None)));
    chat.apply(Update::Restore(Box::new(plan(thread, first, edge))));
    press(&mut chat, "y");
    assert_eq!(orders.try_recv(), Ok(ask(Some("abc123"))));
    // A second y does not send it again.
    press(&mut chat, "y");
    assert!(orders.try_recv().is_err());
    // The files changed meanwhile: the daemon refuses and nothing was touched.
    chat.answered(ask(Some("abc123")), Err("conflict".into()));
    assert!(screen(&mut chat).contains("Not restored: conflict"));
    // Done: it reads the checkpoints again and says how to undo it.
    let backup = Uuid::now_v7();
    let done = RestorePlan {
        backup: Some(backup),
        ..plan(thread, first, edge)
    };
    // The user went back to the conversation before it was done.
    press(&mut chat, "q");
    chat.apply(Update::Restore(Box::new(done)));
    assert_eq!(orders.try_recv(), Ok(Order::Checkpoints { thread }));
    assert!(screen(&mut chat).contains("Restored. u undoes it"));
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
    press(&mut chat, "d");
    while orders.try_recv().is_ok() {}
    chat.apply(Update::Checkpoints(Box::new(ThreadCheckpoints {
        thread,
        backups: vec![backup, Uuid::now_v7()],
        checkpoints: vec![point(first, "start", "saved")],
        omitted: 0,
    })));
    press(&mut chat, "u");
    let undo = Order::Restore {
        thread,
        source: backup,
        edge: RestoreEdge::Undo,
        confirm: None,
    };
    assert_eq!(orders.try_recv(), Ok(undo));
}

#[test]
fn fork_from_a_turn_opens_a_new_thread_and_leaves_this_one() {
    let (mut chat, orders) = chat();
    let (thread, first, _) = two_turns(&mut chat);
    press(&mut chat, "f");
    let Ok(Order::Fork {
        thread: from,
        id,
        turn,
    }) = orders.try_recv()
    else {
        panic!("no fork");
    };
    assert_eq!((from, turn), (thread, first));
    assert!(orders.try_recv().is_err());
    // Still here until the daemon makes it.
    assert_eq!(chat.talk.as_ref().unwrap().thread, thread);
    let order = Order::Fork { thread, id, turn };
    chat.answered(order.clone(), Err("turn_active".into()));
    assert!(screen(&mut chat).contains("Not forked: turn_active"));
    chat.answered(order, Ok(()));
    let talk = chat.talk.as_ref().unwrap();
    assert_eq!((talk.thread, &talk.mode), (id, &Mode::Read));
    // From the diff of a turn too.
    let (mut chat, orders) = self::chat();
    let (thread, first, _) = two_turns(&mut chat);
    press(&mut chat, "d");
    while orders.try_recv().is_ok() {}
    press(&mut chat, "f");
    let Ok(Order::Fork {
        thread: from, turn, ..
    }) = orders.try_recv()
    else {
        panic!("no fork");
    };
    assert_eq!((from, turn), (thread, first));
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap().as_millis() as i64
}
fn limited(thread: Uuid, state: &str, resets_at_ms: Option<i64>) -> ThreadInfo {
    ThreadInfo {
        phase: "idle".into(),
        limit: Some(ThreadLimit {
            turn: Uuid::now_v7(),
            resets_at_ms,
            seen_at_ms: 0,
            state: state.into(),
            message: None,
        }),
        ..info(thread)
    }
}
fn now_is(chat: &mut Chat, info: ThreadInfo) {
    chat.apply(Update::Events {
        cut: false,
        events: vec![],
        info: Box::new(info),
        requests: vec![],
        queue: None,
        usage: None,
    });
}

#[test]
fn a_thread_stopped_by_a_limit_is_marked_and_goes_on_only_when_allowed() {
    let (mut chat, orders) = chat();
    let thread = Uuid::now_v7();
    let soon = Some(now_ms() + 90 * 60 * 1000);
    chat.apply(Update::Threads(vec![
        limited(thread, "waiting", soon),
        info(Uuid::now_v7()),
    ]));
    assert!(screen(&mut chat).contains("[limit]"));
    press(&mut chat, "\r");
    now_is(&mut chat, limited(thread, "waiting", soon));
    let shown = screen(&mut chat);
    assert!(shown.contains("usage limit"), "{shown}");
    assert!(shown.contains("L limit"), "{shown}");
    press(&mut chat, "L");
    let shown = screen(&mut chat);
    assert!(shown.contains("stopped at its usage limit"), "{shown}");
    assert!(shown.contains("ends in 1 h"), "{shown}");
    assert!(shown.contains("c go on by itself"), "{shown}");
    press(&mut chat, "c");
    let go_on = Order::Continue { thread, text: None };
    assert_eq!(orders.try_recv(), Ok(go_on.clone()));
    chat.answered(go_on, Ok(()));
    assert!(screen(&mut chat).contains("goes on by itself"));
    now_is(&mut chat, limited(thread, "scheduled", soon));
    assert!(screen(&mut chat).contains("It goes on by itself in 1 h"));
    // Without a time from the provider it cannot be scheduled.
    now_is(&mut chat, limited(thread, "waiting", None));
    let shown = screen(&mut chat);
    assert!(shown.contains("did not say when it ends"), "{shown}");
    press(&mut chat, "c");
    assert!(orders.try_recv().is_err());
    // A limit whose end has come cannot be scheduled either.
    now_is(&mut chat, limited(thread, "waiting", Some(now_ms() - 1000)));
    assert!(screen(&mut chat).contains("said it ended"));
    press(&mut chat, "c");
    assert!(orders.try_recv().is_err());
    assert!(screen(&mut chat).contains("already ended"));
    // It went on: the view goes back to the conversation.
    now_is(&mut chat, info(thread));
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
    assert!(screen(&mut chat).contains("does not stop it any more"));
    // A thread without a limit says so.
    now_is(&mut chat, info(thread));
    press(&mut chat, "L");
    assert!(orders.try_recv().is_err());
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
}

#[test]
fn another_provider_gets_only_the_context_the_user_reviewed() {
    let (mut chat, orders) = chat();
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    now_is(&mut chat, limited(thread, "waiting", None));
    press(&mut chat, "L");
    assert!(screen(&mut chat).contains("closes the agent of this one first"));
    press(&mut chat, "p");
    // `one` answers now, so `two` is the only other one. Its agent is open.
    assert_eq!(orders.try_recv(), Ok(Order::Close { thread }));
    let preview = Order::Handoff {
        thread,
        vendor: "two".into(),
        submit: None,
    };
    assert_eq!(orders.try_recv(), Ok(preview));
    chat.apply(Update::Handoff(Box::new(HandoffPlan {
        thread,
        from: "one".into(),
        vendor: "two".into(),
        mode: "ask".into(),
        context: "Summary: fix the bug\u{1b}[2J".into(),
        warning: "New ACP session in the same folder.".into(),
        confirm: "h1".into(),
    })));
    let shown = screen(&mut chat);
    for words in [
        "one to two",
        "Summary: fix the bug",
        "New ACP session",
        "y send",
        "e edit",
    ] {
        assert!(shown.contains(words), "{words}\n{shown}");
    }
    assert!(!shown.contains('\u{1b}'));
    // Edited in the composer, then reviewed again.
    press(&mut chat, "e!");
    press(&mut chat, "\u{1b}");
    assert!(screen(&mut chat).contains("fix the bug [2J!"));
    press(&mut chat, "y");
    let Ok(Order::Handoff {
        submit:
            Some(HandoffSubmit {
                request_id,
                confirm,
                text,
            }),
        ..
    }) = orders.try_recv()
    else {
        panic!("not sent");
    };
    // What it gets is what was on the screen, without what a terminal obeys.
    assert_eq!((&*confirm, &*text), ("h1", "Summary: fix the bug [2J!"));
    let sent = |text: &str| Order::Handoff {
        thread,
        vendor: "two".into(),
        submit: Some(HandoffSubmit {
            request_id,
            confirm: "h1".into(),
            text: text.into(),
        }),
    };
    chat.answered(sent(&text), Err("conflict".into()));
    assert!(screen(&mut chat).contains("Not switched: conflict"));
    // The same request again, so it cannot arrive twice.
    press(&mut chat, "y");
    assert_eq!(orders.try_recv(), Ok(sent(&text)));
    chat.answered(sent(&text), Ok(()));
    assert!(screen(&mut chat).contains("two answers from now on"));
    let talk = chat.talk.as_ref().unwrap();
    assert_eq!(talk.mode, Mode::Read);
    assert!(talk.handoff.is_none());
}

#[test]
fn remote_context_notice_shows_provenance_and_access_decision() {
    let (mut chat, _) = chat();
    chat.enter(Uuid::now_v7(), Mode::Read);
    let note = "Remote result r (review required)\nTask t / attempt a / fence 1\nMachine b / profile tester\nSource turn c / revision 3 / current 8\nReference only. Content withheld.";
    news(
        &mut chat,
        Uuid::now_v7(),
        said("remote-result:r", ItemKind::Notice, note),
        vec![],
    );
    let view = screen(&mut chat);
    for line in note.lines() {
        assert!(view.contains(line), "{view}");
    }
}

#[test]
fn the_header_names_the_account_next_to_the_vendor() {
    let (mut chat, _orders) = chat();
    let thread = Uuid::now_v7();
    let with = |alias: Option<&str>| ThreadInfo {
        vendor: Some("claude".into()),
        account: Some(poimen_protocol::v2::threads::ThreadAccount {
            id: "id-a".into(),
            provider: "claude".into(),
            alias: alias.map(str::to_owned),
        }),
        ..info(thread)
    };
    chat.apply(Update::Threads(vec![with(Some("work"))]));
    press(&mut chat, "\r");
    now_is(&mut chat, with(Some("work")));
    assert!(screen(&mut chat).contains("claude@work"));
    now_is(&mut chat, with(None));
    assert!(screen(&mut chat).contains("claude@unlinked"));
}

#[test]
fn u_refreshes_usage_on_open_and_accounts_overlay_preserves_chat_scroll_and_draft() {
    let (mut chat, orders) = chat();
    let thread = Uuid::now_v7();
    chat.enter(thread, Mode::Read);
    news(
        &mut chat,
        thread,
        said("m1", ItemKind::AgentMessage, &"line\n".repeat(40)),
        vec![],
    );
    // Scroll to top of conversation, enter Write mode, type a draft message.
    press(&mut chat, "g");
    let spot_before = chat.talk.as_ref().unwrap().spot;
    press(&mut chat, "i");
    press(&mut chat, "borrador en curso sin enviar");
    assert_eq!(chat.drafts[&thread].text, "borrador en curso sin enviar");

    // Simulate opening AccountsStudio over :chat, navigating, and cancelling with Esc.
    let tmp = std::env::temp_dir().join(format!("poimen-chat-481-{}", std::process::id()));
    let mut studio = crate::accounts_studio::AccountsStudio::open(
        &tmp,
        Some("w1".into()),
        std::collections::BTreeSet::new(),
    );
    assert_eq!(
        studio.handle_key(KeyCode::Esc.into()),
        crate::accounts_studio::AccountsEffect::Close
    );

    // Chat scroll position and draft text are 100% preserved!
    assert_eq!(chat.talk.as_ref().unwrap().spot, spot_before);
    assert_eq!(chat.drafts[&thread].text, "borrador en curso sin enviar");
    assert!(screen(&mut chat).contains("borrador en curso sin enviar"));

    // Returning to Read mode and pressing U triggers an on-demand Order::Usage refresh.
    press(&mut chat, "\u{1b}");
    while orders.try_recv().is_ok() {}
    press(&mut chat, "U");
    assert_eq!(orders.try_recv(), Ok(Order::Usage { thread }));
    assert_eq!(chat.talk.as_ref().unwrap().spot, spot_before);
}

#[test]
fn tab_changes_only_the_presentation_even_with_a_request_and_a_draft() {
    let (mut chat, orders) = chat();
    let (thread, first, second) = two_turns(&mut chat);
    let request = permission(thread, "review me");
    news(&mut chat, second, vec![], vec![request.clone()]);
    assert!(screen_at(&mut chat, 80, 23).contains("[Terminal]  Chat"));
    press(&mut chat, "ihello");
    chat.paste("\nworld");
    let at = chat.drafts[&thread].at;
    press(&mut chat, "\t");
    let shown = screen_at(&mut chat, 80, 23);
    assert!(
        shown.contains("Terminal  [Chat]") && shown.contains("| two"),
        "{shown}"
    );
    assert!(shown.contains("Esc, then a to answer"));
    assert_eq!(chat.talk.as_ref().unwrap().focused(), Some(second));
    press(&mut chat, "\u{1b}gG\t");
    assert_eq!(chat.talk.as_ref().unwrap().focused(), Some(first));
    assert_eq!(chat.drafts[&thread].text, "hello\nworld");
    assert_eq!(chat.drafts[&thread].at, at);
    assert_eq!(
        chat.talk.as_ref().unwrap().requests[0].request,
        request.request
    );
    press(&mut chat, "a\t");
    assert_eq!(
        chat.talk.as_ref().unwrap().presentation,
        Presentation::Terminal
    );
    assert!(matches!(
        chat.talk.as_ref().unwrap().mode,
        Mode::Answer { .. }
    ));
    assert!(orders.try_recv().is_err());
}

#[test]
fn searching_and_pasting_are_local_until_a_turn_is_chosen() {
    let (mut chat, orders) = chat();
    let (_, first, second) = two_turns(&mut chat);
    chat.key(KeyCode::F(1).into());
    chat.paste("find turn");
    press(&mut chat, "\r");
    assert!(screen(&mut chat).contains("Find in loaded turns"));
    chat.paste("TWO");
    assert!(!screen(&mut chat).contains("  one "));
    news(
        &mut chat,
        Uuid::now_v7(),
        said("c", ItemKind::UserMessage, "two again"),
        vec![],
    );
    press(&mut chat, "\r");
    assert_eq!(chat.talk.as_ref().unwrap().focused(), Some(second));
    press(&mut chat, "/one\u{1b}");
    assert_eq!(chat.talk.as_ref().unwrap().focused(), Some(second));
    press(&mut chat, "/one\r");
    assert_eq!(chat.talk.as_ref().unwrap().focused(), Some(first));
    press(&mut chat, "/nothing\r");
    assert!(screen(&mut chat).contains("No matches"));
    assert_eq!(control(&mut chat, 'c'), After::Stay);
    assert!(orders.try_recv().is_err());
}

#[test]
fn a_thread_action_is_filtered_and_close_needs_explicit_confirmation() {
    let (mut chat, orders) = chat();
    let (thread, _, _) = two_turns(&mut chat);
    press(&mut chat, ":rename\r");
    chat.paste("Tests");
    press(&mut chat, "\r");
    assert_eq!(
        orders.try_recv().unwrap(),
        Order::Rename {
            thread,
            title: "Tests".into()
        }
    );
    press(&mut chat, ":close\r\r");
    assert!(screen(&mut chat).contains("Close the agent?"));
    chat.paste("y");
    press(&mut chat, "\u{1b}");
    assert!(orders.try_recv().is_err());
    press(&mut chat, "Xy");
    assert_eq!(orders.try_recv().unwrap(), Order::Close { thread });
}

#[test]
fn attachments_are_reviewed_and_retry_the_identical_snapshot_in_order() {
    let (mut chat, orders) = chat();
    let (thread, _, _) = two_turns(&mut chat);
    let root = std::env::temp_dir().join(format!("poimen-tui-{thread}"));
    std::fs::create_dir_all(root.join("docs")).unwrap();
    let path = root.join("docs/report.txt");
    std::fs::write(&path, "first").unwrap();
    std::fs::write(root.join("next"), "second").unwrap();
    chat.talk.as_mut().unwrap().info.as_mut().unwrap().cwd =
        GitPath::new(root.as_os_str().as_bytes());
    press(&mut chat, "iread");
    control(&mut chat, 'o');
    press(&mut chat, "docs\rreport\r");
    assert!(screen(&mut chat).contains("1 attached"));
    std::fs::write(&path, "edited after selection").unwrap();
    control(&mut chat, 'o');
    press(&mut chat, "next\r");
    control(&mut chat, 't');
    assert!(chat.note.contains("Corrections cannot"));
    press(&mut chat, "\t\r");
    let shown = screen(&mut chat);
    assert!(
        shown.contains("docs/report.txt") && shown.contains("6 B  next"),
        "{shown}"
    );
    chat.paste("y");
    press(&mut chat, "\r\u{1b}\r");
    assert!(orders.try_recv().is_err());
    press(&mut chat, "y");
    let order = orders.try_recv().unwrap();
    let ids = vec![Uuid::now_v7(), Uuid::now_v7()];
    let op = order
        .clone()
        .operation(|_, files| {
            assert_eq!(&*files[0].bytes, b"first");
            assert_eq!(&*files[1].bytes, b"second");
            Ok(ids.clone())
        })
        .unwrap();
    assert!(
        matches!(op,Operation::ThreadSendAttached { attachments, text, .. } if attachments == ids && text == "read")
    );
    chat.answered(order.clone(), Err("transport".into()));
    press(&mut chat, "\ry");
    assert_eq!(orders.try_recv().unwrap(), order);
    chat.answered(order.clone(), Err("missing capability".into()));
    control(&mut chat, 'o');
    press(&mut chat, "\r\u{1b}\ry");
    let Order::Send { id, files, .. } = orders.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(files.len(), 1);
    assert!(matches!(order,Order::Send{id: previous, ..} if previous != id));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn file_browser_rejects_empty_large_and_outside_files() {
    let thread = Uuid::now_v7();
    let root = std::env::temp_dir().join(format!("poimen-tui-{thread}"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("empty"), "").unwrap();
    std::fs::write(root.join("large"), vec![0; 512 * 1024 + 1]).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", root.join("link")).unwrap();
    let mut info = info(thread);
    info.cwd = GitPath::new(root.as_os_str().as_bytes());
    let mut browser = files::Browser::new(&info).unwrap();
    assert!(browser.visit("../").is_err());
    let mut files = vec![];
    for path in ["empty", "large", "link", "/etc/hosts", "../"] {
        assert!(browser.add(path, &mut files).is_err(), "{path}");
    }
    assert!(files.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copy_and_reply_use_the_selected_item_and_never_send_it() {
    let (mut chat, orders) = chat();
    let (thread, _, _) = two_turns(&mut chat);
    press(&mut chat, ":copy");
    assert_eq!(chat.key(KeyCode::Enter.into()), After::Copy("one".into()));
    press(&mut chat, "iold draft\u{1b}\t/two\rR");
    assert_eq!(chat.drafts[&thread].text, "old draft\n> two\n");
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Write);
    assert!(orders.try_recv().is_err());
}

#[test]
fn turn_search_reveals_a_match_inside_a_folded_result() {
    let (mut chat, orders) = chat();
    two_turns(&mut chat);
    news(
        &mut chat,
        Uuid::now_v7(),
        said("result", ItemKind::ToolResult, "first\nrésumé text"),
        vec![],
    );
    press(&mut chat, "/resume\r");
    assert!(screen(&mut chat).contains("résumé text"));
    assert!(orders.try_recv().is_err());
}

#[test]
fn actions_in_the_composer_dont_consume_shortcuts_in_the_draft() {
    let (mut chat, orders) = chat();
    let (thread, _, _) = two_turns(&mut chat);
    press(&mut chat, "i:?/yX");
    chat.key(KeyCode::F(1).into());
    let shown = screen_at(&mut chat, 80, 23);
    assert!(
        shown.contains("Thread actions") && shown.contains("Close the agent..."),
        "{shown}"
    );
    press(&mut chat, "change view\r");
    assert_eq!(chat.talk.as_ref().unwrap().presentation, Presentation::Chat);
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Write);
    assert_eq!(chat.drafts[&thread].text, ":?/yX");
    assert!(orders.try_recv().is_err());
}

#[test]
fn mentions_only_complete_on_selection_and_delete_removes_files_from_the_draft() {
    let (mut chat, orders) = chat();
    let (thread, _, _) = two_turns(&mut chat);
    let root = std::env::temp_dir().join(format!("poimen-tui-{thread}"));
    std::fs::create_dir_all(root.join("docs")).unwrap();
    let path = root.join("docs/report.txt");
    std::fs::write(&path, "content").unwrap();
    chat.talk.as_mut().unwrap().info.as_mut().unwrap().cwd =
        GitPath::new(root.as_os_str().as_bytes());
    press(&mut chat, "iRead ");
    chat.paste("@docs/rep");
    assert!(!chat.files.contains_key(&thread));
    control(&mut chat, 'o');
    assert!(screen(&mut chat).contains("> rep_"));
    press(&mut chat, "\u{1b}");
    assert_eq!(chat.drafts[&thread].text, "Read @docs/rep");
    control(&mut chat, 'o');
    press(&mut chat, "\r!\r");
    assert_eq!(chat.drafts[&thread].text, "Read @docs/report.txt!");
    assert_eq!(chat.files[&thread].len(), 1);
    chat.key(KeyCode::Delete.into());
    assert!(!chat.files.contains_key(&thread));
    assert!(orders.try_recv().is_err());
    assert!(path.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_account_picker_revalidates_ownership_before_delivering_a_draft() {
    let (mut chat, orders) = chat();
    let thread = Uuid::now_v7();
    let account = |id: &str| ThreadAccount {
        id: id.into(),
        provider: "one".into(),
        alias: Some("shared alias".into()),
    };
    let bound = |id: &str| ThreadInfo {
        account: Some(account(id)),
        ..info(thread)
    };
    chat.account = Some(account("a"));
    chat.apply(Update::Threads(vec![
        ThreadInfo {
            workspace: "w2".into(),
            ..bound("a")
        },
        bound("b"),
        bound("a"),
    ]));
    assert_eq!(chat.threads.as_ref().unwrap(), &[bound("a")]);
    press(&mut chat, "\riheld draft");
    now_is(&mut chat, bound("b"));
    assert!(chat.talk.is_none());
    assert!(chat.note.contains("ownership"));
    assert_eq!(chat.drafts[&thread].text, "held draft");
    assert!(orders.try_recv().is_err());
}

#[test]
fn chat_left_click_opens_threads_folds_tools_toggles_presentation_and_focuses_composer() {
    let (mut chat, _orders) = chat();
    let t1 = Uuid::now_v7();
    let t2 = Uuid::now_v7();
    let mut first = info(t1);
    first.title = "Auth refactor".into();
    first.vendor = Some("Anthropic".into());
    let mut second = info(t2);
    second.title = "Fix daemon".into();
    second.vendor = Some("OpenAI".into());
    chat.apply(Update::Threads(vec![first, second]));
    let list_screen = screen(&mut chat);

    // Rule 9 & 10: product names only, status trailing on right of thread list rows.
    assert!(
        !list_screen.contains("Anthropic") && !list_screen.contains("OpenAI"),
        "{list_screen}"
    );
    assert!(
        list_screen.contains("Auth refactor (Claude)")
            && list_screen.contains("Fix daemon (Codex)"),
        "{list_screen}"
    );
    let auth_line = list_screen
        .lines()
        .find(|l| l.contains("Auth refactor"))
        .unwrap();
    assert!(
        auth_line.find("Auth refactor").unwrap() < auth_line.find("[working]").unwrap(),
        "status must trail thread title: {auth_line:?}"
    );

    let click = |column, row| {
        Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    // Click row 2 (second thread): first click selects, second click enters thread.
    chat.event(&click(10, 2));
    assert_eq!(chat.selected, Some(t2));
    assert!(chat.talk.is_none());
    chat.event(&click(10, 2));
    assert_eq!(chat.talk.as_ref().map(|t| t.thread), Some(t2));

    // Populate a foldable tool result, render, and click it to unfold and refold.
    let turn = Uuid::now_v7();
    news(
        &mut chat,
        turn,
        said("tool", ItemKind::ToolResult, "line 1\nline 2\nline 3"),
        vec![],
    );
    let _ = screen(&mut chat);
    assert!(!chat.talk.as_ref().unwrap().items[0].open);
    chat.event(&click(5, 1));
    assert!(chat.talk.as_ref().unwrap().items[0].open);
    let _ = screen(&mut chat);
    chat.event(&click(5, 1));
    assert!(!chat.talk.as_ref().unwrap().items[0].open);

    // Click header presentation toggle switches Terminal <-> Chat.
    assert_eq!(
        chat.talk.as_ref().unwrap().presentation,
        Presentation::Terminal
    );
    chat.event(&click(4, 0));
    assert_eq!(chat.talk.as_ref().unwrap().presentation, Presentation::Chat);

    // Click bottom of body focuses composer (`Mode::Write`).
    let _ = screen(&mut chat);
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Read);
    chat.event(&click(5, 22));
    assert_eq!(chat.talk.as_ref().unwrap().mode, Mode::Write);
}
