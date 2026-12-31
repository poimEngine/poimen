//! Provider accounts (#473). The user file `<root>/poimen/accounts.toml` keeps
//! references only: a stable id, an alias and the path of a provider profile.
//! Tokens and credential contents never pass through Poimen. Project files
//! cannot define accounts: this file is read from the user scope only.
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 65536;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Subscription,
    ApiKey,
    Cloud,
    Unknown,
}

impl Access {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "subscription" => Some(Self::Subscription),
            "api_key" => Some(Self::ApiKey),
            "cloud" => Some(Self::Cloud),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Stable identity. Renaming changes `alias`, never this.
    pub id: String,
    pub provider: String,
    pub alias: String,
    pub access: Access,
    /// Absolute path of the provider's own profile directory. `None` is the
    /// provider's usual location, used without any override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
    #[serde(default)]
    pub default: bool,
    /// Set when unlinked. The record stays so history keeps its identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlinked_ms: Option<u64>,
    /// Workspaces where the user prefers it over the provider default (#474).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<String>,
    /// Remote mesh peer IDs explicitly authorized on this machine to use this
    /// account for delegated work (#474). Empty by default: no remote peer may
    /// use a local account without explicit authorization on this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorized_peers: Vec<String>,
}

impl Account {
    pub fn active(&self) -> bool {
        self.unlinked_ms.is_none()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    #[serde(default, rename = "account")]
    accounts: Vec<Account>,
}

/// The environment variable that points a provider CLI at another profile.
/// `None` means Poimen cannot isolate that provider's accounts yet.
pub fn profile_env(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        _ => None,
    }
}

pub fn accounts_file(root: &Path) -> PathBuf {
    root.join("poimen").join("accounts.toml")
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, msg.into())
}

/// A missing file means no registered accounts: today's behaviour.
pub fn load_accounts(path: &Path) -> io::Result<Vec<Account>> {
    let text = match crate::load::read_limited(path, MAX_BYTES, Some(crate::load::euid())) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let file: File =
        toml::from_str(&text).map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    if file.schema_version != 1 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unsupported accounts schema_version",
        ));
    }
    validate(&file.accounts).map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(file.accounts)
}

pub fn save_accounts(path: &Path, accounts: &[Account]) -> io::Result<()> {
    validate(accounts)?;
    let file = File {
        schema_version: 1,
        accounts: accounts.to_vec(),
    };
    let text = toml::to_string_pretty(&file).map_err(io::Error::other)?;
    crate::load::write_private(path, text.as_bytes(), true)
}

/// Unique ids, unique aliases and profiles among active accounts, and at most
/// one default per provider.
pub fn validate(accounts: &[Account]) -> io::Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut aliases = std::collections::BTreeSet::new();
    let mut profiles = std::collections::BTreeSet::new();
    let mut defaults = std::collections::BTreeSet::new();
    let mut preferred = std::collections::BTreeSet::new();
    for a in accounts {
        crate::validate_slug(&a.alias).map_err(invalid)?;
        crate::validate_slug(&a.provider).map_err(invalid)?;
        if a.id.is_empty() || !ids.insert(a.id.as_str()) {
            return Err(invalid(format!("duplicate account id {:?}", a.id)));
        }
        if a.profile.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(invalid("the profile must be an absolute path"));
        }
        if !a.active() {
            if a.default {
                return Err(invalid("an unlinked account cannot be the default"));
            }
            continue;
        }
        if !aliases.insert(a.alias.as_str()) {
            return Err(invalid(format!(
                "the alias {:?} is already in use",
                a.alias
            )));
        }
        // The usual location counts once per provider.
        let key = (
            a.profile.is_none().then_some(a.provider.as_str()),
            a.profile.as_deref(),
        );
        if !profiles.insert(key) {
            return Err(invalid(match &a.profile {
                Some(p) => format!("another account already uses the profile {}", p.display()),
                None => format!(
                    "another {} account already uses the usual profile",
                    a.provider
                ),
            }));
        }
        if a.default && !defaults.insert(a.provider.as_str()) {
            return Err(invalid(format!("two default accounts for {}", a.provider)));
        }
        for w in &a.workspaces {
            if !preferred.insert((a.provider.as_str(), w.as_str())) {
                return Err(invalid(format!(
                    "two preferred {} accounts for workspace {w}",
                    a.provider
                )));
            }
        }
        for peer in &a.authorized_peers {
            if !valid_peer_id(peer) {
                return Err(invalid(format!(
                    "invalid authorized peer id {peer:?} on account {:?}",
                    a.alias
                )));
            }
        }
    }
    Ok(())
}

