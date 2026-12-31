use super::*;
use uuid::Uuid;
const SOURCE: &[u8] = include_bytes!("../../../../../tests/fixtures/flows/review.json");
const PEER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Fixture(std::path::PathBuf, Store);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mesh-rev-{}", Uuid::now_v7()));
        std::fs::create_dir(&path).unwrap();
        let store = Store::open(&path).unwrap();
        Self(path, store)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(crate::state_db_path(&self.0).parent().unwrap());
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn rev(source: &[u8]) -> Revision {
    Revision {
        pattern: Uuid::now_v7(),
        name: "review".into(),
        parents: vec![],
        blob: digest(source),
        format: Format::Json,
        deleted: false,
        tags: vec![],
        size: source.len() as u32,
    }
}
fn request(action: Transfer) -> PeerRequest {
    PeerRequest::Transfer {
        scope: Scope::User,
        action,
    }
}
fn save(store: &Store, id: &str, rev: &Revision, bytes: &[u8]) {
    let offer = Transfer::Offer {
        id: id.into(),
        revision: rev.clone(),
    };
    let mut answer = store.mesh_edit(&Scope::User, offer).unwrap();
    while let Answer::Receipt {
        offset: Some(offset),
    } = answer
    {
        let from = offset as usize;
        answer = store
            .mesh_edit(
                &Scope::User,
                Transfer::Append {
                    id: id.into(),
                    offset,
                    data: ArtifactChunk::encode(&bytes[from..bytes.len().min(from + CHUNK)]),
                },
            )
            .unwrap();
    }
    assert!(matches!(answer, Answer::Receipt { offset: None }));
}
#[test]
fn serving_peer_rechecks_every_read_write_and_node() {
    let Fixture(_, ref db) = Fixture::new();
    let id = Uuid::now_v7().to_string();
    let manifest = rev(SOURCE);
    save(db, &id, &manifest, SOURCE);
    let discover = || PeerRequest::Discover {
        after: String::new(),
    };
    let describe = || request(Transfer::Metadata { id: id.clone() });
    let read = || {
        request(Transfer::Chunk {
            id: id.clone(),
            offset: 0,
        })
    };
    let offer = || {
        request(Transfer::Offer {
            id: id.clone(),
            revision: manifest.clone(),
        })
    };
    let node = NodeRef {
        scope: Scope::User,
        revision: id.clone(),
        node: "plan".into(),
    };
    db.grant_peer(PEER, "w1", &[]).unwrap();
    assert_eq!(
        db.library_serve(PEER, discover()).unwrap(),
        Answer::Libraries { scopes: vec![] }
    );
    assert!(matches!(
        db.library_serve(PEER, describe()),
        Err(Error::Forbidden)
    ));
    db.library_grant(
        PEER,
        &Scope::User,
        Rights {
            read: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.library_serve(PEER, discover()).unwrap(),
        Answer::Libraries {
            scopes: vec![Scope::User]
        }
    );
    assert!(db.library_serve(PEER, read()).is_ok());
    assert!(matches!(
        db.library_serve(PEER, offer()),
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        db.mesh_execution_node(PEER, &node),
        Err(Error::Forbidden)
    ));
    assert!(
        !db.library_rights(PEER, &Scope::User)
            .unwrap()
            .remote_account
    );
    assert!(matches!(
        db.library_serve(
            PEER,
            PeerRequest::Transfer {
                scope: Scope::Project("user".into()),
                action: Transfer::Metadata { id: id.clone() }
            }
        ),
        Err(Error::Forbidden)
    ));
    db.library_grant(
        PEER,
        &Scope::User,
        Rights {
            execute: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(db.mesh_execution_node(PEER, &node).unwrap().role, "brain");
    assert!(matches!(
        db.library_serve(PEER, read()),
        Err(Error::Forbidden)
    ));
    db.revoke_peer(PEER, None).unwrap();
    assert!(matches!(
        db.mesh_execution_node(PEER, &node),
        Err(Error::Forbidden)
    ));
}

#[test]
fn interrupted_chunk_resumes_across_reopen_and_invalid_content_never_commits() {
    let mut f = Fixture::new();
    let mut src = SOURCE.to_vec();
    src.resize(CHUNK + 300, b' ');
    let manifest = rev(&src);
    let id = Uuid::now_v7().to_string();
    let offer = || {
        request(Transfer::Offer {
            id: id.clone(),
            revision: manifest.clone(),
        })
    };
    let append = |offset: u32, bytes: &[u8]| {
        request(Transfer::Append {
            id: id.clone(),
            offset,
            data: ArtifactChunk::encode(bytes),
        })
    };
    let grant = Rights {
        write: true,
        ..Default::default()
    };
    f.1.library_grant(PEER, &Scope::User, grant).unwrap();
    assert_eq!(
        f.1.library_serve(PEER, offer()).unwrap(),
        Answer::Receipt { offset: Some(0) }
    );
    f.1.library_serve(PEER, append(0, &src[..CHUNK])).unwrap();
    // Release the daemon writer lock, then acquire it again.
    let other = Fixture::new();
    let old = std::mem::replace(&mut f.1, Store::open(&other.0.join("restart")).unwrap());
    drop(old);
    f.1 = Store::open(&f.0).unwrap();
    assert_eq!(
        f.1.library_serve(PEER, offer()).unwrap(),
        Answer::Receipt {
            offset: Some(CHUNK as u32)
        }
    );
    assert!(f.1.library_serve(PEER, append(0, &src[..CHUNK])).is_ok());
    f.1.library_grant(PEER, &Scope::User, Rights::default())
        .unwrap();
    assert!(matches!(
        f.1.library_serve(PEER, append(CHUNK as u32, &src[CHUNK..])),
        Err(Error::Forbidden)
    ));
    f.1.library_grant(PEER, &Scope::User, grant).unwrap();
    assert_eq!(
        f.1.library_serve(PEER, offer()).unwrap(),
        Answer::Receipt { offset: Some(0) }
    );
    f.1.library_serve(PEER, append(0, &src[..CHUNK])).unwrap();
    assert!(
        f.1.library_serve(PEER, append(CHUNK as u32, &[b'x'; 300]))
            .is_err()
    );
    assert!(!known(&f.1.conn, "user", &id).unwrap());
    f.1.library_serve(PEER, offer()).unwrap();
    f.1.library_serve(PEER, append(0, &src[..CHUNK])).unwrap();
    assert_eq!(
        f.1.library_serve(PEER, append(CHUNK as u32, &src[CHUNK..]))
            .unwrap(),
        Answer::Receipt { offset: None }
    );
    assert_eq!(
        f.1.library_serve(PEER, offer()).unwrap(),
        Answer::Receipt { offset: None }
    );
    let mut too_large = manifest.clone();
    too_large.size = 1024 * 1024 + 1;
    assert!(
        f.1.library_serve(
            PEER,
            request(Transfer::Offer {
                id: Uuid::now_v7().to_string(),
                revision: too_large
            })
        )
        .is_err()
    );
    let invalid = b"{\"provider_token\":\"fixture-only\"}";
    let bad = Uuid::now_v7().to_string();
    f.1.library_serve(
        PEER,
        request(Transfer::Offer {
            id: bad.clone(),
            revision: rev(invalid),
        }),
    )
    .unwrap();
    assert!(
        f.1.library_serve(
            PEER,
            request(Transfer::Append {
                id: bad.clone(),
                offset: 0,
                data: ArtifactChunk::encode(invalid)
            })
        )
        .is_err()
    );
    assert!(!known(&f.1.conn, "user", &bad).unwrap());
}

#[test]
fn divergent_rename_and_delete_require_review_and_both_parents_survive_replay() {
    let f = Fixture::new();
    let db = &f.1;
    let root = Uuid::now_v7().to_string();
    let initial = rev(SOURCE);
    save(db, &root, &initial, SOURCE);
    db.conn
        .execute("INSERT INTO flow_pins VALUES('historical-run',?)", [&root])
        .unwrap();
    let left = Uuid::now_v7().to_string();
    let mut rename = initial.clone();
    rename.name = "renamed".into();
    rename.parents = vec![root.clone()];
    save(db, &left, &rename, SOURCE);
    let right = Uuid::now_v7().to_string();
    let mut delete = initial.clone();
    delete.deleted = true;
    delete.parents = vec![root.clone()];
    let apply = |id: &str, revision: &Revision| {
        db.library_local(request(Transfer::Offer {
            id: id.into(),
            revision: revision.clone(),
        }))
        .unwrap()
    };
    apply(&right, &delete);
    let heads = || match db
        .library_local(request(Transfer::Page {
            after: 0,
            heads_only: true,
        }))
        .unwrap()
    {
        Answer::Page { entries, .. } => entries,
        _ => unreachable!(),
    };
    assert_eq!(heads().len(), 2);
    let mut resolution = delete.clone();
    resolution.parents = vec![left.clone(), right.clone()];
    resolution.parents.sort();
    let resolved = Uuid::now_v7().to_string();
    save(db, &resolved, &resolution, SOURCE);
    for _ in 0..2 {
        apply(&root, &initial);
        apply(&left, &rename);
        apply(&right, &delete);
    }
    assert_eq!(
        heads(),
        vec![Entry {
            id: resolved,
            revision: resolution,
            head: true
        }]
    );
    let pinned:String=db.conn.query_row("SELECT source FROM flow_pins p JOIN flow_revisions r ON r.rev=p.revision JOIN flow_sources s ON s.digest=r.digest WHERE p.owner='historical-run'",[],|r|r.get(0)).unwrap();
    assert_eq!(pinned.as_bytes(), SOURCE);
    assert!(
        db.conn
            .query_row("SELECT deleted FROM flow_heads", [], |r| r
                .get::<_, bool>(0))
            .unwrap()
    );
}

#[test]
fn traffic_fixture_contains_only_granted_metadata_and_selected_flow_bytes() {
    use poimen_protocol::{delegation::DelegationReply, read_frame, write_frame};
    let f = Fixture::new();
    let store = &f.1;
    let private = [
        "fixture-provider-token",
        "fixture-personal-account",
        "fixture-chat",
        "fixture-source-tree",
    ];
    store
        .conn
        .execute_batch(
            "CREATE TABLE private_fixture(account TEXT, token TEXT, chat TEXT, checkout TEXT)",
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO private_fixture VALUES(?,?,?,?)",
            params![private[1], private[0], private[2], private[3]],
        )
        .unwrap();
    std::fs::write(f.0.join("source.rs"), private[3]).unwrap();
    let mut revision = rev(SOURCE);
    revision.pattern = "01911111-1111-7111-8111-111111111111".parse().unwrap();
    let id = "01922222-2222-7222-8222-222222222222";
    save(store, id, &revision, SOURCE);
    store
        .library_grant(
            PEER,
            &Scope::User,
            Rights {
                read: true,
                ..Default::default()
            },
        )
        .unwrap();
    let wire = |action| {
        let answer = store.library_serve(PEER, request(action)).unwrap();
        let reply = DelegationReply::LibraryV1 {
            answer: Box::new(answer),
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &reply).unwrap();
        for marker in private {
            assert!(
                !frame
                    .windows(marker.len())
                    .any(|part| part == marker.as_bytes())
            );
        }
        read_frame::<_, DelegationReply>(&mut frame.as_slice()).unwrap()
    };
    let page = wire(Transfer::Page {
        after: 0,
        heads_only: true,
    });
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/library-mesh/heads.json"
    ))
    .unwrap();
    assert_eq!(serde_json::to_value(page).unwrap(), fixture);
    let DelegationReply::LibraryV1 { answer } = wire(Transfer::Chunk {
        id: id.into(),
        offset: 0,
    }) else {
        unreachable!()
    };
    let Answer::Chunk { data, .. } = *answer else {
        unreachable!()
    };
    assert_eq!(ArtifactChunk::decode(&data).unwrap(), SOURCE);
}

#[test]
fn independent_git_ingestion_and_replication_share_one_revision() {
    use poimen_protocol::v2::library as local;
    let mut f = Fixture::new();
    let directory = f.0.join("patterns");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("review.json"), SOURCE).unwrap();
    f.1.library_refresh("user", &directory).unwrap();
    let local::Answer::Page { entries, .. } =
        f.1.library_page("user", "review", None, 4, false).unwrap()
    else {
        panic!("expected a library page")
    };
    let git = &entries[0];
    let remote = rev(SOURCE);
    let id = Uuid::now_v7().to_string();
    for _ in 0..2 {
        assert_eq!(
            f.1.library_local(request(Transfer::Offer {
                id: id.clone(),
                revision: remote.clone()
            }))
            .unwrap(),
            Answer::Receipt { offset: None }
        );
    }
    assert_eq!(
        canonical_revision(&f.1.conn, "user", &id).unwrap(),
        git.revision.to_string()
    );
    assert_eq!(
        f.1.conn
            .query_row("SELECT count(*) FROM flow_revisions", [], |r| r
                .get::<_, u32>(0))
            .unwrap(),
        1
    );
    let child = Uuid::now_v7().to_string();
    let mut renamed = remote.clone();
    renamed.parents = vec![id];
    renamed.name = "renamed".into();
    f.1.library_local(request(Transfer::Offer {
        id: child.clone(),
        revision: renamed,
    }))
    .unwrap();
    assert!(
        matches!(f.1.library_open("user",git.id,None,0).unwrap(),local::Answer::Content{entry,..} if entry.revision.to_string()==child)
    );
}

