//! Private WireGuard Remote Machines (`12-remote-machines-contract.md`) and reusable multi-role
//! Orchestration Patterns (`11-orchestration-canvas-contract.md §8`).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

/// Topology role of a WireGuard peer in Poimen's private hub-and-spoke VPN mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MachineRole {
    Hub,
    #[default]
    Spoke,
}

impl MachineRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Spoke => "spoke",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "hub" => Some(Self::Hub),
            "spoke" => Some(Self::Spoke),
            _ => None,
        }
    }
}

/// Reachability presence reported in `Hosts` modal (`00 §3` & `09 §2`: always text-labeled, never color-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachinePresence {
    Online,
    Offline,
    Unknown,
}

impl MachinePresence {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Online => "[online]",
            Self::Offline => "[offline]",
            Self::Unknown => "[unknown]",
        }
    }
}

/// One remote Poimen engine reachable strictly over the user's private WireGuard network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSpec {
    pub name: String,
    /// Private WireGuard / RFC1918 / CGNAT / ULA / loopback IP address (public IPs are rejected).
    pub address: String,
    pub port: u16,
    pub role: MachineRole,
    pub user: Option<String>,
    pub wireguard_iface: Option<String>,
    pub remote_poimen_bin: Option<String>,
}

/// Validate that `addr` is a private WireGuard / RFC1918 / CGNAT (`100.64.0.0/10`) / IPv6 ULA
/// (`fc00::/7`) or loopback IP address. Public IPs and unvalidated hostnames are rejected so
/// Poimen never binds or targets public internet endpoints directly.
pub fn validate_private_wireguard_address(addr: &str) -> Result<IpAddr, String> {
    let trimmed = addr.trim();
    let ip: IpAddr = trimmed.parse().map_err(|_| {
        format!(
            "invalid machine address {addr:?}; expected a private WireGuard IP (e.g. 10.x.x.x, 100.64.x.x, 192.168.x.x, fd00::/8)"
        )
    })?;
    if is_private_vpn_ip(ip) {
        Ok(ip)
    } else {
        Err(format!(
            "public address {addr:?} is rejected; Poimen server interconnection requires a private WireGuard/VPN IP (10/8, 100.64/10, 172.16/12, 192.168/16, fc00::/7, or loopback)"
        ))
    }
}

pub fn is_private_vpn_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

fn is_private_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_private() || v4.is_loopback() || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT (WireGuard / Tailscale)
}

fn is_private_v6(v6: Ipv6Addr) -> bool {
    v6.is_loopback() || (v6.segments()[0] & 0xfe00 == 0xfc00) // RFC 4193 ULA (fc00::/7)
}

/// Fast non-blocking-style TCP probe (capped at `timeout_ms`) to report honest `[online]` / `[offline]`.
pub fn probe_machine_presence(spec: &MachineSpec, timeout_ms: u64) -> MachinePresence {
    let Ok(ip) = spec.address.parse::<IpAddr>() else {
        return MachinePresence::Unknown;
    };
    let sock = SocketAddr::new(ip, spec.port);
    match TcpStream::connect_timeout(&sock, Duration::from_millis(timeout_ms)) {
        Ok(_) => MachinePresence::Online,
        Err(_) => MachinePresence::Offline,
    }
}

/// One step in a reusable multi-role Pattern (`11 §8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternStep {
    pub role: String,
    pub task_hint: Option<String>,
}

/// Reusable multi-role team template (`11 §8` Patterns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternSpec {
    pub name: String,
    pub description: String,
    pub steps: Vec<PatternStep>,
    pub builtin: bool,
}

/// Built-in reusable multi-role Patterns shipped out of the box (`feature-flow`, `bugfix-fast`, `audit-hardening`).
pub fn builtin_patterns() -> BTreeMap<String, PatternSpec> {
    let step = |role: &str, hint: &str| PatternStep {
        role: role.to_string(),
        task_hint: Some(hint.to_string()),
    };
    let mut map = BTreeMap::new();
    for p in [
        PatternSpec {
            name: "feature-flow".into(),
            description: "Plan, implement in isolated worktree, cross-review, and verify tests."
                .into(),
            steps: vec![
                step(
                    "brain",
                    "Break task into verifiable subtasks and coordinate",
                ),
                step("coder", "Implement changes in isolated git worktree"),
                step(
                    "reviewer",
                    "Independent cross-vendor code and security review",
                ),
                step("tester", "Add regression tests and verify full suite"),
            ],
            builtin: true,
        },
        PatternSpec {
            name: "bugfix-fast".into(),
            description: "Focused worktree fix paired with deterministic regression testing."
                .into(),
            steps: vec![
                step("coder", "Isolate root cause and apply minimal fix"),
                step("tester", "Reproduce failure and verify regression test"),
            ],
            builtin: true,
        },
        PatternSpec {
            name: "audit-hardening".into(),
            description:
                "Read-only architecture & security audit followed by documentation updates.".into(),
            steps: vec![
                step(
                    "architect",
                    "Review module boundaries and protocol contracts",
                ),
                step(
                    "auditor",
                    "Read-only security, permissions, and secrets audit",
                ),
                step("docs", "Update user manuals and schema documentation"),
            ],
            builtin: true,
        },
    ] {
        map.insert(p.name.clone(), p);
    }
    map
}

/// Render an indented ASCII delegation tree for `pattern` (`09 §3` Orchestration Canvas TUI parity).
pub fn render_pattern_ascii_tree(pattern: &PatternSpec) -> Vec<String> {
    let mut lines = vec![
        format!("Pattern: {} ({} steps)", pattern.name, pattern.steps.len()),
        format!("  {}", pattern.description),
        "  [Input: Task]".to_string(),
    ];
    for (idx, st) in pattern.steps.iter().enumerate() {
        let branch = if idx + 1 == pattern.steps.len() {
            "  `-->"
        } else {
            "  |-->"
        };
        let hint = st
            .task_hint
            .as_deref()
            .map(|h| format!(" — {h}"))
            .unwrap_or_default();
        lines.push(format!("{branch} [{}]{hint}", st.role));
    }
    lines.push("  `--> [Output: Verified PR / Summary]".to_string());
    lines
}
