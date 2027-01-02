//! What a pull request from a branch would publish. The provider is reached
//! only through the user's `gh`, so no token passes through the daemon.
use super::*;
use poimen_protocol::v2::pulls::{
    MAX_PULL_COMMITS, MAX_PULL_DESCRIPTION, MAX_PULL_TITLE, PULL_ENV, PullCommit, PullDraft,
    PullPublicationPhase, RepoLink, RepoLinkKind, RepoProvider,
};
use std::sync::Arc;

const REPLY_BYTES: usize = 1024 * 1024;
const MAX_ENV: usize = 16 * 1024;
const MAX_SUBJECT: usize = 120;
/// Enough for a slow `pre-push` hook.
const PUSH_TIME: Duration = Duration::from_secs(600);
const CREATE_TIME: Duration = Duration::from_secs(60);

/// The branch that proposals and links belong to. They outlive the worktree.
pub(crate) struct Branch {
    pub repository: Vec<u8>,
    pub name: String,
}

impl Branch {
    pub(crate) fn key(&self) -> (&[u8], &str) {
        (&self.repository, &self.name)
    }
}

pub(crate) struct Suggestion {
    pub title: String,
    pub description: String,
    pub by: String,
}

/// What a client chose. The rest is suggested.
#[derive(Default)]
pub(crate) struct Asked {
    pub remote: Option<String>,
    pub base: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Changes not committed yet count too: a fan-out pick commits them
    /// after the operator saw the draft.
    pub pending: bool,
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

/// Parsed headers and JSON body from `gh api -i`.
pub(crate) struct GhHttpReply {
    pub status: u16,
    pub etag: Option<String>,
    pub rate_limit_remaining: Option<u32>,
    pub rate_limit_reset_at_ms: Option<u64>,
    pub body: serde_json::Value,
}

/// Parse status, rate-limit headers (`X-RateLimit-Remaining`, `X-RateLimit-Reset`, `Retry-After`),
/// `ETag`, and JSON body from `gh api -i` output.
pub(crate) fn parse_gh_http_reply(out: &[u8], now_ms: u64) -> Option<GhHttpReply> {
    let end = out.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&out[..end]).ok()?;
    let mut lines = head.lines();
    let first = lines.next()?;
    let status: u16 = first
        .strip_prefix("HTTP/")?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()?;
    let mut etag = None;
    let mut rate_limit_remaining = None;
    let mut rate_limit_reset_at_ms = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let val = value.trim();
        match key.as_str() {
            "etag" if !val.is_empty() => etag = Some(val.to_owned()),
            "x-ratelimit-remaining" => {
                if let Ok(n) = val.parse::<u32>() {
                    rate_limit_remaining = Some(n);
                }
            }
            "x-ratelimit-reset" => {
                if let Ok(secs) = val.parse::<u64>() {
                    rate_limit_reset_at_ms = Some(secs.saturating_mul(1000));
                }
            }
            "retry-after" => {
                if let Ok(secs) = val.parse::<u64>() {
                    rate_limit_reset_at_ms = Some(now_ms.saturating_add(secs.saturating_mul(1000)));
                    rate_limit_remaining = Some(0);
                }
            }
            _ => {}
        }
    }
    let body = serde_json::from_slice(&out[end + 4..]).unwrap_or_default();
    Some(GhHttpReply {
        status,
        etag,
        rate_limit_remaining,
        rate_limit_reset_at_ms,
        body,
    })
}

