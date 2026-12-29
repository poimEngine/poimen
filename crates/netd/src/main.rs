//! Network helper. External clients use a separate listener (clients),
//! an invitation over stdin (client-pair), a subscription (client-watch) or
//! one operation over stdin (client-call).
//! The mesh uses the following modes.
//!
//! - `run`: serve the daemon over standard input, which the daemon made a socket for us (what the
//!   daemon starts; nothing else needs it).
//! - `id --key FILE`: print this machine's id, creating the key (mode 0600) if it is new.
//! - `code --key FILE --invitation LINE`: print the pairing code this machine shows for an open
//!   invitation, to compare with the one the authority shows. Use - to read the line from stdin.
use poimen_netd::{mesh, net};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("clients") if args.len() >= 4 => std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map(UnixStream::from)
            .and_then(|socket| poimen_netd::clients::host(socket, &args[1..]))
            .map_err(|_| "client listener unavailable".to_string()),
        Some("client-pair") if args.len() == 5 => {
            poimen_netd::clients::connect(&args[1..], poimen_netd::clients::Mode::Pair)
        }
        Some("client-watch") if args.len() == 6 => {
            poimen_netd::clients::connect(&args[1..], poimen_netd::clients::Mode::Watch(&args[5]))
        }
        Some("client-terminal") if args.len() == 6 => poimen_netd::clients::connect(
            &args[1..],
            poimen_netd::clients::Mode::Terminal(&args[5]),
        ),
        Some("client-call") if args.len() == 6 => {
            poimen_netd::clients::connect(&args[1..], poimen_netd::clients::Mode::Call(&args[5]))
        }
        Some("run") => std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map(UnixStream::from)
            .and_then(poimen_netd::server::run)
            .map_err(|e| e.to_string()),
        Some("id") => flag(&args, "--key")
            .ok_or_else(|| "usage: poimen-net id --key FILE".to_string())
            .and_then(|key| mesh::identity(Path::new(&key)).map_err(|e| e.to_string()))
            .map(|id| println!("{id}")),
        Some("code") => match (flag(&args, "--key"), flag(&args, "--invitation")) {
            (Some(key), Some(line)) => mesh::identity(Path::new(&key))
                .map_err(|e| e.to_string())
                .and_then(|me| {
                    let line = if line == "-" {
                        use std::io::Read;
                        let mut input = String::new();
                        std::io::stdin()
                            .take(16384)
                            .read_to_string(&mut input)
                            .map_err(|e| e.to_string())?;
                        input
                    } else {
                        line
                    };
                    let inv = net::membership::Invitation::decode(&line)
                        .filter(|i| i.is_open())
                        .ok_or_else(|| "not an open invitation".to_string())?;
                    Ok(net::membership::pairing_code(
                        &inv.token,
                        &inv.authority,
                        &me,
                    ))
                })
                .map(|code| println!("{code}")),
            _ => Err("usage: poimen-net code --key FILE --invitation LINE".into()),
        },
        _ => {
            Err("usage: poimen-net run | id --key FILE | code --key FILE --invitation LINE".into())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("poimen-net: {e}");
            ExitCode::FAILURE
        }
    }
}