fn valid_peer_id(peer: &str) -> bool {
    !peer.is_empty()
        && peer.len() <= 128
        && peer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Resolve a profile directory: it must exist, belong to the user and be closed
/// to group and others, so nobody else can plant a login there.
pub fn check_profile(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid("the profile must be an absolute path"));
    }
    let real = fs::canonicalize(path)?;
    let meta = fs::metadata(&real)?;
    if !meta.is_dir() {
        return Err(invalid("the profile must be a directory"));
    }
    if meta.uid() != crate::load::euid() || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "the profile must belong to you and not be writable by group or others",
        ));
    }
    Ok(real)
}

/// An active account by alias, or any account by id.
pub fn find<'a>(accounts: &'a mut [Account], selector: &str) -> Option<&'a mut Account> {
    let pos = accounts
        .iter()
        .position(|a| a.active() && a.alias == selector)
        .or_else(|| accounts.iter().position(|a| a.id == selector))?;
    accounts.get_mut(pos)
}

/// The name stored in a user account can differ from the chat transport.
pub fn chat_provider(vendor: &str) -> &str {
    match vendor {
        "codex-acp" => "codex",
        "claude-api-acp" => "claude",
        other => other,
    }
}

/// The account a new run of `provider` uses. `wanted` is an alias or an id
/// that someone asked for. Without it, the one the user prefers in
/// `workspace`, then the provider's default. `Ok(None)` when the user
/// registered no account for that provider: nothing changes then.
pub fn pick<'a>(
    accounts: &'a [Account],
    provider: &str,
    wanted: Option<&str>,
    workspace: Option<&str>,
) -> Result<Option<&'a Account>, &'static str> {
    if let Some(sel) = wanted {
        let a = accounts
            .iter()
            .find(|a| a.active() && a.alias == sel)
            .or_else(|| accounts.iter().find(|a| a.id == sel))
            .ok_or("account_not_found")?;
        if !a.active() {
            return Err("account_unavailable");
        }
        if a.provider != provider {
            return Err("account_provider_mismatch");
        }
        return Ok(Some(a));
    }
    let mut mine = accounts
        .iter()
        .filter(|a| a.active() && a.provider == provider)
        .peekable();
    if mine.peek().is_none() {
        return Ok(None);
    }
    let mine: Vec<&Account> = mine.collect();
    let here = workspace.and_then(|w| mine.iter().find(|a| a.workspaces.iter().any(|x| x == w)));
    here.or_else(|| mine.iter().find(|a| a.default))
        .map(|a| Some(*a))
        .ok_or("account_required")
}

/// Load the user's accounts and pick one, as `pick` does.
pub fn resolve(
    root: &Path,
    provider: &str,
    wanted: Option<&str>,
    workspace: Option<&str>,
) -> Result<Option<Account>, &'static str> {
    let all = load_accounts(&accounts_file(root)).map_err(|_| "accounts_unreadable")?;
    pick(&all, provider, wanted, workspace).map(|a| a.cloned())
}

/// Explicitly authorize `peer` on this machine to use active account `id` (#474).
pub fn authorize_peer(accounts: &mut [Account], id: &str, peer: &str) -> io::Result<()> {
    let peer = peer.trim().to_ascii_lowercase();
    if !valid_peer_id(&peer) {
        return Err(invalid("invalid peer id"));
    }
    let acct = accounts
        .iter_mut()
        .find(|a| a.id == id && a.active())
        .ok_or_else(|| invalid("only an active account can authorize a peer"))?;
    if !acct
        .authorized_peers
        .iter()
        .any(|p| p.eq_ignore_ascii_case(&peer))
    {
        acct.authorized_peers.push(peer);
    }
    Ok(())
}

/// Revoke `peer`'s authorization on account `id` (#474). Returns whether it was present.
pub fn revoke_peer(accounts: &mut [Account], id: &str, peer: &str) -> io::Result<bool> {
    let peer = peer.trim().to_ascii_lowercase();
    let acct = accounts
        .iter_mut()
        .find(|a| a.id == id)
        .ok_or_else(|| invalid("account not found"))?;
    let before = acct.authorized_peers.len();
    acct.authorized_peers
        .retain(|p| !p.eq_ignore_ascii_case(&peer));
    Ok(acct.authorized_peers.len() != before)
}

