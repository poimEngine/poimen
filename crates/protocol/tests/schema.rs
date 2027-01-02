//! Generate public contract artifacts without linking schema generation into Poimen.
#![cfg(feature = "schema")]

use poimen_domain::resource::{Spec, Status};
use poimen_protocol::{
    v2::{
        self, Node, Operation, Plan, Reply, Request, Resource, Response, Selector, Uuid, artifacts,
        fanout, files, git, history, pulls, quota, threads,
    },
    watch::{Change, Frame, Next, Page},
};
use serde_json::{Value, json};
use std::path::PathBuf;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(0x0199_0402_0000_7000_8000_0000_0000_0000 + n)
}

fn examples() -> Vec<(Operation, Reply)> {
    let selector = Selector {
        workspace: "w1".into(),
        kind: Some("Run".into()),
        ..Default::default()
    };
    let run = Resource {
        api_version: "v2".into(),
        kind: "Run".into(),
        uid: uid(3),
        owner_machine: "local".into(),
        workspace: "w1".into(),
        name: "Run".into(),
        spec: Spec::from_iter([
            ("poimen_lifecycle".into(), json!("v1")),
            ("task_uid".into(), json!(uid(2))),
            ("run_uid".into(), json!(uid(3))),
            ("body".into(), json!({"object":"Run"})),
        ]),
        status: Status {
            phase: "queued".into(),
            observed_generation: 1,
            conditions: vec![],
            reason: "submitted".into(),
            updated_at: 1_800_000_000_000,
        },
        generation: 1,
        resource_version: 1,
        deletion_timestamp: None,
        finalizers: ["poimen/execution".into()].into(),
    };
    let committed = |version| Reply::Committed {
        uid: run.uid,
        generation: 1,
        resource_version: version,
    };
    let spec = |vendor: &str| fanout::AttemptSpec {
        vendor: vendor.into(),
        account: None,
        role: None,
        mode: None,
    };
    let fanout = fanout::FanoutInfo {
        fanout: uid(40),
        workspace: "w1".into(),
        base_rev: "a".repeat(40),
        base_branch: "main".into(),
        task: "add retry to fetch".into(),
        checks: vec!["cargo".into(), "test".into()],
        state: fanout::FanoutState::Running,
        winner: None,
        pull_request: None,
        created_ms: 1_800_000_000_000,
        attempts: vec![fanout::AttemptInfo {
            index: 1,
            spec: spec("claude"),
            thread: Some(uid(41)),
            worktree: Some("/repo-worktrees/fanout-1".into()),
            branch: Some("fanout-1".into()),
            state: fanout::AttemptState::Running,
            reason: String::new(),
            checks: fanout::ChecksState::None,
            checks_exit: None,
            checks_ms: None,
            started_ms: Some(1_800_000_000_000),
            finished_ms: None,
            files: Some(0),
            added: Some(0),
            removed: Some(0),
            tokens: None,
            cost_micros: None,
        }],
    };
    let one = || Reply::Fanout {
        fanout: Box::new(fanout.clone()),
    };
    vec![
        (
            Operation::ThreadRestore { thread: uid(20), source: uid(21), edge: threads::RestoreEdge::Start, path: None, confirm: None },
            Reply::ThreadRestore { restore: threads::RestorePlan {
                thread: uid(20), source: uid(21), edge: threads::RestoreEdge::Start,
                write: vec!["src/parser.rs".into()], remove: vec![], staged: vec![], skipped: vec![],
                warning: "Files only. The conversation stays at its current turn. Use thread fork to branch from an earlier turn.".into(),
                confirm: "a".repeat(64), backup: None,
            }},
        ),
        (
            Operation::ListResources {
                selector: selector.clone(),
                continuation: None,
            },
            Reply::Resources {
                page: Page {
                    items: vec![],
                    next: Next::Watch("opaque-cursor-A".into()),
                },
            },
        ),
        (
            Operation::GetResource {
                workspace: "w1".into(),
                uid: run.uid,
            },
            Reply::Resource {
                resource: run.clone(),
            },
        ),
        (
            Operation::Watch {
                selector,
                cursor: "opaque-cursor-A".into(),
                watch_id: uid(6),
                wait_ms: 250,
            },
            Reply::Watched {
                frame: Some(Frame {
                    cursor: "opaque-cursor-B".into(),
                    change: Change::Added {
                        resource: run.clone(),
                    },
                }),
            },
        ),
        (
            Operation::CancelWatch {
                workspace: "w1".into(),
                watch_id: uid(6),
            },
            Reply::WatchCancelled { found: true },
        ),
        (
            Operation::Apply {
                workspace: "w1".into(),
                request_id: uid(1),
                plan: Plan {
                    run_uid: run.uid,
                    task_uid: uid(2),
                    goal: "Measure the local build".into(),
                    input_revision: "abc".into(),
                    nodes: vec![Node {
                        uid: uid(4),
                        name: "measure".into(),
                        format: "json".into(),
                    }],
                    dependencies: vec![],
                },
            },
            committed(1),
        ),
        (
            Operation::Cancel {
                workspace: "w1".into(),
                request_id: uid(5),
                run_uid: run.uid,
                expected_version: 1,
            },
            committed(2),
        ),
        (
            Operation::ResolvePane {
                pane: "w1:p1".into(),
            },
            Reply::Panel {
                pane: "w1:p1".into(),
                session: "s1".into(),
                workspace: "w1".into(),
                tab: "w1:t1".into(),
                machine: "local".into(),
            },
        ),
        (
            Operation::PatternStart {
                workspace: "w1".into(),
                request_id: run.uid,
                cwd: "/work/project".into(),
                flow: poimen_domain::flow::Flow::from_json(include_bytes!(
                    "../../../tests/fixtures/flows/review.json"
                ))
                .unwrap(),
                input_revision: "abc".into(),
                goal: "Review changes".into(),
            },
            committed(1),
        ),
        (
            Operation::PatternSubmit {
                attempt_uid: uid(12),
                input_revision: "abc".into(),
                format: "json".into(),
                payload: "{}".into(),
                sha256: "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a".into(),
            },
            Reply::PatternSubmitted {
                attempt_uid: uid(12),
                sha256: "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a".into(),
            },
        ),
        (
            Operation::PatternOutput {
                workspace: "w1".into(),
                run_uid: run.uid,
                node: "plan".into(),
            },
            Reply::PatternValue {
                run_uid: run.uid,
                node: "plan".into(),
                attempt_uid: uid(12),
                input_revision: "abc".into(),
                format: "json".into(),
                payload: "{}".into(),
                sha256: "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a".into(),
            },
        ),
        (
            Operation::PatternConsult {
                attempt_uid: uid(12),
                request_id: uid(9),
                evidence_ref: "result-1".into(),
            },
            committed(4),
        ),
        (
            Operation::PatternResume {
                workspace: "w1".into(),
                run_uid: run.uid,
                request_id: uid(10),
                expected_version: 5,
            },
            committed(6),
        ),
        (
            Operation::WorkAsk {
                attempt_uid: uid(12),
                request_id: uid(13),
                text: "Which baseline?".into(),
            },
            committed(7),
        ),
        (
            Operation::WorkQuestion {
                workspace: "w1".into(),
                question_uid: uid(13),
            },
            Reply::Question {
                question: v2::Question {
                    uid: uid(13),
                    workspace: "w1".into(),
                    run_uid: run.uid,
                    attempt_uid: uid(12),
                    node: "plan".into(),
                    phase: "waiting".into(),
                    text: "Which baseline?".into(),
                    answer: None,
                },
            },
        ),
        (
            Operation::WorkAnswer {
                workspace: "w1".into(),
                question_uid: uid(13),
                request_id: uid(14),
                text: "Use release A".into(),
            },
            committed(8),
        ),
        (
            Operation::GitOpen {
                workspace: "w1".into(),
                root: Some(git::GitPath::new(b"/work/project")),
            },
            Reply::GitWorktrees {
                worktrees: vec![git::GitWorktree {
                    worktree: uid(15),
                    repository: "project".into(),
                    path: git::GitPath::new(b"/work/project"),
                }],
            },
        ),
        (
            Operation::GitStatus {
                workspace: "w1".into(),
                worktree: uid(15),
                base_rev: None,
                page: None,
            },
            Reply::GitStatus {
                status: git::GitStatus {
                    worktree: uid(15),
                    branch: "main".into(),
                    detached: false,
                    version: "0".repeat(64),
                    truncated: false,
                    entries: vec![git::GitEntry {
                        path: git::GitPath::new(b"src/lib.rs"),
                        renamed_from: None,
                        section: git::GitSection::Unstaged,
                        letter: 'M',
                        binary: false,
                    }],
                    next: None,
                },
            },
        ),
        (
            Operation::GitDiff {
                workspace: "w1".into(),
                worktree: uid(15),
                path: git::GitPath::new(b"src/lib.rs"),
                renamed_from: None,
                section: git::GitSection::Unstaged,
                base_rev: None,
                max_bytes: 65_536,
                page: None,
            },
            Reply::GitDiff {
                diff: git::GitDiff {
                    worktree: uid(15),
                    binary: false,
                    truncated: true,
                    data: git::GitDiff::encode(b"-old\n+new\n"),
                    next: Some(git::GitPage {
                        snapshot: uid(16),
                        offset: 10,
                    }),
                },
            },
        ),
        (
            Operation::GitStage {
                workspace: "w1".into(),
                worktree: uid(15),
                version: "0".repeat(64),
                path: git::GitPath::new(b"src/lib.rs"),
                renamed_from: None,
            },
            Reply::GitChanged {
                worktree: uid(15),
                version: "1".repeat(64),
            },
        ),
        (
            Operation::GitUnstage {
                workspace: "w1".into(),
                worktree: uid(15),
                version: "1".repeat(64),
                path: git::GitPath::new(b"src/lib.rs"),
                renamed_from: None,
            },
            Reply::GitChanged {
                worktree: uid(15),
                version: "0".repeat(64),
            },
        ),
        (
            Operation::GitCommit {
                workspace: "w1".into(),
                worktree: uid(15),
                version: "1".repeat(64),
                request_id: uid(17),
                message: "Fix the parser".into(),
                env: [("PATH".to_string(), "/usr/bin:/bin".to_string())].into(),
            },
            git_commit(git::GitCommitPhase::Running, None),
        ),
        (
            Operation::GitCommitStatus {
                workspace: "w1".into(),
                request_id: uid(17),
                wait_ms: 10_000,
            },
            git_commit(git::GitCommitPhase::Committed, Some("a".repeat(40))),
        ),
        (
            Operation::GitCommitCancel {
                workspace: "w1".into(),
                request_id: uid(17),
            },
            git_commit(git::GitCommitPhase::Cancelled, None),
        ),
        (
            Operation::FilesOpen {
                workspace: "w1".into(),
                root: Some(git::GitPath::new(b"/work/project")),
            },
            Reply::FilesRoot { root: uid(18) },
        ),
        (
            Operation::FilesList {
                workspace: "w1".into(),
                root: uid(18),
                path: Some(git::GitPath::new(b"src")),
                page: None,
            },
            Reply::FilesList {
                files: files::FileList {
                    root: uid(18),
                    entries: vec![files::FileEntry {
                        name: git::GitPath::new(b"lib.rs"),
                        kind: files::FileKind::File,
                        size: 12,
                        ignored: false,
                    }],
                    ignored_known: true,
                    truncated: false,
                    next: None,
                },
            },
        ),
        (
            Operation::FilesFind {
                workspace: "w1".into(),
                root: uid(18),
                query: "lib".into(),
                page: None,
            },
            Reply::FilesFound {
                matches: files::FileMatches {
                    root: uid(18),
                    paths: vec![git::GitPath::new(b"src/lib.rs")],
                    truncated: false,
                    next: None,
                },
            },
        ),
        (
            Operation::FilesRead {
                workspace: "w1".into(),
                root: uid(18),
                path: git::GitPath::new(b"src/lib.rs"),
                page: None,
            },
            Reply::FilesContent {
                content: files::FileContent {
                    root: uid(18),
                    size: 13,
                    version: Some(
                        "536e506bb90914c243a12b397b9a998f85ae2cbd9ba02dfd03a9e155ca5ca0f4".into(),
                    ),
                    binary: false,
                    truncated: false,
                    data: files::FileContent::encode(b"fn main() {}\n"),
                    next: None,
                },
            },
        ),
        (
            Operation::FilesSave {
                workspace: "w1".into(),
                root: uid(18),
                path: git::GitPath::new(b"src/lib.rs"),
                version: "536e506bb90914c243a12b397b9a998f85ae2cbd9ba02dfd03a9e155ca5ca0f4".into(),
                data: files::FileContent::encode(b"fn main() {}\n"),
                last: true,
                page: None,
            },
            Reply::FilesSaved {
                saved: files::FileSaved {
                    root: uid(18),
                    version: Some(
                        "536e506bb90914c243a12b397b9a998f85ae2cbd9ba02dfd03a9e155ca5ca0f4".into(),
                    ),
                    next: None,
                },
            },
        ),
        (
            Operation::ArtifactManifest {
                workspace: "w1".into(),
                artifact_uid: uid(60),
            },
            Reply::ArtifactManifest {
                manifest: Box::new(artifacts::ArtifactManifest {
                    artifact_uid: uid(60),
                    producer: "a".repeat(64),
                    run_uid: uid(3),
                    attempt_uid: uid(61),
                    input_revision: "rev-1".into(),
                    size: 12,
                    sha256: "ef".repeat(32),
                    kind: artifacts::ArtifactKind::Input,
                    target: "b".repeat(64),
                    expires_at: 1_800_000_600_000,
                    entries: vec![artifacts::ArtifactEntry {
                        path: "samples/a.csv".into(),
                        size: 12,
                        sha256: "12".repeat(32),
                    }],
                }),
            },
        ),
        (
            Operation::ArtifactChunk {
                workspace: "w1".into(),
                artifact_uid: uid(60),
                path: "samples/a.csv".into(),
                offset: 0,
                max_bytes: artifacts::ARTIFACT_CHUNK_BYTES as u32,
            },
            Reply::ArtifactChunk {
                chunk: artifacts::ArtifactChunk {
                    artifact_uid: uid(60),
                    path: "samples/a.csv".into(),
                    offset: 0,
                    total_size: 12,
                    data: artifacts::ArtifactChunk::encode(b"t,ms\n1,10.5\n"),
                    next_offset: None,
                    eof: true,
                },
            },
        ),
        (
            Operation::PullPrepare {
                workspace: "w1".into(),
                worktree: uid(15),
                remote: None,
                base: Some("main".into()),
                title: None,
                description: None,
                env: [("PATH".to_string(), "/usr/bin:/bin".to_string())].into(),
            },
            Reply::PullDraft {
                draft: Box::new(pulls::PullDraft {
                    worktree: uid(15),
                    version: "2".repeat(64),
                    remote: "origin".into(),
                    host: "github.com".into(),
                    repository: "acme/tool".into(),
                    branch: "feat/parser".into(),
                    base: "main".into(),
                    head: "a".repeat(40),
                    commits: vec![pulls::PullCommit {
                        commit: "a".repeat(40),
                        subject: "Fix the parser".into(),
                    }],
                    commits_total: 1,
                    title: "Fix the parser".into(),
                    description: "It lost the last line.".into(),
                    proposed_by: Some("w1:p2".into()),
                    existing: None,
                    uncommitted: false,
                    links: vec![repo_link()],
                }),
            },
        ),
        (
            Operation::PullPropose {
                workspace: "w1".into(),
                worktree: uid(15),
                title: "Fix the parser".into(),
                description: "It lost the last line.".into(),
            },
            Reply::PullProposed { worktree: uid(15) },
        ),
        (
            Operation::PullLinks {
                workspace: "w1".into(),
                worktree: uid(15),
                add: Some("https://github.com/acme/tool/issues/12".into()),
                remove: None,
            },
            Reply::PullLinks {
                worktree: uid(15),
                links: vec![repo_link()],
            },
        ),
        (
            Operation::PullPublish {
                workspace: "w1".into(),
                worktree: uid(15),
                version: "2".repeat(64),
                request_id: uid(19),
                remote: "origin".into(),
                base: "main".into(),
                title: "Fix the parser".into(),
                description: "It lost the last line.".into(),
                draft: false,
                env: [("PATH".to_string(), "/usr/bin:/bin".to_string())].into(),
            },
            publication(pulls::PullPublicationPhase::Running),
        ),
        (
            Operation::PullPublishStatus {
                workspace: "w1".into(),
                request_id: uid(19),
                wait_ms: 10_000,
            },
            publication(pulls::PullPublicationPhase::Published),
        ),
        (
            Operation::PullPublishCancel {
                workspace: "w1".into(),
                request_id: uid(19),
            },
            publication(pulls::PullPublicationPhase::Cancelled),
        ),
        (
            Operation::ThreadCreate {
                workspace: "w1".into(),
                request_id: uid(20),
                title: "Fix the parser".into(),
                cwd: git::GitPath::new(b"/work/project"),
                role: Some("reviewer".into()),
                mode: Some(threads::PermissionMode::Ask),
                account: Some("work".into()),
            },
            Reply::Thread {
                thread: thread("Fix the parser", 0),
            },
        ),
        (
            Operation::ThreadAccess {
                thread: uid(20),
                vendor: None,
            },
            access(threads::PermissionMode::Ask),
        ),
        (
            Operation::ThreadSetMode {
                thread: uid(20),
                mode: threads::PermissionMode::Deny,
            },
            access(threads::PermissionMode::Deny),
        ),
        (
            Operation::ThreadGet { thread: uid(20) },
            Reply::Thread {
                thread: thread("Fix the parser", 4),
            },
        ),
        (
            Operation::ThreadList {
                workspace: Some("w1".into()),
                before: None,
            },
            Reply::Threads {
                page: threads::ThreadPage {
                    threads: vec![thread("Fix the parser", 4)],
                    next: None,
                    storage: threads::ThreadStorage {
                        used: 700,
                        quota: 256 << 20,
                        nearly_full: false,
                    },
                },
            },
        ),
        (
            Operation::ThreadRead {
                thread: uid(20),
                after: 0,
                wait_ms: 10_000,
            },
            Reply::ThreadEvents {
                page: threads::ThreadEvents {
                    thread: uid(20),
                    last: 9,
                    events: thread_events(),
                },
            },
        ),
        (
            Operation::ThreadRename {
                thread: uid(20),
                title: "Parser".into(),
            },
            Reply::Thread {
                thread: thread("Parser", 4),
            },
        ),
        (
            Operation::ThreadDelete { thread: uid(20) },
            Reply::ThreadDeleted { thread: uid(20) },
        ),
        (
            Operation::ThreadSend {
                thread: uid(20),
                request_id: uid(22),
                vendor: Some("claude-acp".into()),
                text: "Now the tests".into(),
            },
            Reply::ThreadMessage {
                message: message("queued", 1, 1),
            },
        ),
        (
            Operation::ThreadQueue {
                thread: uid(20),
                after: 0,
                seen: Some(3),
                wait_ms: 10_000,
            },
            Reply::ThreadQueue { queue: queue(true) },
        ),
        (
            Operation::ThreadMessageEdit {
                thread: uid(20),
                message: uid(22),
                version: 1,
                text: "Now the docs".into(),
            },
            Reply::ThreadMessage {
                message: message("queued", 2, 1),
            },
        ),
        (
            Operation::ThreadMessageRemove {
                thread: uid(20),
                message: uid(22),
            },
            Reply::ThreadMessage {
                message: message("removed", 2, 0),
            },
        ),
        (
            Operation::ThreadQueueClear {
                thread: uid(20),
                version: 4,
            },
            Reply::ThreadQueue {
                queue: queue(false),
            },
        ),
        (
            Operation::ThreadQueueResume {
                thread: uid(20),
                version: 4,
            },
            Reply::ThreadQueue {
                queue: queue(false),
            },
        ),
        (
            Operation::ThreadInterrupt {
                thread: uid(20),
                turn: uid(22),
            },
            Reply::ThreadMessage {
                message: message("cancel_pending", 1, 0),
            },
        ),
        (
            Operation::ThreadSteer {
                thread: uid(20),
                turn: uid(21),
                request_id: uid(22),
                text: "Use the other parser".into(),
            },
            Reply::ThreadMessage {
                message: message("delivering", 1, 0),
            },
        ),
        (
            Operation::ThreadFork {
                thread: uid(20),
                request_id: uid(22),
                turn: Some(uid(21)),
                title: "Try another parser".into(),
                worktree: false,
            },
            Reply::Thread {
                thread: threads::ThreadInfo {
                    thread: uid(22),
                    forked_from: Some(threads::ThreadFork {
                        thread: uid(20),
                        turn: Some(uid(21)),
                    }),
                    ..thread("Try another parser", 0)
                },
            },
        ),
        (
            Operation::ThreadCheckpoints { thread: uid(20) },
            Reply::ThreadCheckpoints {
                checkpoints: threads::ThreadCheckpoints {
                    thread: uid(20),
                    backups: vec![],
                    checkpoints: vec![
                        threads::TurnCheckpoint {
                            turn: uid(21),
                            edge: "start".into(),
                            state: "saved".into(),
                            refname: Some(format!(
                                "refs/poimen/checkpoints/{}/{}-start",
                                uid(20),
                                uid(21)
                            )),
                            commit: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
                            detail: None,
                            at_ms: 1_766_880_000_000,
                        },
                        threads::TurnCheckpoint {
                            turn: uid(21),
                            edge: "end".into(),
                            state: "failed".into(),
                            refname: None,
                            commit: None,
                            detail: Some("Git failed (exit Some(128))".into()),
                            at_ms: 1_766_880_060_000,
                        },
                    ],
                    omitted: 0,
                },
            },
        ),
        (
            Operation::ThreadDiff {
                thread: uid(20),
                turn: uid(21),
            },
            Reply::ThreadDiff {
                diff: threads::TurnDiff {
                    thread: uid(20),
                    turn: uid(21),
                    stat: " src/parser.rs | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)"
                        .into(),
                    patch: "diff --git a/src/parser.rs b/src/parser.rs\n-old\n+new\n".into(),
                    cut: false,
                },
            },
        ),
        (
            Operation::ThreadContinue {
                thread: uid(20),
                text: Some("The limit has ended. Go on.".into()),
            },
            Reply::Thread {
                thread: threads::ThreadInfo {
                    limit: Some(threads::ThreadLimit {
                        turn: uid(21),
                        resets_at_ms: Some(1_798_452_767_000),
                        seen_at_ms: 1_798_449_167_000,
                        state: "scheduled".into(),
                        message: Some("The limit has ended. Go on.".into()),
                    }),
                    ..thread("Fix the parser", 4)
                },
            },
        ),
        (
            Operation::ThreadUsage { thread: uid(20) },
            Reply::ThreadUsage {
                usage: threads::ThreadUsage {
                    thread: uid(20),
                    turns: vec![threads::TurnUsage {
                        turn: uid(21),
                        vendor: Some("claude".into()),
                        usage: poimen_domain::thread::Usage {
                            account: Some("Anthropic API key".into()),
                            model: Some("claude-opus-5-6".into()),
                            input_tokens: Some(20),
                            output_tokens: Some(10),
                            total_tokens: Some(30),
                            context_used: Some(15),
                            context_size: Some(1_000_000),
                            session_cost: Some("0.00042".into()),
                            currency: Some("USD".into()),
                            ..Default::default()
                        },
                    }],
                    omitted: 0,
                    totals: vec![threads::UsageTotal {
                        vendor: Some("claude".into()),
                        turns: 1,
                        usage: poimen_domain::thread::Usage {
                            account: Some("Anthropic API key".into()),
                            model: Some("claude-opus-5-6".into()),
                            input_tokens: Some(20),
                            output_tokens: Some(10),
                            total_tokens: Some(30),
                            session_cost: Some("0.00042".into()),
                            currency: Some("USD".into()),
                            ..Default::default()
                        },
                    }],
                },
            },
        ),
        (
            Operation::ThreadRequests {
                thread: None,
                resolved: false,
                after: 0,
                wait_ms: 10_000,
            },
            Reply::ThreadRequests {
                page: threads::ThreadRequests {
                    requests: vec![request(None), question()],
                    next: None,
                },
            },
        ),
        (
            Operation::ThreadAnswer {
                thread: uid(20),
                request: uid(23),
                request_id: uid(24),
                answer: threads::RequestAnswer::Option { id: "allow".into() },
            },
            Reply::ThreadRequest {
                request: request(Some("allow")).into(),
            },
        ),
        (
            Operation::ThreadClose { thread: uid(20) },
            Reply::Thread {
                thread: thread("Parser", 4),
            },
        ),
        (
            Operation::AttachmentBegin {
                uid: uid(40),
                message_uid: uid(22),
                size: 3,
                sha256: [
                    186, 120, 22, 191, 143, 1, 207, 234, 65, 65, 64, 222, 93, 174, 34, 35, 176, 3,
                    97, 163, 150, 23, 122, 156, 180, 16, 255, 97, 242, 0, 21, 173,
                ],
            },
            Reply::AttachmentOffset {
                uid: uid(40),
                confirmed: 0,
            },
        ),
        (
            Operation::AttachmentAppend {
                uid: uid(40),
                offset: 0,
                data: "YWJj".into(),
            },
            Reply::AttachmentOffset {
                uid: uid(40),
                confirmed: 3,
            },
        ),
        (
            Operation::ThreadSendAttached {
                thread: uid(20),
                request_id: uid(22),
                vendor: Some("claude-acp".into()),
                text: "Read this".into(),
                attachments: vec![uid(40)],
            },
            Reply::ThreadMessage {
                message: message("queued", 1, 1),
            },
        ),
        (
            Operation::ThreadHandoff {
                thread: uid(20),
                vendor: "review".into(),
                submit: None,
            },
            Reply::ThreadHandoff {
                handoff: threads::HandoffPlan {
                    thread: uid(20),
                    from: "claude-acp".into(),
                    vendor: "review".into(),
                    mode: "plan".into(),
                    context: "Review the parser.".into(),
                    warning: "New session. Send only the edited text.".into(),
                    confirm: "a".repeat(64),
                },
            },
        ),
        (
            Operation::ClientManage { workspace: "w1".into(), command: poimen_protocol::clients::Manage::List },
            Reply::Clients { workspace: "w1".into(), host: None, entries: vec![] },
        ),
        (
            Operation::ThreadContext {thread:uid(20), command:v2::context::Command::Status {attempt:uid(30)}},
            Reply::ThreadContext {context:Box::new(v2::context::Context {
                scope:v2::context::Scope { version:1, assignment:uid(29), attempt:uid(30), origin:"a".repeat(64), machine:"b".repeat(64), workspace:"w1".into(),thread:uid(20),turn:uid(21), revision:4,provider:"claude".into(),role:"tester".into(),expires_ms:1800000000000,manifest_sha256:"e".repeat(64) },
                manifest:v2::context::Manifest {commit:None,worktree:None,dirty:vec![],entries:vec![artifacts::ArtifactEntry{path:"objective".into(),size:5,sha256:"f".repeat(64)}],deferred:vec![]},
                state:"approved".into(),confirm:None,transferred_bytes:5,result:None
            })},
        ),
        (
            Operation::AttentionRead {
                workspace: "w1".into(),
                uid: run.uid,
            },
            Reply::Resource {
                resource: {
                    let mut notice = run.clone();
                    notice.kind = "Attention".into();
                    notice.name = "attention".into();
                    notice.spec = serde_json::from_value(serde_json::json!({
                        "poimen_thread": "v1",
                        "target": uid(20),
                        "turn": uid(21),
                        "reason": "permission",
                        "request": uid(22),
                    }))
                    .unwrap();
                    notice.status.phase = "read".into();
                    notice.status.reason = "read".into();
                    notice
                },
            },
        ),
        (
            Operation::AccountQuota {
                provider: Some("claude".into()),
                account: None,
                refresh: false,
            },
            Reply::AccountQuota {
                accounts: vec![
                    quota::AccountQuotaReport {
                        account_id: "acct-work".into(),
                        alias: "work".into(),
                        provider: "claude".into(),
                        identity_fingerprint: Some("fp-work".into()),
                        status: quota::QuotaStatus::Ok,
                        observed_at_ms: Some(1_800_000_000_000),
                        age_secs: Some(12),
                        stale: false,
                        stale_reason: None,
                        retry_after_secs: None,
                        limits: vec![
                            quota::QuotaLimit {
                                id: "5h".into(),
                                source: "provider_cli".into(),
                                observed_at_ms: 1_800_000_000_000,
                                age_secs: 12,
                                model_group: Some("all".into()),
                                models: vec!["sonnet".into(), "opus".into()],
                                window: quota::QuotaWindow {
                                    kind: quota::WindowKind::Rolling,
                                    duration_secs: Some(18_000),
                                    label: Some("5h".into()),
                                    starts_at_ms: Some(1_799_982_000_000),
                                    ends_at_ms: Some(1_800_000_000_000),
                                    resets_at_ms: Some(1_800_006_000_000),
                                },
                                unit: quota::QuotaUnit::Percent,
                                measurement: quota::QuotaMeasurement::from_ratio(32.0, 100.0),
                                exhausted: false,
                            },
                            quota::QuotaLimit {
                                id: "7d".into(),
                                source: "provider_cli".into(),
                                observed_at_ms: 1_800_000_000_000,
                                age_secs: 12,
                                model_group: None,
                                models: vec![],
                                window: quota::QuotaWindow {
                                    kind: quota::WindowKind::Fixed,
                                    duration_secs: Some(604_800),
                                    label: Some("weekly".into()),
                                    starts_at_ms: None,
                                    ends_at_ms: None,
                                    resets_at_ms: Some(1_800_259_200_000),
                                },
                                unit: quota::QuotaUnit::Percent,
                                measurement: quota::QuotaMeasurement::from_percent(0.0),
                                exhausted: false,
                            },
                        ],
                        credits: vec![quota::CreditBalance {
                            id: "prepaid".into(),
                            source: "provider_cli".into(),
                            observed_at_ms: 1_800_000_000_000,
                            unit: "credits".into(),
                            remaining: Some(450.0),
                            total: Some(500.0),
                            resets_at_ms: None,
                        }],
                        spend: vec![quota::SpendPeriod {
                            id: "monthly_usd".into(),
                            source: "provider_cli".into(),
                            observed_at_ms: 1_800_000_000_000,
                            currency: "USD".into(),
                            period: "monthly".into(),
                            spent: Some(12.5),
                            limit: Some(100.0),
                            starts_at_ms: Some(1_798_761_600_000),
                            ends_at_ms: Some(1_801_440_000_000),
                        }],
                    },
                    quota::AccountQuotaReport {
                        account_id: "acct-empty".into(),
                        alias: "empty".into(),
                        provider: "claude".into(),
                        identity_fingerprint: None,
                        status: quota::QuotaStatus::NoData,
                        observed_at_ms: None,
                        age_secs: None,
                        stale: false,
                        stale_reason: None,
                        retry_after_secs: None,
                        limits: vec![],
                        credits: vec![],
                        spend: vec![],
                    },
                ],
            },
        ),
        (
            Operation::AccountUsageHistory {
                provider: Some("claude".into()),
                account: Some("work".into()),
                range: history::HistoryRange::Day,
                group_by: history::HistoryGranularity::Hour,
                tz_offset_mins: 60,
                as_of_ms: Some(1_800_000_000_000),
            },
            Reply::AccountUsageHistory {
                history: Box::new(history::AccountUsageHistoryReport {
                    range: history::HistoryRange::Day,
                    range_kind: "calendar_day".into(),
                    group_by: history::HistoryGranularity::Hour,
                    start_ms: 1_799_967_600_000,
                    end_ms: 1_800_054_000_000,
                    tz_offset_mins: 60,
                    timezone_label: "UTC+01:00".into(),
                    accounts: vec![history::AccountHistory {
                        account_id: "acct-work".into(),
                        alias: "work".into(),
                        provider: "claude".into(),
                        coverage: history::HistoryCoverage {
                            total_buckets: 2,
                            buckets_with_quota_samples: 2,
                            buckets_with_local_activity: 1,
                            missing_buckets: 0,
                            complete: true,
                            resets_detected_ms: vec![],
                            plan_changes_detected_ms: vec![],
                            notes: vec![],
                        },
                        buckets: vec![history::HistoryBucket {
                            start_ms: 1_799_996_400_000,
                            end_ms: 1_800_000_000_000,
                            label: "2027-01-15 09:00".into(),
                            has_quota_sample: true,
                            has_local_activity: true,
                            missing_data: false,
                            quota_closing: vec![history::QuotaClosingSample {
                                limit_id: "5h".into(),
                                source: "provider_cli".into(),
                                observed_at_ms: 1_799_999_900_000,
                                model_group: None,
                                models: vec!["sonnet".into()],
                                window_kind: quota::WindowKind::Rolling,
                                window_duration_secs: Some(18_000),
                                window_label: Some("5h".into()),
                                used_pct: Some(60.0),
                                remaining_pct: Some(40.0),
                                resets_at_ms: Some(1_800_014_400_000),
                                exhausted: false,
                                interval_consumed_pct: None,
                                interval_pct_basis: None,
                                reset_in_bucket: false,
                                plan_changed_in_bucket: false,
                            }],
                            local_activity: vec![history::LocalActivityGroup {
                                origin: "observed_by_poimen".into(),
                                model: Some("sonnet".into()),
                                turns: 3,
                                input_tokens: Some(1200),
                                output_tokens: Some(400),
                                cached_read_tokens: None,
                                cached_write_tokens: None,
                                thought_tokens: None,
                                total_tokens: Some(1600),
                                currency: Some("USD".into()),
                                cost: Some("0.3".into()),
                                session_cost_basis: "provider_session".into(),
                            }],
                        }],
                        local_totals: vec![],
                    }],
                }),
            },
        ),
        (
            Operation::AccountQuotaHistoryClear {
                account: Some("work".into()),
            },
            Reply::AccountQuotaHistoryCleared { deleted: 4 },
        ),
        (
            Operation::FlowLibrary {
                workspace: "w1".into(), scope: v2::library::Scope::User,
                command: v2::library::Command::List {query:"".into(),cursor:None,limit:8,deleted:false},
            },
            Reply::FlowLibrary {result: v2::library::Answer::Page {entries:vec![],next:None,snapshot:0}},
        ),
        (
            Operation::NativeAccounts { account: Some("work".into()) },
            Reply::NativeAccounts { accounts: vec![v2::native::NativeAccount {
                id: uid(22).to_string(), alias: "work".into(), provider: "codex".into(),
                billing: v2::native::Billing::Subscription, backend: Some("codex-acp".into()),
                installed: true, features: vec![v2::native::ChatFeature::DeviceLogin],
            }] },
        ),
        (
            Operation::NativeModels { account: "work".into() },
            Reply::NativeModels { account: "work".into(), models: vec!["example".into()] },
        ),
        (
            Operation::FanoutStart {
                workspace: "w1".into(),
                request_id: uid(40),
                cwd: git::GitPath::new(b"/work/repo"),
                task: "add retry to fetch".into(),
                attempts: vec![spec("claude"), spec("codex")],
                checks: vec!["cargo".into(), "test".into()],
            },
            one(),
        ),
        (Operation::FanoutGet { fanout: uid(40) }, one()),
        (
            Operation::FanoutList {
                workspace: Some("w1".into()),
            },
            Reply::Fanouts {
                fanouts: vec![fanout.clone()],
            },
        ),
        (Operation::FanoutCancel { fanout: uid(40) }, one()),
        (
            Operation::FanoutPick {
                fanout: uid(40),
                attempt: 1,
                confirm: None,
                title: None,
                description: None,
                draft: false,
                env: Default::default(),
            },
            Reply::FanoutPickPreview {
                draft: Box::new(pulls::PullDraft {
                    worktree: uid(42),
                    version: "a".repeat(64),
                    remote: "origin".into(),
                    host: "github.com".into(),
                    repository: "o/r".into(),
                    branch: "fanout-1".into(),
                    base: "main".into(),
                    head: "b".repeat(40),
                    commits: vec![],
                    commits_total: 0,
                    title: "add retry to fetch".into(),
                    description: "add retry to fetch".into(),
                    proposed_by: None,
                    existing: None,
                    uncommitted: true,
                    links: vec![],
                }),
                confirm: "c".repeat(64),
            },
        ),
        (
            Operation::FanoutDiscard {
                fanout: uid(40),
                attempts: vec![],
                confirm: None,
            },
            Reply::FanoutDiscardPreview {
                items: vec![fanout::DiscardItem {
                    index: 2,
                    worktree: "/repo-worktrees/fanout-2".into(),
                    branch: "fanout-2".into(),
                    dirty: true,
                    unmerged: true,
                    missing: false,
                }],
                confirm: "d".repeat(64),
            },
        ),
    ]
}

