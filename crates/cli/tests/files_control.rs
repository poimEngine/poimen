//! Project files through the real daemon: what can be listed, found and read,
//! and what stays out of reach.
use poimen_sdk::{ControlError, control::*, files, git};
use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    os::unix::fs::symlink,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Instant,
};
mod lab;
use lab::*;

fn path(bytes: &[u8]) -> git::GitPath {
    git::GitPath::new(bytes)
}
fn names(paths: &[git::GitPath]) -> Vec<String> {
    let text = |p: &git::GitPath| String::from_utf8_lossy(&p.bytes().unwrap()).into_owned();
    paths.iter().map(text).collect()
}

#[test]
fn a_directory_lists_its_entries_and_marks_what_git_ignores() {
    let lab = Lab::start();
    let mut c = lab.client();
    let root = files::open(&mut c, "w1", Some(raw(&lab.repo)), soon(5000)).unwrap();
    fs::write(
        lab.repo.join(".gitignore"),
        "*.log\n!keep.log\nout/\ntracked\n",
    )
    .unwrap();
    for name in ["a.log", "keep.log", "-n", ":(glob)*", "b c"] {
        fs::write(lab.repo.join(name), "12345").unwrap();
    }
    fs::write(lab.repo.join(OsStr::from_bytes(b"raw-\xff")), "").unwrap();
    fs::create_dir_all(lab.repo.join("out/deep")).unwrap();
    fs::write(lab.repo.join("out/deep/x"), "").unwrap();
    symlink("/etc", lab.repo.join("link")).unwrap();

    let all = files::list(&mut c, "w1", root, None, soon(5000)).unwrap();
    assert!(all.ignored_known && !all.truncated);
    let seen: Vec<_> = all
        .entries
        .iter()
        .map(|e| e.name.bytes().unwrap())
        .collect();
    assert!(!seen.contains(&b".git".to_vec()) && seen.is_sorted() && seen.len() == 10);
    let ignored: Vec<_> = all.entries.iter().filter(|e| e.ignored).collect();
    // `tracked` matches a pattern, but Git tracks it.
    let ignored: Vec<_> = ignored.iter().map(|e| e.name.bytes().unwrap()).collect();
    assert_eq!(ignored, [b"a.log".to_vec(), b"out".to_vec()]);
    let kind = |name: &[u8]| {
        let entry = all.entries.iter().find(|e| e.name == path(name)).unwrap();
        (entry.kind, entry.size)
    };
    assert_eq!(kind(b"b c"), (files::FileKind::File, 5));
    assert_eq!(kind(b"out").0, files::FileKind::Directory);
    assert_eq!(kind(b"link").0, files::FileKind::Symlink);
    let inside = files::list(&mut c, "w1", root, Some(&path(b"out/deep")), soon(5000)).unwrap();
    assert!(inside.entries.len() == 1 && inside.entries[0].ignored);

    // Several pages, joined in order and only valid on their own connection.
    fs::create_dir(lab.repo.join("many")).unwrap();
    for i in 0..450 {
        fs::write(lab.repo.join(format!("many/{i:03}")), "").unwrap();
    }
    let many = files::list(&mut c, "w1", root, Some(&path(b"many")), soon(5000)).unwrap();
    assert_eq!(many.entries.len(), 450);
    let ask = |page| Operation::FilesList {
        workspace: "w1".into(),
        root,
        path: Some(path(b"many")),
        page,
    };
    let Reply::FilesList { files: first } = c.call_until(ask(None), soon(5000)).unwrap() else {
        panic!()
    };
    assert!(first.entries.len() < 450);
    let stolen = lab.client().call_until(ask(first.next), soon(5000));
    assert_eq!(code(stolen), "cursor_expired");
}

#[test]
fn a_search_matches_names_inside_and_outside_a_repository() {
    let lab = Lab::start();
    let mut c = lab.client();
    fs::write(lab.repo.join(".gitignore"), "out/\n").unwrap();
    for dir in ["src/Parser", "out"] {
        fs::create_dir_all(lab.repo.join(dir)).unwrap();
        fs::write(lab.repo.join(dir).join("Parse.rs"), "").unwrap();
    }
    fs::write(lab.repo.join("gone-parse"), "").unwrap();
    lab.git(&["add", "gone-parse"]);
    fs::remove_file(lab.repo.join("gone-parse")).unwrap();
    let root = files::open(&mut c, "w1", Some(raw(&lab.repo)), soon(5000)).unwrap();
    let mut find = |root, query: &str| {
        let found = files::find(&mut c, "w1", root, query, soon(5000)).unwrap();
        (names(&found.paths), found.truncated)
    };
    assert_eq!(
        find(root, "PARSE"),
        (vec!["src/Parser/Parse.rs".into()], false)
    );
    assert_eq!(find(root, "parser/").0, ["src/Parser/Parse.rs"]);
    assert!(find(root, "parser").0.is_empty());

    let plain = lab.root.join("plain");
    fs::create_dir_all(plain.join("a/b")).unwrap();
    fs::write(plain.join("a/b/target"), "").unwrap();
    symlink("..", plain.join("a/loop-target")).unwrap();
    symlink(&lab.repo, plain.join("elsewhere")).unwrap();
    for i in 0..1100 {
        fs::write(plain.join(format!("a/many-{i}")), "").unwrap();
    }
    let mut c = lab.client();
    let outside = files::open(&mut c, "w1", Some(raw(&plain)), soon(5000)).unwrap();
    assert_eq!(find(outside, "target").0, ["a/b/target", "a/loop-target"]);
    assert!(find(outside, "tracked").0.is_empty());
    let (many, truncated) = find(outside, "many-");
    assert!(many.len() == 1000 && truncated);
    let listed = files::list(&mut c, "w1", outside, None, soon(5000)).unwrap();
    assert!(!listed.ignored_known);
    assert_eq!(
        code(files::find(&mut c, "w1", outside, "", soon(5000))),
        "invalid_request"
    );
}

