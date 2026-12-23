//! Pull requests against a pretend `gh` and no network.
mod lab;
use lab::*;
use poimen_sdk::{control::*, pulls};
use std::{
    fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Output, thread, time::Duration,
};

const GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.log"
env | grep -E '^(GH_TOKEN|GITHUB_TOKEN|GH_CONFIG_DIR)=' >> "$HOME/gh.env"
say() { printf 'HTTP/2.0 %s\r\nServer: x\r\n\r\n%s' "$1" "$2"; }
case "$(cat "$HOME/gh.mode" 2>/dev/null)" in
  signed-out) echo 'run gh auth login' >&2; exit 4 ;;
  expired) say '401 Unauthorized' '{}'; exit 1 ;;
  hidden) say '404 Not Found' '{}'; exit 1 ;;
  broken) echo 'dial tcp: no route' >&2; exit 1 ;;
  hung) exec sleep 60 ;;
esac
opened='[{"number":9,"head":{"ref":"feat/new-parser"}}]'
case "$*" in
  *POST*)
    cat > "$HOME/gh.body"
    case "$(cat "$HOME/gh.post" 2>/dev/null)" in
      refused) say '422 Unprocessable' '{"message":"Validation Failed","errors":[{"message":"base is protected"}]}'; exit 1 ;;
      nothing) exit 1 ;;
      lost) printf '%s' "$opened" > "$HOME/gh.pulls"; exit 1 ;;
      *) printf '%s' "$opened" > "$HOME/gh.pulls"; say '201 Created' '{"number":9}' ;;
    esac ;;
  *pulls*) say '200 OK' "$(cat "$HOME/gh.pulls" 2>/dev/null || echo '[]')" ;;
  *repos/old/name*) say '200 OK' '{"full_name":"acme/tool","default_branch":"main"}' ;;
  *) say '422 Unexpected' '{}'; exit 1 ;;
esac
"#;

/// `topic` has two commits over `origin/main`.
fn lab() -> Lab {
    let lab = Lab::start();
    let bin = lab.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("gh"), GH).unwrap();
    fs::set_permissions(bin.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
    lab.git(&[
        "remote",
        "add",
        "origin",
        "https://me:ghp_secret@github.com/old/name.git",
    ]);
    lab.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    lab.git(&["switch", "-qc", "feat/new-parser"]);
    for name in ["one", "two"] {
        lab.git(&["commit", "-q", "--allow-empty", "-m", name]);
    }
    lab
}

fn pr(lab: &Lab, args: &[&str]) -> Output {
    let path = format!("{}:/usr/bin:/bin", lab.root.join("bin").display());
    Lab::command(&lab.root)
        .env("PATH", path)
        .env("GH_TOKEN", "ghp_from_the_terminal")
        .env("GH_CONFIG_DIR", "/somewhere")
        .arg("pr")
        .args(args)
        .output()
        .unwrap()
}
fn ok(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}
fn refused(out: Output) -> String {
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}
fn draft(lab: &Lab) -> pulls::PullDraft {
    serde_json::from_str(&ok(pr(lab, &["show", "--json"]))).unwrap()
}

#[test]
fn a_draft_shows_what_would_be_published_and_no_credentials() {
    let lab = lab();
    let text = ok(pr(&lab, &["show"]));
    let head = lab.ask(&["rev-parse", "HEAD"]);
    for part in [
        "github.com/acme/tool",
        "feat/new-parser -> main",
        &head,
        "Commits      2",
        "new parser",
        "- one\n  - two",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("Already open") && !text.contains("Warning"));
    let seen = draft(&lab);
    assert_eq!(seen.commits.len(), 2);
    assert_eq!(draft(&lab).version, seen.version);

    // Everything the operator reads is covered by the version.
    lab.git(&["commit", "-q", "--allow-empty", "-m", "three"]);
    let more = draft(&lab);
    assert_ne!(more.version, seen.version);
    fs::write(
        lab.root.join("gh.pulls"),
        r#"[{"number":4,"head":{"ref":"other"}},{"number":9,"head":{"ref":"feat/new-parser"}}]"#,
    )
    .unwrap();
    let open = draft(&lab);
    assert_ne!(open.version, more.version);
    assert_eq!(
        open.existing.unwrap().url,
        "https://github.com/acme/tool/pull/9"
    );
    fs::write(lab.repo.join("loose"), "x").unwrap();
    assert!(ok(pr(&lab, &["show"])).contains("uncommitted changes"));

    let log = fs::read_to_string(lab.root.join("gh.log")).unwrap();
    assert!(!log.contains("secret") && log.contains("head=acme:feat/new-parser"));
    let env = fs::read_to_string(lab.root.join("gh.env")).unwrap();
    assert!(env.contains("GH_CONFIG_DIR=/somewhere") && !env.contains("TOKEN"));
}

