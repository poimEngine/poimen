//! Pull requests. Everyone who can open the worktree may propose the text, and
//! only the operator sees what would be published.
use super::*;
use crate::git::{Suggestion, link, text};

impl Session<'_> {
    pub(super) fn pull_prepare(
        &self,
        wait: (&UnixStream, u64),
        workspace: &str,
        worktree: Uuid,
        remote: Option<&str>,
        base: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let root = self
            .shared
            .git
            .locate(&self.principal, workspace, worktree)?;
        let call = self.git_call(wait.0, wait.1)?;
        let branch = call.branch(&root)?;
        let key = (branch.repository.as_slice(), branch.name.as_str());
        let (proposal, links) = {
            let store = lock(&self.shared.store);
            (store.proposed_pull(key), store.pull_links(key))
        };
        let draft = call.draft(
            worktree,
            &root,
            &branch.name,
            remote,
            base,
            env,
            proposal.map_err(|_| "internal")?,
            links.map_err(|_| "internal")?,
        )?;
        Ok(Reply::PullDraft {
            draft: Box::new(draft),
        })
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
            .propose_pull((&branch.repository, &branch.name), &proposal)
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
        let key = (branch.repository.as_slice(), branch.name.as_str());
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