fn thread(title: &str, last: u64) -> threads::ThreadInfo {
    threads::ThreadInfo {
        thread: uid(20),
        workspace: "w1".into(),
        title: title.into(),
        cwd: git::GitPath::new(b"/work/project"),
        created_at_ms: 1_800_000_000_000,
        phase: "idle".into(),
        reason: "created".into(),
        last,
        bytes: last * 175,
        vendor: Some("claude-acp".into()),
        queued: 0,
        paused: false,
        agent: true,
        steering: true,
        requests: 0,
        role: Some("reviewer".into()),
        mode: Some(threads::PermissionMode::Ask),
        forked_from: None,
        limit: None,
        account: Some(threads::ThreadAccount {
            id: "0190f0c2-0000-7000-8000-000000000001".into(),
            provider: "claude".into(),
            alias: Some("work".into()),
        }),
    }
}

fn access(mode: threads::PermissionMode) -> Reply {
    use threads::PermissionMode::{Ask, Deny};
    Reply::ThreadAccess {
        access: Box::new(threads::ThreadAccess {
            thread: uid(20),
            vendor: Some("claude-acp".into()),
            role: Some("reviewer".into()),
            chosen: Some(mode),
            ceiling: Ask,
            limited_by: "role".into(),
            available: vec![Deny, Ask],
            mode: Some(mode),
            native: Some(if mode == Deny { "plan" } else { "default" }.into()),
            problem: None,
            current: Some("default".into()),
            account: None,
            applies: "next_turn".into(),
        }),
    }
}