#[test]
fn a_draft_that_cannot_be_made_says_what_is_missing() {
    let lab = lab();
    let mode = |mode: &str| fs::write(lab.root.join("gh.mode"), mode).unwrap();
    for (name, reason) in [
        ("signed-out", "gh auth login"),
        ("expired", "gh auth login"),
        ("hidden", "cannot see this repository"),
        ("broken", "try again later"),
    ] {
        mode(name);
        let said = refused(pr(&lab, &["show"]));
        assert!(said.contains(reason) && !said.contains("secret"), "{said}");
    }
    mode("");
    let without = Lab::command(&lab.root)
        .args(["pr", "show"])
        .env("PATH", lab.root.join("empty"))
        .output();
    let said = refused(without.unwrap());
    assert!(said.contains("is not on the PATH"), "{said}");

    let said = refused(pr(&lab, &["show", "--base", "absent"]));
    assert!(said.contains("fetch it first"), "{said}");
    for base in ["--upload-pack=x", "a..b", "main^"] {
        refused(pr(&lab, &["show", "--base", base]));
    }
    let said = refused(pr(&lab, &["show", "--remote", "other"]));
    assert!(said.contains("no such remote"), "{said}");
    lab.git(&["switch", "-q", "main"]);
    assert!(refused(pr(&lab, &["show"])).contains("this one is the base"));
    lab.git(&["switch", "-qc", "empty"]);
    assert!(refused(pr(&lab, &["show"])).contains("no commits of its own"));
    lab.git(&["switch", "-q", "--detach"]);
    assert!(refused(pr(&lab, &["show"])).contains("not on a branch"));
    lab.git(&["switch", "-q", "feat/new-parser"]);
    lab.git(&["remote", "set-url", "origin", "/srv/git/tool.git"]);
    assert!(refused(pr(&lab, &["show"])).contains("does not name a repository"));
}

#[test]
fn a_hung_provider_ends_with_the_deadline_and_holds_no_git() {
    let lab = lab();
    fs::write(lab.root.join("gh.mode"), "hung").unwrap();
    let bin = lab.root.join("bin");
    let waits: Vec<_> = (0..5)
        .map(|_| {
            let mut c = lab.client();
            let tree = lab.open(&mut c)[0].worktree;
            let path = format!("{}:/usr/bin:/bin", bin.display());
            thread::spawn(move || {
                let ask = Operation::PullPrepare {
                    workspace: "w1".into(),
                    worktree: tree,
                    remote: None,
                    base: None,
                    title: None,
                    description: None,
                    env: [("PATH".to_string(), path)].into(),
                };
                code(c.call_until(ask, soon(2500)))
            })
        })
        .collect();
    let log = lab.root.join("gh.log");
    until("gh did not start", || {
        fs::read_to_string(&log).is_ok_and(|l| l.lines().count() == 5)
    });
    // More of them than places for Git, which still answers at once.
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    poimen_sdk::git::status(&mut c, "w1", tree, soon(1000)).unwrap();
    for wait in waits {
        assert!(wait.join().unwrap().contains("deadline"));
    }
}

