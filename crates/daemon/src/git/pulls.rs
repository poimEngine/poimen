//! What a pull request from a branch would publish. The provider is reached
//! only through the user's `gh`, so no token passes through the daemon.
use super::*;
use poimen_protocol::v2::pulls::{
    MAX_PULL_COMMITS, MAX_PULL_DESCRIPTION, MAX_PULL_TITLE, PULL_ENV, PullCommit, PullDraft,
    RepoLink, RepoLinkKind, RepoProvider,
};

const REPLY_BYTES: usize = 1024 * 1024;
const MAX_ENV: usize = 16 * 1024;
const MAX_SUBJECT: usize = 120;

/// The branch that proposals and links belong to. They outlive the worktree.
pub(crate) struct Branch {
    pub repository: Vec<u8>,
    pub name: String,
}

pub(crate) struct Suggestion {
    pub title: String,
    pub description: String,
    pub by: String,
}

/// A repository on a provider. Built from an address without its credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    host: String,
    repository: String,
}

/// Title and description as they will be sent, or `None` when they cannot be.
pub(crate) fn text(title: &str, description: &str) -> Option<(String, String)> {
    let title = title.trim();
    let description = description.replace("\r\n", "\n").trim().to_owned();
    let plain = !title.is_empty()
        && title.chars().count() <= MAX_PULL_TITLE
        && !title.chars().any(char::is_control)
        && description.len() <= MAX_PULL_DESCRIPTION
        && !description
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t');
    plain.then(|| (title.to_owned(), description))
}