fn request(option: Option<&str>) -> threads::ThreadRequest {
    let choice = |id: &str, name: &str, kind| threads::Choice {
        id: id.into(),
        name: name.into(),
        kind,
    };
    let state = if option.is_some() {
        "answered"
    } else {
        "pending"
    };
    threads::ThreadRequest {
        thread: uid(20),
        request: uid(23),
        place: 1,
        turn: uid(21),
        item: "ask-2".into(),
        asked_at_ms: 1_800_000_000_000,
        state: state.into(),
        ask: threads::Ask::Permission {
            title: "Terminal".into(),
            detail: "cargo test".into(),
            omitted: 0,
            options: vec![
                choice("allow", "Yes", threads::ChoiceKind::AllowOnce),
                choice("reject", "No", threads::ChoiceKind::RejectOnce),
            ],
        },
        decision: option.map(|option| threads::RequestDecision {
            request_id: uid(24),
            accepted: true,
            option: Some(option.into()),
            by: "uid:1000/operator".into(),
            at_ms: 1_800_000_005_000,
        }),
    }
}

fn question() -> threads::ThreadRequest {
    let mut asked = request(None);
    let schema = r#"{"type":"object","required":["color"],"properties":{"color":
        {"type":"string","title":"Color","oneOf":[{"const":"blue","title":"Blue"}]}}}"#;
    asked.ask = threads::Ask::Question {
        message: "Which color?".into(),
        schema: serde_json::from_str(schema).unwrap(),
    };
    asked.request = uid(25);
    asked.place = 2;
    asked
}