/// Pick an account on this machine for a remote delegation request from `peer` (#474).
///
/// - If no active account is registered for `provider`, returns `Ok(None)` (legacy behavior).
/// - If accounts exist for `provider`, ONLY accounts whose `authorized_peers` explicitly
///   include `peer` may be used. Otherwise returns `Err("account_remote_unauthorized")`.
/// - When multiple accounts are authorized for `peer`, selects the provider's default among
///   them, or returns `Err("account_required")` if ambiguous.
pub fn pick_for_peer<'a>(
    accounts: &'a [Account],
    provider: &str,
    peer: &str,
) -> Result<Option<&'a Account>, &'static str> {
    let mine: Vec<&Account> = accounts
        .iter()
        .filter(|a| a.active() && a.provider == provider)
        .collect();
    if mine.is_empty() {
        return Ok(None);
    }
    let authorized: Vec<&Account> = mine
        .into_iter()
        .filter(|a| {
            a.authorized_peers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(peer))
        })
        .collect();
    match authorized.as_slice() {
        [] => Err("account_remote_unauthorized"),
        [one] => Ok(Some(*one)),
        many => many
            .iter()
            .copied()
            .find(|a| a.default)
            .map(Some)
            .ok_or("account_required"),
    }
}

/// Load the user's accounts and resolve an explicitly authorized account for remote `peer`.
pub fn resolve_for_peer(
    root: &Path,
    provider: &str,
    peer: &str,
) -> Result<Option<Account>, &'static str> {
    let all = load_accounts(&accounts_file(root)).map_err(|_| "accounts_unreadable")?;
    pick_for_peer(&all, provider, peer).map(|a| a.cloned())
}

/// Make `id` the account preferred in `workspace` among its provider's.
pub fn prefer_in(accounts: &mut [Account], id: &str, workspace: &str) -> io::Result<()> {
    let provider = accounts
        .iter()
        .find(|a| a.id == id && a.active())
        .map(|a| a.provider.clone())
        .ok_or_else(|| invalid("only an active account can be preferred"))?;
    for a in accounts.iter_mut().filter(|a| a.provider == provider) {
        a.workspaces.retain(|w| w != workspace);
        if a.id == id {
            a.workspaces.push(workspace.to_owned());
        }
    }
    Ok(())
}

