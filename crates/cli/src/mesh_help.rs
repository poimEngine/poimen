//! The easy path to the network link: switch it on, generate a relay's configuration, and say in
//! plain words why two machines do not connect. Everything here is plain ASCII.
use poimen_local::interfaces;
use poimen_protocol::FleetRowInfo;
use std::net::IpAddr;

pub const PUBLIC_RELAY_MARK: &str = ".n0.iroh.link";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub what: String,
    /// What to do about it, when there is something to do.
    pub fix: Option<String>,
}

impl Check {
    fn new(level: Level, what: impl Into<String>, fix: Option<&str>) -> Self {
        Self {
            level,
            what: what.into(),
            fix: fix.map(str::to_owned),
        }
    }

    pub fn line(&self) -> String {
        let tag = match self.level {
            Level::Ok => "[ ok ]",
            Level::Warn => "[warn]",
            Level::Fail => "[FAIL]",
        };
        match &self.fix {
            Some(fix) => format!("{tag} {}\n       -> {fix}", self.what),
            None => format!("{tag} {}", self.what),
        }
    }
}

/// What the doctor learns about the running daemon. `None` fields are what it could not learn.
pub struct DaemonView {
    /// The daemon's answer to "what network are you in": role and number of members, or why the
    /// link is not running.
    pub network: Result<(String, usize), String>,
    pub fleet: Vec<FleetRowInfo>,
}

pub struct Inputs<'a> {
    pub helper_found: bool,
    /// The user's `[mesh]` section: whether it is on, relays, and optional direct-mode settings.
    pub enabled: bool,
    pub relays: &'a [String],
    pub port: Option<u16>,
    pub bind: Option<&'a str>,
    pub advertise: &'a [String],
    /// This machine's interface addresses (`poimen_local::interfaces::addresses`).
    pub interfaces: &'a [(String, IpAddr)],
    /// `None` when the daemon cannot be reached.
    pub daemon: Option<DaemonView>,
}

/// Human-readable ASCII summary of direct-mode `[mesh]` settings (VPS public IP / WireGuard).
pub fn direct_summary(bind: Option<&str>, port: Option<u16>, advertise: &[String]) -> String {
    let mut parts = Vec::new();
    if let Some(ip) = bind {
        parts.push(format!("bind={ip}"));
    }
    if let Some(p) = port {
        parts.push(format!("port={p}/udp"));
    }
    if !advertise.is_empty() {
        parts.push(format!("advertise={}", advertise.join(",")));
    }
    parts.join(" ")
}

/// The checks, in the order a person would try them: build, configuration, daemon, network, peers.
pub fn diagnose(i: &Inputs<'_>) -> Vec<Check> {
    let mut out = Vec::new();
    if i.helper_found {
        out.push(Check::new(
            Level::Ok,
            "this build has network support",
            None,
        ));
    } else {
        out.push(Check::new(
            Level::Fail,
            "this build has no network support",
            Some("install a poimen built with the iroh feature (cargo build --features iroh)"),
        ));
        return out;
    }
    if i.enabled {
        out.push(Check::new(
            Level::Ok,
            "the network link is switched on in your configuration",
            None,
        ));
    } else {
        out.push(Check::new(
            Level::Fail,
            "the network link is switched off in your configuration",
            Some("run: poimen mesh enable"),
        ));
    }
    let direct_configured = i.port.is_some() || i.bind.is_some() || !i.advertise.is_empty();
    match i.relays {
        [] if direct_configured => out.push(Check::new(
            Level::Ok,
            format!(
                "direct mode configured without relay ({})",
                direct_summary(i.bind, i.port, i.advertise)
            ),
            None,
        )),
        [] => out.push(Check::new(
            Level::Warn,
            "no relay is configured: only machines that can reach each other directly will connect",
            Some("run: poimen mesh relay --host <your relay host>, then poimen mesh enable --relay https://<host>"),
        )),
        list if list.iter().any(|r| r.contains(PUBLIC_RELAY_MARK)) => out.push(Check::new(
            Level::Warn,
            "a public test relay is configured: it has no service promise and limits traffic",
            Some("run your own relay (poimen mesh relay) for real use"),
        )),
        list => out.push(Check::new(Level::Ok, format!("{} relay(s) configured", list.len()), None)),
    }
    out.push(listen_check(i.bind, i.interfaces));
    let Some(daemon) = &i.daemon else {
        out.push(Check::new(
            Level::Fail,
            "the daemon is not running",
            Some("start it with: poimen tui (or poimen daemon)"),
        ));
        return out;
    };
    out.push(Check::new(Level::Ok, "the daemon is running", None));
    match &daemon.network {
        Err(why) if i.enabled => out.push(Check::new(
            Level::Fail,
            format!("the daemon is running without the link ({why})"),
            Some("restart the daemon: it was started before the link was switched on; your terminals keep running"),
        )),
        Err(_) => {}
        Ok((role, _)) if role == "none" || role == "removed" => out.push(Check::new(
            Level::Warn,
            if role == "removed" {
                "this machine was removed from its network"
            } else {
                "this machine is not in a network yet"
            },
            Some("run: poimen mesh create <name> here, or poimen mesh join <invitation> with an invitation"),
        )),
        Ok((role, members)) => {
            out.push(Check::new(
                Level::Ok,
                format!("in a network as {role} with {members} member(s)"),
                None,
            ));
            if daemon.fleet.is_empty() {
                out.push(Check::new(
                    Level::Warn,
                    "no other machine yet",
                    Some("run: poimen mesh pair here, and give the line it prints to the other machine"),
                ));
            }
            for row in &daemon.fleet {
                out.push(machine_check(row));
            }
        }
    }
    out
}

