//! Pull requests. Everyone who can open the worktree may propose the text, and
//! only the operator sees what would be published.
use super::*;
use crate::git::{Publish, Suggestion, link, text};
use poimen_protocol::v2::pulls::{PullDraft, PullPublication, PullPublicationPhase as Phase};
use sha2::Digest;

impl Session<'_> {
    pub(super) fn draft(
        &self,
        wait: (&UnixStream, u64),
        workspace: &str,
        worktree: Uuid,
        asked: &Asked,
    ) -> Outcome<(PullDraft, crate::git::Branch, std::path::PathBuf)> {
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let call = self.git_call(wait.0, wait.1)?;
        let branch = call.branch(&root)?;
        let (proposal, links) = {
            let store = lock(&self.shared.store);
            (
                store.proposed_pull(branch.key()),
                store.pull_links(branch.key()),
            )
        };
        let draft = call.draft(
            worktree,
            &root,
            &branch.name,
            asked,
            proposal.map_err(|_| "internal")?,
            links.map_err(|_| "internal")?,
        )?;
        Ok((draft, branch, root))
    }

    pub(super) fn pull_prepare(
        &self,
        wait: (&UnixStream, u64),
        workspace: &str,
        worktree: Uuid,
        asked: Asked,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let (draft, ..) = self.draft(wait, workspace, worktree, &asked)?;
        Ok(Reply::PullDraft {
            draft: Box::new(draft),
        })
    }

    pub(super) fn publication_known(
        &self,
        workspace: &str,
        request: Uuid,
        digest: Option<&str>,
        wait: (Instant, &UnixStream),
    ) -> Outcome<Option<Reply>> {
        let Some(found) = self.recorded(Ledger::Publications, workspace, request, digest)? else {
            return Ok(None);
        };
        let gone = || poimen_local::disconnected(wait.1).unwrap_or(true);
        let jobs = &self.shared.git.publications;
        let live = jobs.follow(&self.principal, workspace, request, wait.0, &gone);
        let mut publication = live.unwrap_or_else(|| PullPublication {
            request_id: request,
            phase: match found.phase.as_str() {
                "running" => Phase::Running,
                "published" => Phase::Published,
                "failed" => Phase::Failed,
                "cancelled" => Phase::Cancelled,
                _ => Phase::Unknown,
            },
            link: found.result.as_deref().and_then(link),
            // Not stored: after a restart nobody knows who opened it.
            created: false,
            output: None,
        });
        publication.output = publication.output.map(|said| reason(&said).to_owned());
        Ok(Some(Reply::PullPublication { publication }))
    }

    pub(super) fn pull_publish(
        &self,
        wait: (&UnixStream, u64),
        workspace: String,
        worktree: Uuid,
        (request, version, unfinished): (Uuid, String, bool),
        asked: Asked,
    ) -> Outcome<Reply> {
        self.operator(&workspace)?;
        if request.get_version_num() != 7 {
            return Err("invalid_request");
        }
        // As with a commit, a retry can come from another terminal.
        let bytes = serde_json::to_vec(&(worktree, &version, unfinished, &asked.remote))
            .map_err(|_| "internal")?;
        let digest = format!("{:x}", sha2::Sha256::digest(bytes));
        let known =
            || self.publication_known(&workspace, request, Some(&digest), (Instant::now(), wait.0));
        // Before the worktree: its ID does not survive a restart, a retry does.
        if let Some(reply) = known()? {
            return Ok(reply);
        }
        let (draft, branch, root) = self.draft(wait, &workspace, worktree, &asked)?;
        if draft.version != version {
            return Err("conflict");
        }
        check(wait.1)?;
        let running = PullPublication {
            request_id: request,
            phase: Phase::Running,
            link: None,
            created: false,
            output: None,
        };
        let service = &self.shared.git;
        let jobs = &service.publications;
        let target = [&branch.repository, &b"\0"[..], branch.name.as_bytes()].concat();
        let stop = jobs.admit(&self.principal, &workspace, request, Some(target), running)?;
        let key = request.to_string();
        let begun = lock(&self.shared.store).begin_job(
            Ledger::Publications,
            &key,
            &self.principal,
            &workspace,
            &digest,
        );
        if begun.is_err() {
            jobs.forget(request);
            return Err("internal");
        }
        let shared = Arc::clone(self.shared);
        let record = move |state: &PullPublication| {
            let phase = match state.phase {
                Phase::Published => "published",
                Phase::Failed => "failed",
                Phase::Cancelled => "cancelled",
                Phase::Running | Phase::Unknown => "unknown",
            };
            let store = lock(&shared.store);
            let url = state.link.as_ref().map(|l| l.url.as_str());
            let mut saved = store.end_job(Ledger::Publications, &key, phase, url);
            if let Some(link) = &state.link {
                saved = saved.and_then(|()| store.link_pull(branch.key(), link).map(|_| ()));
            }
            if state.created {
                saved = saved.and_then(|()| store.forget_proposal(branch.key()));
            }
            if let Err(e) = saved {
                eprintln!("poimen could not record the end of a publication: {e}");
            }
        };
        let publish = Publish {
            request,
            worktree: root,
            draft,
            unfinished,
            env: asked.env,
        };
        if service.publish(publish, stop, record).is_err() {
            jobs.forget(request);
            let _ = lock(&self.shared.store).end_job(
                Ledger::Publications,
                &request.to_string(),
                "failed",
                None,
            );
            return Err("internal");
        }
        known()?.ok_or("internal")
    }

    pub(super) fn pull_propose(
        &self,
        wait: (&UnixStream, u64),
        workspace: &str,
        worktree: Uuid,
        title: &str,
        description: &str,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let (title, description) = text(title, description).ok_or("invalid_text")?;
        let branch = self.git_call(wait.0, wait.1)?.branch(&root)?;
        let proposal = Suggestion {
            title,
            description,
            by: self
                .pane
                .map_or_else(|| "operator".into(), |pane| pane.to_string()),
        };
        lock(&self.shared.store)
            .propose_pull(branch.key(), &proposal)
            .map_err(|_| "internal")?;
        Ok(Reply::PullProposed { worktree })
    }

    pub(super) fn pull_links(
        &self,
        wait: (&UnixStream, u64),
        workspace: &str,
        worktree: Uuid,
        add: Option<&str>,
        remove: Option<&str>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let read = |url: Option<&str>| match url {
            Some(url) => link(url).map(Some).ok_or("invalid_link"),
            None => Ok(None),
        };
        let (add, remove) = (read(add)?, read(remove)?);
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let branch = self.git_call(wait.0, wait.1)?.branch(&root)?;
        let key = branch.key();
        let store = lock(&self.shared.store);
        if let Some(link) = remove {
            store.unlink_pull(key, &link).map_err(|_| "internal")?;
        }
        if let Some(link) = add
            && !store.link_pull(key, &link).map_err(|_| "internal")?
        {
            return Err("resource_capacity");
        }
        let links = store.pull_links(key).map_err(|_| "internal")?;
        Ok(Reply::PullLinks { worktree, links })
    }
}
