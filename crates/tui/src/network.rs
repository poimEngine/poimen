//! Keyboard and mouse share the same actions. Text entered here never reaches a PTY or command history.
pub(crate) mod ssh;
use crate::layout::ViewState;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{Mesh, mesh::MeshOption};
use poimen_protocol::{PendingJoinInfo, RequestBody, ResponseBody};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Hosts,
    Network,
    Peers,
    /// External installations paired with this host (P59).
    Clients,
    Requests,
    Settings,
    Ssh,
}

pub(crate) const TABS: [Tab; 7] = [
    Tab::Hosts,
    Tab::Network,
    Tab::Peers,
    Tab::Requests,
    Tab::Clients,
    Tab::Settings,
    Tab::Ssh,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Setup,
    Create,
    Join,
    Pair,
    Invite,
    Id,
    Doctor,
    Grants,
    Sidebar,
    Link,
    Relays,
    Port,
    Bind,
    Advertise,
}

use Item::*;
const ACTIONS: &[Item] = &[
    Setup, Create, Join, Pair, Invite, Id, Doctor, Grants, Sidebar,
];
const SETTINGS: &[Item] = &[Link, Relays, Port, Bind, Advertise];

impl Item {
    pub fn label(self) -> &'static str {
        match self {
            Setup => "Link settings",
            Create => "Create network",
            Join => "Join network",
            Pair => "Pair a machine",
            Invite => "Invite by ID",
            Id => "My machine ID",
            Doctor => "Run diagnostics",
            Grants => "View permissions",
            Sidebar => "Remote sidebar",
            Link => "Network link",
            Relays => "Relay URLs",
            Port => "UDP port",
            Bind => "Bind address",
            Advertise => "Advertise",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Setup => "Enable the link, set up direct access or add relays.",
            Create => "Name the network you will manage here.",
            Join => "Paste an invitation from another machine.",
            Pair => "Invite once, then compare codes in Requests.",
            Invite => "Enter the other machine's full ID (64 hex digits).",
            Id => "Show or copy this machine's public ID.",
            Doctor => "Check the link and learn how to fix problems.",
            Grants => "Review access and capacity shared with peers.",
            Sidebar => "Show or hide remote terminals in the sidebar.",
            Link => "Enable or disable the link on the next daemon start.",
            Relays => "Space-separated HTTPS URLs. Leave blank for direct only.",
            Port => "UDP port from 1 to 65535. Leave blank for automatic.",
            Bind => "Local IP, e.g. 10.8.0.1. Blank binds all interfaces.",
            Advertise => "Space-separated IP:port addresses. Blank for automatic.",
        }
    }

    fn value(self, mesh: &Mesh) -> String {
        match self {
            Relays => mesh.relays.join(" "),
            Port => mesh.port.map(|p| p.to_string()).unwrap_or_default(),
            Bind => mesh.bind.clone().unwrap_or_default(),
            Advertise => mesh.advertise.join(" "),
            _ => String::new(),
        }
    }

    pub(crate) fn unavailable(self, view: &View) -> Option<&'static str> {
        match (self, view.role.as_deref()) {
            (Create | Join | Pair | Invite, None) if !view.mesh.enabled => {
                Some("Enable the link in Settings first.")
            }
            (Create | Join | Pair | Invite, None) if view.restart => {
                Some("Restart the daemon to apply changes.")
            }
            (Create | Join | Pair | Invite, None) => Some("Link unavailable. Run diagnostics."),
            (Create | Join, Some("authority" | "member" | "joining")) => {
                Some("Already in a network.")
            }
            (Pair | Invite, Some("none" | "removed")) => Some("Create a network here first."),
            (Pair | Invite, Some("member" | "joining")) => {
                Some("Only the network owner can invite.")
            }
            _ => None,
        }
    }

    pub fn detail(self, state: &ViewState) -> String {
        let mesh = &state.network.mesh;
        let switch = |on| if on { "ON" } else { "OFF" }.to_owned();
        match self {
            Sidebar => format!(
                "{}  |  Show remote terminals",
                switch(!state.remote_tree.hidden)
            ),
            Link => switch(mesh.enabled),
            Relays if mesh.relays.is_empty() => "Direct only".into(),
            Bind if mesh.bind.is_none() => "All interfaces".into(),
            Port | Advertise if self.value(mesh).is_empty() => "Automatic".into(),
            Relays | Port | Bind | Advertise => self.value(mesh),
            _ => self.hint().into(),
        }
    }

    fn submit(self, text: &str) -> Result<Effect, String> {
        let list = || text.split_whitespace().map(str::to_owned).collect();
        Ok(match self {
            Create if text.is_empty() => return Err("Enter a network name.".into()),
            Create => Effect::Request(RequestBody::MeshCreate {
                network_id: text.into(),
            }),
            Join if !text.starts_with("poimen-invite-1:") => {
                return Err("Paste the full poimen-invite-1:... invitation.".into());
            }
            Join => Effect::Request(RequestBody::MeshJoin {
                invitation: text.into(),
                wait_ms: 120_000,
            }),
            Invite if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) => {
                return Err(self.hint().into());
            }
            Invite => Effect::Request(RequestBody::MeshInvite {
                member: text.to_ascii_lowercase(),
            }),
            Port => Effect::Save(MeshOption::Port(if text.is_empty() {
                None
            } else {
                Some(
                    text.parse::<u16>()
                        .ok()
                        .filter(|v| *v != 0)
                        .ok_or_else(|| self.hint().to_owned())?,
                )
            })),
            Bind => Effect::Save(MeshOption::Bind((!text.is_empty()).then(|| text.into()))),
            Relays => Effect::Save(MeshOption::Relays(list())),
            Advertise => Effect::Save(MeshOption::Advertise(list())),
            _ => return Err("Select an editable field.".into()),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum Screen {
    #[default]
    Menu,
    Edit(Item, String),
    Ssh(ssh::Form),
    Switch(bool),
    Remove(String),
    /// Confirm taking a client's access back.
    Revoke(poimen_protocol::clients::Grant),
    Busy(String),
    Report {
        title: String,
        text: String,
        copy: bool,
        scroll: usize,
    },
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub tab: Tab,
    pub(crate) screen: Screen,
    pub(crate) mesh: Mesh,
    pub(crate) status: String,
    /// Live daemon role. An unavailable link is different from the role "none".
    pub role: Option<String>,
    pub(crate) note: String,
    pub(crate) restart: bool,
    /// The clients of this host's workspaces, or why there are none to show.
    pub clients: Vec<poimen_protocol::clients::Grant>,
    pub clients_note: String,
}

impl View {
    pub(crate) fn initial_row(&self) -> usize {
        let first = match self.role.as_deref() {
            Some("none" | "removed") => Create,
            Some("authority") => Pair,
            Some("member") => Id,
            _ => Setup,
        };
        self.items()
            .iter()
            .position(|&i| i == first)
            .unwrap_or_default()
    }

    pub(crate) fn items(&self) -> &'static [Item] {
        match self.tab {
            Tab::Network => ACTIONS,
            Tab::Settings => SETTINGS,
            _ => &[],
        }
    }

    pub(crate) fn report(&mut self, title: &str, text: String, copy: bool) {
        self.screen = Screen::Report {
            title: title.into(),
            text,
            copy,
            scroll: 0,
        };
        self.note.clear();
    }

    /// Insert clipboard text in the active form without interpreting it as keystrokes.
    pub fn paste(&mut self, input: &str) {
        if let Screen::Ssh(form) = &mut self.screen {
            let input = input.trim();
            if input.chars().any(|c| c.is_control() || c.is_whitespace())
                || form.input.len().saturating_add(input.len()) > ssh::MAX_INPUT
            {
                self.note = "Paste one destination or username only.".into();
            } else {
                form.input.push_str(input);
                self.note.clear();
            }
            return;
        }
        if let Screen::Edit(item, value) = &mut self.screen {
            if input.len().saturating_add(value.len()) > 16384 {
                self.note = "Paste too long. No changes made.".into();
                return;
            }
            if matches!(item, Relays | Advertise) {
                let single = input.split_whitespace().collect::<Vec<_>>().join(" ");
                if !value.is_empty() && !value.ends_with(' ') {
                    value.push(' ');
                }
                value.push_str(&single);
                self.note.clear();
                return;
            }
            value.extend(
                input
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(16384usize.saturating_sub(value.len())),
            );
            self.note.clear();
        }
    }
}

pub(crate) fn len(state: &ViewState) -> usize {
    match state.network.tab {
        Tab::Hosts => state.machine_rows.len(),
        Tab::Peers => state.fleet.rows.len(),
        Tab::Clients => state.network.clients.len(),
        Tab::Ssh => ssh::rows(state).count(),
        Tab::Requests => state.pending.len(),
        _ => state.network.items().len(),
    }
}

pub(crate) fn select(state: &mut ViewState, tab: Tab) {
    state.network.tab = tab;
    state.network.note.clear();
    state.network.screen = Screen::Menu;
    state.overlay_selected = state.network.initial_row();
    state.pending_confirm = None;
}

pub enum Effect {
    Handled,
    Pass,
    Request(RequestBody),
    Save(MeshOption),
    Read(&'static str),
    Copy(String),
    Sidebar,
    Answer(String, bool),
    Ssh,
    /// Take back the client grant with this id in that workspace.
    Revoke(String, poimen_protocol::v2::Uuid),
}

/// Shared by Hosts and `mesh pending`. Each line fits the 80-column modal.
pub const PAIRING_SCOPE: &[&str] = &[
    "Membership allows connections and shares member IDs, presence,",
    "session counts and memory. No new grants. Existing grants still apply.",
    "Check each host with poimen mesh grants ID. Use poimen mesh with",
    "grant (reads), terminals (observe/write), ssh (SSH), quota (execution).",
    "revoke ID clears local grants. Membership stays.",
    "remove ID permanently bars this ID as peers receive the updated list.",
];

/// Track the selected request across refreshes, even when earlier rows disappear.
pub fn replace_pending(state: &mut ViewState, pending: Vec<PendingJoinInfo>) {
    if state.network.tab == Tab::Requests {
        let selected = state.pending.get(state.overlay_selected);
        let position = selected.and_then(|old| {
            pending
                .iter()
                .position(|p| p.member == old.member && p.code == old.code)
        });
        if let Some(index) = position {
            state.overlay_selected = index;
        } else {
            state.overlay_selected = state.overlay_selected.min(pending.len().saturating_sub(1));
            if state.pending_confirm.take().is_some() {
                state.network.note = "Request changed or expired. Review again.".into();
            }
        }
    }
    state.pending = pending;
}

fn request_index(state: &ViewState) -> Option<usize> {
    match state.network.tab {
        Tab::Hosts => Some(0),
        Tab::Requests => Some(state.overlay_selected),
        _ => None,
    }
}

/// Interpret a key in the Hosts overlay. The caller executes the resulting action.
pub fn key(state: &mut ViewState, key: KeyEvent) -> Effect {
    use KeyCode::*;
    let code = key.code;
    let row = state.overlay_selected;
    let view = &mut state.network;
    if code == Esc && !matches!(view.screen, Screen::Menu) {
        view.screen = Screen::Menu;
        view.note.clear();
        return Effect::Handled;
    }
    match &mut view.screen {
        Screen::Ssh(form) => {
            view.note.clear();
            match code {
                Enter if key.kind == crossterm::event::KeyEventKind::Press => return Effect::Ssh,
                Backspace => {
                    form.input.pop();
                }
                Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => form.input.clear(),
                Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && form.input.len() < ssh::MAX_INPUT =>
                {
                    form.input.push(c)
                }
                _ => {}
            }
            return Effect::Handled;
        }
        Screen::Edit(item, value) => {
            view.note.clear();
            match code {
                Enter => match item.submit(value.trim()) {
                    Ok(effect) => return effect,
                    Err(message) => view.note = message,
                },
                Backspace => {
                    value.pop();
                }
                Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => value.clear(),
                Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && value.len() < 16384 =>
                {
                    value.push(c)
                }
                _ => {}
            }
            return Effect::Handled;
        }
        Screen::Report {
            text, copy, scroll, ..
        } => {
            match code {
                Char('c') if *copy => return Effect::Copy(text.clone()),
                Up | Char('k') => *scroll = scroll.saturating_sub(1),
                Down | Char('j') => *scroll += 1,
                Char('q') | Enter => {
                    view.screen = Screen::Menu;
                    view.note.clear();
                }
                _ => {}
            }
            return Effect::Handled;
        }
        Screen::Remove(member) => {
            if code == Char('y') && state.fleet.rows.iter().any(|r| r.id == *member) {
                return Effect::Request(RequestBody::MeshRemove {
                    member: member.clone(),
                });
            }
            if code == Char('n') {
                view.screen = Screen::Menu;
            }
            return Effect::Handled;
        }
        Screen::Revoke(grant) => {
            if code == Char('y') {
                return Effect::Revoke(grant.workspace.clone(), grant.id);
            }
            if code == Char('n') {
                view.screen = Screen::Menu;
            }
            return Effect::Handled;
        }
        Screen::Switch(on) => {
            if code == Char('y') {
                return Effect::Save(MeshOption::Enabled(*on));
            }
            if code == Char('n') {
                view.screen = Screen::Menu;
            }
            return Effect::Handled;
        }
        Screen::Busy(_) => return Effect::Handled,
        Screen::Menu => {}
    }
    if matches!(code, Tab | BackTab | Left | Right) {
        let index = TABS.iter().position(|t| *t == view.tab).unwrap();
        let delta = if matches!(code, BackTab | Left) {
            TABS.len() - 1
        } else {
            1
        };
        select(state, TABS[(index + delta) % TABS.len()]);
        return Effect::Handled;
    }
    let tab = view.tab;
    if let Some(index) = request_index(state)
        && let Some(p) = state.pending.get(index)
    {
        match code {
            Char('a') | Enter if code != Enter || tab == self::Tab::Requests => {
                let who = p.selector();
                // The Hosts shortcut must show the same full review as Requests.
                if tab == self::Tab::Hosts {
                    select(state, self::Tab::Requests);
                }
                state.network.note.clear();
                state.pending_confirm = Some(who);
                return Effect::Handled;
            }
            Char('d') => return Effect::Answer(p.selector(), false),
            Char('y') if state.pending_confirm.is_some() => {
                let who = p.selector();
                if state.pending_confirm.take().as_ref() == Some(&who) {
                    return Effect::Answer(who, true);
                }
                return Effect::Handled;
            }
            Char('n') | Esc if state.pending_confirm.take().is_some() => return Effect::Handled,
            _ => {}
        }
    }
    match code {
        Char('m') => return Effect::Sidebar,
        Char('N') => select(state, self::Tab::Network),
        Enter if tab == self::Tab::Ssh => {
            let form = ssh::rows(state).nth(row).map(|row| row.form());
            if let Some(form) = form {
                state.network.note.clear();
                state.network.screen = Screen::Ssh(form);
            }
        }
        Char('s') if tab == self::Tab::Peers => {
            if let Some(peer) = state.fleet.rows.get(row) {
                state.network.note.clear();
                state.network.screen = Screen::Ssh(ssh::Row::Peer(peer).form());
            }
        }
        Char('x') if tab == self::Tab::Peers => {
            if let Some(peer) = state.fleet.rows.get(row) {
                state.network.screen = Screen::Remove(peer.id.clone());
            }
        }
        Char('x') if tab == self::Tab::Clients => {
            if let Some(grant) = state.network.clients.get(row) {
                state.network.note.clear();
                state.network.screen = Screen::Revoke(grant.clone());
            }
        }
        Enter if tab == self::Tab::Clients => {
            if let Some(grant) = state.network.clients.get(row) {
                state
                    .network
                    .report("Client ID", grant.endpoint.clone(), true);
            }
        }
        Enter if tab == self::Tab::Peers => {
            if let Some(peer) = state.fleet.rows.get(row) {
                state.network.report("Machine ID", peer.id.clone(), true);
            }
        }
        Enter if let Some(&item) = state.network.items().get(row) => {
            let view = &mut state.network;
            view.note.clear();
            if let Some(reason) = item.unavailable(view) {
                view.note = reason.into();
                return Effect::Handled;
            }
            view.screen = match item {
                Setup => {
                    select(state, self::Tab::Settings);
                    return Effect::Handled;
                }
                Id => return Effect::Read("id"),
                Doctor => return Effect::Read("doctor"),
                Grants => return Effect::Read("grants"),
                Sidebar => return Effect::Sidebar,
                Pair => return Effect::Request(RequestBody::MeshPair),
                Link => Screen::Switch(!view.mesh.enabled),
                _ => Screen::Edit(item, item.value(&view.mesh)),
            };
        }
        _ => return Effect::Pass,
    }
    Effect::Handled
}

pub(crate) enum Update {
    Code(String),
    Report(&'static str, String, bool),
    Done(String),
}

/// The helper owns the identity. Keep the one-use invitation out of helper arguments.
pub fn pairing_code(invitation: &str) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new(poimen_daemon::find_helper()?)
        .arg("code")
        .arg("--key")
        .arg(poimen_daemon::default_key_path().ok()?)
        .args(["--invitation", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let written = child.stdin.take()?.write_all(invitation.as_bytes());
    let out = child.wait_with_output().ok()?;
    (written.is_ok() && out.status.success())
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn run(
    effect: Effect,
    runtime: &Path,
    exe: &Path,
    tx: &mpsc::Sender<Update>,
) -> Result<Update, String> {
    match effect {
        Effect::Read(command) => {
            // Reuse the CLI's diagnostics and grants presentation, including its suggested fixes.
            let mut cmd = Command::new(exe);
            if poimen_config::safe_mode() {
                cmd.arg("--safe-mode");
            }
            let out = cmd
                .arg("--runtime-dir")
                .arg(runtime)
                .args(["mesh", command])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() {
                text.push('\n');
                text.push_str(String::from_utf8_lossy(&out.stderr).trim());
            }
            let title = match command {
                "id" => Id,
                "doctor" => Doctor,
                _ => Grants,
            };
            Ok(Update::Report(
                title.label(),
                text,
                command == "id" && out.status.success(),
            ))
        }
        Effect::Request(request) => {
            let mut patience = Duration::from_secs(20);
            if let RequestBody::MeshJoin {
                invitation,
                wait_ms,
            } = &request
            {
                if let Some(code) = pairing_code(invitation) {
                    let _ = tx.send(Update::Code(code));
                }
                patience += Duration::from_millis(u64::from(*wait_ms));
            }
            let mut client =
                poimen_sdk::PoimenClient::connect(&poimen_daemon::socket_path(runtime))
                    .map_err(|e| e.to_string())?;
            let reply = client
                .call_until(request, Instant::now() + patience)
                .map_err(|e| e.to_string())?;
            mesh_reply(reply)
        }
        _ => unreachable!(),
    }
}

fn mesh_reply(reply: ResponseBody) -> Result<Update, String> {
    match reply {
        ResponseBody::MeshNetwork {
            invitation: Some(text),
            ..
        } => Ok(Update::Report(
            "One-use invitation | 15 minutes | Share privately",
            text,
            true,
        )),
        ResponseBody::MeshNetwork {
            network_id, role, ..
        } => Ok(Update::Done(format!(
            "Updated {} ({role})",
            network_id.unwrap_or_default()
        ))),
        ResponseBody::Error { message, .. } => Err(message),
        _ => Err("Unexpected network reply.".into()),
    }
}

pub(crate) fn start(effect: Effect, runtime: &Path, exe: &Path) -> Receiver<Update> {
    let (tx, rx) = mpsc::channel();
    let (runtime, exe) = (runtime.to_owned(), exe.to_owned());
    std::thread::spawn(move || {
        let result = run(effect, &runtime, &exe, &tx)
            .unwrap_or_else(|e| Update::Report("Network error", e, false));
        let _ = tx.send(result);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_successful_invitation_reply_offers_a_copy() {
        let reply = |invitation| ResponseBody::MeshNetwork {
            role: "authority".into(),
            network_id: Some("studio".into()),
            epoch: 1,
            authority: None,
            members: vec![],
            invitation,
        };
        let invite = "poimen-invite-1:".to_owned() + &"ab".repeat(900);
        assert!(
            matches!(mesh_reply(reply(Some(invite.clone()))),Ok(Update::Report(_,text,true)) if text==invite)
        );
        assert!(
            matches!(mesh_reply(reply(None)),Ok(Update::Done(message)) if message.contains("studio"))
        );
        let denied = ResponseBody::Error {
            code: poimen_protocol::ErrorCode::InvalidRequest,
            message: "only the owner can invite".into(),
        };
        assert!(matches!(mesh_reply(denied),Err(message) if message.contains("owner")));
        assert!(mesh_reply(ResponseBody::MeshPending { rows: vec![] }).is_err());
    }
}