/// Container and VM bridges are private but local to this machine: no other machine is there.
// ponytail: name heuristic; read /sys/class/net/<name>/bridge or the driver if it misleads.
fn local_bridge(name: &str) -> bool {
    let docker = name
        .strip_prefix("br-")
        .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    docker
        || [
            "docker", "veth", "virbr", "cni", "podman", "lxc", "lxdbr", "incusbr", "vmnet",
            "vboxnet", "cali", "flannel", "kube-", "bridge",
        ]
        .iter()
        .any(|p| name.starts_with(p))
}

fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Where the link listens: `mesh.bind` must be an address of this machine, and a private one keeps
/// the port off the public network. Reachability is never trust: machines still need approval.
fn listen_check(bind: Option<&str>, interfaces: &[(String, IpAddr)]) -> Check {
    let usable: Vec<&(String, IpAddr)> = interfaces
        .iter()
        .filter(|(name, ip)| interfaces::is_private(*ip) && !local_bridge(name))
        .collect();
    let private: Vec<String> = usable
        .iter()
        .map(|(name, ip)| format!("{name} {ip}"))
        .collect();
    let mut names: Vec<&str> = usable.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let choose = (!private.is_empty()).then(|| {
        format!(
            "to listen only there, set bind in [mesh] to one of: {}",
            private.join(", ")
        )
    });
    let Some(bind) = bind else {
        return match choose {
            Some(fix) => Check::new(
                Level::Ok,
                format!("private network interfaces found: {}", names.join(", ")),
                Some(&fix),
            ),
            None => Check::new(
                Level::Ok,
                "no private network interface found (WireGuard, Tailscale or a LAN); nothing changed",
                None,
            ),
        };
    };
    let Ok(ip) = bind.parse::<IpAddr>() else {
        return Check::new(
            Level::Fail,
            format!("mesh.bind {bind:?} is not an IP address"),
            choose.as_deref(),
        );
    };
    let or_choose = |first: &str| match &choose {
        Some(c) => format!("{first}; or {c}"),
        None => first.to_owned(),
    };
    match interfaces.iter().find(|(_, a)| *a == ip) {
        None => Check::new(
            Level::Fail,
            format!(
                "mesh.bind {ip} is not an address of this machine: the link cannot listen there"
            ),
            Some(&or_choose(
                "bring that interface up (for example wg-quick up wg0) and restart the daemon",
            )),
        ),
        Some(_) if ip.is_loopback() => Check::new(
            Level::Fail,
            format!("mesh.bind {ip} is loopback: no other machine can reach it"),
            Some(&or_choose("remove bind from [mesh]")),
        ),
        Some((name, _)) if link_local(ip) => Check::new(
            Level::Fail,
            format!(
                "mesh.bind {ip} on {name} is link-local, which needs a scope and is not supported"
            ),
            Some(&or_choose("remove bind from [mesh]")),
        ),
        Some((name, _)) if local_bridge(name) => Check::new(
            Level::Warn,
            format!(
                "mesh.bind {ip} is on {name}, a bridge local to this machine: other machines cannot reach it"
            ),
            choose.as_deref(),
        ),
        Some((name, _)) if interfaces::is_private(ip) => Check::new(
            Level::Ok,
            format!("the link listens only on {name} {ip}, a private network"),
            None,
        ),
        Some((name, _)) => Check::new(
            Level::Warn,
            format!(
                "mesh.bind {ip} on {name} is public: anyone can reach the port, though machines still need approval"
            ),
            choose.as_deref(),
        ),
    }
}

