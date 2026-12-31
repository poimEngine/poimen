//! `poimen account …` (#473): register, check and pick provider accounts.
//! Only references are stored; status comes from the provider's own CLI.
use crate::json_cli::CliError;
use poimen_config::accounts::{
    Access, Account, accounts_file, authorize_peer, check_profile, find, load_accounts, parse_utc,
    prefer_in, profile_env, revoke_peer, save_accounts, set_default,
};
use poimen_config::{config_root, load as load_config};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage: poimen account add PROVIDER ALIAS [--profile DIR] [--access subscription|api_key|cloud|unknown] [--default] | list | capabilities [ALIAS|ID] | models ALIAS|ID | check [ALIAS|ID] | quota [ALIAS|ID] [--provider PROVIDER] [--refresh] | history [clear] [ALIAS|ID] [--provider PROVIDER] [--range 1h|24h|day|week|7d|month|plan_window] [--group-by hour|day] [--tz-offset-mins N] | claude-statusline <install|remove> ALIAS [--yes] | default ALIAS [--workspace W] | authorize ALIAS --peer PEER [--revoke] | rename ALIAS NEW | unlink ALIAS|ID [--yes] | login ALIAS";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

fn usage() -> CliError {
    CliError::Usage {
        json: true,
        message: USAGE.into(),
    }
}

fn fail(code: &str, msg: impl Into<String>) -> CliError {
    CliError::JsonRuntime {
        code: code.into(),
        message: msg.into(),
    }
}

fn print(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
    );
}

fn now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn root() -> Result<PathBuf, CliError> {
    config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| fail("config_root_error", e.to_string()))
}

/// The user-scope vendors only: a project cannot add a provider here.
fn vendor_commands(root: &Path) -> Result<BTreeMap<String, String>, CliError> {
    let euid = poimen_daemon::current_uid().map_err(|e| fail("uid_error", e.to_string()))?;
    let resolved =
        load_config(root, None, euid).map_err(|e| fail("config_error", e.to_string()))?;
    Ok(resolved
        .config
        .vendors
        .into_iter()
        .map(|(name, v)| (name, v.command))
        .collect())
}

fn describe(a: &Account) -> Value {
    json!({
        "id": a.id,
        "provider": a.provider,
        "alias": a.alias,
        "access": a.access,
        "profile": a.profile,
        "default": a.default,
        "unlinked": !a.active(),
        "workspaces": a.workspaces,
        "authorized_peers": a.authorized_peers,
    })
}

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != name);
    args.len() != before
}

fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, CliError> {
    let Some(i) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    if i + 1 >= args.len() {
        return Err(usage());
    }
    let value = args.remove(i + 1);
    args.remove(i);
    Ok(Some(value))
}