#[test]
fn links_are_kept_by_branch_and_survive_the_daemon() {
    let mut lab = lab();
    let url = "https://github.com/acme/tool/issues/12";
    ok(pr(&lab, &["link", &format!("{url}#comment")]));
    ok(pr(&lab, &["link", url]));
    let two = ok(pr(&lab, &["link", "https://github.com/acme/tool/pull/9"]));
    assert_eq!(two.lines().count(), 2);
    let said = refused(pr(&lab, &["link", "http://user:pw@github.com/a/b/pull/1"]));
    assert!(
        said.contains("not the https address") && !said.contains("pw"),
        "{said}"
    );
    lab.child.kill().unwrap();
    lab.child.wait().unwrap();
    lab.child = Lab::daemon(&lab.root);
    until("daemon did not return", || {
        poimen_sdk::ControlClient::connect_until(&lab.socket(), soon(500)).is_ok()
    });
    assert_eq!(draft(&lab).links.len(), 2);
    lab.git(&["switch", "-qc", "another"]);
    assert_eq!(ok(pr(&lab, &["link"])), "");
    lab.git(&["switch", "-q", "feat/new-parser"]);
    let one = ok(pr(&lab, &["link", "--remove", url]));
    assert_eq!(one, "https://github.com/acme/tool/pull/9\n");
}

/// Runs inside a real pane, like the agent it stands for.
#[test]
fn an_agent_proposes_the_text_and_sees_nothing_else() {
    if let Some(root) = std::env::var_os("POIMEN_PR_ROOT") {
        let root = PathBuf::from(root);
        let run = |args: &[&str]| {
            let out = Lab::command(&root)
                .env("POIMEN_WORKSPACE_ID", "w1")
                .args(args)
                .output()
                .unwrap();
            format!(
                "{} {}",
                out.status.success(),
                String::from_utf8_lossy(&out.stderr)
            )
        };
        let said = [
            run(&["pr", "propose", "--title", "From the agent"]),
            run(&["pr", "propose", "--title", "two\nlines"]),
            run(&["pr", "show"]),
            run(&["pr", "create"]),
            run(&["pr", "link", "https://github.com/a/b/pull/1"]),
        ];
        fs::write(root.join("temp"), said.join("---")).unwrap();
        fs::rename(root.join("temp"), root.join("said")).unwrap();
        thread::sleep(Duration::from_secs(20));
        return;
    }
    let lab = lab();
    let script = lab.root.join("agent");
    let body = format!(
        "#!/bin/sh\nexport POIMEN_PR_ROOT='{}'\nexec '{}' --exact an_agent_proposes_the_text_and_sees_nothing_else --nocapture\n",
        lab.root.display(),
        std::env::current_exe().unwrap().display(),
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    lab.cli(&[
        "spawn",
        "reviewer",
        "--vendor",
        "simulator",
        "--command",
        script.to_str().unwrap(),
        "--name",
        "writer",
        "--workspace",
        "w1",
    ]);
    until("the agent said nothing", || lab.root.join("said").exists());
    let said = fs::read_to_string(lab.root.join("said")).unwrap();
    let said: Vec<_> = said.split("---").collect();
    assert_eq!(said[0], "true ", "{said:?}");
    assert!(said[1].starts_with("false"), "{said:?}");
    assert!(said[2].contains("only the operator"), "{said:?}");
    assert!(said[3].contains("only the operator"), "{said:?}");
    assert!(said[4].contains("only the operator"), "{said:?}");

    let seen = draft(&lab);
    assert_eq!(seen.title, "From the agent");
    assert!(seen.proposed_by.unwrap().starts_with("w1:"));
    ok(pr(&lab, &["propose", "--title", "Mine"]));
    let mine = draft(&lab);
    assert_eq!(
        (&*mine.title, mine.proposed_by.as_deref()),
        ("Mine", Some("operator"))
    );
    assert_ne!(mine.version, seen.version);
}

/// Pushes go to `remote.git` through a pretend SSH.
fn publishing_lab() -> Lab {
    let lab = lab();
    let remote = lab.root.join("remote.git");
    lab.git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
    let ssh = lab.root.join("bin/pretend-ssh");
    let body = format!(
        "#!/bin/sh\nfor last; do :; done\nexec \"${{last%% *}}\" '{}'\n",
        remote.display()
    );
    fs::write(&ssh, body).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    lab.git(&["config", "core.sshCommand", ssh.to_str().unwrap()]);
    lab.git(&["config", "ssh.variant", "simple"]);
    lab.git(&["remote", "set-url", "origin", "git@github.com:old/name.git"]);
    lab
}
fn pushed(lab: &Lab) -> String {
    let remote = lab.root.join("remote.git");
    lab.ask(&[
        "--git-dir",
        remote.to_str().unwrap(),
        "for-each-ref",
        "--format=%(refname) %(objectname)",
    ])
}
fn topic(lab: &Lab, commit: &str) -> String {
    format!(
        "refs/heads/feat/new-parser {}",
        lab.ask(&["rev-parse", commit])
    )
}
fn posts(lab: &Lab) -> usize {
    let log = fs::read_to_string(lab.root.join("gh.log")).unwrap();
    log.lines().filter(|l| l.contains("POST")).count()
}
fn create(lab: &Lab, more: &[&str]) -> Output {
    let version = |out: String| out.trim().rsplit(' ').next().unwrap().to_owned();
    let receipt = version(ok(pr(lab, &[&["create"], more].concat())));
    pr(lab, &[&["create", "--accept", &receipt], more].concat())
}

#[test]
fn only_what_was_reviewed_is_published_and_only_once() {
    let lab = publishing_lab();
    // Neither of these was shown, so neither can travel with the branch.
    lab.git(&["tag", "-a", "v1", "-m", "v1"]);
    lab.git(&["config", "push.followTags", "true"]);
    ok(pr(&lab, &["propose", "--title", "Proposed"]));
    let seen = ok(pr(&lab, &["create", "--title", "Faster parser"]));
    assert!(seen.contains("Faster parser") && seen.contains("Nothing was published"));
    assert_eq!((pushed(&lab), posts(&lab)), (String::new(), 0));
    let receipt = seen.trim().rsplit(' ').next().unwrap();

    // Another text and another commit are both something else.
    let other = pr(&lab, &["create", "--accept", receipt]);
    assert!(refused(other).contains("something changed"));
    lab.git(&["commit", "-q", "--allow-empty", "-m", "three"]);
    let stale = ["create", "--title", "Faster parser", "--accept", receipt];
    assert!(refused(pr(&lab, &stale)).contains("something changed"));
    assert_eq!(pushed(&lab), "");

    let url = "https://github.com/acme/tool/pull/9\n";
    assert_eq!(
        ok(create(&lab, &["--title", "Faster parser", "--draft"])),
        url
    );
    assert_eq!(pushed(&lab), topic(&lab, "HEAD"));
    let sent = fs::read_to_string(lab.root.join("gh.body")).unwrap();
    let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent["title"], "Faster parser");
    assert_eq!(
        (&sent["head"], &sent["base"]),
        (&"feat/new-parser".into(), &"main".into())
    );
    assert_eq!(sent["draft"], true);
    // Other users can read the arguments of a process.
    let log = fs::read_to_string(lab.root.join("gh.log")).unwrap();
    assert!(!log.contains("Faster"));
    let after = draft(&lab);
    assert_eq!(after.links.len(), 1);
    assert_eq!(after.proposed_by, None);

    // With the pull request open, publishing again only pushes.
    lab.git(&["commit", "-q", "--allow-empty", "-m", "four"]);
    ok(pr(&lab, &["propose", "--title", "Kept"]));
    assert_eq!(ok(create(&lab, &[])), url);
    assert_eq!(pushed(&lab), topic(&lab, "HEAD"));
    assert_eq!(posts(&lab), 1);
    assert_eq!(draft(&lab).title, "Kept");
}