fn message(state: &str, version: u64, ahead: u32) -> threads::SentMessage {
    threads::SentMessage {
        thread: uid(20),
        message: uid(22),
        state: state.into(),
        version,
        ahead,
    }
}

fn queue(waiting: bool) -> threads::ThreadQueue {
    let message = threads::QueuedMessage {
        message: uid(22),
        place: 2,
        version: 1,
        text: "Now the tests".into(),
    };
    threads::ThreadQueue {
        thread: uid(20),
        version: if waiting { 4 } else { 5 },
        paused: waiting,
        messages: waiting.then_some(message).into_iter().collect(),
        next: None,
    }
}

fn thread_events() -> Vec<threads::ThreadEvent> {
    use threads::{Ending, ItemKind, ThreadChange as C};
    let (call, result) = ("call-1", "call-1/result");
    let changes = [
        C::TurnStarted,
        C::ItemOpened {
            item: call.into(),
            kind: ItemKind::ToolCall,
            of: None,
        },
        C::ItemOpened {
            item: result.into(),
            kind: ItemKind::ToolResult,
            of: Some(call.into()),
        },
        C::ItemText {
            item: result.into(),
            text: "the beginning".into(),
        },
        C::ItemOmitted {
            item: result.into(),
            bytes: 4096,
        },
        C::ItemText {
            item: result.into(),
            text: "the end".into(),
        },
        C::ItemClosed {
            item: result.into(),
            ending: Ending::Done,
        },
        C::ItemClosed {
            item: call.into(),
            ending: Ending::Done,
        },
        C::TurnEnded {
            ending: Ending::Done,
        },
    ];
    changes
        .into_iter()
        .zip(1..)
        .map(|(change, seq)| threads::ThreadEvent {
            seq,
            turn: uid(21),
            change,
        })
        .collect()
}