pub fn run(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut args = args.to_vec();
    if args.is_empty() {
        return Err(usage());
    }
    let sub = args.remove(0);
    if sub == "capabilities" || sub == "models" {
        let deadline = Instant::now() + Duration::from_secs(10);
        let account = match args.as_slice() {
            [sel] => Some(sel.clone()),
            [] if sub == "capabilities" => None,
            _ => return Err(usage()),
        };
        let mut client = poimen_sdk::ControlClient::connect_until(
            &poimen_daemon::socket_path(runtime_dir),
            deadline,
        )
        .map_err(crate::json_cli::control_error)?;
        let output = if sub == "models" {
            json!({"models":client.native_models_until(account.ok_or_else(usage)?,deadline).map_err(crate::json_cli::control_error)?})
        } else {
            json!({"accounts":client.native_accounts_until(account,deadline).map_err(crate::json_cli::control_error)?})
        };
        print(&output);
        return Ok(());
    }
    if sub == "quota" {
        let provider = option(&mut args, "--provider")?;
        let refresh = flag(&mut args, "--refresh");
        let account = match args.as_slice() {
            [] => None,
            [sel] => Some(sel.clone()),
            _ => return Err(usage()),
        };
        let deadline = Instant::now() + Duration::from_secs(25);
        let socket = poimen_daemon::socket_path(runtime_dir);
        let mut client = poimen_sdk::ControlClient::connect_until(&socket, deadline)
            .map_err(crate::json_cli::control_error)?;
        let accounts = client
            .account_quota_until(provider, account, refresh, deadline)
            .map_err(crate::json_cli::control_error)?;
        print(&json!({ "ok": true, "accounts": accounts }));
        return Ok(());
    }
    if sub == "history" {
        use poimen_protocol::v2::history::{HistoryGranularity, HistoryRange};
        let deadline = Instant::now() + Duration::from_secs(25);
        let socket = poimen_daemon::socket_path(runtime_dir);
        if args.first().map(String::as_str) == Some("clear") {
            args.remove(0);
            let account = match args.as_slice() {
                [] => None,
                [sel] => Some(sel.clone()),
                _ => return Err(usage()),
            };
            let mut client = poimen_sdk::ControlClient::connect_until(&socket, deadline)
                .map_err(crate::json_cli::control_error)?;
            let deleted = client
                .clear_quota_history_until(account, deadline)
                .map_err(crate::json_cli::control_error)?;
            print(&json!({ "ok": true, "deleted": deleted }));
            return Ok(());
        }
        let provider = option(&mut args, "--provider")?;
        let range = match option(&mut args, "--range")? {
            Some(s) => HistoryRange::parse(&s).ok_or_else(usage)?,
            None => HistoryRange::Last24Hours,
        };
        let group_by = match option(&mut args, "--group-by")? {
            Some(s) => HistoryGranularity::parse(&s).ok_or_else(usage)?,
            None => match range {
                HistoryRange::LastHour | HistoryRange::Last24Hours | HistoryRange::Day => {
                    HistoryGranularity::Hour
                }
                _ => HistoryGranularity::Day,
            },
        };
        let tz_offset_mins = match option(&mut args, "--tz-offset-mins")? {
            Some(s) => s.parse::<i32>().map_err(|_| usage())?,
            None => 0,
        };
        let as_of_ms = match option(&mut args, "--as-of-ms")? {
            Some(s) => Some(s.parse::<i64>().map_err(|_| usage())?),
            None => None,
        };
        let account = match args.as_slice() {
            [] => None,
            [sel] => Some(sel.clone()),
            _ => return Err(usage()),
        };
        let mut client = poimen_sdk::ControlClient::connect_until(&socket, deadline)
            .map_err(crate::json_cli::control_error)?;
        let history = client
            .account_usage_history_until(
                provider,
                account,
                range,
                group_by,
                tz_offset_mins,
                as_of_ms,
                deadline,
            )
            .map_err(crate::json_cli::control_error)?;
        print(&json!({ "ok": true, "history": history }));
        return Ok(());
    }
    let root = root()?;
    let path = accounts_file(&root);
    let io = |e: std::io::Error| fail("accounts_error", e.to_string());
    let mut accounts = load_accounts(&path).map_err(io)?;
    match sub.as_str() {
        "list" if args.is_empty() => {
            let list: Vec<Value> = accounts.iter().map(describe).collect();
            print(&json!({ "ok": true, "accounts": list }));
        }
        "add" => {
            let profile = option(&mut args, "--profile")?;
            let access = match option(&mut args, "--access")? {
                Some(s) => Access::parse(&s).ok_or_else(usage)?,
                None => Access::Unknown,
            };
            let make_default = flag(&mut args, "--default");
            let [provider, alias] = <[String; 2]>::try_from(args).map_err(|_| usage())?;
            if !vendor_commands(&root)?.contains_key(&provider) {
                return Err(fail(
                    "unknown_provider",
                    format!("no vendor named {provider}"),
                ));
            }
            // Without --profile the provider's usual location is used as it is.
            let profile = profile
                .map(|p| check_profile(Path::new(&p)))
                .transpose()
                .map_err(|e| fail("invalid_profile", e.to_string()))?;
            let first = !accounts
                .iter()
                .any(|a| a.active() && a.provider == provider && a.default);
            let id = uuid::Uuid::now_v7().to_string();
            accounts.push(Account {
                id: id.clone(),
                provider,
                alias,
                access,
                profile,
                default: false,
                unlinked_ms: None,
                workspaces: Vec::new(),
                authorized_peers: Vec::new(),
            });
            if first || make_default {
                set_default(&mut accounts, &id).map_err(io)?;
            }
            save(&path, &accounts)?;
            let added = accounts.iter().find(|a| a.id == id).map(describe);
            print(&json!({ "ok": true, "account": added }));
        }
        "default" => {
            let workspace = option(&mut args, "--workspace")?;
            let [sel] = <[String; 1]>::try_from(args).map_err(|_| usage())?;
            let id = selected(&mut accounts, &sel)?.id.clone();
            let unlinked = |e: std::io::Error| fail("account_unlinked", e.to_string());
            match &workspace {
                // Only new work in that workspace; running agents keep theirs.
                Some(w) => prefer_in(&mut accounts, &id, w).map_err(unlinked)?,
                None => set_default(&mut accounts, &id).map_err(unlinked)?,
            }
            save(&path, &accounts)?;
            print(&json!({ "ok": true, "default": id, "workspace": workspace }));
        }
        "authorize" => {
            let peer = option(&mut args, "--peer")?.ok_or_else(usage)?;
            let revoke = flag(&mut args, "--revoke");
            let [sel] = <[String; 1]>::try_from(args).map_err(|_| usage())?;
            let id = selected(&mut accounts, &sel)?.id.clone();
            let peer_norm = peer.trim().to_ascii_lowercase();
            let revoked = if revoke {
                revoke_peer(&mut accounts, &id, &peer_norm)
                    .map_err(|e| fail("invalid_peer", e.to_string()))?
            } else {
                authorize_peer(&mut accounts, &id, &peer_norm)
                    .map_err(|e| fail("invalid_peer", e.to_string()))?;
                false
            };
            save(&path, &accounts)?;
            let out = accounts.iter().find(|a| a.id == id).map(describe);
            print(&json!({
                "ok": true,
                "account": out,
                "peer": peer_norm,
                "authorized": !revoke,
                "revoked": revoked,
            }));
        }
        "rename" => {
            let [sel, new] = <[String; 2]>::try_from(args).map_err(|_| usage())?;
            let a = selected(&mut accounts, &sel)?;
            a.alias = new;
            let out = describe(a);
            save(&path, &accounts)?;
            print(&json!({ "ok": true, "account": out }));
        }
        "unlink" => {
            let yes = flag(&mut args, "--yes");
            let [sel] = <[String; 1]>::try_from(args).map_err(|_| usage())?;
            let a = selected(&mut accounts, &sel)?;
            if !a.active() {
                return Err(fail("account_unlinked", "this account is already unlinked"));
            }
            if !yes {
                return Err(fail(
                    "confirmation_required",
                    format!(
                        "unlinking {} stops offering it for new work; running sessions keep it, \
                         the profile {} is not deleted and history keeps id {}. Repeat with --yes",
                        a.alias,
                        a.profile
                            .as_deref()
                            .map_or("(usual location)".into(), |p| p.display().to_string()),
                        a.id
                    ),
                ));
            }
            a.unlinked_ms = Some(now_s() as u64 * 1000);
            a.default = false;
            let out = describe(a);
            save(&path, &accounts)?;
            print(&json!({ "ok": true, "account": out }));
        }
        "check" => {
            let commands = vendor_commands(&root)?;
            if let [sel] = args.as_slice() {
                let id = selected(&mut accounts, sel)?.id.clone();
                accounts.retain(|a| a.id == id);
            } else if !args.is_empty() {
                return Err(usage());
            } else {
                accounts.retain(Account::active);
            }
            let probes: Vec<_> = accounts
                .iter()
                .map(|a| probe(a, commands.get(&a.provider).map(String::as_str)))
                .collect();
            let results: Vec<Value> = accounts
                .iter()
                .zip(&probes)
                .map(|(a, p)| {
                    // Two profiles that report one identity are the same account.
                    let same: Vec<&str> = accounts
                        .iter()
                        .zip(&probes)
                        .filter(|(b, q)| {
                            b.id != a.id
                                && b.provider == a.provider
                                && p.identity.is_some()
                                && q.identity == p.identity
                        })
                        .map(|(b, _)| b.alias.as_str())
                        .collect();
                    json!({
                        "id": a.id,
                        "alias": a.alias,
                        "provider": a.provider,
                        "state": p.state,
                        "session": p.session,
                        "detail": p.detail,
                        "same_account_as": same,
                    })
                })
                .collect();
            print(&json!({ "ok": true, "accounts": results }));
        }
        "claude-statusline" => {
            let yes = flag(&mut args, "--yes");
            let [action, sel] = <[String; 2]>::try_from(args).map_err(|_| usage())?;
            let a = selected(&mut accounts, &sel)?.clone();
            if a.provider != "claude" {
                return Err(fail(
                    "account_provider_mismatch",
                    "claude-statusline applies only to claude accounts",
                ));
            }
            let Some(profile_dir) = a.profile.as_deref() else {
                return Err(fail(
                    "profile_required",
                    "configure an explicit --profile directory before installing a statusline bridge",
                ));
            };
            match action.as_str() {
                "install" => {
                    if !yes {
                        return Err(fail(
                            "confirmation_required",
                            format!(
                                "installing the Claude Code statusLine bridge updates {}/settings.json (backing up any existing statusLine) and stores only structured rate_limits/cost fields. Repeat with --yes",
                                profile_dir.display()
                            ),
                        ));
                    }
                    let bridge =
                        poimen_daemon::install_claude_statusline_bridge(profile_dir).map_err(io)?;
                    print(&json!({
                        "ok": true,
                        "account": a.id,
                        "action": "installed",
                        "bridge": bridge,
                    }));
                }
                "remove" => {
                    let removed =
                        poimen_daemon::remove_claude_statusline_bridge(profile_dir).map_err(io)?;
                    print(&json!({
                        "ok": true,
                        "account": a.id,
                        "action": "removed",
                        "changed": removed,
                    }));
                }
                _ => return Err(usage()),
            }
        }
        "login" => {
            let [sel] = <[String; 1]>::try_from(args).map_err(|_| usage())?;
            let a = selected(&mut accounts, &sel)?.clone();
            let commands = vendor_commands(&root)?;
            let (Some(var), Some(cmd)) = (profile_env(&a.provider), commands.get(&a.provider))
            else {
                return Err(fail(
                    "unsupported",
                    format!("Poimen cannot isolate {} profiles yet", a.provider),
                ));
            };
            let login: &[&str] = if a.provider == "claude" {
                &["auth", "login"]
            } else {
                &["login"]
            };
            let mut command = Command::new(cmd);
            command.args(login);
            if let Some(p) = &a.profile {
                command.env(var, p);
            }
            let status = command
                .status()
                .map_err(|e| fail("login_failed", e.to_string()))?;
            if !status.success() {
                return Err(fail("login_failed", format!("{cmd} exited with {status}")));
            }
            print(&json!({ "ok": true, "account": a.id }));
        }
        _ => return Err(usage()),
    }
    Ok(())
}