fn name_like(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(['-', '.'])
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn place(host: &str, owner: &str, name: &str) -> Option<Place> {
    let host = host.to_ascii_lowercase();
    // GitHub answers SSH on port 443 under another name.
    let host = match host.as_str() {
        "ssh.github.com" => "github.com",
        host => host,
    };
    (name_like(host) && name_like(owner) && name_like(name)).then(|| Place {
        host: host.into(),
        repository: format!("{owner}/{name}"),
    })
}

/// `https://`, `ssh://` and `user@host:path` addresses. Credentials and ports
/// are dropped, so an address can be shown and compared.
// ponytail: a host alias from ~/.ssh/config is taken literally and `gh` will
// not know it. Ask `ssh -G` for the real name if people use them.
fn remote_place(url: &str) -> Option<Place> {
    let (host, path) = match url.split_once("://") {
        Some(("https" | "http" | "ssh", rest)) => {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?;
            (host.split(':').next()?, path)
        }
        Some(_) => return None,
        None => {
            let (authority, path) = url.split_once(':')?;
            (authority.rsplit('@').next()?, path)
        }
    };
    let path = path.trim_matches('/');
    let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
    place(host, owner, name)
}

fn linked(at: &Place, kind: RepoLinkKind, number: u64) -> RepoLink {
    let word = match kind {
        RepoLinkKind::PullRequest => "pull",
        RepoLinkKind::Issue => "issues",
    };
    RepoLink {
        provider: RepoProvider::Github,
        host: at.host.clone(),
        repository: at.repository.clone(),
        kind,
        number,
        url: format!("https://{}/{}/{word}/{number}", at.host, at.repository),
    }
}

/// Read the web address of a pull request or an issue.
pub(crate) fn link(url: &str) -> Option<RepoLink> {
    let rest = url.trim().strip_prefix("https://")?;
    let rest = rest.split(['?', '#']).next()?;
    let mut parts = rest.split('/');
    let at = place(parts.next()?, parts.next()?, parts.next()?)?;
    let kind = match parts.next()? {
        "pull" => RepoLinkKind::PullRequest,
        "issues" => RepoLinkKind::Issue,
        _ => return None,
    };
    let number = parts.next()?;
    // `parse` would also accept `+7`.
    let plain = number.bytes().all(|b| b.is_ascii_digit());
    let number = number.parse().ok().filter(|&n: &u64| plain && n > 0)?;
    Some(linked(&at, kind, number))
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// Commit text as a suggestion that `text` accepts.
fn suggested(title: &str, description: &str) -> (String, String) {
    let lines: Vec<String> = description.trim().lines().map(printable).collect();
    let mut description = lines.join("\n");
    let mut end = description.len().min(MAX_PULL_DESCRIPTION);
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    description.truncate(end);
    (
        cut(printable(title).trim(), MAX_PULL_TITLE),
        description.trim().to_owned(),
    )
}

/// The status and the body of what `gh api -i` printed.
fn answer(out: &[u8]) -> Option<(u16, serde_json::Value)> {
    let end = out.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&out[..end]).ok()?;
    let status = head
        .strip_prefix("HTTP/")?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()?;
    Some((
        status,
        serde_json::from_slice(&out[end + 4..]).unwrap_or_default(),
    ))
}

impl Call<'_> {
    fn line(&self, worktree: &Path, args: &[&str]) -> Outcome<Option<String>> {
        let out = self.output(git(worktree).args(args), STATUS_BYTES)?;
        Ok(out
            .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
            .map(|text| text.trim_end_matches('\n').to_owned())
            .filter(|text| !text.is_empty()))
    }

    pub(crate) fn branch(&self, worktree: &Path) -> Outcome<Branch> {
        let common = self
            .output(
                git(worktree).args(["rev-parse", "--git-common-dir"]),
                STATUS_BYTES,
            )?
            .ok_or("git_failed")?
            .0;
        let common = common.strip_suffix(b"\n").unwrap_or(&common);
        // Git answers relative to the worktree when it can.
        let common = worktree
            .join(OsStr::from_bytes(common))
            .canonicalize()
            .map_err(|_| "git_failed")?;
        Ok(Branch {
            repository: common.as_os_str().as_bytes().to_vec(),
            name: self
                .line(worktree, &["symbolic-ref", "-q", "--short", "HEAD"])?
                .ok_or("no_branch")?,
        })
    }

    fn remote(&self, worktree: &Path, branch: &str, asked: Option<&str>) -> Outcome<String> {
        let names = self.line(worktree, &["remote"])?.unwrap_or_default();
        let names: Vec<&str> = names.lines().filter(|n| !n.starts_with('-')).collect();
        let known = |name: &str| names.contains(&name);
        if let Some(asked) = asked {
            return known(asked).then(|| asked.into()).ok_or("no_remote");
        }
        let key = format!("branch.{branch}.remote");
        let own = self.line(worktree, &["config", "--get", &key])?;
        own.filter(|name| known(name))
            .or_else(|| known("origin").then(|| "origin".into()))
            .or_else(|| (names.len() == 1).then(|| names[0].into()))
            .ok_or("no_remote")
    }

    /// One request to the provider, signed by whatever session `gh` keeps.
    fn gh(
        &self,
        env: &BTreeMap<String, String>,
        host: &str,
        args: &[&str],
    ) -> Outcome<serde_json::Value> {
        let mut command = Command::new("gh");
        command
            .args(["api", "-i", "--hostname", host])
            .args(args)
            .current_dir("/")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1");
        // The daemon may carry a token or a debug switch from its own launch.
        for name in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GH_HOST",
            "GH_REPO",
            "GH_DEBUG",
            "GH_FORCE_TTY",
        ] {
            command.env_remove(name);
        }
        for (name, value) in env {
            command.env(name, value);
        }
        let mut out = Vec::new();
        // A slow network must not hold one of the few places for Git.
        let done = run_fed(
            &mut command,
            None,
            false,
            self.until,
            &mut || self.gone(),
            &mut |bytes| {
                out.extend_from_slice(bytes);
                out.len() <= REPLY_BYTES
            },
        )
        .map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut => "deadline_expired",
            io::ErrorKind::ConnectionAborted => "cancelled",
            io::ErrorKind::NotFound => "gh_missing",
            _ => "gh_failed",
        })?;
        match answer(&out) {
            Some((200..=299, body)) if done.success => Ok(body),
            Some((401, _)) => Err("gh_signed_out"),
            Some((403 | 404, _)) => Err("gh_forbidden"),
            // How `gh` reports that a command needs a session.
            _ if done.code == Some(4) => Err("gh_signed_out"),
            _ => Err("gh_failed"),
        }
    }

    fn open_pull(
        &self,
        env: &BTreeMap<String, String>,
        at: &Place,
        branch: &str,
    ) -> Outcome<Option<RepoLink>> {
        let owner = at.repository.split('/').next().unwrap_or_default();
        let found = self.gh(
            env,
            &at.host,
            &[
                "-X",
                "GET",
                &format!("repos/{}/pulls", at.repository),
                "-f",
                "state=open",
                "-f",
                &format!("head={owner}:{branch}"),
            ],
        )?;
        let found = found.as_array().ok_or("gh_failed")?;
        // An empty `head` filter would match every pull request.
        Ok(found
            .iter()
            .find(|pull| pull["head"]["ref"] == branch)
            .and_then(|pull| pull["number"].as_u64())
            .map(|number| linked(at, RepoLinkKind::PullRequest, number)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draft(
        &self,
        id: Uuid,
        worktree: &Path,
        branch: &str,
        remote: Option<&str>,
        base: Option<&str>,
        env: &BTreeMap<String, String>,
        proposal: Option<Suggestion>,
        links: Vec<RepoLink>,
    ) -> Outcome<PullDraft> {
        let allowed = env.iter().all(|(name, value)| {
            PULL_ENV.contains(&name.as_str()) && value.len() <= MAX_ENV && !value.contains('\0')
        });
        if !allowed {
            return Err("invalid_request");
        }
        let head = self.head(worktree)?.ok_or("nothing_to_publish")?;
        let remote = self.remote(worktree, branch, remote)?;
        let url = self
            .line(worktree, &["remote", "get-url", "--push", &remote])?
            .ok_or("no_remote")?;
        let at = remote_place(&url).ok_or("unsupported_remote")?;
        let about = self.gh(env, &at.host, &[&format!("repos/{}", at.repository)])?;
        // A renamed repository answers under its current name.
        let (owner, name) = about["full_name"]
            .as_str()
            .and_then(|full| full.split_once('/'))
            .ok_or("gh_failed")?;
        let at = place(&at.host, owner, name).ok_or("gh_failed")?;
        let main = about["default_branch"].as_str().ok_or("gh_failed")?;
        let base = base.unwrap_or(main);
        if branch == base || branch == main {
            return Err("branch_is_base");
        }
        let full = format!("refs/heads/{base}");
        if self.line(worktree, &["check-ref-format", "--normalize", &full])? != Some(full) {
            return Err("invalid_request");
        }
        let known = format!("refs/remotes/{remote}/{base}^{{commit}}");
        let from = self
            .line(worktree, &["rev-parse", "-q", "--verify", &known])?
            .ok_or("base_unknown")?;
        let range = format!("{from}..{head}");
        let total = self
            .line(worktree, &["rev-list", "--count", &range])?
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or("git_failed")?;
        if total == 0 {
            return Err("nothing_to_publish");
        }
        let count = format!("--max-count={MAX_PULL_COMMITS}");
        let log = self
            .output(
                git(worktree)
                    .args(["-c", "log.showSignature=false", "log", &count])
                    .args(["--format=%H %s", &range]),
                STATUS_BYTES,
            )?
            .ok_or("git_failed")?
            .0;
        let commits: Vec<PullCommit> = String::from_utf8_lossy(&log)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(commit, subject)| PullCommit {
                commit: commit.into(),
                subject: cut(&printable(subject), MAX_SUBJECT),
            })
            .collect();
        let (title, description, proposed_by) = match proposal {
            Some(p) => (p.title, p.description, Some(p.by)),
            None => {
                let (title, description) = if total == 1 {
                    let message = self
                        .output(
                            git(worktree)
                                .args(["-c", "log.showSignature=false", "log", "-1"])
                                .args(["--format=%s%n%b", &head]),
                            STATUS_BYTES,
                        )?
                        .ok_or("git_failed")?
                        .0;
                    let message = String::from_utf8_lossy(&message).into_owned();
                    let (title, body) = message.split_once('\n').unwrap_or((&message, ""));
                    suggested(title, body)
                } else {
                    let last = branch.rsplit('/').next().unwrap_or(branch);
                    let subjects: Vec<_> = commits
                        .iter()
                        .rev()
                        .map(|c| format!("- {}", c.subject))
                        .collect();
                    suggested(&last.replace(['-', '_'], " "), &subjects.join("\n"))
                };
                (title, description, None)
            }
        };
        let existing = self.open_pull(env, &at, branch)?;
        let changes = self
            .output(git(worktree).args(["status", "--porcelain", "-z"]), 1)?
            .ok_or("git_failed")?;
        let mut draft = PullDraft {
            worktree: id,
            version: String::new(),
            remote,
            host: at.host,
            repository: at.repository,
            branch: branch.into(),
            base: base.into(),
            head,
            commits,
            commits_total: total,
            title,
            description,
            proposed_by,
            existing,
            uncommitted: !changes.0.is_empty(),
            links,
        };
        draft.version = version(&draft)?;
        Ok(draft)
    }
}

fn version(d: &PullDraft) -> Outcome<String> {
    let seen = serde_json::to_vec(&(
        (&d.remote, &d.host, &d.repository, &d.branch, &d.base),
        (&d.head, &d.commits, d.commits_total),
        (&d.title, &d.description, &d.proposed_by, &d.existing),
    ))
    .map_err(|_| "internal")?;
    Ok(format!("{:x}", Sha256::digest(seen)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_loses_its_credentials_and_an_odd_one_is_refused() {
        for url in [
            "https://github.com/o/r.git",
            "https://user:ghp_secret@github.com/o/r",
            "git@github.com:o/r.git",
            "ssh://git@github.com:22/o/r.git",
            "ssh://git@ssh.github.com:443/o/r.git",
        ] {
            let at = remote_place(url).unwrap();
            assert_eq!((&*at.host, &*at.repository), ("github.com", "o/r"), "{url}");
        }
        for url in [
            "/srv/git/o/r.git",
            "file:///srv/o/r",
            "ext::sh -c x",
            "https://github.com/o",
            "https://github.com/o/r/extra",
            "https://github.com/-o/r",
            "https://github.com/../r",
            "git@github.com:o/r?x=1",
        ] {
            assert_eq!(remote_place(url), None, "{url}");
        }
    }

    #[test]
    fn a_link_keeps_only_what_identifies_it() {
        let pull = link(" https://GitHub.com/o/r/pull/7/files?w=1#diff ").unwrap();
        assert_eq!(pull.kind, RepoLinkKind::PullRequest);
        assert_eq!(pull.url, "https://github.com/o/r/pull/7");
        let issue = link("https://git.example.com/o/r/issues/12").unwrap();
        assert_eq!((issue.kind, issue.number), (RepoLinkKind::Issue, 12));
        for url in [
            "http://github.com/o/r/pull/7",
            "https://user:pw@github.com/o/r/pull/7",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/+7",
            "https://github.com/o/r/pull/",
            "https://github.com/o/r/commit/7",
        ] {
            assert_eq!(link(url), None, "{url}");
        }
    }

    #[test]
    fn text_is_bounded_and_a_suggestion_always_fits() {
        assert_eq!(
            text(" Fix \n", "a\r\nb\n"),
            Some(("Fix".into(), "a\nb".into()))
        );
        for (title, description) in [
            ("", "x"),
            ("two\nlines", ""),
            ("ok", "\u{1b}[2J"),
            (&*"t".repeat(MAX_PULL_TITLE + 1), ""),
            ("ok", &*"d".repeat(MAX_PULL_DESCRIPTION + 1)),
        ] {
            assert_eq!(text(title, description), None);
        }
        let long = "é\u{1b}".repeat(MAX_PULL_DESCRIPTION);
        let (title, description) = suggested(&long, &long);
        assert!(text(&title, &description).is_some());
    }
}
