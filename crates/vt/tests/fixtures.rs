//! Replay VT & UTF-8 fragmentation fixtures across arbitrary byte chunk boundaries (#36).

use poimen_vt::Screen;
use std::fs;
use std::path::PathBuf;

#[test]
fn vt_fixtures_produce_identical_snapshots_across_all_chunk_sizes() {
    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/vt/fragmented_utf8_and_sgr.json");
    let raw = fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_path.display()));
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("valid fixture JSON");
    let cases = doc["cases"].as_array().expect("cases array");
    assert!(!cases.is_empty());

    for case in cases {
        let name = case["name"].as_str().unwrap();
        let rows = case["rows"].as_u64().unwrap() as u16;
        let cols = case["cols"].as_u64().unwrap() as u16;
        let payload = case["payload_utf8"].as_str().unwrap().as_bytes();
        let expected: Vec<String> = case["expected_lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();

        // Reference unfragmented feed.
        let mut full = Screen::new(rows, cols, 1_000);
        full.feed(payload);
        let ref_snap = full.snapshot();
        let plain: Vec<String> = ref_snap
            .plain_lines()
            .into_iter()
            .take(expected.len())
            .collect();
        assert_eq!(plain, expected, "case {name}: unfragmented mismatch");

        // Fragmented across every small prime/power chunk size including single-byte streaming.
        for chunk_size in [1usize, 2, 3, 4, 5, 7, 13, 64] {
            let mut frag = Screen::new(rows, cols, 1_000);
            for chunk in payload.chunks(chunk_size) {
                frag.feed(chunk);
            }
            let snap = frag.snapshot();
            assert_eq!(
                snap.lines, ref_snap.lines,
                "case {name} chunk_size={chunk_size}: cell/style mismatch"
            );
            assert_eq!(
                (snap.cursor_row, snap.cursor_col, snap.alt_screen),
                (
                    ref_snap.cursor_row,
                    ref_snap.cursor_col,
                    ref_snap.alt_screen
                ),
                "case {name} chunk_size={chunk_size}: cursor/mode mismatch"
            );
        }
    }
}