fn machine_check(r: &FleetRowInfo) -> Check {
    let who = &r.id[..12.min(r.id.len())];
    match (r.state.as_str(), &r.transport) {
        ("online", Some(via)) => Check::new(
            Level::Ok,
            format!(
                "machine {who} is online ({via}{})",
                r.rtt_ms.map_or(String::new(), |v| format!(", {v} ms"))
            ),
            None,
        ),
        ("online", None) => Check::new(
            Level::Warn,
            format!("machine {who} answers but no path is open yet"),
            None,
        ),
        ("unknown", _) if r.age_secs.is_none() => Check::new(
            Level::Warn,
            format!("machine {who} has never been heard from"),
            Some(
                "check that its daemon runs with the link on (poimen mesh doctor there) and that it reaches the relay or this machine",
            ),
        ),
        ("unknown", _) => Check::new(
            Level::Warn,
            format!(
                "machine {who} has been quiet for {} s",
                r.age_secs.unwrap_or(0)
            ),
            Some("it may be off or asleep, or the network between you may be down"),
        ),
        _ => Check::new(
            Level::Warn,
            format!(
                "machine {who} is offline: nothing heard for {} s",
                r.age_secs.unwrap_or(0)
            ),
            Some("if it was retired for good, run: poimen mesh remove <id>"),
        ),
    }
}

/// True when nothing failed.
pub fn healthy(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.level != Level::Fail)
}