fn save(path: &Path, accounts: &[Account]) -> Result<(), CliError> {
    save_accounts(path, accounts).map_err(|e| fail("invalid_account", e.to_string()))
}

fn selected<'a>(accounts: &'a mut [Account], sel: &str) -> Result<&'a mut Account, CliError> {
    find(accounts, sel).ok_or_else(|| fail("account_not_found", format!("no account {sel}")))
}

struct Probe {
    state: &'static str,
    session: Option<bool>,
    detail: String,
    /// Compared in memory only, never printed or stored.
    identity: Option<String>,
}

fn probe(a: &Account, command: Option<&str>) -> Probe {
    let unsupported = |detail: &str| Probe {
        state: "unsupported",
        session: None,
        detail: detail.into(),
        identity: None,
    };
    let (Some(var), Some(cmd)) = (profile_env(&a.provider), command) else {
        return unsupported("Poimen cannot check accounts for this provider yet");
    };
    let args: &[&str] = if a.provider == "claude" {
        &["auth", "status", "--json"]
    } else {
        &["login", "status"]
    };
    let Some((ok, out)) = run_limited(cmd, args, var, a.profile.as_deref()) else {
        return Probe {
            state: "unverified",
            session: None,
            detail: format!("{cmd} did not answer; run it yourself to see why"),
            identity: None,
        };
    };
    if a.provider == "claude" {
        claude_status(&out)
    } else {
        codex_status(ok, &out)
    }
}