#[test]
fn a_lost_answer_and_a_refusal_are_told_apart() {
    let lab = publishing_lab();
    let post = |how: &str| fs::write(lab.root.join("gh.post"), how).unwrap();
    post("refused");
    let said = refused(create(&lab, &[]));
    assert!(said.contains("base is protected"), "{said}");
    post("nothing");
    assert!(refused(create(&lab, &[])).contains("not known"));
    post("lost");
    assert!(ok(create(&lab, &[])).contains("/pull/9"));
    assert_eq!(posts(&lab), 3);
}

#[test]
fn a_push_that_would_overwrite_or_that_a_hook_refuses_changes_nothing() {
    let lab = publishing_lab();
    lab.git(&["push", "-q", "origin", "HEAD:refs/heads/feat/new-parser"]);
    let theirs = pushed(&lab);
    lab.git(&[
        "commit",
        "-q",
        "--amend",
        "--allow-empty",
        "-m",
        "rewritten",
    ]);
    // Not even when the repository asks for it.
    lab.git(&["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"]);
    let said = refused(create(&lab, &[]));
    assert!(
        said.contains("rejected") || said.contains("fast-forward"),
        "{said}"
    );
    assert_eq!((pushed(&lab), posts(&lab)), (theirs, 0));

    lab.git(&[
        "reset",
        "-q",
        "--soft",
        "refs/remotes/origin/feat/new-parser",
    ]);
    lab.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
    lab.hook("pre-push", "echo 'tests are red' >&2; exit 1");
    let said = refused(create(&lab, &[]));
    assert!(said.contains("tests are red"), "{said}");
    assert_eq!(posts(&lab), 0);
}