fn gh_api_get(
    host: &str,
    endpoint: &str,
    etag: Option<&str>,
    now_ms: u64,
) -> Result<GhHttpReply, String> {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["api", "-i", "--hostname", host, endpoint]);
    if let Some(tag) = etag {
        cmd.args(["-H", &format!("If-None-Match: {tag}")]);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run gh api: {e}"))?;
    let parsed = parse_gh_http_reply(&out.stdout, now_ms).ok_or_else(|| {
        format!(
            "unexpected gh api response (exit={}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    Ok(parsed)
}

/// Poll PR state, failing CI check-runs, review comments, and PR comments via the user's `gh` CLI
/// (no token ever passes through the daemon).
pub(crate) fn fetch_pr_feedback_via_gh(
    pr_url: &str,
    etag: Option<&str>,
    now_ms: u64,
) -> Result<crate::controllers::pr_feedback::PrPollSnapshot, String> {
    use crate::controllers::pr_feedback::{
        ExternalFeedbackEvent, PrPollSnapshot, ci_failure_dedup_key, comment_dedup_key,
    };
    use crate::store::pr_feedback::{FeedbackKind, PrState};

    let parsed_link = link(pr_url)
        .filter(|l| l.kind == RepoLinkKind::PullRequest)
        .ok_or_else(|| format!("invalid pull request URL: {pr_url:?}"))?;

    let pr_endpoint = format!(
        "repos/{}/pulls/{}",
        parsed_link.repository, parsed_link.number
    );
    let pr_reply = gh_api_get(&parsed_link.host, &pr_endpoint, etag, now_ms)?;
    if pr_reply.status == 304 {
        return Ok(PrPollSnapshot {
            pr_state: PrState::Open,
            fetched_at_ms: now_ms,
            rate_limit_remaining: pr_reply.rate_limit_remaining,
            rate_limit_reset_at_ms: pr_reply.rate_limit_reset_at_ms,
            etag: pr_reply.etag.or_else(|| etag.map(str::to_owned)),
            events: Vec::new(),
        });
    }
    if pr_reply.status == 429
        || (pr_reply.status == 403 && pr_reply.rate_limit_remaining == Some(0))
    {
        return Ok(PrPollSnapshot {
            pr_state: PrState::Open,
            fetched_at_ms: now_ms,
            rate_limit_remaining: Some(0),
            rate_limit_reset_at_ms: pr_reply
                .rate_limit_reset_at_ms
                .or_else(|| Some(now_ms.saturating_add(60_000))),
            etag: pr_reply.etag,
            events: Vec::new(),
        });
    }
    if !(200..300).contains(&pr_reply.status) {
        return Err(format!(
            "GitHub API returned HTTP {} for {}",
            pr_reply.status, pr_endpoint
        ));
    }

    let merged = pr_reply
        .body
        .get("merged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let pr_state = if merged {
        PrState::Merged
    } else if pr_reply
        .body
        .get("state")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("closed"))
    {
        PrState::Closed
    } else {
        PrState::Open
    };

    let mut events = Vec::new();
    let mut rl_rem = pr_reply.rate_limit_remaining;
    let mut rl_reset = pr_reply.rate_limit_reset_at_ms;

    if pr_state == PrState::Open {
        if let Some(head_sha) = pr_reply
            .body
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(|v| v.as_str())
        {
            let checks_ep = format!(
                "repos/{}/commits/{head_sha}/check-runs?per_page=50",
                parsed_link.repository
            );
            if let Ok(chk) = gh_api_get(&parsed_link.host, &checks_ep, None, now_ms) {
                rl_rem = chk.rate_limit_remaining.or(rl_rem);
                rl_reset = chk.rate_limit_reset_at_ms.or(rl_reset);
                if (200..300).contains(&chk.status)
                    && let Some(runs) = chk.body.get("check_runs").and_then(|v| v.as_array())
                {
                    for run in runs {
                        let conclusion =
                            run.get("conclusion").and_then(|v| v.as_str()).unwrap_or("");
                        if matches!(
                            conclusion,
                            "failure" | "timed_out" | "action_required" | "startup_failure"
                        ) {
                            let name = run
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unnamed-check");
                            let summary = run
                                .get("output")
                                .and_then(|o| o.get("summary"))
                                .and_then(|v| v.as_str())
                                .or_else(|| {
                                    run.get("output")
                                        .and_then(|o| o.get("title"))
                                        .and_then(|v| v.as_str())
                                })
                                .unwrap_or("");
                            let url = run.get("html_url").and_then(|v| v.as_str()).unwrap_or("");
                            let body = if summary.is_empty() {
                                format!("Check `{name}` concluded with `{conclusion}`.\n{url}")
                            } else {
                                format!(
                                    "Check `{name}` concluded with `{conclusion}`.\n{summary}\n{url}"
                                )
                            };
                            events.push(ExternalFeedbackEvent {
                                dedup_key: ci_failure_dedup_key(head_sha, name, conclusion),
                                kind: FeedbackKind::CiFailure,
                                source_author: "github-actions".into(),
                                title: format!("CI failure: {name} ({conclusion})"),
                                body,
                                observed_at_ms: now_ms,
                            });
                        }
                    }
                }
            }
        }

        for (ep, kind) in [
            (
                format!(
                    "repos/{}/pulls/{}/comments?per_page=50",
                    parsed_link.repository, parsed_link.number
                ),
                FeedbackKind::ReviewComment,
            ),
            (
                format!(
                    "repos/{}/issues/{}/comments?per_page=50",
                    parsed_link.repository, parsed_link.number
                ),
                FeedbackKind::IssueComment,
            ),
        ] {
            if rl_rem == Some(0) {
                break;
            }
            if let Ok(rep) = gh_api_get(&parsed_link.host, &ep, None, now_ms) {
                rl_rem = rep.rate_limit_remaining.or(rl_rem);
                rl_reset = rep.rate_limit_reset_at_ms.or(rl_reset);
                if (200..300).contains(&rep.status)
                    && let Some(items) = rep.body.as_array()
                {
                    for item in items {
                        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
                            continue;
                        };
                        let updated_at = item
                            .get("updated_at")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let author = item
                            .get("user")
                            .and_then(|u| u.get("login"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let body = item.get("body").and_then(|v| v.as_str()).unwrap_or("");
                        let path = item.get("path").and_then(|v| v.as_str());
                        let title = match path {
                            Some(p) => format!("Review comment on {p} by @{author}"),
                            None => format!("PR comment by @{author}"),
                        };
                        events.push(ExternalFeedbackEvent {
                            dedup_key: comment_dedup_key(kind, id, updated_at),
                            kind,
                            source_author: author.into(),
                            title,
                            body: body.into(),
                            observed_at_ms: now_ms,
                        });
                    }
                }
            }
        }
    }

    Ok(PrPollSnapshot {
        pr_state,
        fetched_at_ms: now_ms,
        rate_limit_remaining: rl_rem,
        rate_limit_reset_at_ms: rl_reset,
        etag: pr_reply.etag,
        events,
    })
}

/// Fetch one GitHub issue and any cross-referenced pull request URLs via the user's `gh` CLI
/// (no token ever passes through the daemon).
pub(crate) fn fetch_issue_via_gh(
    issue_url: &str,
) -> Result<
    (
        crate::controllers::issue_threads::IssueSnapshot,
        Vec<String>,
    ),
    String,
> {
    use crate::controllers::issue_threads::IssueSnapshot;

    let parsed = link(issue_url)
        .filter(|l| l.kind == RepoLinkKind::Issue)
        .ok_or_else(|| format!("invalid issue URL: {issue_url:?}"))?;

    let ep = format!("repos/{}/issues/{}", parsed.repository, parsed.number);
    let reply = gh_api_get(&parsed.host, &ep, None, 0)?;
    if !(200..300).contains(&reply.status) {
        return Err(format!(
            "GitHub API returned HTTP {} for {}",
            reply.status, ep
        ));
    }
    let title = reply
        .body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let state = reply
        .body
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("open")
        .to_owned();
    let author = reply
        .body
        .get("user")
        .and_then(|u| u.get("login"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let body = reply
        .body
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let labels = reply
        .body
        .get("labels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    // Also inspect timeline cross-references for linked pull requests (best-effort).
    let mut linked_prs = Vec::new();
    let tl_ep = format!(
        "repos/{}/issues/{}/timeline?per_page=50",
        parsed.repository, parsed.number
    );
    if let Ok(tl) = gh_api_get(&parsed.host, &tl_ep, None, 0)
        && (200..300).contains(&tl.status)
        && let Some(events) = tl.body.as_array()
    {
        for ev in events {
            let src = ev.get("source").and_then(|s| s.get("issue"));
            if let Some(html_url) = src
                .filter(|i| i.get("pull_request").is_some())
                .and_then(|i| i.get("html_url"))
                .and_then(|v| v.as_str())
                && let Some(pr_link) = link(html_url)
                && pr_link.kind == RepoLinkKind::PullRequest
            {
                linked_prs.push(pr_link.url);
            }
        }
    }

    Ok((
        IssueSnapshot {
            url: parsed.url,
            repository: parsed.repository,
            number: parsed.number,
            title,
            state,
            author,
            labels,
            body,
        },
        linked_prs,
    ))
}

/// Apply an explicitly confirmed issue mutation (`comment`, `assign`, or `close`) via the user's
/// `gh` CLI. Caller MUST have already verified the separate confirmation token.
pub(crate) fn apply_issue_mutation_via_gh(
    issue_url: &str,
    mutation: &crate::controllers::issue_threads::IssueMutation,
) -> Result<(), String> {
    use crate::controllers::issue_threads::IssueMutation;

    let parsed = link(issue_url)
        .filter(|l| l.kind == RepoLinkKind::Issue)
        .ok_or_else(|| format!("invalid issue URL: {issue_url:?}"))?;
    let num = parsed.number.to_string();
    let repo_ref = format!("{}/{}", parsed.host, parsed.repository);

    let mut cmd = std::process::Command::new("gh");
    match mutation {
        IssueMutation::Comment { body } => {
            cmd.args(["issue", "comment", &num, "-R", &repo_ref, "--body", body]);
        }
        IssueMutation::Assign { assignee } => {
            cmd.args([
                "issue",
                "edit",
                &num,
                "-R",
                &repo_ref,
                "--add-assignee",
                assignee,
            ]);
        }
        IssueMutation::Close => {
            cmd.args(["issue", "close", &num, "-R", &repo_ref]);
        }
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run gh issue: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh issue {} failed: {}",
            mutation.action_name(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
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
        match self.ask(env, host, args, None)? {
            (200..=299, body) => Ok(body),
            (401, _) => Err("gh_signed_out"),
            (403 | 404, _) => Err("gh_forbidden"),
            _ => Err("gh_failed"),
        }
    }

    /// The provider's status and body, whatever it answered.
    fn ask(
        &self,
        env: &BTreeMap<String, String>,
        host: &str,
        args: &[&str],
        input: Option<Vec<u8>>,
    ) -> Outcome<(u16, serde_json::Value)> {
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
            input,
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
            Some(answer) => Ok(answer),
            // How `gh` reports that a command needs a session.
            None if done.code == Some(4) => Err("gh_signed_out"),
            None => Err("gh_failed"),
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

    pub(crate) fn draft(
        &self,
        id: Uuid,
        worktree: &Path,
        branch: &str,
        asked: &Asked,
        proposal: Option<Suggestion>,
        links: Vec<RepoLink>,
    ) -> Outcome<PullDraft> {
        let env = &asked.env;
        let allowed = env.iter().all(|(name, value)| {
            PULL_ENV.contains(&name.as_str()) && value.len() <= MAX_ENV && !value.contains('\0')
        });
        if !allowed {
            return Err("invalid_request");
        }
        let head = self.head(worktree)?.ok_or("nothing_to_publish")?;
        let remote = self.remote(worktree, branch, asked.remote.as_deref())?;
        let url = self
            .line(worktree, &["remote", "get-url", "--push", "--all", &remote])?
            .ok_or("no_remote")?;
        // A push goes to every address of the remote. With several, they do
        // not name one repository and this refuses them.
        let at = remote_place(&url).ok_or("unsupported_remote")?;
        let about = self.gh(env, &at.host, &[&format!("repos/{}", at.repository)])?;
        // A renamed repository answers under its current name.
        let (owner, name) = about["full_name"]
            .as_str()
            .and_then(|full| full.split_once('/'))
            .ok_or("gh_failed")?;
        let at = place(&at.host, owner, name).ok_or("gh_failed")?;
        let main = about["default_branch"].as_str().ok_or("gh_failed")?;
        let base = asked.base.as_deref().unwrap_or(main);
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
        if total == 0 && !asked.pending {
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
        let (title, description) = text(
            asked.title.as_deref().unwrap_or(&title),
            asked.description.as_deref().unwrap_or(&description),
        )
        .ok_or("invalid_text")?;
        let proposed_by =
            proposed_by.filter(|_| asked.title.is_none() || asked.description.is_none());
        let existing = self.open_pull(env, &at, branch)?;
        let changes = self
            .output(git(worktree).args(["status", "--porcelain", "-z"]), 1)?
            .ok_or("git_failed")?;
        if total == 0 && changes.0.is_empty() {
            return Err("nothing_to_publish");
        }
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
        (&d.title, &d.description, &d.existing),
    ))
    .map_err(|_| "internal")?;
    Ok(format!("{:x}", Sha256::digest(seen)))
}

/// Why the provider refused, in its own words.
fn refusal(body: &serde_json::Value) -> String {
    let more = body["errors"].as_array().into_iter().flatten();
    let texts = std::iter::once(&body["message"]).chain(more.map(|e| &e["message"]));
    let texts: Vec<String> = texts
        .filter_map(|t| t.as_str())
        .take(8)
        .map(|t| cut(&printable(t), MAX_PULL_TITLE))
        .collect();
    texts.join("\n")
}

/// Git hides a password in its own messages. A hook that prints its arguments
/// does not.
fn redact(said: String, urls: &str) -> String {
    let mut said = said;
    for url in urls.lines() {
        if let Some((secret, _)) = url
            .split_once("://")
            .and_then(|(_, rest)| rest.split_once('/'))
            .and_then(|(authority, _)| authority.rsplit_once('@'))
        {
            said = said.replace(&format!("{secret}@"), "");
        }
    }
    said
}

/// A publication that was confirmed against `draft`.
pub(crate) struct Publish {
    pub request: Uuid,
    pub worktree: PathBuf,
    pub draft: PullDraft,
    /// Open the pull request as a draft.
    pub unfinished: bool,
    pub env: BTreeMap<String, String>,
}

impl Publish {
    fn ended(
        &self,
        phase: PullPublicationPhase,
        link: Option<RepoLink>,
        output: String,
    ) -> PullPublication {
        PullPublication {
            request_id: self.request,
            phase,
            link,
            created: false,
            output: Some(output),
        }
    }

    fn push(&self, stop: &AtomicBool) -> Result<(), (PullPublicationPhase, String)> {
        let mut command = plain(&self.worktree);
        command.env("GIT_TERMINAL_PROMPT", "0");
        // Nobody is at the daemon's terminal to answer SSH, so do not wait.
        command
            .env("SSH_ASKPASS", "false")
            .env("SSH_ASKPASS_REQUIRE", "force");
        for name in PULL_ENV {
            match self.env.get(name) {
                Some(value) => command.env(name, value),
                None if name != "PATH" => command.env_remove(name),
                None => &mut command,
            };
        }
        let d = &self.draft;
        // The exact commit that was shown, and no tag or submodule with it.
        command
            .args(["push", "--no-force", "--no-follow-tags"])
            .args(["--recurse-submodules=no", "--", &d.remote])
            .arg(format!("{}:refs/heads/{}", d.head, d.branch));
        let mut said = writes::Tail::default();
        let done = run_piped(
            &mut command,
            true,
            Instant::now() + PUSH_TIME,
            &mut || stop.load(Ordering::SeqCst),
            &mut |bytes| {
                said.push(bytes);
                true
            },
        );
        let (phase, note) = match done {
            Ok(done) if done.success => return Ok(()),
            Ok(_) => (PullPublicationPhase::Failed, ""),
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                (PullPublicationPhase::Cancelled, "")
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                (PullPublicationPhase::Failed, "the daemon cannot run Git")
            }
            Err(_) => (
                PullPublicationPhase::Failed,
                "(stopped before the push finished)",
            ),
        };
        let urls = plain(&self.worktree)
            .args(["remote", "get-url", "--push", "--all", &d.remote])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let said = format!("{}\n{note}", redact(said.text(), &urls));
        Err((phase, said.trim().to_owned()))
    }

    fn run(&self, stop: &AtomicBool) -> PullPublication {
        if let Err((phase, said)) = self.push(stop) {
            return self.ended(phase, None, said);
        }
        if stop.load(Ordering::SeqCst) {
            return self.ended(PullPublicationPhase::Cancelled, None, String::new());
        }
        // From here a stop could hide a pull request that was created.
        static NEVER: AtomicBool = AtomicBool::new(false);
        let service = Service::default();
        let call = |limit| Call {
            service: &service,
            stop: Stop::Flag(&NEVER),
            until: Instant::now() + limit,
        };
        let d = &self.draft;
        let at = Place {
            host: d.host.clone(),
            repository: d.repository.clone(),
        };
        let open = || call(CREATE_TIME).open_pull(&self.env, &at, &d.branch);
        match open() {
            Ok(None) => {}
            Ok(found) => return self.ended(PullPublicationPhase::Published, found, String::new()),
            // Creating one now could repeat a pull request we failed to see.
            Err(code) => return self.ended(PullPublicationPhase::Failed, None, code.into()),
        }
        let body = serde_json::json!({
            "title": d.title, "body": d.description, "head": d.branch,
            "base": d.base, "draft": self.unfinished,
        });
        let path = format!("repos/{}/pulls", d.repository);
        // The text goes through stdin: arguments are visible to other users.
        let created = call(CREATE_TIME).ask(
            &self.env,
            &d.host,
            &["-X", "POST", &path, "--input", "-"],
            Some(body.to_string().into_bytes()),
        );
        if let Ok((200..=299, body)) = &created
            && let Some(number) = body["number"].as_u64()
        {
            let link = linked(&at, RepoLinkKind::PullRequest, number);
            return PullPublication {
                created: true,
                ..self.ended(PullPublicationPhase::Published, Some(link), String::new())
            };
        }
        // The answer can be lost after the pull request was created, and
        // someone else can create it first.
        match (open(), created) {
            (Ok(Some(link)), _) => {
                self.ended(PullPublicationPhase::Published, Some(link), String::new())
            }
            (_, Ok((400..=499, body))) => {
                self.ended(PullPublicationPhase::Failed, None, refusal(&body))
            }
            (_, Err(code @ ("gh_missing" | "gh_signed_out"))) => {
                self.ended(PullPublicationPhase::Failed, None, code.into())
            }
            _ => self.ended(PullPublicationPhase::Unknown, None, String::new()),
        }
    }
}

impl Service {
    /// `record` must be durable before anyone can see the end.
    pub(crate) fn publish(
        self: &Arc<Self>,
        asked: Publish,
        stop: Arc<AtomicBool>,
        record: impl FnOnce(&PullPublication) + Send + 'static,
    ) -> io::Result<()> {
        let service = Arc::clone(self);
        std::thread::Builder::new()
            .name("pull-publish".into())
            .spawn(move || {
                let state = asked.run(&stop);
                record(&state);
                service.publications.finish(asked.request, state);
            })
            .map(|_| ())
    }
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
            "https://github.com/o/r\nhttps://github.com/o/copy",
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

    #[test]
    fn what_a_hook_prints_does_not_reveal_the_address_credentials() {
        let said = redact(
            "pushing to https://me:ghp_x@github.com/o/r".into(),
            "https://me:ghp_x@github.com/o/r",
        );
        assert_eq!(said, "pushing to https://github.com/o/r");
    }

    #[test]
    fn gh_http_reply_parses_rate_limit_etag_and_retry_after() {
        let raw = b"HTTP/2.0 200 OK\r\n\
            ETag: \"abc123\"\r\n\
            X-RateLimit-Remaining: 42\r\n\
            X-RateLimit-Reset: 1700000000\r\n\
            \r\n\
            {\"state\":\"open\"}";
        let rep = parse_gh_http_reply(raw, 1_000).unwrap();
        assert_eq!(rep.status, 200);
        assert_eq!(rep.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(rep.rate_limit_remaining, Some(42));
        assert_eq!(rep.rate_limit_reset_at_ms, Some(1_700_000_000_000));

        let throttled = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 90\r\n\r\n{}";
        let rep2 = parse_gh_http_reply(throttled, 5_000).unwrap();
        assert_eq!(rep2.status, 429);
        assert_eq!(rep2.rate_limit_remaining, Some(0));
        assert_eq!(rep2.rate_limit_reset_at_ms, Some(95_000));
    }
}