/// The configuration of a relay that only this network's machines may use. `members` are the ids
/// to allow; with none, a placeholder shows where they go.
pub fn relay_config(
    host: &str,
    contact: Option<&str>,
    members: &[String],
) -> Result<String, String> {
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && host.contains('.');
    if !host_ok {
        return Err(format!(
            "{host:?} is not a host name (for example relay.example.com)"
        ));
    }
    if let Some(c) = contact
        && (c.len() > 200
            || c.chars()
                .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\\')
            || !c.contains('@'))
    {
        return Err(format!("{c:?} is not an e-mail address"));
    }
    let mut out = String::new();
    out.push_str(
        "# Relay for your poimen network. Run it with:  iroh-relay --config-path relay.toml\n",
    );
    out.push_str(
        "# Install it with:  cargo install iroh-relay --version =1.7.0 --features server\n",
    );
    out.push_str(
        "enable_relay = true\nhttp_bind_addr = \"[::]:80\"\nenable_quic_addr_discovery = true\n\n",
    );
    out.push_str(&format!("[tls]\nhttps_bind_addr = \"[::]:443\"\nquic_bind_addr = \"[::]:7842\"\nhostname = \"{host}\"\ncert_mode = \"LetsEncrypt\"\n"));
    if let Some(c) = contact {
        out.push_str(&format!("contact = \"{c}\"\n"));
    }
    out.push_str("prod_tls = true\ncert_dir = \"/var/lib/iroh-relay\"\n\n");
    out.push_str("# Only your machines may use this relay. Add each new machine's id (poimen mesh id).\n[access]\nallowlist = [\n");
    if members.is_empty() {
        out.push_str("  # \"<64-character id of a machine>\",\n");
    }
    for m in members {
        out.push_str(&format!("  \"{m}\",\n"));
    }
    out.push_str("]\n\n");
    out.push_str("# Open TCP 80 and 443 and UDP 7842 in the firewall of this machine.\n");
    out.push_str(&format!(
        "# Then on each of your machines:  poimen mesh enable --relay https://{host}\n"
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(state: &str, via: Option<&str>, age: Option<u64>) -> FleetRowInfo {
        FleetRowInfo {
            id: "ab".repeat(32),
            state: state.into(),
            transport: via.map(str::to_owned),
            rtt_ms: via.map(|_| 9),
            age_secs: age,
            sessions: None,
            mem_total_mib: None,
            mem_available_mib: None,
        }
    }

    fn run(i: Inputs<'_>) -> Vec<Check> {
        diagnose(&i)
    }

    fn base_inputs<'a>(
        helper_found: bool,
        enabled: bool,
        relays: &'a [String],
        daemon: Option<DaemonView>,
    ) -> Inputs<'a> {
        Inputs {
            helper_found,
            enabled,
            relays,
            port: None,
            bind: None,
            advertise: &[],
            interfaces: &[],
            daemon,
        }
    }

    #[test]
    fn a_build_without_the_network_stops_the_diagnosis_at_once() {
        let checks = run(base_inputs(false, true, &[], None));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Fail);
        assert!(!healthy(&checks));
    }

    #[test]
    fn each_missing_step_says_what_to_run() {
        // Switched off: the fix is the next command.
        let off = run(base_inputs(true, false, &[], None));
        assert!(
            off.iter()
                .any(|c| c.level == Level::Fail
                    && c.fix.as_deref() == Some("run: poimen mesh enable"))
        );
        // No daemon.
        assert!(off.iter().any(|c| c.what == "the daemon is not running"));
        // Switched on after the daemon started: tell the person to restart it.
        let stale = run(base_inputs(
            true,
            true,
            &["https://relay.example.com".into()],
            Some(DaemonView {
                network: Err("the network link is off".into()),
                fleet: vec![],
            }),
        ));
        let fail = stale.iter().find(|c| c.level == Level::Fail).unwrap();
        assert!(fail.fix.as_deref().unwrap().contains("restart the daemon"));
        // Linked but in no network yet.
        let alone = run(base_inputs(
            true,
            true,
            &["https://relay.example.com".into()],
            Some(DaemonView {
                network: Ok(("none".into(), 0)),
                fleet: vec![],
            }),
        ));
        assert!(
            alone
                .iter()
                .any(|c| c.level == Level::Warn && c.what.contains("not in a network"))
        );
        assert!(healthy(&alone));
    }

    fn nic(name: &str, ip: &str) -> (String, IpAddr) {
        (name.into(), ip.parse().unwrap())
    }

    #[test]
    fn the_listen_address_is_judged_against_this_machines_interfaces() {
        let lan = [
            nic("lo", "127.0.0.1"),
            nic("eth0", "203.0.113.7"),
            nic("wg0", "10.8.0.1"),
            nic("docker0", "172.17.0.1"),
        ];
        // Nothing chosen: the private interfaces are offered, and loopback and public ones are not.
        let offer = listen_check(None, &lan);
        assert_eq!(offer.level, Level::Ok);
        assert!(
            offer.what.ends_with("found: wg0")
                && !offer.what.contains("eth0")
                && !offer.what.contains("lo ")
        );
        assert!(
            offer
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("bind") && f.contains("wg0 10.8.0.1"))
        );
        // A container bridge is local to this machine, not a network to other machines.
        assert!(!offer.what.contains("docker0") && !offer.fix.unwrap().contains("docker0"));
        // No private network: say so and change nothing.
        let none = listen_check(None, &[nic("lo", "127.0.0.1"), nic("eth0", "203.0.113.7")]);
        assert_eq!(none.level, Level::Ok);
        assert!(none.what.contains("no private network interface") && none.fix.is_none());
        // A private bind is fine, a public one is a warning, and an address elsewhere fails.
        assert_eq!(listen_check(Some("10.8.0.1"), &lan).level, Level::Ok);
        let public = listen_check(Some("203.0.113.7"), &lan);
        assert_eq!(public.level, Level::Warn);
        assert!(
            public
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("wg0 10.8.0.1"))
        );
        let gone = listen_check(Some("10.9.0.1"), &lan);
        assert_eq!(gone.level, Level::Fail);
        assert_eq!(listen_check(Some("wg0"), &lan).level, Level::Fail);
        // The absent case leads with bringing the interface up, not with moving off the VPN.
        assert!(
            gone.fix
                .as_deref()
                .is_some_and(|f| f.starts_with("bring that interface up"))
        );
        // Loopback, link-local and a container bridge are not networks to other machines.
        let more = [
            nic("lo", "127.0.0.1"),
            nic("wlo1", "fe80::1"),
            nic("docker0", "172.17.0.1"),
            nic("br-lan", "192.168.8.1"),
        ];
        assert_eq!(listen_check(Some("127.0.0.1"), &more).level, Level::Fail);
        assert_eq!(listen_check(Some("fe80::1"), &more).level, Level::Fail);
        assert_eq!(listen_check(Some("172.17.0.1"), &more).level, Level::Warn);
        // A real LAN bridge named br-lan is not mistaken for a Docker one.
        assert_eq!(listen_check(Some("192.168.8.1"), &more).level, Level::Ok);
        assert!(local_bridge("br-21c27f41f7f5") && !local_bridge("br-lan"));
        // An interface with IPv4 and IPv6 is named once, wherever its entries fall.
        let both = [
            nic("wg0", "10.8.0.1"),
            nic("wlo1", "192.168.1.5"),
            nic("wg0", "fd00::1"),
        ];
        assert!(listen_check(None, &both).what.ends_with("found: wg0, wlo1"));
        // A Tailscale address counts as private.
        assert_eq!(
            listen_check(Some("100.101.1.2"), &[nic("tailscale0", "100.101.1.2")]).level,
            Level::Ok
        );
    }

    #[test]
    fn relays_are_judged_as_policy_says() {
        let none = run(base_inputs(true, true, &[], None));
        assert!(
            none.iter()
                .any(|c| c.level == Level::Warn && c.what.contains("no relay"))
        );
        // Direct mode (VPS fixed port or WireGuard bind/advertise) without relay is reported OK.
        let direct = run(Inputs {
            helper_found: true,
            enabled: true,
            relays: &[],
            port: Some(7845),
            bind: Some("10.8.0.1"),
            advertise: &[],
            interfaces: &[],
            daemon: None,
        });
        assert!(direct.iter().any(|c| c.level == Level::Ok
            && c.what.contains("direct mode")
            && c.what.contains("bind=10.8.0.1")
            && c.what.contains("port=7845/udp")));
        let public = run(base_inputs(
            true,
            true,
            &["https://use1-1.relay.n0.iroh.link./".into()],
            None,
        ));
        assert!(
            public
                .iter()
                .any(|c| c.level == Level::Warn && c.what.contains("public test relay"))
        );
        let own = run(base_inputs(
            true,
            true,
            &["https://r.example.com".into()],
            None,
        ));
        assert!(
            own.iter()
                .any(|c| c.level == Level::Ok && c.what.contains("1 relay"))
        );
    }

    #[test]
    fn every_machine_state_has_its_own_explanation() {
        let base = |fleet| {
            run(base_inputs(
                true,
                true,
                &["https://relay.example.com".into()],
                Some(DaemonView {
                    network: Ok(("authority".into(), 2)),
                    fleet,
                }),
            ))
        };
        let text = |rows: Vec<FleetRowInfo>| {
            base(rows)
                .iter()
                .map(Check::line)
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            text(vec![row("online", Some("direct"), Some(3))]).contains("is online (direct, 9 ms)")
        );
        assert!(text(vec![row("online", None, Some(3))]).contains("no path is open yet"));
        assert!(text(vec![row("unknown", None, None)]).contains("never been heard from"));
        assert!(text(vec![row("unknown", Some("relay"), Some(80))]).contains("quiet for 80 s"));
        let gone = text(vec![row("offline", None, Some(900))]);
        assert!(
            gone.contains("offline: nothing heard for 900 s")
                && gone.contains("poimen mesh remove")
        );
        assert!(text(vec![]).contains("no other machine yet"));
        // Nothing here is a failure: a quiet machine is a warning, not a broken setup.
        assert!(healthy(&base(vec![row("offline", None, Some(900))])));
    }

    #[test]
    fn the_report_is_plain_ascii() {
        let rows = vec![
            row("unknown", None, None),
            row("offline", None, Some(900)),
            row("online", Some("relay"), Some(1)),
        ];
        let checks = run(base_inputs(
            true,
            false,
            &[],
            Some(DaemonView {
                network: Ok(("member".into(), 3)),
                fleet: rows,
            }),
        ));
        for c in &checks {
            for l in c.line().lines() {
                assert!(l.is_ascii(), "{l}");
            }
        }
    }

    #[test]
    fn a_relay_configuration_is_generated_for_your_machines_only() {
        let ids = vec!["a".repeat(64), "b".repeat(64)];
        let text = relay_config("relay.example.com", Some("me@example.com"), &ids).unwrap();
        let parsed: toml::Table = toml::from_str(&text).expect("the generated file is TOML");
        assert_eq!(
            parsed["tls"]["hostname"].as_str(),
            Some("relay.example.com")
        );
        assert_eq!(parsed["tls"]["cert_mode"].as_str(), Some("LetsEncrypt"));
        assert_eq!(parsed["tls"]["contact"].as_str(), Some("me@example.com"));
        let allowed: Vec<&str> = parsed["access"]["allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(allowed, vec![ids[0].as_str(), ids[1].as_str()]);
        // Without members there is a placeholder, still valid TOML, and an empty allowlist.
        let empty = relay_config("relay.example.com", None, &[]).unwrap();
        let parsed: toml::Table = toml::from_str(&empty).unwrap();
        assert!(parsed["access"]["allowlist"].as_array().unwrap().is_empty());
        assert!(parsed["tls"].get("contact").is_none());
        // Hosts and addresses that could break the file are refused.
        for host in [
            "",
            "nodot",
            "a b.example.com",
            "x\\",
            "ex\"ample.com",
            "-.example.com ",
            "a..b.com",
        ] {
            assert!(relay_config(host, None, &[]).is_err(), "{host:?}");
        }
        for contact in ["no-at", "a b@c.d", "me\"@x.y", "me@x.y\nz"] {
            assert!(
                relay_config("relay.example.com", Some(contact), &[]).is_err(),
                "{contact:?}"
            );
        }
    }
}
