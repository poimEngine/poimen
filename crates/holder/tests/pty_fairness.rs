use poimen_holder::output::{
    BoundedOutputQueue, FairOutputDrainer, MAX_QUEUED_BLOCKS, OUTPUT_BLOCK_BYTES,
};
use poimen_holder::pty::{Pty, Size};
use std::io::{Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn slow_consumer_queue_stays_bounded_and_preserves_order() {
    let mut q = BoundedOutputQueue::new(4, 8);
    for i in 0..8u8 {
        q.push(&[b'A' + i; 8]);
    }
    assert_eq!(q.block_len(), 4);
    assert_eq!(q.queued_bytes(), 32);
    assert_eq!(q.dropped_bytes(), 32);

    // Remaining blocks must be the latest 4 in exact FIFO order: E, F, G, H.
    let mut out = Vec::new();
    while let Some(b) = q.pop_block() {
        out.push(b[0]);
    }
    assert_eq!(out, vec![b'E', b'F', b'G', b'H']);
}

#[test]
fn saturating_one_pty_never_starves_32_exchanges_on_a_concurrent_session() {
    let size = Size { rows: 24, cols: 80 };

    // Busy PTY continuously floods output to saturate its output queue.
    let (mut busy_pty, mut busy_reader, _busy_input) = Pty::spawn(
        "/bin/sh",
        &[
            "-c".into(),
            "awk 'BEGIN{while(1) printf \"FLOOD_LINE_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\\n\"}'".into(),
        ],
        None,
        size,
    )
    .unwrap();

    // Interactive PTY echoes numbered probes one by one.
    let (mut inter_pty, mut inter_reader, mut inter_input) = Pty::spawn(
        "/bin/sh",
        &[
            "-c".into(),
            "stty -echo; while IFS= read -r line; do printf 'ACK:%s\\n' \"$line\"; done".into(),
        ],
        None,
        size,
    )
    .unwrap();

    // Separate per-session bounded channels matching the per-session queue architecture so one
    // saturating PTY cannot crowd out a sibling before reaching the fair drainer.
    let (tx_busy, rx_busy) = mpsc::sync_channel::<Vec<u8>>(MAX_QUEUED_BLOCKS);
    let (tx_inter, rx_inter) = mpsc::sync_channel::<Vec<u8>>(MAX_QUEUED_BLOCKS);
    thread::spawn(move || {
        let mut buf = [0u8; OUTPUT_BLOCK_BYTES];
        while let Ok(n) = busy_reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            match tx_busy.try_send(buf[..n].to_vec()) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                Err(mpsc::TrySendError::Disconnected(_)) => break,
            }
        }
    });
    thread::spawn(move || {
        let mut buf = [0u8; OUTPUT_BLOCK_BYTES];
        while let Ok(n) = inter_reader.read(&mut buf) {
            if n == 0 || tx_inter.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut drainer = FairOutputDrainer::<u8>::default();
    drainer.register(1);
    drainer.register(2);

    let mut inter_buf = String::new();
    for seq in 0..32u32 {
        let probe = format!("EXCHANGE_{seq:02}");
        inter_input
            .write_all(format!("{probe}\n").as_bytes())
            .unwrap();
        inter_input.flush().unwrap();

        let expected = format!("ACK:{probe}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !inter_buf.contains(&expected) {
            for _ in 0..16 {
                match rx_busy.try_recv() {
                    Ok(chunk) => drainer.push(1, &chunk),
                    Err(_) => break,
                }
            }
            for _ in 0..16 {
                match rx_inter.try_recv() {
                    Ok(chunk) => drainer.push(2, &chunk),
                    Err(_) => break,
                }
            }
            // Busy queue must never exceed its configured cap.
            if let Some(bq) = drainer.queue(1) {
                assert!(bq.block_len() <= MAX_QUEUED_BLOCKS);
            }
            for (id, block) in drainer.drain_turn() {
                if id == 2 {
                    inter_buf.push_str(&String::from_utf8_lossy(&block));
                }
            }
            assert!(
                Instant::now() < deadline,
                "interactive session starved on exchange {seq}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    let _ = busy_pty.kill();
    let _ = inter_pty.kill();
}