fn claude_status(out: &str) -> Probe {
    let unverified = |detail: &str| Probe {
        state: "unverified",
        session: None,
        detail: detail.into(),
        identity: None,
    };
    let Ok(v) = serde_json::from_str::<Value>(out) else {
        return unverified("unrecognised claude auth status output");
    };
    match v["loggedIn"].as_bool() {
        Some(false) => Probe {
            state: "no_session",
            session: Some(false),
            detail: "not signed in; run poimen account login".into(),
            identity: None,
        },
        Some(true) => {
            let expired = v["loginExpiresAt"]
                .as_str()
                .and_then(parse_utc)
                .is_some_and(|t| t <= now_s());
            let identity = v["email"]
                .as_str()
                .map(|e| format!("{e}\0{}", v["orgId"].as_str().unwrap_or("")));
            match (expired, identity) {
                (true, _) => Probe {
                    state: "expired",
                    session: Some(true),
                    detail: "the sign-in expired; run poimen account login".into(),
                    identity: None,
                },
                (false, Some(id)) => Probe {
                    state: "ok",
                    session: Some(true),
                    detail: "signed in".into(),
                    identity: Some(id),
                },
                (false, None) => Probe {
                    state: "unverified",
                    session: Some(true),
                    detail: "signed in, but claude did not report who".into(),
                    identity: None,
                },
            }
        }
        None => unverified("unrecognised claude auth status output"),
    }
}

fn codex_status(ok: bool, out: &str) -> Probe {
    // Codex reports a session but not which account holds it.
    let (state, session, detail) = if out.contains("Not logged in") {
        (
            "no_session",
            Some(false),
            "not signed in; run poimen account login",
        )
    } else if ok && out.contains("Logged in") {
        (
            "unverified",
            Some(true),
            "signed in; codex does not report which account",
        )
    } else {
        ("unverified", None, "unrecognised codex login status output")
    };
    Probe {
        state,
        session,
        detail: detail.into(),
        identity: None,
    }
}

/// Run a status command with the profile selected, bounded in time and size.
fn run_limited(
    cmd: &str,
    args: &[&str],
    var: &str,
    profile: Option<&Path>,
) -> Option<(bool, String)> {
    let mut command = Command::new(cmd);
    if let Some(p) = profile {
        command.env(var, p);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    // ponytail: polls every 50 ms; status output is small enough to sit in the pipe.
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut out = String::new();
    child
        .stdout
        .take()?
        .take(65536)
        .read_to_string(&mut out)
        .ok()?;
    Some((status.success(), out))
}