#[test]
fn a_file_is_read_whole_with_its_version_or_cut_without_one() {
    let lab = Lab::start();
    let mut c = lab.client();
    let root = files::open(&mut c, "w1", Some(raw(&lab.repo)), soon(5000)).unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(lab.repo.join("big"), &big).unwrap();
    let (bytes, end) = files::read(&mut c, "w1", root, &path(b"big"), soon(5000)).unwrap();
    assert!(bytes == big && end.binary && !end.truncated && end.size == 300_000);
    let sum = Command::new("sha256sum")
        .arg(lab.repo.join("big"))
        .output()
        .unwrap();
    let sum = String::from_utf8(sum.stdout).unwrap();
    assert_eq!(end.version.as_deref(), sum.split(' ').next());

    // The pages belong to one moment, even if the file changes in between.
    let ask = |page| Operation::FilesRead {
        workspace: "w1".into(),
        root,
        path: path(b"big"),
        page,
    };
    let Reply::FilesContent { content: first } = c.call_until(ask(None), soon(5000)).unwrap()
    else {
        panic!()
    };
    fs::write(lab.repo.join("big"), "changed").unwrap();
    let Reply::FilesContent { content: second } =
        c.call_until(ask(first.next), soon(5000)).unwrap()
    else {
        panic!()
    };
    assert_eq!(second.version, first.version);
    assert_eq!(second.bytes().unwrap(), big[32 * 1024..64 * 1024]);

    let huge = fs::File::create(lab.repo.join("huge")).unwrap();
    huge.set_len(3 << 30).unwrap();
    let begin = Instant::now();
    let (bytes, end) = files::read(&mut c, "w1", root, &path(b"huge"), soon(15_000)).unwrap();
    assert!(bytes.len() == files::MAX_FILE_BYTES && end.truncated);
    assert!(end.version.is_none() && end.size == 3 << 30);
    assert!(begin.elapsed().as_secs() < 10);
    let (empty, end) = {
        fs::write(lab.repo.join("empty"), "").unwrap();
        files::read(&mut c, "w1", root, &path(b"empty"), soon(5000)).unwrap()
    };
    assert!(empty.is_empty() && end.version.is_some());
}

#[test]
fn nothing_outside_the_root_can_be_read_even_while_it_is_replaced() {
    let lab = Lab::start();
    let mut c = lab.client();
    let secret = lab.root.join("secret");
    fs::create_dir(&secret).unwrap();
    fs::write(secret.join("file"), "outside").unwrap();
    symlink(secret.join("file"), lab.repo.join("link")).unwrap();
    symlink(&secret, lab.repo.join("dirlink")).unwrap();
    fs::create_dir(lab.repo.join("dir")).unwrap();
    fs::write(lab.repo.join("dir/file"), "inside").unwrap();
    Command::new("mkfifo")
        .arg(lab.repo.join("pipe"))
        .status()
        .unwrap();
    let root = files::open(&mut c, "w1", Some(raw(&lab.repo)), soon(5000)).unwrap();
    let absolute = secret.join("file");
    for (name, expected) in [
        (&b"../secret/file"[..], "invalid_request"),
        (absolute.as_os_str().as_bytes(), "invalid_request"),
        (b".git/config", "invalid_request"),
        (b"dir/../../secret/file", "invalid_request"),
        (b"link", "unreadable_file"),
        (b"dirlink/file", "unreadable_file"),
        (b"pipe", "unreadable_file"),
        (b"dir", "unreadable_file"),
        (b"absent", "not_found"),
    ] {
        let read = files::read(&mut c, "w1", root, &path(name), soon(5000));
        assert_eq!(code(read), expected, "{}", String::from_utf8_lossy(name));
    }
    let listed = files::list(&mut c, "w1", root, Some(&path(b"dirlink")), soon(5000));
    assert_eq!(code(listed), "unreadable_file");
    for bad in [
        Path::new("repo"),
        &lab.repo.join(".git"),
        &lab.root.join("absent"),
    ] {
        assert!(files::open(&mut c, "w1", Some(raw(bad)), soon(5000)).is_err());
    }

    // Swap the directory for a link as fast as possible while reading it.
    let done = AtomicBool::new(false);
    let (dir, held) = (lab.repo.join("dir"), lab.repo.join("held"));
    let (mut good, mut bad) = (0, 0);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                fs::rename(&dir, &held).unwrap();
                symlink(&secret, &dir).unwrap();
                fs::remove_file(&dir).unwrap();
                fs::rename(&held, &dir).unwrap();
            }
        });
        for _ in 0..2000 {
            match files::read(&mut c, "w1", root, &path(b"dir/file"), soon(5000)) {
                Ok((bytes, _)) if bytes == b"inside" => good += 1,
                Err(ControlError::Rejected { .. }) => bad += 1,
                other => {
                    done.store(true, Ordering::SeqCst);
                    panic!("{other:?}");
                }
            }
        }
        done.store(true, Ordering::SeqCst);
    });
    assert!(
        good > 0 && bad > 0,
        "no race happened: {good} read, {bad} refused"
    );

    // The ID names the directory that was opened, not whatever has its path.
    fs::rename(&lab.repo, lab.root.join("moved")).unwrap();
    symlink(&secret, &lab.repo).unwrap();
    let read = files::read(&mut c, "w1", root, &path(b"file"), soon(5000));
    assert_eq!(code(read), "not_found");
    fs::remove_file(&lab.repo).unwrap();
    fs::rename(lab.root.join("moved"), &lab.repo).unwrap();
}
