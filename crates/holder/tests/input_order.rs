use poimen_holder::input::{
    BRACKETED_PASTE_END, BRACKETED_PASTE_START, InputBudgetError, OrderedInputWriter,
    USER_INPUT_BUDGET_BYTES, VT_REPLY_BUDGET_BYTES,
};
use std::io::{self, Write};

/// Test sink that accepts at most `limit` bytes per `write()` call to exercise partial writes.
struct PartialSink {
    limit: usize,
    written: Vec<u8>,
}

impl Write for PartialSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(self.limit);
        self.written.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn saturation_preserves_order_and_allows_vt_replies_to_progress() {
    let mut writer = OrderedInputWriter::default();
    assert_eq!(USER_INPUT_BUDGET_BYTES, 1024 * 1024);
    assert_eq!(VT_REPLY_BUDGET_BYTES, 64 * 1024);

    // Fill the entire 1 MiB user input budget with ordered blocks.
    let half = vec![b'A'; 512 * 1024];
    let rest = vec![b'B'; 512 * 1024];
    writer.enqueue_user(half).unwrap();
    writer.enqueue_user(rest).unwrap();
    assert_eq!(writer.user_queued_bytes(), USER_INPUT_BUDGET_BYTES);

    // Further user writes are rejected cleanly without corrupting queued order.
    assert!(matches!(
        writer.enqueue_user(b"overflow".to_vec()),
        Err(InputBudgetError::UserBudgetExceeded { .. })
    ));

    // VT protocol reply STILL fits in its separate 64 KiB reserved budget and drains first!
    writer.enqueue_vt_reply(b"\x1b[12;34R".to_vec()).unwrap();

    let mut sink = PartialSink {
        limit: 5,
        written: Vec::new(),
    };
    let n = writer.flush_step(&mut sink, 8).unwrap();
    assert_eq!(n, 8);
    assert_eq!(&sink.written, b"\x1b[12;34R");
    assert_eq!(writer.reply_queued_bytes(), 0);

    // Now drain user data and confirm A precedes B in strict FIFO order.
    let mut user_sink = PartialSink {
        limit: 65_536,
        written: Vec::new(),
    };
    while writer.user_queued_bytes() > 0 {
        let wrote = writer.flush_step(&mut user_sink, 131_072).unwrap();
        assert!(wrote > 0);
    }
    assert_eq!(user_sink.written.len(), USER_INPUT_BUDGET_BYTES);
    assert!(user_sink.written[..512 * 1024].iter().all(|&b| b == b'A'));
    assert!(user_sink.written[512 * 1024..].iter().all(|&b| b == b'B'));
}

#[test]
fn canceling_bracketed_paste_midstream_emits_closing_delimiter_before_next_keypress() {
    let mut writer = OrderedInputWriter::default();
    writer
        .enqueue_bracketed_paste(b"CHUNK1CHUNK2CHUNK3", 6)
        .unwrap();

    let mut sink = PartialSink {
        limit: 12,
        written: Vec::new(),
    };
    // Write opening delimiter (6 bytes) + first chunk (6 bytes) -> paste is now active midstream.
    writer.flush_step(&mut sink, 12).unwrap();
    assert!(writer.is_paste_active());
    assert_eq!(&sink.written, b"\x1b[200~CHUNK1");

    // Cancel midstream and queue the user's next keypress (`q`).
    writer.cancel_bracketed_paste();
    assert!(!writer.is_paste_active());
    writer.enqueue_user(b"q".to_vec()).unwrap();

    while writer.user_queued_bytes() > 0 {
        writer.flush_step(&mut sink, 64).unwrap();
    }

    // Must contain start delimiter, first chunk, closing delimiter, and next keypress — NEVER CHUNK2/CHUNK3.
    let mut expected = Vec::new();
    expected.extend_from_slice(BRACKETED_PASTE_START);
    expected.extend_from_slice(b"CHUNK1");
    expected.extend_from_slice(BRACKETED_PASTE_END);
    expected.push(b'q');
    assert_eq!(sink.written, expected);
}

#[test]
fn literal_input_and_paste_payload_do_not_change_delimiter_state() {
    let mut writer = OrderedInputWriter::default();
    let mut bytes = Vec::new();
    writer.enqueue_user(BRACKETED_PASTE_START.to_vec()).unwrap();
    writer.flush_step(&mut bytes, 64).unwrap();
    assert!(
        !writer.is_paste_active(),
        "literal bytes are not a paste command"
    );
    writer
        .enqueue_bracketed_paste(BRACKETED_PASTE_END, 6)
        .unwrap();
    writer.flush_step(&mut bytes, 12).unwrap();
    assert!(
        writer.is_paste_active(),
        "payload bytes cannot close the paste"
    );
    writer.cancel_bracketed_paste();
    writer.flush_step(&mut bytes, 64).unwrap();
    assert_eq!(bytes, b"\x1b[200~\x1b[200~\x1b[201~\x1b[201~");
}

#[test]
fn cancellation_finishes_a_partial_delimiter_only_once() {
    for n in [2, 11] {
        let mut writer = OrderedInputWriter::default();
        let mut bytes = Vec::new();
        writer.enqueue_bracketed_paste(b"abc", 3).unwrap();
        writer.flush_step(&mut bytes, n).unwrap();
        writer.cancel_bracketed_paste();
        writer.cancel_bracketed_paste();
        writer.enqueue_user(b"q".to_vec()).unwrap();
        writer.flush_step(&mut bytes, 64).unwrap();
        let body = if n == 2 { &b""[..] } else { b"abc" };
        assert_eq!(
            bytes,
            [BRACKETED_PASTE_START, body, BRACKETED_PASTE_END, b"q"].concat()
        );
    }
}