#[test]
fn expired_history_preserves_deletion_for_fresh_snapshots_and_stale_files() {
    use super::super::library::Change;
    use poimen_protocol::v2::library as local;
    let mut f = Fixture::new();
    let scope = Scope::Project("team".into());
    let key = scope.key().unwrap();
    let local = format!("project:{}", f.0.display());
    f.1.mesh_bind(&scope, f.0.to_str().unwrap()).unwrap();
    let dir = f.0.join(".poimen/patterns");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("review.json");
    std::fs::write(&file, SOURCE).unwrap();
    f.1.library_refresh(&local, &dir).unwrap();
    let local::Answer::Page { entries, .. } = f.1.library_page(&local, "", None, 4, false).unwrap()
    else {
        unreachable!()
    };
    let original = &entries[0];
    let tomb =
        f.1.library_change(&local, original.id, original.revision, Change::Delete)
            .unwrap();
    f.1.library_flush(&local, &dir, false).unwrap();
    f.1.conn
        .execute("UPDATE flow_revisions SET created_ms=0", [])
        .unwrap();
    f.1.library_storage(&local, true).unwrap();
    assert_eq!(
        f.1.conn
            .query_row("SELECT count(*) FROM flow_revisions", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
    std::fs::write(&file, SOURCE).unwrap();
    for _ in 0..2 {
        f.1.library_refresh(&local, &dir).unwrap();
        let Answer::Page { entries, .. } =
            f.1.library_local(PeerRequest::Transfer {
                scope: scope.clone(),
                action: Transfer::Page {
                    after: 0,
                    heads_only: true,
                },
            })
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, tomb.revision.to_string());
        assert!(entries[0].revision.deleted);
        assert!(known(&f.1.conn, &key, &original.revision.to_string()).unwrap());
        assert!(
            matches!(f.1.library_page(&local,"",None,4,false).unwrap(),local::Answer::Page{entries,..} if entries.is_empty())
        );
    }
}

#[test]
fn dispatch_receipt_survives_restart_and_cancellation_wins_over_late_completion() {
    use poimen_protocol::delegation::{DelegationReply, LaunchId};
    let f = Fixture::new();
    let launch = LaunchId {
        assignment_uid: Uuid::now_v7(),
        attempt_uid: Uuid::now_v7(),
        request_id: Uuid::now_v7(),
        fence: 2,
    };
    let pin = NodeRef {
        scope: Scope::User,
        revision: Uuid::now_v7().to_string(),
        node: "checks".into(),
    };
    let claim = |db: &Store| {
        db.begin_library_dispatch(PEER, launch, "approved-request", &pin, 5000, 1000)
            .unwrap()
    };
    assert_eq!(claim(&f.1), None);
    assert!(matches!(claim(&f.1),Some(DelegationReply::Refused{code,..}) if code=="ambiguous"));
    assert!(f.1.dispatch_receipt(PEER, launch, "changed-node").is_err());
    let launched = DelegationReply::Launched {
        assignment_uid: launch.assignment_uid,
        attempt_uid: launch.attempt_uid,
        fence: 2,
        session_id: "s1".into(),
        pane_id: None,
        workspace: "w1".into(),
    };
    assert!(
        f.1.finish_library_dispatch(launch.attempt_uid, &launched)
            .unwrap()
    );
    // Release the single writer while retaining the instance and its database.
    let mut f = f;
    let other = Fixture::new();
    drop(std::mem::replace(
        &mut f.1,
        Store::open(&other.0.join("restart")).unwrap(),
    ));
    f.1 = Store::open(&f.0).unwrap();
    assert_eq!(claim(&f.1), Some(launched.clone()));
    assert_eq!(f.1.dispatch_node(PEER, launch.attempt_uid).unwrap(), pin);
    assert!(
        !f.1.cancel_library_dispatch(PEER, launch.assignment_uid, launch.attempt_uid, 1)
            .unwrap()
    );
    assert!(
        f.1.cancel_library_dispatch(PEER, launch.assignment_uid, launch.attempt_uid, 2)
            .unwrap()
    );
    assert!(
        !f.1.finish_library_dispatch(launch.attempt_uid, &launched)
            .unwrap()
    );
    assert!(matches!(claim(&f.1),Some(DelegationReply::Refused{code,..}) if code=="cancelled"));
}

#[test]
fn paged_heads_and_staged_uploads_respect_library_limits() {
    let f = Fixture::new();
    let scope = Scope::Project("limited".into());
    f.1.mesh_bind(&scope, f.0.to_str().unwrap()).unwrap();
    let local = format!("project:{}", f.0.display());
    f.1.library_limits(&local, 1, 1024).unwrap();
    let mut src = SOURCE.to_vec();
    src.resize(1025, b' ');
    let offer = |manifest| {
        f.1.library_local(PeerRequest::Transfer {
            scope: scope.clone(),
            action: Transfer::Offer {
                id: Uuid::now_v7().to_string(),
                revision: manifest,
            },
        })
    };
    assert!(matches!(offer(rev(&src)), Err(Error::Quota)));
    let pending = rev(SOURCE);
    assert_eq!(
        offer(pending.clone()).unwrap(),
        Answer::Receipt { offset: Some(0) }
    );
    assert!(matches!(offer(pending), Err(Error::Quota)));
    for i in 0..=PAGE {
        let mut item = rev(SOURCE);
        item.name = format!("page-{i}");
        save(&f.1, &Uuid::now_v7().to_string(), &item, SOURCE);
    }
    let page = |after| {
        f.1.library_local(request(Transfer::Page {
            after,
            heads_only: true,
        }))
        .unwrap()
    };
    let Answer::Page {
        entries,
        next: Some(next),
    } = page(0)
    else {
        panic!("expected continuation")
    };
    assert_eq!(entries.len(), PAGE);
    assert!(matches!(page(next),Answer::Page{entries,next:None} if entries.len()==1));
}

#[test]
fn adopted_create_receipt_binds_only_the_fenced_library_attempt_for_cancellation() {
    use crate::store::assignments::{RemoteAttempt, RemoteAttemptPhase, RemoteReservation};
    use poimen_domain::session::SessionId;
    use poimen_protocol::delegation::LaunchId;
    let f = Fixture::new();
    let db = &f.1;
    let launch = LaunchId {
        assignment_uid: Uuid::now_v7(),
        attempt_uid: Uuid::now_v7(),
        request_id: Uuid::now_v7(),
        fence: 1,
    };
    let node = NodeRef {
        scope: Scope::User,
        revision: Uuid::now_v7().to_string(),
        node: "checks".into(),
    };
    db.begin_library_dispatch(PEER, launch, "fixture", &node, 5000, 1)
        .unwrap();
    let attempt = RemoteAttempt {
        attempt_uid: launch.attempt_uid,
        origin: PEER.into(),
        assignment_uid: launch.assignment_uid,
        fence: launch.fence,
        commit_request_id: launch.request_id,
        holder_uid: None,
        phase: RemoteAttemptPhase::SpawnIntended,
    };
    let reservation = RemoteReservation {
        attempt_uid: launch.attempt_uid,
        assignment_uid: launch.assignment_uid,
        origin: PEER.into(),
        bytes: 4096,
        cpu_millis: 1000,
        expires_at_ms: 5000,
        phase: "held".into(),
    };
    db.prepare_remote_attempt(&attempt, &reservation).unwrap();
    db.cancel_library_dispatch(
        PEER,
        launch.assignment_uid,
        launch.attempt_uid,
        launch.fence,
    )
    .unwrap();
    let sid = SessionId::new(8);
    db.begin_request(&launch.request_id.to_string(), sid)
        .unwrap();
    db.conn.execute("INSERT INTO session_attempts(attempt_uid,session_id,request_id,role,bytes,topology,state)
        VALUES(?,8,?,'worker',4096,'{}','reserved')",(launch.attempt_uid.to_string(),launch.request_id.to_string())).unwrap();
    db.recover_library_dispatches().unwrap();
    assert!(db.cancelled_library_holders().unwrap().is_empty());
    db.reconcile_in_flight(&[sid].into_iter().collect())
        .unwrap();
    assert_eq!(
        db.cancelled_library_holders().unwrap(),
        vec![(
            PEER.into(),
            launch.assignment_uid,
            launch.attempt_uid,
            launch.fence
        )]
    );
    assert_eq!(
        db.remote_attempt_for_assignment(PEER, launch.assignment_uid)
            .unwrap()
            .unwrap()
            .holder_uid,
        Some(sid.to_string())
    );
}

#[test]
fn exported_bound_team_survives_authorized_mesh_chunks() {
    let sender = Fixture::new();
    let receiver = Fixture::new();
    sender
        .1
        .library_grant(
            PEER,
            &Scope::User,
            Rights {
                read: true,
                ..Default::default()
            },
        )
        .unwrap();
    receiver
        .1
        .library_grant(
            PEER,
            &Scope::User,
            Rights {
                write: true,
                ..Default::default()
            },
        )
        .unwrap();
    let team = parse_flow(
        Format::Toml,
        include_bytes!("../../../../../tests/fixtures/flows/bound-team.toml"),
    )
    .unwrap();
    let toml = poimen_config::patterns::preview_toml(&team)
        .unwrap()
        .into_bytes();
    let json = team.to_json().unwrap();
    for (name, format, bytes) in [("toml", Format::Toml, toml), ("json", Format::Json, json)] {
        let id = Uuid::now_v7().to_string();
        let mut manifest = rev(&bytes);
        manifest.name = format!("bound-{name}");
        manifest.format = format;
        save(&sender.1, &id, &manifest, &bytes);
        let metadata = sender
            .1
            .library_serve(PEER, request(Transfer::Metadata { id: id.clone() }))
            .unwrap();
        let Answer::Metadata { entry } = metadata else {
            panic!("missing metadata")
        };
        let mut receipt = receiver
            .1
            .library_serve(
                PEER,
                request(Transfer::Offer {
                    id: id.clone(),
                    revision: entry.revision,
                }),
            )
            .unwrap();
        let mut payload = Vec::new();
        while let Answer::Receipt {
            offset: Some(offset),
        } = receipt
        {
            let chunk = sender
                .1
                .library_serve(
                    PEER,
                    request(Transfer::Chunk {
                        id: id.clone(),
                        offset,
                    }),
                )
                .unwrap();
            let Answer::Chunk { offset: got, data } = chunk else {
                panic!("missing payload")
            };
            assert_eq!(got, offset);
            payload.extend(ArtifactChunk::decode(&data).unwrap());
            receipt = receiver
                .1
                .library_serve(
                    PEER,
                    request(Transfer::Append {
                        id: id.clone(),
                        offset,
                        data,
                    }),
                )
                .unwrap();
        }
        assert!(matches!(receipt, Answer::Receipt { offset: None }));
        assert_eq!(payload, bytes);
        let source = std::str::from_utf8(&payload).unwrap();
        for private in [
            "local-only-",
            "private-profile-",
            "fixture-token-609",
            "account_id",
        ] {
            assert!(!source.contains(private));
        }
        let graph = parse_flow(format, &payload).unwrap();
        assert_eq!(graph.nodes.len(), 3);
        assert!(
            graph.nodes[0]
                .requires
                .as_ref()
                .unwrap()
                .skills
                .iter()
                .any(|s| s == "plan-tasks")
        );
        assert!(
            !receiver
                .1
                .library_rights(PEER, &Scope::User)
                .unwrap()
                .remote_account
        );
    }
}