fn publication(phase: pulls::PullPublicationPhase) -> Reply {
    let done = phase == pulls::PullPublicationPhase::Published;
    Reply::PullPublication {
        publication: pulls::PullPublication {
            request_id: uid(19),
            phase,
            link: done.then(|| pulls::RepoLink {
                kind: pulls::RepoLinkKind::PullRequest,
                number: 13,
                url: "https://github.com/acme/tool/pull/13".into(),
                ..repo_link()
            }),
            created: done,
            output: None,
        },
    }
}

fn repo_link() -> pulls::RepoLink {
    pulls::RepoLink {
        provider: pulls::RepoProvider::Github,
        host: "github.com".into(),
        repository: "acme/tool".into(),
        kind: pulls::RepoLinkKind::Issue,
        number: 12,
        url: "https://github.com/acme/tool/issues/12".into(),
    }
}

fn git_commit(phase: git::GitCommitPhase, commit: Option<String>) -> Reply {
    Reply::GitCommit {
        commit: git::GitCommitState {
            request_id: uid(17),
            phase,
            commit,
            output: None,
        },
    }
}

fn check(name: &str, value: Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/protocol/schema")
        .join(name);
    let bytes = serde_json::to_string_pretty(&value).unwrap() + "\n";
    if std::env::var("POIMEN_UPDATE_SCHEMA").as_deref() == Ok("1") {
        std::fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        bytes,
        "{name} drifted"
    );
}