#[test]
fn a_slow_push_can_be_cancelled_and_is_not_repeated_after_a_crash() {
    let mut lab = publishing_lab();
    lab.hook("pre-push", "echo x >> \"$PWD/../held\"; exec sleep 30");
    let held = lab.root.join("held");
    let started = |n: usize| {
        until("the push did not start", || {
            fs::read_to_string(&held).is_ok_and(|t| t.lines().count() == n)
        })
    };
    let ask = |c: &mut poimen_sdk::ControlClient, lab: &Lab, seen: &pulls::PullDraft, request| {
        let path = format!("{}:/usr/bin:/bin", lab.root.join("bin").display());
        let publish = Operation::PullPublish {
            workspace: "w1".into(),
            worktree: seen.worktree,
            version: seen.version.clone(),
            request_id: request,
            remote: seen.remote.clone(),
            base: seen.base.clone(),
            title: seen.title.clone(),
            description: seen.description.clone(),
            draft: false,
            env: [("PATH".to_string(), path)].into(),
        };
        pulls::publication(c, publish, soon(8000))
    };
    let status = |request| Operation::PullPublishStatus {
        workspace: "w1".into(),
        request_id: request,
        wait_ms: 5000,
    };
    let mut c = lab.client();
    // The same operator opens it from another process, and gets the same ID.
    lab.open(&mut c);
    let old = draft(&lab);
    lab.git(&["commit", "-q", "--allow-empty", "-m", "three"]);
    // A client that skips the review is stopped by the daemon.
    let stale = ask(&mut c, &lab, &old, Uuid::now_v7());
    assert_eq!(code(stale), "conflict");
    let seen = draft(&lab);
    let first = Uuid::now_v7();
    let state = ask(&mut c, &lab, &seen, first).unwrap();
    assert_eq!(state.phase, pulls::PullPublicationPhase::Running);
    started(1);
    assert_eq!(ask(&mut c, &lab, &seen, first).unwrap(), state);
    let second = ask(&mut c, &lab, &seen, Uuid::now_v7());
    assert_eq!(code(second), "already_running");
    // The worktree stays usable in the meantime.
    let tree = seen.worktree;
    poimen_sdk::git::status(&mut c, "w1", tree, soon(1000)).unwrap();
    let cancel = Operation::PullPublishCancel {
        workspace: "w1".into(),
        request_id: first,
    };
    pulls::publication(&mut c, cancel, soon(5000)).unwrap();
    let state = pulls::publication(&mut c, status(first), soon(8000)).unwrap();
    assert_eq!(state.phase, pulls::PullPublicationPhase::Cancelled);

    let lost = Uuid::now_v7();
    ask(&mut c, &lab, &seen, lost).unwrap();
    started(2);
    lab.child.kill().unwrap();
    lab.child.wait().unwrap();
    lab.child = Lab::daemon(&lab.root);
    until("daemon did not return", || {
        poimen_sdk::ControlClient::connect_until(&lab.socket(), soon(500)).is_ok()
    });
    let mut c = lab.client();
    let again = ask(&mut c, &lab, &seen, lost).unwrap();
    assert_eq!(again.phase, pulls::PullPublicationPhase::Unknown);
    assert_eq!(
        (
            fs::read_to_string(&held).unwrap().lines().count(),
            posts(&lab)
        ),
        (2, 0)
    );
    fs::remove_file(lab.repo.join(".git/hooks/pre-push")).unwrap();
    assert!(ok(create(&lab, &[])).contains("/pull/9"));
}
