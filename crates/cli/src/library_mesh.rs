use poimen_sdk::{PoimenClient, library_mesh::*};
use std::path::Path;
use uuid::Uuid;

const HELP: &str = "poimen mesh library bind project/ID ROOT | grant PEER SCOPE read,write,execute,remote-account|off | grants|status PEER SCOPE | discover PEER | pull|push PEER SCOPE | list SCOPE [SEARCH] | open SCOPE REV | restore SCOPE BASE HISTORICAL | diff SCOPE LEFT RIGHT | review SCOPE LEFT RIGHT [FILE] | resolve SCOPE LEFT RIGHT left|right|FILE";

pub(super) fn run(runtime: &Path, args: &[String]) -> Result<(), String> {
    let mut c =
        PoimenClient::connect(&poimen_daemon::socket_path(runtime)).map_err(|e| e.to_string())?;
    let error = |e: poimen_sdk::SdkError| e.to_string();
    let command = match args {
        [op, scope, root] if op == "bind" => Command::Bind {
            scope: Scope::parse(scope)?,
            root: root.clone(),
        },
        [op, peer, scope, flags] if op == "grant" => {
            let mut rights = Rights::default();
            if flags != "off" {
                for flag in flags.split(',') {
                    match flag {
                        "read" => rights.read = true,
                        "write" => rights.write = true,
                        "execute" => rights.execute = true,
                        "remote-account" => rights.remote_account = true,
                        _ => return Err(HELP.into()),
                    }
                }
            }
            Command::Grant {
                peer: peer.clone(),
                scope: Scope::parse(scope)?,
                rights,
            }
        }
        [op, peer, scope] if op == "grants" => Command::Grants {
            peer: peer.clone(),
            scope: Scope::parse(scope)?,
        },
        [op, peer, scope] if op == "status" => Command::Status {
            peer: peer.clone(),
            scope: Scope::parse(scope)?,
        },
        [op, peer] if op == "discover" => {
            let mut after = String::new();
            loop {
                let request = PeerRequest::Discover {
                    after: after.clone(),
                };
                let Answer::Libraries { scopes } = c
                    .library_mesh(Command::Remote {
                        peer: peer.clone(),
                        request,
                    })
                    .map_err(error)?
                else {
                    return Err("unexpected library response".into());
                };
                if scopes.len() > PAGE {
                    return Err("invalid discovery page".into());
                }
                for scope in &scopes {
                    let key = scope.key()?;
                    if key <= after {
                        return Err("invalid discovery cursor".into());
                    }
                    println!("{key}");
                    after = key;
                }
                if scopes.len() < PAGE {
                    return Ok(());
                }
            }
        }
        [op, peer, scope] if op == "pull" || op == "push" => {
            let stats = c
                .sync_library(peer, &Scope::parse(scope)?, op == "push")
                .map_err(error)?;
            println!(
                "{} heads, {} chunks, {} source bytes transferred",
                stats.heads, stats.chunks, stats.bytes
            );
            return Ok(());
        }
        [op, scope, rest @ ..] if op == "list" && rest.len() <= 1 => {
            let query = rest.first().map(|s| s.to_lowercase()).unwrap_or_default();
            for e in c.library_heads(&Scope::parse(scope)?).map_err(error)? {
                if e.revision.name.to_lowercase().contains(&query)
                    || e.revision
                        .tags
                        .iter()
                        .any(|t| t.to_lowercase().contains(&query))
                {
                    println!(
                        "{} {} {} {}",
                        e.revision.pattern,
                        e.id,
                        e.revision.name,
                        if e.revision.deleted {
                            "deleted"
                        } else {
                            "active"
                        }
                    );
                }
            }
            return Ok(());
        }
        [op, scope, id] if op == "open" => {
            let scope = Scope::parse(scope)?;
            let e = c.library_entry(&scope, id).map_err(error)?;
            let source = c.library_source(&scope, &e).map_err(error)?;
            use std::io::Write;
            return std::io::stdout()
                .write_all(&source)
                .map_err(|e| e.to_string());
        }
        [op, scope, base, historical] if op == "restore" => {
            let id = Uuid::now_v7().to_string();
            c.restore_mesh_revision(&Scope::parse(scope)?, base, historical, &id)
                .map_err(error)?;
            println!("{id}");
            return Ok(());
        }
        [op, scope, left, right, choice @ ..]
            if matches!(op.as_str(), "review" | "diff" | "resolve") =>
        {
            let scope = Scope::parse(scope)?;
            let review = Review::load(&mut c, &scope, left, right).map_err(error)?;
            let mut edited = None;
            let side = match (op.as_str(), choice) {
                ("diff", []) => {
                    for line in review.lines() {
                        println!("{line}");
                    }
                    return Ok(());
                }
                ("review", args) if args.len() <= 1 => {
                    let candidate = args
                        .first()
                        .map(|path| read_merge(Path::new(path)))
                        .transpose()?;
                    use poimen_tui::library_conflict::{Choice, review as screen};
                    match screen(&review, candidate.as_ref().map(|(_, text)| text.as_str()))
                        .map_err(|e| e.to_string())?
                    {
                        None => return Ok(()),
                        Some(Choice::Right) => true,
                        Some(Choice::Left) => false,
                        Some(Choice::Merged) => {
                            edited = candidate;
                            false
                        }
                    }
                }
                ("resolve", [flag]) if flag == "left" || flag == "right" => flag == "right",
                ("resolve", [path]) => {
                    edited = Some(read_merge(Path::new(path))?);
                    false
                }
                _ => return Err(HELP.into()),
            };
            let id = Uuid::now_v7().to_string();
            review
                .resolve(
                    &mut c,
                    &scope,
                    side,
                    edited.as_ref().map(|(f, b)| (*f, b.as_bytes())),
                    &id,
                )
                .map_err(error)?;
            println!("{id}");
            return Ok(());
        }
        _ => return Err(HELP.into()),
    };
    let answer = c.library_mesh(command).map_err(error)?;
    println!(
        "{}",
        serde_json::to_string(&answer).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn read_merge(path: &Path) -> Result<(Format, String), String> {
    use std::io::Read;
    let format = match path.extension().and_then(|s| s.to_str()) {
        Some("toml") => Format::Toml,
        Some("json") => Format::Json,
        _ => return Err("expected a reviewed TOML or JSON file".into()),
    };
    let max = poimen_domain::flow::MAX_DOCUMENT_BYTES;
    let mut source = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(max as u64 + 1).read_to_string(&mut source))
        .map_err(|e| e.to_string())?;
    match format {
        Format::Json => poimen_config::patterns::parse_json(source.as_bytes())?,
        Format::Toml => poimen_config::patterns::parse_toml(&source)?,
    };
    Ok((format, source))
}