#[test]
fn public_schemas_and_examples_follow_rust_types() {
    check("request.json", json!(schemars::schema_for!(Request)));
    check("response.json", json!(schemars::schema_for!(Response)));
    check(
        "client-request.json",
        json!(schemars::schema_for!(poimen_protocol::clients::Request)),
    );
    check(
        "client-answer.json",
        json!(schemars::schema_for!(poimen_protocol::clients::Answer)),
    );
    let mut cases = serde_json::Map::new();
    for (i, (operation, result)) in examples().into_iter().enumerate() {
        let method = operation.capability();
        let id = i as u64 + 1;
        let request = json!(Request {
            id,
            deadline_ms: 800_000,
            operation
        });
        let response = json!(Response { id, result });
        assert_eq!(
            json!(serde_json::from_value::<Request>(request.clone()).unwrap()),
            request
        );
        assert_eq!(
            json!(serde_json::from_value::<Response>(response.clone()).unwrap()),
            response
        );
        let mut invalid = request.clone();
        invalid["operation"]["principal"] = json!("untrusted");
        assert!(serde_json::from_value::<Request>(invalid.clone()).is_err());
        let rejection = Response {
            id,
            result: Reply::Error {
                code: "invalid_request".into(),
                message: "invalid_request".into(),
                decision: None,
            },
        };
        assert!(cases.insert(method.into(),json!({"request":request,"response":response,"invalid_request":invalid,"rejection":rejection})).is_none());
    }
    assert_eq!(cases.len(), v2::CAPABILITIES.len());
    assert!(v2::CAPABILITIES.iter().all(|m| cases.contains_key(*m)));
    check("examples.json", Value::Object(cases));
}

