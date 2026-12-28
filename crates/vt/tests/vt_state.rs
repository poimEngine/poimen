use poimen_vt::{Color, FLAG_BOLD, FLAG_INVERSE, FLAG_ITALIC, FLAG_UNDERLINE, Screen};

/// Feed `bytes` in fixed-size chunks and return the resulting snapshot (ignoring `seq`).
fn replay_chunked(rows: u16, cols: u16, bytes: &[u8], chunk_size: usize) -> poimen_vt::Snapshot {
    let mut screen = Screen::new(rows, cols, 1000);
    for chunk in bytes.chunks(chunk_size) {
        screen.feed(chunk);
    }
    let mut snap = screen.snapshot();
    snap.seq = 0;
    snap
}

#[test]
fn whole_buffer_and_fragmented_replays_match_for_unicode_and_control_sequences() {
    // Mix ASCII, CJK wide chars, combining diacritics, emoji, and ANSI SGR/cursor sequences.
    let stream = concat!(
        "\x1b[1;38;2;255;128;64mHola\x1b[0m ",
        "日本語 ",
        "e\u{0301} ",
        "🚀 ",
        "\x1b[4;7mestilo\x1b[0m\r\n",
        "linea 2\x1b[3DXYZ"
    )
    .as_bytes();

    let whole = replay_chunked(10, 40, stream, stream.len());
    for chunk_size in [1, 2, 3, 7, 13] {
        let fragmented = replay_chunked(10, 40, stream, chunk_size);
        assert_eq!(
            fragmented, whole,
            "chunk size {chunk_size} diverged from whole-buffer replay"
        );
    }

    let plain = whole.plain_lines();
    assert!(
        plain[0].contains("Hola 日本語 e\u{0301} 🚀 estilo"),
        "{plain:?}"
    );
    assert_eq!(plain[1], "lineXYZ");
}

#[test]
fn seven_byte_split_multibyte_regression() {
    // 7-byte chunking intentionally splits 2-, 3-, and 4-byte UTF-8 sequences and CSI escapes
    // mid-sequence across chunk boundaries.
    let mut payload = Vec::new();
    for i in 0..20 {
        payload.extend_from_slice(
            format!("\x1b[38;5;{}m[{}] café 漢字 🧪\x1b[0m ", 16 + i, i).as_bytes(),
        );
    }
    let whole = replay_chunked(12, 60, &payload, payload.len());
    let split7 = replay_chunked(12, 60, &payload, 7);
    let split1 = replay_chunked(12, 60, &payload, 1);
    assert_eq!(split7, whole);
    assert_eq!(split1, whole);
    let joined = split7.plain_lines().join("");
    assert!(joined.contains("café 漢字 🧪"), "{joined:?}");
}

#[test]
fn sgr_colors_and_attributes_are_preserved_in_runs() {
    let mut screen = Screen::new(4, 40, 100);
    screen.feed(b"\x1b[1;3;4;7;38;2;10;20;30;48;5;200mHi\x1b[0m plain");
    let snap = screen.snapshot();
    assert_eq!(snap.lines[0].runs.len(), 2);
    let styled = &snap.lines[0].runs[0];
    assert_eq!(styled.text, "Hi");
    assert_eq!(styled.style.fg, Color::Rgb(10, 20, 30));
    assert_eq!(styled.style.bg, Color::Indexed(200));
    assert_eq!(
        styled.style.flags,
        FLAG_BOLD | FLAG_ITALIC | FLAG_UNDERLINE | FLAG_INVERSE
    );
    let plain = &snap.lines[0].runs[1];
    assert_eq!(plain.text, " plain");
    assert!(plain.style.is_default());
}

#[test]
fn alternate_screen_preserves_and_restores_primary_buffer() {
    let mut screen = Screen::new(5, 30, 100);
    screen.feed(b"primary line 1\r\nprimary line 2");
    let before = screen.snapshot();
    assert!(!before.alt_screen);
    assert_eq!(before.plain_lines()[0], "primary line 1");
    assert_eq!(before.plain_lines()[1], "primary line 2");

    // Enter alternate screen (DECSET 1049) and draw fullscreen app content.
    screen.feed(b"\x1b[?1049h\x1b[HALT APP SCREEN");
    let during = screen.snapshot();
    assert!(during.alt_screen);
    assert_eq!(during.plain_lines()[0], "ALT APP SCREEN");
    assert_eq!(during.plain_lines()[1], "");

    // Leave alternate screen (DECRST 1049): primary content returns intact.
    screen.feed(b"\x1b[?1049l");
    let after = screen.snapshot();
    assert!(!after.alt_screen);
    assert_eq!(after.plain_lines()[0], "primary line 1");
    assert_eq!(after.plain_lines()[1], "primary line 2");
}

