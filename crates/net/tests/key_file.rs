//! The machine's secret key: created once with mode 0600, and the same for every process that asks
//! at the same moment (the daemon's helper and `poimen mesh id` race at start-up).
#![cfg(feature = "iroh")]
use poimen_net::iroh_transport::load_or_create_key;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};

#[test]
fn processes_racing_to_create_the_key_all_get_the_same_complete_key() {
    let d = std::env::temp_dir().join(format!("key-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();

    for round in 0..50 {
        let path = d.join(format!("key-{round}"));
        let start = Arc::new(Barrier::new(8));
        let racers: Vec<_> = (0..8)
            .map(|_| {
                let (path, start) = (path.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    load_or_create_key(&path).map(|k| k.public().to_string())
                })
            })
            .collect();
        let ids: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
        let first = ids[0].as_ref().unwrap();
        for id in &ids {
            assert_eq!(id.as_ref().unwrap(), first, "round {round}: {ids:?}");
        }
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), 32);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            load_or_create_key(&path).unwrap().public().to_string(),
            *first
        );
    }
    let left: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(left.is_empty(), "temporary files left behind: {left:?}");
    let _ = std::fs::remove_dir_all(&d);
}
