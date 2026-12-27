//! Interactive logins use the operator's terminal. Never send credentials to a pane or the daemon.
use crate::layout::{MachineOverlayRow, ViewState};
use poimen_protocol::FleetRowInfo;
use std::net::Ipv6Addr;
use std::path::Path;
use std::process::Command;

pub(crate) const MAX_INPUT: usize = 320;

pub(crate) enum Row<'a> {
    New,
    Host(&'a MachineOverlayRow),
    Peer(&'a FleetRowInfo),
}

pub(crate) fn rows(state: &ViewState) -> impl Iterator<Item = Row<'_>> {
    std::iter::once(Row::New)
        .chain(
            state
                .machine_rows
                .iter()
                .filter(|m| !m.is_local)
                .map(Row::Host),
        )
        .chain(state.fleet.rows.iter().map(Row::Peer))
}

impl Row<'_> {
    pub(crate) fn form(&self) -> Form {
        match self {
            Self::New => Form::default(),
            Self::Host(m) => {
                let user = m.user.as_ref().map(|u| format!("{u}@")).unwrap_or_default();
                let address = if m.address.contains(':') {
                    format!("[{}]", m.address)
                } else {
                    m.address.clone()
                };
                Form {
                    peer: None,
                    input: format!("{user}{address}:{}", m.port),
                }
            }
            Self::Peer(p) => Form {
                peer: Some(p.id.clone()),
                input: String::new(),
            },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Form {
    // Pin the full ID at selection time. Fleet order can change during editing.
    pub peer: Option<String>,
    pub input: String,
}

fn name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

const DEST: &str = "Use [user@]host[:port], an SSH alias or [IPv6]:port.";

fn direct_args(value: &str) -> Result<Vec<String>, &'static str> {
    let mut args = Vec::new();
    let address = match value.split_once('@') {
        Some((user, host)) if name(user) => {
            args.extend(["-l".into(), user.into()]);
            host
        }
        Some(_) => return Err(DEST),
        None => value,
    };
    let (host, port) = if let Some(ip) = address.strip_prefix('[') {
        let (host, suffix) = ip.split_once(']').ok_or(DEST)?;
        host.parse::<Ipv6Addr>().map_err(|_| DEST)?;
        (
            host,
            if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or(DEST)?)
            },
        )
    } else {
        let (host, port) = address
            .split_once(':')
            .map_or((address, None), |(h, p)| (h, Some(p)));
        if !name(host) {
            return Err(DEST);
        }
        (host, port)
    };
    if let Some(port) = port {
        let port = port
            .parse::<std::num::NonZeroU16>()
            .map_err(|_| "Port must be 1-65535.")?;
        args.extend(["-p".into(), port.to_string()]);
    }
    args.extend(["--".into(), host.into()]);
    Ok(args)
}

impl Form {
    pub(crate) fn command(
        &self,
        fleet: &[FleetRowInfo],
        exe: &Path,
        runtime: &Path,
    ) -> Result<Command, &'static str> {
        if self.input.len() > MAX_INPUT {
            return Err("Destination too long.");
        }
        let input = self.input.trim();
        let Some(peer) = &self.peer else {
            let mut cmd = Command::new("ssh");
            cmd.args(direct_args(input)?);
            return Ok(cmd);
        };
        if peer.len() != 64
            || !peer.bytes().all(|b| b.is_ascii_hexdigit())
            || !fleet.iter().any(|row| row.id == *peer)
        {
            return Err("Peer unavailable. Select it again in SSH.");
        }
        // The CLI interprets these two values as grant changes, never as login names.
        if !input.is_empty() && (!name(input) || matches!(input, "on" | "off")) {
            return Err("Enter a username only. The words on and off are reserved.");
        }
        let mut cmd = Command::new(exe);
        if poimen_config::safe_mode() {
            cmd.arg("--safe-mode");
        }
        cmd.arg("--runtime-dir")
            .arg(runtime)
            .args(["mesh", "ssh", peer]);
        if !input.is_empty() {
            cmd.arg(input);
        }
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_have_no_remote_command_or_extra_options() {
        assert_eq!(direct_args("dev").unwrap(), ["--", "dev"]);
        assert_eq!(
            direct_args("ana@box.test:2222").unwrap(),
            ["-l", "ana", "-p", "2222", "--", "box.test"]
        );
        assert_eq!(
            direct_args("[2001:db8::1]:22").unwrap(),
            ["-p", "22", "--", "2001:db8::1"]
        );
        for dest in [
            "",
            "-v",
            "a@-v",
            "a@@b",
            "@box",
            "a:b@host",
            "a b",
            "a;cmd",
            "a\nb",
            "host:",
            "host:0",
            "host:65536",
            "[host]",
            "[::1]x",
            "::1",
        ] {
            assert!(direct_args(dest).is_err(), "{dest}");
        }
    }

    #[test]
    fn peer_login_cannot_mutate_permissions_or_switch_destinations() {
        let peer = "a".repeat(64);
        let fleet = [FleetRowInfo {
            id: peer.clone(),
            state: "online".into(),
            transport: None,
            rtt_ms: None,
            age_secs: None,
            sessions: None,
            mem_total_mib: None,
            mem_available_mib: None,
        }];
        let mut form = Row::Peer(&fleet[0]).form();
        let command = |f: &Form, rows: &[FleetRowInfo]| {
            f.command(rows, Path::new("/bin/poimen"), Path::new("/run/test"))
        };
        for user in ["on", " off ", "-v", "a@b", "a b", "ana\ncmd"] {
            form.input = user.into();
            assert!(command(&form, &fleet).is_err());
        }
        form.input = "ana".into();
        assert!(command(&form, &[]).is_err());
        let cmd = command(&form, &fleet).unwrap();
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.ends_with(&["--runtime-dir", "/run/test", "mesh", "ssh", &peer, "ana"]));
    }
}