#[test]
fn account_quota_compatibility_scenarios_roundtrip() {
    let scenarios = vec![
        quota::AccountQuotaReport {
            account_id: "no-data".into(),
            alias: "fresh".into(),
            provider: "claude".into(),
            identity_fingerprint: None,
            status: quota::QuotaStatus::NoData,
            observed_at_ms: None,
            age_secs: None,
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![],
            credits: vec![],
            spend: vec![],
        },
        quota::AccountQuotaReport {
            account_id: "exhausted".into(),
            alias: "busy".into(),
            provider: "claude".into(),
            identity_fingerprint: Some("fp-busy".into()),
            status: quota::QuotaStatus::Exhausted,
            observed_at_ms: Some(1_800_000_000_000),
            age_secs: Some(3),
            stale: false,
            stale_reason: None,
            retry_after_secs: Some(300),
            limits: vec![
                quota::QuotaLimit {
                    id: "5h".into(),
                    source: "provider_cli".into(),
                    observed_at_ms: 1_800_000_000_000,
                    age_secs: 3,
                    model_group: None,
                    models: vec!["sonnet".into()],
                    window: quota::QuotaWindow {
                        kind: quota::WindowKind::Rolling,
                        duration_secs: Some(18_000),
                        label: Some("5h".into()),
                        starts_at_ms: None,
                        ends_at_ms: None,
                        resets_at_ms: Some(1_800_003_600_000),
                    },
                    unit: quota::QuotaUnit::Percent,
                    measurement: quota::QuotaMeasurement::from_percent(100.0),
                    exhausted: true,
                },
                quota::QuotaLimit {
                    id: "unknown_window".into(),
                    source: "provider_cli".into(),
                    observed_at_ms: 1_800_000_000_000,
                    age_secs: 3,
                    model_group: None,
                    models: vec![],
                    window: quota::QuotaWindow {
                        kind: quota::WindowKind::Unknown,
                        duration_secs: None,
                        label: None,
                        starts_at_ms: None,
                        ends_at_ms: None,
                        resets_at_ms: Some(1_800_086_400_000),
                    },
                    unit: quota::QuotaUnit::Unknown,
                    measurement: quota::QuotaMeasurement::unknown(),
                    exhausted: false,
                },
            ],
            credits: vec![],
            spend: vec![],
        },
        quota::AccountQuotaReport {
            account_id: "partial-stale".into(),
            alias: "team".into(),
            provider: "codex".into(),
            identity_fingerprint: Some("fp-team".into()),
            status: quota::QuotaStatus::Partial,
            observed_at_ms: Some(1_799_999_900_000),
            age_secs: Some(100),
            stale: true,
            stale_reason: Some("rate limited".into()),
            retry_after_secs: Some(60),
            limits: vec![quota::QuotaLimit {
                id: "bad".into(),
                source: "provider_cli".into(),
                observed_at_ms: 1_799_999_900_000,
                age_secs: 100,
                model_group: None,
                models: vec![],
                window: quota::QuotaWindow {
                    kind: quota::WindowKind::Fixed,
                    duration_secs: Some(3600),
                    label: Some("1h".into()),
                    starts_at_ms: None,
                    ends_at_ms: None,
                    resets_at_ms: None,
                },
                unit: quota::QuotaUnit::Requests,
                measurement: quota::QuotaMeasurement::from_ratio(10.0, 0.0),
                exhausted: false,
            }],
            credits: vec![],
            spend: vec![],
        },
    ];
    let reply = Response {
        id: 99,
        result: Reply::AccountQuota {
            accounts: scenarios.clone(),
        },
    };
    let encoded = serde_json::to_string(&reply).unwrap();
    let decoded: Response = serde_json::from_str(&encoded).unwrap();
    let Reply::AccountQuota { accounts } = decoded.result else {
        panic!("expected AccountQuota reply");
    };
    assert_eq!(accounts, scenarios);
}
