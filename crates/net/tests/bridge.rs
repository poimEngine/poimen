use poimen_net::{Closed, Frame, Inbox, Limits, MAX_FRAME_BYTES, Net, SendError, sim};
use std::time::{Duration, Instant};

fn frame(n: u32) -> Frame {
    Frame {
        peer: "p".into(),
        payload: n.to_le_bytes().to_vec(),
    }
}

fn number(frame: &Frame) -> u32 {
    u32::from_le_bytes(frame.payload[..4].try_into().unwrap())
}

fn pair(limits: Limits, capacity: usize, delay: Duration) -> ((Net, Inbox), (Net, Inbox)) {
    let (a, b) = sim::pair(capacity, delay);
    (
        Net::start(a, limits).unwrap(),
        Net::start(b, limits).unwrap(),
    )
}

fn drain(inbox: &Inbox, count: usize, within: Duration) -> Vec<u32> {
    let deadline = Instant::now() + within;
    let mut seen = vec![];
    while seen.len() < count && Instant::now() < deadline {
        if let Ok(Some(f)) = inbox.recv_timeout(Duration::from_millis(20)) {
            seen.push(number(&f));
        }
    }
    seen
}

#[test]
fn frames_arrive_in_order_in_both_directions() {
    let ((a, a_in), (b, b_in)) = pair(Limits::default(), 8, Duration::ZERO);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in 0..500 {
                a.send_timeout(frame(n), Duration::from_secs(5)).unwrap();
            }
        });
        scope.spawn(|| {
            for n in 0..500 {
                b.send_timeout(frame(1000 + n), Duration::from_secs(5))
                    .unwrap();
            }
        });
        let from_a = scope.spawn(move || drain(&b_in, 500, Duration::from_secs(10)));
        let from_b = scope.spawn(move || drain(&a_in, 500, Duration::from_secs(10)));
        assert_eq!(from_a.join().unwrap(), (0..500).collect::<Vec<_>>());
        assert_eq!(from_b.join().unwrap(), (1000..1500).collect::<Vec<_>>());
    });
    assert_eq!(a.stats().sent, 500);
    assert_eq!(b.stats().received, 500);
}

#[test]
fn an_oversized_frame_is_refused() {
    let ((a, _a_in), (_b, _b_in)) = pair(Limits::default(), 8, Duration::ZERO);
    let big = Frame {
        peer: "p".into(),
        payload: vec![0; MAX_FRAME_BYTES + 1],
    };
    assert_eq!(a.send(big), Err(SendError::TooLarge));
}

#[test]
fn a_reader_that_stops_pushes_back_instead_of_growing_memory() {
    let limits = Limits {
        outbound: 4,
        inbound: 4,
    };
    let ((a, _a_in), (b, b_in)) = pair(limits, 2, Duration::ZERO);
    // b's daemon never reads: only a bounded number of frames can be accepted.
    let mut accepted = vec![];
    for n in 0..1000 {
        match a.send_timeout(frame(n), Duration::from_millis(50)) {
            Ok(()) => accepted.push(n),
            Err(SendError::Full(_)) => break,
            Err(other) => panic!("{other:?}"),
        }
    }
    assert!(
        accepted.len() < 40,
        "{} frames accepted with every queue bounded",
        accepted.len()
    );
    assert!(
        b.stats().inbound_stalls > 0,
        "the bridge never held a frame"
    );
    // Reading again lets every accepted frame through, in order, with none lost.
    assert_eq!(
        drain(&b_in, accepted.len(), Duration::from_secs(5)),
        accepted
    );
}

#[test]
fn a_stalled_inbox_does_not_freeze_outbound_traffic() {
    let limits = Limits {
        outbound: 4,
        inbound: 2,
    };
    let ((a, a_in), (b, b_in)) = pair(limits, 64, Duration::ZERO);
    // Fill b's inbox and leave it unread, so b holds a frame.
    for n in 0..10 {
        a.send_timeout(frame(n), Duration::from_secs(1)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(b.stats().inbound_stalls > 0);
    // b can still send to a.
    b.send_timeout(frame(99), Duration::from_secs(2)).unwrap();
    assert_eq!(drain(&a_in, 1, Duration::from_secs(2)), vec![99]);
    drop(b_in);
}

#[test]
fn a_slow_link_makes_send_timeout_give_the_frame_back() {
    let limits = Limits {
        outbound: 1,
        inbound: 1,
    };
    let ((a, _a_in), (_b, _b_in)) = pair(limits, 1, Duration::from_millis(200));
    let mut refused = false;
    for n in 0..20 {
        if let Err(SendError::Full(back)) = a.send_timeout(frame(n), Duration::from_millis(20)) {
            assert_eq!(number(&back), n);
            refused = true;
            break;
        }
    }
    assert!(refused, "a slow link never refused a frame");
}

#[test]
fn shutdown_cancels_a_blocked_send_and_ends_the_thread() {
    let limits = Limits {
        outbound: 2,
        inbound: 2,
    };
    // The link is slow, so a send is in flight when shutdown arrives.
    let ((a, _a_in), (_b, _b_in)) = pair(limits, 1, Duration::from_secs(60));
    for n in 0..4 {
        let _ = a.send(frame(n));
    }
    let started = Instant::now();
    a.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(a.send(frame(9)), Err(SendError::Closed));
    a.shutdown(); // twice is fine
}

#[test]
fn shutdown_with_an_idle_link_and_drop_both_end_cleanly() {
    let ((a, _a_in), (b, _b_in)) = pair(Limits::default(), 8, Duration::ZERO);
    let started = Instant::now();
    a.shutdown();
    drop(b);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_peer_that_leaves_ends_the_bridge_and_the_inbox() {
    let ((a, a_in), (b, b_in)) = pair(Limits::default(), 8, Duration::ZERO);
    drop(b_in);
    b.shutdown();
    drop(b);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match a_in.recv_timeout(Duration::from_millis(20)) {
            Err(Closed) => break,
            Ok(_) => assert!(Instant::now() < deadline, "the inbox never closed"),
        }
    }
    assert_eq!(a.send(frame(1)), Err(SendError::Closed));
}
