//! `poimen plugin`: review, approve and stop local plugins (#178). The daemon decides; this only
//! asks and shows.
use crate::client::DaemonClient;
use poimen_config::plugins::{Permission, check};
use poimen_protocol::{PluginInfo, RequestBody, ResponseBody};
use std::io::{IsTerminal, Write};
use std::path::Path;

const USAGE: &str = "usage: poimen plugin list [--json] | check ID | enable ID [--yes FINGERPRINT] | disable ID | reload ID";

pub fn run(runtime: &Path, args: &[String]) -> Result<(), String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let plugin = |id: &str| id.to_owned();
    match args.as_slice() {
        ["list"] => {
            let rows = ask(runtime, RequestBody::PluginList)?;
            if rows.is_empty() {
                println!("no plugins");
            }
            rows.iter().for_each(|r| print!("{}", show(r)));
        }
        ["list", "--json"] => {
            let rows = ask(runtime, RequestBody::PluginList)?;
            println!(
                "{}",
                serde_json::to_string(&rows).map_err(|e| e.to_string())?
            );
        }
        ["check", id] => {
            let root = poimen_config::config_root(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let uid = poimen_local::current_uid();
            let found = check(&root, id, uid).map_err(|e| e.to_string())?;
            println!("{id} {} is valid; its code was not run", found.version);
            let names = found.permissions.iter().map(|p| p.as_str());
            println!("permissions: {}", join(names));
            println!("fingerprint: {}", found.fingerprint());
        }
        ["enable", id] => enable(runtime, id, None)?,
        ["enable", id, "--yes", fingerprint] => enable(runtime, id, Some(fingerprint))?,
        ["disable", id] => {
            let request = RequestBody::PluginDisable { plugin: plugin(id) };
            let rows = ask(runtime, request)?;
            println!("{id} is stopped and no longer approved");
            if let Some(warning) = find(&rows, id).and_then(|r| r.error.as_ref()) {
                eprintln!("warning: {warning}");
            }
        }
        ["reload", id] => {
            let request = RequestBody::PluginReload { plugin: plugin(id) };
            print!("{}", one(&ask(runtime, request)?, id)?);
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn ask(runtime: &Path, request: RequestBody) -> Result<Vec<PluginInfo>, String> {
    let mut client = DaemonClient::connect(runtime)
        .map_err(|e| format!("{e}\nto start it without plugins: poimen --safe-mode daemon"))?;
    match client.call(request)? {
        ResponseBody::Plugins { rows } => Ok(rows),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

fn find<'a>(rows: &'a [PluginInfo], id: &str) -> Option<&'a PluginInfo> {
    rows.iter().find(|r| r.id == id)
}

fn one(rows: &[PluginInfo], id: &str) -> Result<String, String> {
    find(rows, id)
        .map(show)
        .ok_or_else(|| format!("there is no plugin {id:?}"))
}

fn join<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let all = names.collect::<Vec<_>>().join(", ");
    if all.is_empty() { "none".into() } else { all }
}

fn show(r: &PluginInfo) -> String {
    let version = r.version.as_deref().unwrap_or("-");
    let permissions = join(r.permissions.iter().map(String::as_str));
    let mut out = format!("{}  {}  {version}  {permissions}\n", r.id, r.state());
    if r.state() == "running-old" {
        out += "  the files changed; the approved version is still running\n";
    }
    if let Some(e) = &r.error {
        out += &format!("  {e}\n");
    }
    out
}

fn enable(runtime: &Path, id: &str, accepted: Option<&str>) -> Result<(), String> {
    let rows = ask(runtime, RequestBody::PluginList)?;
    let row = find(&rows, id).ok_or_else(|| format!("there is no plugin {id:?}"))?;
    let Some(fingerprint) = row.fingerprint.clone() else {
        return Err(row.error.clone().unwrap_or_else(|| "invalid files".into()));
    };
    if accepted.is_none() {
        println!("{id} {}", row.version.as_deref().unwrap_or("-"));
        println!("fingerprint: {fingerprint}");
        println!("it may:");
        for name in &row.permissions {
            let what = if name == Permission::SessionsRead.as_str() {
                "know when a session ends (not what it shows or runs)"
            } else if name == Permission::UiNotify.as_str() {
                "show you one short notice per event"
            } else {
                "use a permission that this version does not know"
            };
            println!("  {name}: {what}");
        }
        if row.permissions.is_empty() {
            println!("  nothing");
        }
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            println!("Nothing was approved. To approve it, repeat with:");
            println!("  --yes {fingerprint}");
            return Ok(());
        }
        print!("Approve this version and start it? [y/N] ");
        let mut answer = String::new();
        std::io::stdout()
            .flush()
            .and_then(|()| std::io::stdin().read_line(&mut answer))
            .map_err(|e| format!("cannot read the answer: {e}"))?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Nothing was approved.");
            return Ok(());
        }
    }
    // The daemon compares it with the files again, so a change after the review is refused.
    let request = RequestBody::PluginEnable {
        plugin: id.into(),
        fingerprint: accepted.map_or(fingerprint, str::to_owned),
    };
    print!("{}", one(&ask(runtime, request)?, id)?);
    Ok(())
}