/// The variable and directory that select `account` in its provider's
/// process. `None` for the usual location, which needs nothing.
pub fn account_env(account: &Account) -> Result<Option<(&'static str, &Path)>, &'static str> {
    match (&account.profile, profile_env(&account.provider)) {
        (None, _) => Ok(None),
        (Some(p), Some(var)) => Ok(Some((var, p.as_path()))),
        (Some(_), None) => Err("account_unisolated"),
    }
}

/// Make `id` the only default of its provider.
pub fn set_default(accounts: &mut [Account], id: &str) -> io::Result<()> {
    let provider = accounts
        .iter()
        .find(|a| a.id == id && a.active())
        .map(|a| a.provider.clone())
        .ok_or_else(|| invalid("only an active account can be the default"))?;
    for a in accounts.iter_mut().filter(|a| a.provider == provider) {
        a.default = a.id == id;
    }
    Ok(())
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SS…Z`, as provider CLIs report.
pub fn parse_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || !s.ends_with('Z') || b[4] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Howard Hinnant's days-from-civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: &str, alias: &str, profile: &str) -> Account {
        Account {
            id: id.into(),
            provider: "claude".into(),
            alias: alias.into(),
            access: Access::Subscription,
            profile: Some(profile.into()),
            default: false,
            unlinked_ms: None,
            workspaces: Vec::new(),
            authorized_peers: Vec::new(),
        }
    }

    #[test]
    fn aliases_profiles_and_defaults_must_not_collide() {
        assert!(validate(&[acct("1", "work", "/a"), acct("2", "home", "/b")]).is_ok());
        assert!(validate(&[acct("1", "work", "/a"), acct("2", "work", "/b")]).is_err());
        assert!(validate(&[acct("1", "work", "/a"), acct("2", "home", "/a")]).is_err());
        assert!(validate(&[acct("1", "work", "/a"), acct("1", "home", "/b")]).is_err());
        assert!(validate(&[acct("1", "w", "relative")]).is_err());
        // One account per provider may use the usual location.
        let usual = |id: &str, alias: &str, provider: &str| Account {
            profile: None,
            provider: provider.into(),
            ..acct(id, alias, "/x")
        };
        assert!(validate(&[usual("1", "a", "claude"), usual("2", "b", "codex")]).is_ok());
        assert!(validate(&[usual("1", "a", "claude"), usual("2", "b", "claude")]).is_err());
        let mut two = [acct("1", "work", "/a"), acct("2", "home", "/b")];
        two[0].default = true;
        two[1].default = true;
        assert!(validate(&two).is_err());
        // An unlinked account frees its alias and profile.
        two[0].unlinked_ms = Some(1);
        two[0].default = false;
        two[1].alias = "work".into();
        two[1].profile = Some("/a".into());
        assert!(validate(&two).is_ok());
    }

    #[test]
    fn default_is_unique_per_provider_and_rename_keeps_id() {
        let mut all = vec![acct("1", "work", "/a"), acct("2", "home", "/b")];
        all.push(Account {
            provider: "codex".into(),
            default: true,
            ..acct("3", "cx", "/c")
        });
        set_default(&mut all, "1").unwrap();
        set_default(&mut all, "2").unwrap();
        assert!(!all[0].default && all[1].default && all[2].default);
        find(&mut all, "home").unwrap().alias = "personal".into();
        assert_eq!(find(&mut all, "2").unwrap().alias, "personal");
        assert!(find(&mut all, "home").is_none());
    }

    #[test]
    fn pick_follows_explicit_then_default_and_refuses_ambiguity() {
        let mut all = vec![acct("1", "work", "/a"), acct("2", "home", "/b")];
        assert_eq!(
            pick(&all, "codex", None, None),
            Ok(None),
            "no accounts: nothing changes"
        );
        assert_eq!(pick(&all, "claude", None, None), Err("account_required"));
        all[1].default = true;
        assert_eq!(pick(&all, "claude", None, None).unwrap().unwrap().id, "2");
        assert_eq!(
            pick(&all, "claude", Some("work"), None)
                .unwrap()
                .unwrap()
                .id,
            "1"
        );
        assert_eq!(
            pick(&all, "claude", Some("1"), None).unwrap().unwrap().id,
            "1"
        );
        assert_eq!(
            pick(&all, "codex", Some("work"), None),
            Err("account_provider_mismatch")
        );
        assert_eq!(
            pick(&all, "claude", Some("nope"), None),
            Err("account_not_found")
        );
        all[0].unlinked_ms = Some(1);
        assert_eq!(
            pick(&all, "claude", Some("1"), None),
            Err("account_unavailable")
        );
        // A workspace preference wins over the default, only in that workspace.
        prefer_in(&mut all, "2", "w9").unwrap();
        all[1].default = false;
        all.push(Account {
            default: true,
            ..acct("4", "d", "/d")
        });
        assert_eq!(
            pick(&all, "claude", None, Some("w9")).unwrap().unwrap().id,
            "2"
        );
        assert_eq!(
            pick(&all, "claude", None, Some("w1")).unwrap().unwrap().id,
            "4"
        );
        let gem = Account {
            provider: "gemini".into(),
            ..acct("3", "g", "/g")
        };
        assert_eq!(account_env(&gem), Err("account_unisolated"));
        assert_eq!(
            account_env(&Account {
                profile: None,
                ..gem
            }),
            Ok(None)
        );
        assert_eq!(
            account_env(&all[1]).unwrap().unwrap().0,
            "CLAUDE_CONFIG_DIR"
        );
    }

    #[test]
    fn utc_timestamps_parse_and_reject_garbage() {
        assert_eq!(parse_utc("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_utc("2026-12-29T00:00:00Z"), Some(1_798_502_400));
        assert_eq!(parse_utc("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_utc("yesterday"), None);
    }

    #[test]
    fn remote_peer_requires_explicit_machine_authorization() {
        let mut all = vec![
            Account {
                default: true,
                ..acct("1", "a", "/a")
            },
            acct("2", "b", "/b"),
        ];
        // No accounts registered for another provider -> None.
        assert_eq!(pick_for_peer(&all, "codex", "peer-a"), Ok(None));
        // Accounts exist for claude, none authorized for peer-a -> refused.
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-a"),
            Err("account_remote_unauthorized")
        );
        // Authorizing account 2 for peer-a selects it even though 1 is default.
        authorize_peer(&mut all, "2", "Peer-A").unwrap();
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-a").unwrap().unwrap().id,
            "2"
        );
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-b"),
            Err("account_remote_unauthorized")
        );
        // Authorizing both falls back to default (1) among authorized accounts.
        authorize_peer(&mut all, "1", "peer-a").unwrap();
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-a").unwrap().unwrap().id,
            "1"
        );
        // Revoking peer-a from 1 leaves only 2; revoking from 2 blocks again.
        assert!(revoke_peer(&mut all, "1", "peer-a").unwrap());
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-a").unwrap().unwrap().id,
            "2"
        );
        assert!(revoke_peer(&mut all, "2", "peer-a").unwrap());
        assert_eq!(
            pick_for_peer(&all, "claude", "peer-a"),
            Err("account_remote_unauthorized")
        );
    }
}