#[test]
fn scrollback_history_respects_configured_limit_and_resize_updates_grid() {
    let mut screen = Screen::new(4, 20, 10);
    for i in 0..50 {
        screen.feed(format!("row {i}\r\n").as_bytes());
    }
    assert!(
        screen.scrollback_lines() <= 10,
        "scrollback {} exceeded limit 10",
        screen.scrollback_lines()
    );
    let snap = screen.snapshot();
    assert!(snap.plain_lines().iter().any(|l| l == "row 49"));

    let seq_before = screen.seq();
    screen.resize(8, 50);
    assert_eq!(screen.size(), (8, 50));
    assert!(screen.seq() > seq_before);
    let resized = screen.snapshot();
    assert_eq!((resized.rows, resized.cols), (8, 50));
    assert_eq!(resized.lines.len(), 8);
}

#[test]
fn cursor_position_and_visibility_are_tracked() {
    let mut screen = Screen::new(6, 20, 50);
    screen.feed(b"\x1b[3;5HX");
    let snap = screen.snapshot();
    assert!(snap.cursor_visible);
    assert_eq!((snap.cursor_row, snap.cursor_col), (2, 5));

    screen.feed(b"\x1b[?25l");
    assert!(!screen.snapshot().cursor_visible);
    screen.feed(b"\x1b[?25h");
    assert!(screen.snapshot().cursor_visible);
}

#[test]
fn mouse_reporting_and_sgr_modes_are_tracked() {
    let mut screen = Screen::new(6, 20, 50);
    let initial = screen.snapshot();
    assert!(!initial.mouse_reporting);
    assert!(!initial.mouse_sgr);

    screen.feed(b"\x1b[?1000h\x1b[?1006h");
    let enabled = screen.snapshot();
    assert!(enabled.mouse_reporting);
    assert!(enabled.mouse_sgr);

    screen.feed(b"\x1b[?1000l\x1b[?1006l");
    let disabled = screen.snapshot();
    assert!(!disabled.mouse_reporting);
    assert!(!disabled.mouse_sgr);
}

/// B10: history written at one width must still be restorable after the terminal is resized.
#[test]
fn saved_history_survives_a_width_change() {
    let mut screen = Screen::new(3, 24, 16);
    screen.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix");
    let saved_lines = screen.scrollback_lines();
    assert!(saved_lines > 0);
    let mut saved = vec![];
    screen.write_history(&mut saved).unwrap();
    screen.trim_history(0).unwrap();
    screen.resize(3, 40);
    let restored = screen
        .prepare_history(&mut saved.as_slice(), saved_lines)
        .and_then(|ready| screen.install_history(ready));
    assert!(
        restored.is_ok(),
        "history saved at 24 columns was lost after resizing to 40: {restored:?}"
    );
}

fn numbered(lines: usize) -> Screen {
    let mut screen = Screen::new(3, 20, 100);
    for i in 0..lines {
        screen.feed(format!("line {i}\r\n").as_bytes());
    }
    screen
}

#[test]
fn snapshot_at_scrolls_into_history_and_clamps() {
    // Ten lines plus the trailing newline: rows 0..2 show "line 8", "line 9", "".
    let screen = numbered(10);
    assert_eq!(screen.scrollback_lines(), 8);
    assert_eq!(
        screen.snapshot_at(0).plain_lines(),
        screen.snapshot().plain_lines()
    );
    let up = screen.snapshot_at(2);
    assert_eq!(up.plain_lines(), ["line 6", "line 7", "line 8"]);
    assert!(!up.cursor_visible);
    assert_eq!(
        screen.snapshot_at(999).plain_lines(),
        ["line 0", "line 1", "line 2"]
    );
}

#[test]
fn find_returns_history_lines_oldest_first() {
    let screen = numbered(10);
    // "line 1" is history line -7; the visible "line 8" is row 0.
    assert_eq!(screen.find("line [18]", 10).unwrap(), [-7, 0]);
    assert_eq!(screen.find("LINE", 10).unwrap(), Vec::<i32>::new());
    assert_eq!(screen.find("line", 3).unwrap().len(), 3);
    assert_eq!(screen.find("nothing", 10).unwrap(), Vec::<i32>::new());
    assert!(screen.find("(", 10).is_err());
}
