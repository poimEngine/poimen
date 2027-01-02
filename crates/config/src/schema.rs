//! Schema version 1. The `raw` module holds the serde shapes; callers only see validated values.

use crate::limits::MAX_HISTORY_BYTES;
use crate::machines_patterns::{
    MachineRole, MachineSpec, PatternSpec, PatternStep, builtin_patterns,
    validate_private_wireguard_address,
};
use crate::roles::{
    PermissionCeiling, RoleResourceTier, RoleSpec, VendorSkillsMode, VendorSpec, builtin_roles,
    builtin_vendors,
};
use crate::skills::{SkillsConfig, validate_slug};
use crate::{ValidationLimits, ValidationMode};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const SCHEMA_VERSION: u32 = 1;

const MAX_SCROLLBACK_LINES: u32 = 1_000_000;
const MAX_PASTE_BYTES: u32 = 16 * 1024 * 1024;
const MAX_CONCURRENT_SESSIONS: u32 = 256;
const MAX_THREADS_QUOTA_MIB: u32 = 1024 * 1024;
const MIN_SIDEBAR_WIDTH: u16 = 16;
const MAX_SIDEBAR_WIDTH: u16 = 60;
const MAX_MESH_RELAYS: usize = 8;
const MAX_MESH_PEERS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub session: Session,
    pub validation: ValidationMode,
    pub agents: Agents,
    pub terminal: Terminal,
    pub shell_profiles: BTreeMap<String, ShellProfile>,
    pub tui: TuiConfig,
    pub theme: ThemeConfig,
    pub keymap: KeymapConfig,
    pub vendors: BTreeMap<String, VendorSpec>,
    pub roles: BTreeMap<String, RoleSpec>,
    pub skills: SkillsConfig,
    pub machines: BTreeMap<String, MachineSpec>,
    pub patterns: BTreeMap<String, PatternSpec>,
    pub mesh: Mesh,
    pub threads: Threads,
    /// Plugins the user file asks to turn on, by id; absent means off. User TOML only.
    /// This is a preference, not an approval: see [`crate::plugins`].
    pub plugins: BTreeMap<String, bool>,
    /// User-scoped bounded autonomy policies (`[autonomy.<id>]`, P25 / #171). User TOML only.
    pub autonomy: BTreeMap<String, crate::policy::AutonomyPolicy>,
    /// Worktree lifecycle scripts (`[worktree]`, P70 / #343). Repository scripts require explicit
    /// operator approval by SHA-256 fingerprint before execution.
    pub worktree: crate::worktree::WorktreeConfig,
    pub flow: crate::FlowLimits,
}

/// Link to other machines (ADR-0017). Off by default; user scope only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mesh {
    /// Separate listener for external clients. Never inferred from mesh.enabled.
    pub client_bind: Option<String>,
    pub enabled: bool,
    /// Relay URLs (`https://...`). Empty means no relay: only direct addresses work.
    pub relays: Vec<String>,
    /// Peer ids (64 hex characters) allowed to connect. Empty admits nobody.
    pub allowed: Vec<String>,
    /// Port of this machine's `sshd` on loopback, which peers with the SSH grant may tunnel to.
    /// None: the tunnel is off. Never chosen by a peer.
    pub ssh_port: Option<u16>,
    /// A PEM file with the certificate authority (or the certificate) of a relay of your own, trusted
    /// for relays on top of the usual public authorities. Absolute path. None: only the usual ones.
    pub relay_ca: Option<String>,
    /// Fixed UDP port for `poimen-net` (`1..=65535`). None picks a free port on each start.
    pub port: Option<u16>,
    /// Specific local IPv4/IPv6 address to bind (for example a WireGuard `wg0` IP like `10.8.0.1`).
    /// None binds all interfaces.
    pub bind: Option<String>,
    /// Explicit direct `IP:port` endpoints advertised in invitations and route announcements (for
    /// example a VPS public IP behind 1:1 NAT or a WireGuard address). Empty advertises bound sockets.
    pub advertise: Vec<String>,
}

/// Conversations with agents. User scope only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Threads {
    /// What all of them can take on disk, 1..=1_048_576 MiB.
    pub quota_mib: u32,
    /// The most that any of them can do, whatever its role and its mode.
    pub permission_ceiling: PermissionCeiling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub default_shell_profile: Option<String>,
    /// Sessions that may run at once, 1..=256.
    pub max_concurrent: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agents {
    pub default_provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    /// Lines kept per terminal, 0..=1_000_000 (also accepted as `history_lines`).
    pub scrollback_lines: u32,
    /// Optional inline-cell byte limit for retained history, 1..=67_108_864.
    pub history_bytes: Option<u64>,
    /// Largest single paste in bytes, 1..=16_777_216.
    pub max_paste_bytes: u32,
    /// Require confirmation before pasting multi-line payloads.
    pub confirm_multiline_paste: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellProfile {
    pub program: String,
    /// Passed to the program one by one; never joined into a shell string.
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderStyle {
    #[default]
    Rounded,
    Plain,
    Ascii,
}

impl BorderStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            BorderStyle::Rounded => "rounded",
            BorderStyle::Plain => "plain",
            BorderStyle::Ascii => "ascii",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "rounded" => Some(BorderStyle::Rounded),
            "plain" => Some(BorderStyle::Plain),
            "ascii" => Some(BorderStyle::Ascii),
            _ => None,
        }
    }
}

/// Saved workspace shell layout preset (`14 §7`, `#649`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutPreset {
    /// Balanced workspace: sidebar open, responsive tab bar (>= 120 cols), global footer.
    #[default]
    Standard,
    /// Distraction-free Main View: sidebar collapsed, tab bar hidden.
    Focus,
    /// Multi-panel desktop width: wider sidebar, tab bar shown, Session Summary ready to dock.
    Wide,
    /// Code-review cadence: compact sidebar + footer ready for Diff/Review overlays.
    Review,
}

impl LayoutPreset {
    pub const ALL: &'static [Self] = &[Self::Standard, Self::Focus, Self::Wide, Self::Review];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Focus => "focus",
            Self::Wide => "wide",
            Self::Review => "review",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Focus => "Focus (Full Main)",
            Self::Wide => "Wide (Docked Summary)",
            Self::Review => "Review (Diff-First)",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" | "default" => Some(Self::Standard),
            "focus" | "zen" | "full-main" => Some(Self::Focus),
            "wide" | "desktop" => Some(Self::Wide),
            "review" | "diff" => Some(Self::Review),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Standard => Self::Focus,
            Self::Focus => Self::Wide,
            Self::Wide => Self::Review,
            Self::Review => Self::Standard,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiConfig {
    pub sidebar_open: bool,
    /// Fixed sidebar width in columns (16..=60), or `None` for responsive auto width.
    pub sidebar_width: Option<u16>,
    pub border_style: BorderStyle,
    pub ascii_only: bool,
    pub show_top_bar: bool,
    /// Optional Main View tab strip (`14 §2`): `None` = auto (hidden below 120 cols for 2-row
    /// chrome on 80×24, shown at >= 120 cols), `Some(true)` = always show, `Some(false)` = hide.
    pub show_tab_bar: Option<bool>,
    pub show_footer: bool,
    /// Enable clickable mouse support in the TUI (panes, sidebar sessions, action buttons, and
    /// forwarding to inner apps that request mouse reporting).
    pub mouse: bool,
    /// Send a terminal notification (OSC 9) when an agent you are not looking at starts waiting.
    pub attention_notify: bool,
    /// Active workspace layout preset (`14 §7`).
    pub layout_preset: LayoutPreset,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            sidebar_width: None,
            border_style: BorderStyle::Rounded,
            ascii_only: false,
            show_top_bar: true,
            show_tab_bar: None,
            show_footer: true,
            mouse: true,
            attention_notify: true,
            layout_preset: LayoutPreset::Standard,
        }
    }
}

/// Terminal color depth override (`07.31`: TrueColor, 256-color, 16-color ANSI, or auto-detect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorDepth {
    #[default]
    Auto,
    TrueColor,
    Ansi256,
    Ansi16,
}

impl ColorDepth {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::TrueColor, Self::Ansi256, Self::Ansi16];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::TrueColor => "truecolor",
            Self::Ansi256 => "256",
            Self::Ansi16 => "16",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto (detect)",
            Self::TrueColor => "TrueColor (24-bit)",
            Self::Ansi256 => "256 Colors",
            Self::Ansi16 => "16 Colors (ANSI)",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "truecolor" | "24bit" | "rgb" => Some(Self::TrueColor),
            "256" | "ansi256" | "xterm256" => Some(Self::Ansi256),
            "16" | "ansi16" | "ansi" => Some(Self::Ansi16),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::TrueColor,
            Self::TrueColor => Self::Ansi256,
            Self::Ansi256 => Self::Ansi16,
            Self::Ansi16 => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreset {
    #[default]
    Dark,
    Light,
    CatppuccinMocha,
    CatppuccinLatte,
    Ansi,
}

impl ThemePreset {
    pub const ALL: &'static [Self] = &[
        Self::Dark,
        Self::Light,
        Self::CatppuccinMocha,
        Self::CatppuccinLatte,
        Self::Ansi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemePreset::Dark => "dark",
            ThemePreset::Light => "light",
            ThemePreset::CatppuccinMocha => "catppuccin-mocha",
            ThemePreset::CatppuccinLatte => "catppuccin-latte",
            ThemePreset::Ansi => "ansi",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            ThemePreset::Dark => "Poimen Dark (Aquamarine)",
            ThemePreset::Light => "Poimen Light (4.5:1)",
            ThemePreset::CatppuccinMocha => "Catppuccin Mocha",
            ThemePreset::CatppuccinLatte => "Catppuccin Latte (4.5:1)",
            ThemePreset::Ansi => "ANSI 16-Color",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" | "poimen-dark" | "aquamarine" => Some(ThemePreset::Dark),
            "light" | "poimen-light" => Some(ThemePreset::Light),
            "catppuccin-mocha" | "mocha" => Some(ThemePreset::CatppuccinMocha),
            "catppuccin-latte" | "latte" => Some(ThemePreset::CatppuccinLatte),
            "ansi" | "16" => Some(ThemePreset::Ansi),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            ThemePreset::Dark => ThemePreset::Light,
            ThemePreset::Light => ThemePreset::CatppuccinMocha,
            ThemePreset::CatppuccinMocha => ThemePreset::CatppuccinLatte,
            ThemePreset::CatppuccinLatte => ThemePreset::Ansi,
            ThemePreset::Ansi => ThemePreset::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub fn parse_hex(s: &str) -> Option<Self> {
        let hex = s.strip_prefix('#')?;
        if hex.len() != 6 || !hex.is_ascii() {
            return None;
        }
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some(Self { r, g, b })
    }
}

impl fmt::Display for RgbColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThemeConfig {
    pub preset: ThemePreset,
    pub color_depth: ColorDepth,
    pub bar_bg: Option<RgbColor>,
    pub bar_fg: Option<RgbColor>,
    pub accent_pty: Option<RgbColor>,
    pub accent_nav: Option<RgbColor>,
    pub accent_prefix: Option<RgbColor>,
    pub border_inactive: Option<RgbColor>,
    pub selection_bg: Option<RgbColor>,
    pub selection_fg: Option<RgbColor>,
}

/// Keyboard shortcut preset profile (`10 §2.4` & `07.9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeymapProfile {
    #[default]
    Default,
    VimK9s,
}

impl KeymapProfile {
    pub const ALL: &'static [Self] = &[Self::Default, Self::VimK9s];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::VimK9s => "vim-k9s",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Default => "Default (Standard + Hints)",
            Self::VimK9s => "Vim / K9s / Ranger Pro",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" | "standard" => Some(Self::Default),
            "vim-k9s" | "vim" | "k9s" | "ranger" => Some(Self::VimK9s),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::VimK9s,
            Self::VimK9s => Self::Default,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapConfig {
    /// Shortcut profile (`10 §2.4`: `"default"` or `"vim-k9s"`).
    pub profile: KeymapProfile,
    /// Prefix key in PTY mode (e.g. `"ctrl-b"`, `"ctrl-a"`, `"ctrl-space"`). Never `"ctrl-c"`.
    pub prefix: String,
    pub new_session: String,
    pub detach: String,
    pub toggle_sidebar: String,
    pub focus_nav: String,
    pub next_session: String,
    pub prev_session: String,
    pub stop_session: String,
    pub reload_config: String,
    pub split_vertical: String,
    pub split_horizontal: String,
    pub next_pane: String,
    pub zoom_pane: String,
}

impl Default for KeymapConfig {
    fn default() -> Self {
        Self {
            profile: KeymapProfile::Default,
            prefix: "ctrl-b".to_string(),
            new_session: "n".to_string(),
            detach: "d".to_string(),
            toggle_sidebar: "b".to_string(),
            focus_nav: "tab".to_string(),
            next_session: "j".to_string(),
            prev_session: "k".to_string(),
            stop_session: "x".to_string(),
            reload_config: "r".to_string(),
            split_vertical: "v".to_string(),
            split_horizontal: "s".to_string(),
            next_pane: "o".to_string(),
            zoom_pane: "z".to_string(),
        }
    }
}

impl KeymapConfig {
    pub fn validate(&self, file: &str) -> Result<(), ConfigError> {
        let err = |key: &str, message: String| ConfigError {
            file: file.to_owned(),
            key: Some(key.to_owned()),
            message,
        };
        if !is_valid_prefix(&self.prefix) {
            return Err(err(
                "keymap.prefix",
                format!(
                    "invalid prefix {:?}; expected \"ctrl-<a-z>\" (except ctrl-c) or \"ctrl-space\"",
                    self.prefix
                ),
            ));
        }
        let bindings = [
            ("keymap.new_session", &self.new_session),
            ("keymap.detach", &self.detach),
            ("keymap.toggle_sidebar", &self.toggle_sidebar),
            ("keymap.focus_nav", &self.focus_nav),
            ("keymap.next_session", &self.next_session),
            ("keymap.prev_session", &self.prev_session),
            ("keymap.stop_session", &self.stop_session),
            ("keymap.reload_config", &self.reload_config),
            ("keymap.split_vertical", &self.split_vertical),
            ("keymap.split_horizontal", &self.split_horizontal),
            ("keymap.next_pane", &self.next_pane),
            ("keymap.zoom_pane", &self.zoom_pane),
        ];
        let mut seen = BTreeSet::new();
        for (key, value) in bindings {
            if !is_valid_action_key(value) {
                return Err(err(
                    key,
                    format!(
                        "invalid key {:?}; expected a single ASCII key (e.g. a-z, 0-9, %, \", |, -) or tab/left/right/up/down/enter/esc",
                        value
                    ),
                ));
            }
            if !seen.insert(value.as_str()) {
                return Err(err(
                    key,
                    format!("duplicate key binding {:?} in keymap", value),
                ));
            }
        }
        Ok(())
    }
}

pub fn is_valid_prefix(s: &str) -> bool {
    if s == "ctrl-space" {
        return true;
    }
    let Some(rest) = s.strip_prefix("ctrl-") else {
        return false;
    };
    let mut chars = rest.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_lowercase() && c != 'c')
}

pub fn is_valid_action_key(s: &str) -> bool {
    if matches!(
        s,
        "tab" | "left" | "right" | "up" | "down" | "enter" | "esc"
    ) {
        return true;
    }
    let mut chars = s.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(c), None)
            if c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || matches!(c, '%' | '"' | '|' | '-' | '/' | '\\')
    )
}

/// A problem in one configuration file. `Display` names the file and, when known, the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: String,
    pub key: Option<String>,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(k) => write!(f, "{}: {k}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

impl std::error::Error for ConfigError {}

pub(crate) mod raw {
    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Root {
        /// Checked earlier by `VersionProbe`; kept so unknown-key detection still accepts it.
        #[serde(rename = "schema_version")]
        pub _schema_version: u32,
        #[serde(default)]
        pub session: RawSession,
        pub validation: Option<RawValidation>,
        #[serde(default)]
        pub agents: RawAgents,
        #[serde(default)]
        pub terminal: RawTerminal,
        #[serde(default)]
        pub shell_profiles: BTreeMap<String, RawProfile>,
        #[serde(default)]
        pub tui: RawTui,
        #[serde(default)]
        pub theme: RawTheme,
        #[serde(default)]
        pub keymap: RawKeymap,
        #[serde(default)]
        pub vendors: BTreeMap<String, RawVendor>,
        #[serde(default)]
        pub roles: BTreeMap<String, RawRole>,
        #[serde(default)]
        pub skills: RawSkills,
        #[serde(default)]
        pub machines: BTreeMap<String, RawMachine>,
        #[serde(default)]
        pub patterns: BTreeMap<String, RawPattern>,
        #[serde(default)]
        pub mesh: RawMesh,
        #[serde(default)]
        pub threads: RawThreads,
        /// Not in `Patch`, so `init.lua` cannot set it.
        #[serde(default)]
        pub plugins: BTreeMap<String, RawPlugin>,
        /// Not in `Patch`, so `init.lua` and project files cannot set or relax it.
        #[serde(default)]
        pub autonomy: BTreeMap<String, crate::policy::RawAutonomyPolicy>,
        /// Not in `Patch`, so `init.lua` cannot define worktree scripts.
        #[serde(default)]
        pub worktree: crate::worktree::RawWorktreeConfig,
        #[serde(default)]
        pub flow: crate::flow::FlowPatch,
    }

    impl From<Root> for Patch {
        fn from(r: Root) -> Self {
            Self {
                session: r.session,
                validation: r.validation,
                agents: r.agents,
                terminal: r.terminal,
                shell_profiles: r.shell_profiles,
                tui: r.tui,
                theme: r.theme,
                keymap: r.keymap,
                vendors: r.vendors,
                roles: r.roles,
                skills: r.skills,
                machines: r.machines,
                patterns: r.patterns,
                mesh: r.mesh,
                threads: r.threads,
            }
        }
    }

    /// Version-less patch accepted by Lua (`poimen.setup({ ... })`) and converted from TOML `Root`.
    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct Patch {
        #[serde(default)]
        pub session: RawSession,
        pub validation: Option<RawValidation>,
        #[serde(default)]
        pub agents: RawAgents,
        #[serde(default)]
        pub terminal: RawTerminal,
        #[serde(default)]
        pub shell_profiles: BTreeMap<String, RawProfile>,
        #[serde(default)]
        pub tui: RawTui,
        #[serde(default)]
        pub theme: RawTheme,
        #[serde(default)]
        pub keymap: RawKeymap,
        #[serde(default)]
        pub vendors: BTreeMap<String, RawVendor>,
        #[serde(default)]
        pub roles: BTreeMap<String, RawRole>,
        #[serde(default)]
        pub skills: RawSkills,
        #[serde(default)]
        pub machines: BTreeMap<String, RawMachine>,
        #[serde(default)]
        pub patterns: BTreeMap<String, RawPattern>,
        #[serde(default)]
        pub mesh: RawMesh,
        #[serde(default)]
        pub threads: RawThreads,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawThreads {
        pub quota_mib: Option<u32>,
        pub permission_ceiling: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawValidation {
        pub mode: String,
        pub workers: Option<u16>,
        pub max_concurrent: Option<u16>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawSession {
        pub default_shell_profile: Option<String>,
        pub max_concurrent: Option<u32>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct RawPlugin {
        #[serde(default)]
        pub enabled: bool,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawMesh {
        pub client_bind: Option<String>,
        pub enabled: Option<bool>,
        pub relays: Option<Vec<String>>,
        pub allowed: Option<Vec<String>>,
        pub ssh_port: Option<u16>,
        pub relay_ca: Option<String>,
        pub port: Option<u16>,
        pub bind: Option<String>,
        pub advertise: Option<Vec<String>>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawAgents {
        pub default_provider: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawTerminal {
        #[serde(alias = "history_lines")]
        pub scrollback_lines: Option<u32>,
        pub history_bytes: Option<u64>,
        pub max_paste_bytes: Option<u32>,
        pub confirm_multiline_paste: Option<bool>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct RawProfile {
        pub program: String,
        #[serde(default)]
        pub args: Vec<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawTui {
        pub sidebar_open: Option<bool>,
        pub sidebar_width: Option<u16>,
        pub border_style: Option<String>,
        pub ascii_only: Option<bool>,
        pub show_top_bar: Option<bool>,
        pub show_tab_bar: Option<bool>,
        pub show_footer: Option<bool>,
        pub mouse: Option<bool>,
        pub attention_notify: Option<bool>,
        pub layout_preset: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawTheme {
        pub preset: Option<String>,
        pub color_depth: Option<String>,
        pub bar_bg: Option<String>,
        pub bar_fg: Option<String>,
        pub accent_pty: Option<String>,
        pub accent_nav: Option<String>,
        pub accent_prefix: Option<String>,
        pub border_inactive: Option<String>,
        pub selection_bg: Option<String>,
        pub selection_fg: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawKeymap {
        pub profile: Option<String>,
        pub prefix: Option<String>,
        pub new_session: Option<String>,
        pub detach: Option<String>,
        pub toggle_sidebar: Option<String>,
        pub focus_nav: Option<String>,
        pub next_session: Option<String>,
        pub prev_session: Option<String>,
        pub stop_session: Option<String>,
        pub reload_config: Option<String>,
        pub split_vertical: Option<String>,
        pub split_horizontal: Option<String>,
        pub next_pane: Option<String>,
        pub zoom_pane: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawVendor {
        pub command: Option<String>,
        pub args: Option<Vec<String>>,
        pub default_model: Option<String>,
        pub model_flag: Option<String>,
        pub skills_mode: Option<String>,
        pub acp_mode: Option<String>,
        pub acp_modes: Option<BTreeMap<String, String>>,
        pub disabled: Option<bool>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawRole {
        pub vendor: Option<String>,
        pub model: Option<String>,
        pub fallback: Option<Vec<String>>,
        pub must_differ_from: Option<String>,
        pub worktree: Option<bool>,
        pub can_spawn: Option<bool>,
        pub resource_role: Option<String>,
        pub permission_ceiling: Option<String>,
        pub read_only_default: Option<bool>,
        pub required_capabilities: Option<Vec<poimen_providers::Capability>>,
        pub skills: Option<Vec<String>>,
        pub prompt: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawSkills {
        pub global: Option<Vec<String>>,
        pub disabled: Option<Vec<String>>,
        pub auto_detect_language: Option<bool>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawMachine {
        pub address: Option<String>,
        pub port: Option<u16>,
        pub role: Option<String>,
        pub user: Option<String>,
        pub wireguard_iface: Option<String>,
        pub remote_poimen_bin: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawPatternStep {
        pub role: String,
        pub task_hint: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawPattern {
        pub description: Option<String>,
        pub steps: Option<Vec<RawPatternStep>>,
    }
}

/// Only reads `schema_version`, so an unsupported version gets a clear error instead of unknown-key noise.
#[derive(Deserialize)]
struct VersionProbe {
    schema_version: Option<toml::Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            validation: ValidationMode::default(),
            session: Session {
                default_shell_profile: None,
                max_concurrent: 32,
            },
            agents: Agents {
                default_provider: None,
            },
            terminal: Terminal {
                scrollback_lines: 10_000,
                history_bytes: None,
                max_paste_bytes: 256 * 1024,
                confirm_multiline_paste: true,
            },
            shell_profiles: BTreeMap::new(),
            tui: TuiConfig::default(),
            theme: ThemeConfig::default(),
            keymap: KeymapConfig::default(),
            vendors: builtin_vendors(),
            roles: builtin_roles(),
            skills: SkillsConfig::default(),
            machines: BTreeMap::new(),
            patterns: builtin_patterns(),
            mesh: Mesh::default(),
            threads: Threads {
                quota_mib: 256,
                permission_ceiling: PermissionCeiling::Full,
            },
            plugins: BTreeMap::new(),
            autonomy: BTreeMap::new(),
            worktree: crate::worktree::WorktreeConfig::default(),
            flow: crate::FlowLimits::default(),
        }
    }
}

/// Neovim-style commented starter configuration for `poimen config init`.
pub fn default_template() -> &'static str {
    r##"# Poimen user configuration (TOML)
# Reload live inside `poimen tui` with Ctrl-b r (or your custom reload_config key).
# Optional user-scope Lua overrides live in init.lua next to this file.

schema_version = 1

[session]
max_concurrent = 32
# default_shell_profile = "bash"

# Finite validations only. Use either strict, adaptive, or explicit.
# [validation]
# mode = "explicit"
# workers = 2
# max_concurrent = 4

[agents]
# default_provider = "claude"

# Link to other machines (ADR-0017). Off by default; user file only.
# [mesh]
# enabled = false
# relays = ["https://relay.example.com"]
# allowed = []   # peer ids (64 hex characters) that may connect; empty admits nobody
# ssh_port = 22  # this machine's sshd on loopback, for peers given `poimen mesh ssh PEER on`; unset: off
# relay_ca = "/home/you/relay-ca.pem"  # CA (or certificate) of a relay of your own, trusted for relays
# port = 7845                          # fixed UDP port (useful on a VPS with public IP or WireGuard wg0)
# bind = "10.8.0.1"                    # bind only this local IP (for example your WireGuard wg0 address)
# advertise = ["203.0.113.10:7845"]    # explicit direct IP:port addresses announced to peers without a relay

# Conversations with agents. User file only.
# [threads]
# quota_mib = 256
# permission_ceiling = "full"  # the most that any conversation can do: deny, ask, edit or full

[terminal]
scrollback_lines = 10000
# history_bytes = 4194304
max_paste_bytes = 262144
confirm_multiline_paste = true

[tui]
sidebar_open = true
# sidebar_width = 24
border_style = "rounded"   # "rounded" | "plain" | "ascii"
ascii_only = false
show_top_bar = true
show_footer = true
mouse = true               # clickable panes, sidebar sessions, and action buttons
attention_notify = true    # terminal notification when an agent you are not looking at waits

[theme]
preset = "dark"            # "dark" | "light" | "ansi"
# bar_bg = "#181e2a"
# bar_fg = "#dce4f0"
# accent_pty = "#2e8b57"
# accent_nav = "#466eb4"
# accent_prefix = "#d29628"
# border_inactive = "#666666"
# selection_bg = "#283448"
# selection_fg = "#ffffff"

[keymap]
prefix = "ctrl-b"          # e.g. "ctrl-b", "ctrl-a", "ctrl-space" (never "ctrl-c")
new_session = "n"
detach = "d"
toggle_sidebar = "b"
focus_nav = "tab"
next_session = "j"
prev_session = "k"
stop_session = "x"
reload_config = "r"
split_vertical = "v"       # e.g. "v" or "%" (side-by-side split)
split_horizontal = "s"     # e.g. "s" or "\"" (top/bottom split)
next_pane = "o"            # cycle focus across visible split panes
zoom_pane = "z"            # toggle zoom on active pane

# [shell_profiles.bash]
# program = "/bin/bash"
# args = ["-i"]
"##
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialTui {
    pub sidebar_open: Option<bool>,
    pub sidebar_width: Option<u16>,
    pub border_style: Option<BorderStyle>,
    pub ascii_only: Option<bool>,
    pub show_top_bar: Option<bool>,
    pub show_tab_bar: Option<bool>,
    pub show_footer: Option<bool>,
    pub mouse: Option<bool>,
    pub attention_notify: Option<bool>,
    pub layout_preset: Option<LayoutPreset>,
}

impl PartialTui {
    pub(crate) fn is_set(&self) -> bool {
        self.sidebar_open.is_some()
            || self.sidebar_width.is_some()
            || self.border_style.is_some()
            || self.ascii_only.is_some()
            || self.show_top_bar.is_some()
            || self.show_tab_bar.is_some()
            || self.show_footer.is_some()
            || self.mouse.is_some()
            || self.attention_notify.is_some()
            || self.layout_preset.is_some()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialTheme {
    pub preset: Option<ThemePreset>,
    pub color_depth: Option<ColorDepth>,
    pub bar_bg: Option<RgbColor>,
    pub bar_fg: Option<RgbColor>,
    pub accent_pty: Option<RgbColor>,
    pub accent_nav: Option<RgbColor>,
    pub accent_prefix: Option<RgbColor>,
    pub border_inactive: Option<RgbColor>,
    pub selection_bg: Option<RgbColor>,
    pub selection_fg: Option<RgbColor>,
}

impl PartialTheme {
    pub(crate) fn is_set(&self) -> bool {
        self.preset.is_some()
            || self.color_depth.is_some()
            || self.bar_bg.is_some()
            || self.bar_fg.is_some()
            || self.accent_pty.is_some()
            || self.accent_nav.is_some()
            || self.accent_prefix.is_some()
            || self.border_inactive.is_some()
            || self.selection_bg.is_some()
            || self.selection_fg.is_some()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialKeymap {
    pub profile: Option<KeymapProfile>,
    pub prefix: Option<String>,
    pub new_session: Option<String>,
    pub detach: Option<String>,
    pub toggle_sidebar: Option<String>,
    pub focus_nav: Option<String>,
    pub next_session: Option<String>,
    pub prev_session: Option<String>,
    pub stop_session: Option<String>,
    pub reload_config: Option<String>,
    pub split_vertical: Option<String>,
    pub split_horizontal: Option<String>,
    pub next_pane: Option<String>,
    pub zoom_pane: Option<String>,
}

impl PartialKeymap {
    pub(crate) fn is_set(&self) -> bool {
        self.profile.is_some()
            || self.prefix.is_some()
            || self.new_session.is_some()
            || self.detach.is_some()
            || self.toggle_sidebar.is_some()
            || self.focus_nav.is_some()
            || self.next_session.is_some()
            || self.prev_session.is_some()
            || self.stop_session.is_some()
            || self.reload_config.is_some()
            || self.split_vertical.is_some()
            || self.split_horizontal.is_some()
            || self.next_pane.is_some()
            || self.zoom_pane.is_some()
    }
}

fn parse_ceiling(level: &str) -> Result<PermissionCeiling, String> {
    PermissionCeiling::parse_str(level).ok_or_else(|| {
        format!(
            "unknown permission_ceiling {level:?}; expected \"deny\", \"ask\", \"edit\" or \"full\""
        )
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialVendor {
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub default_model: Option<String>,
    pub model_flag: Option<String>,
    pub skills_mode: Option<VendorSkillsMode>,
    pub acp_mode: Option<String>,
    pub acp_modes: Option<BTreeMap<PermissionCeiling, String>>,
    pub disabled: Option<bool>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialRole {
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub fallback: Option<Vec<String>>,
    pub must_differ_from: Option<String>,
    pub worktree: Option<bool>,
    pub can_spawn: Option<bool>,
    pub resource_role: Option<RoleResourceTier>,
    pub permission_ceiling: Option<PermissionCeiling>,
    pub read_only_default: Option<bool>,
    pub required_capabilities: Option<Vec<poimen_providers::Capability>>,
    pub skills: Option<Vec<String>>,
    pub prompt: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PartialSkills {
    pub global: Option<Vec<String>>,
    pub disabled: Option<Vec<String>>,
    pub auto_detect_language: Option<bool>,
}

impl PartialSkills {
    pub(crate) fn is_set(&self) -> bool {
        self.global.is_some() || self.disabled.is_some() || self.auto_detect_language.is_some()
    }
}

/// The keys one document actually sets, validated on their own. Used to resolve scopes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Partial {
    pub validation: Option<ValidationMode>,
    pub default_shell_profile: Option<String>,
    pub max_concurrent: Option<u32>,
    pub default_provider: Option<String>,
    pub scrollback_lines: Option<u32>,
    pub history_bytes: Option<u64>,
    pub max_paste_bytes: Option<u32>,
    pub confirm_multiline_paste: Option<bool>,
    pub shell_profiles: BTreeMap<String, ShellProfile>,
    pub tui: PartialTui,
    pub theme: PartialTheme,
    pub keymap: PartialKeymap,
    pub vendors: BTreeMap<String, PartialVendor>,
    pub roles: BTreeMap<String, PartialRole>,
    pub skills: PartialSkills,
    pub machines: BTreeMap<String, MachineSpec>,
    pub patterns: BTreeMap<String, PatternSpec>,
    pub mesh: PartialMesh,
    pub threads_quota_mib: Option<u32>,
    pub threads_ceiling: Option<PermissionCeiling>,
    pub plugins: BTreeMap<String, bool>,
    pub autonomy: BTreeMap<String, crate::policy::AutonomyPolicy>,
    pub worktree: crate::worktree::PartialWorktreeConfig,
    pub flow: crate::flow::FlowPatch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PartialMesh {
    pub client_bind: Option<String>,
    pub enabled: Option<bool>,
    pub relays: Option<Vec<String>>,
    pub allowed: Option<Vec<String>>,
    pub ssh_port: Option<u16>,
    pub relay_ca: Option<String>,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub advertise: Option<Vec<String>>,
}

impl PartialMesh {
    pub(crate) fn is_set(&self) -> bool {
        self.enabled.is_some()
            || self.client_bind.is_some()
            || self.relays.is_some()
            || self.allowed.is_some()
            || self.ssh_port.is_some()
            || self.relay_ca.is_some()
            || self.port.is_some()
            || self.bind.is_some()
            || self.advertise.is_some()
    }
}

fn parse_opt_hex(
    val: Option<String>,
    file: &str,
    key: &str,
) -> Result<Option<RgbColor>, ConfigError> {
    match val {
        None => Ok(None),
        Some(s) => RgbColor::parse_hex(&s)
            .map(Some)
            .ok_or_else(|| ConfigError {
                file: file.to_owned(),
                key: Some(key.to_owned()),
                message: format!("invalid hex color {s:?}; expected #RRGGBB"),
            }),
    }
}

impl Partial {
    /// Parse and validate one document. `file` is only used in diagnostics.
    pub(crate) fn parse(text: &str, file: &str) -> Result<Partial, ConfigError> {
        let err = |key: Option<&str>, message: String| ConfigError {
            file: file.to_owned(),
            key: key.map(str::to_owned),
            message,
        };

        let probe: VersionProbe = toml::from_str(text).map_err(|e| err(None, e.to_string()))?;
        match probe.schema_version {
            None => {
                return Err(err(
                    Some("schema_version"),
                    format!("missing; this build supports {SCHEMA_VERSION}"),
                ));
            }
            Some(toml::Value::Integer(v)) if v == i64::from(SCHEMA_VERSION) => {}
            Some(v) => {
                return Err(err(
                    Some("schema_version"),
                    format!("unsupported value {v}; this build supports {SCHEMA_VERSION}"),
                ));
            }
        }

        let mut root: raw::Root = toml::from_str(text).map_err(|e| err(None, e.to_string()))?;
        let mut plugins = BTreeMap::new();
        for (id, p) in std::mem::take(&mut root.plugins) {
            validate_slug(&id).map_err(|m| err(Some("plugins"), m))?;
            plugins.insert(id, p.enabled);
        }
        let mut autonomy = BTreeMap::new();
        for (id, raw_policy) in std::mem::take(&mut root.autonomy) {
            let validated = crate::policy::AutonomyPolicy::from_raw(id.clone(), raw_policy)
                .map_err(|(k, m)| err(Some(&k), m))?;
            autonomy.insert(id, validated);
        }
        let worktree =
            crate::worktree::PartialWorktreeConfig::from_raw(std::mem::take(&mut root.worktree))
                .map_err(|(k, m)| err(Some(&k), m))?;
        let flow = std::mem::take(&mut root.flow);
        flow.validate(None)
            .map_err(|(key, msg)| err(Some(key), msg))?;
        let mut partial = Self::from_raw_patch(root.into(), file)?;
        partial.plugins = plugins;
        partial.autonomy = autonomy;
        partial.flow = flow;
        partial.worktree = worktree;
        Ok(partial)
    }

    /// Validate a deserialized patch (shared by both TOML and Lua configuration loaders).
    pub(crate) fn from_raw_patch(root: raw::Patch, file: &str) -> Result<Partial, ConfigError> {
        let err = |key: Option<&str>, message: String| ConfigError {
            file: file.to_owned(),
            key: key.map(str::to_owned),
            message,
        };

        let invalid_mode = || {
            err(
                Some("validation"),
                "use strict or adaptive alone. Explicit needs workers and max_concurrent".into(),
            )
        };
        let validation = match root.validation {
            None => None,
            Some(v) => Some(match (v.mode.as_str(), v.workers, v.max_concurrent) {
                ("strict", None, None) => ValidationMode::Strict,
                ("adaptive", None, None) => ValidationMode::Adaptive,
                ("explicit", Some(w), Some(n)) => {
                    ValidationMode::Explicit(ValidationLimits::new(w, n).ok_or_else(invalid_mode)?)
                }
                _ => return Err(invalid_mode()),
            }),
        };
        if let Some(v) = root.session.max_concurrent
            && !(1..=MAX_CONCURRENT_SESSIONS).contains(&v)
        {
            return Err(err(
                Some("session.max_concurrent"),
                format!("{v} is out of range 1..={MAX_CONCURRENT_SESSIONS}"),
            ));
        }
        if let Some(v) = root.threads.quota_mib
            && !(1..=MAX_THREADS_QUOTA_MIB).contains(&v)
        {
            return Err(err(
                Some("threads.quota_mib"),
                format!("{v} is out of range 1..={MAX_THREADS_QUOTA_MIB}"),
            ));
        }
        let threads_ceiling = root.threads.permission_ceiling.as_deref();
        let threads_ceiling = threads_ceiling
            .map(parse_ceiling)
            .transpose()
            .map_err(|why| err(Some("threads.permission_ceiling"), why))?;
        if let Some(v) = root.terminal.scrollback_lines
            && v > MAX_SCROLLBACK_LINES
        {
            return Err(err(
                Some("terminal.scrollback_lines"),
                format!("{v} is out of range 0..={MAX_SCROLLBACK_LINES}"),
            ));
        }
        if let Some(v) = root.terminal.history_bytes
            && !(1..=MAX_HISTORY_BYTES).contains(&v)
        {
            return Err(err(
                Some("terminal.history_bytes"),
                format!("{v} is out of range 1..={MAX_HISTORY_BYTES}"),
            ));
        }
        if let Some(v) = root.terminal.max_paste_bytes
            && !(1..=MAX_PASTE_BYTES).contains(&v)
        {
            return Err(err(
                Some("terminal.max_paste_bytes"),
                format!("{v} is out of range 1..={MAX_PASTE_BYTES}"),
            ));
        }

        let mut shell_profiles = BTreeMap::new();
        for (name, p) in root.shell_profiles {
            let key = format!("shell_profiles.{name}");
            if !valid_name(&name) {
                return Err(err(
                    Some(&key),
                    "profile names use 1..=64 letters, digits, '-' or '_'".into(),
                ));
            }
            if p.program.is_empty() || p.program.contains('\0') {
                return Err(err(
                    Some(&format!("{key}.program")),
                    "must be a non-empty path without NUL".into(),
                ));
            }
            if p.args.iter().any(|a| a.contains('\0')) {
                return Err(err(
                    Some(&format!("{key}.args")),
                    "arguments must not contain NUL".into(),
                ));
            }
            shell_profiles.insert(
                name,
                ShellProfile {
                    program: p.program,
                    args: p.args,
                },
            );
        }

        if let Some(p) = &root.agents.default_provider
            && !valid_name(p)
        {
            return Err(err(
                Some("agents.default_provider"),
                "provider ids use 1..=64 letters, digits, '-' or '_'".into(),
            ));
        }

        if let Some(w) = root.tui.sidebar_width
            && !(MIN_SIDEBAR_WIDTH..=MAX_SIDEBAR_WIDTH).contains(&w)
        {
            return Err(err(
                Some("tui.sidebar_width"),
                format!("{w} is out of range {MIN_SIDEBAR_WIDTH}..={MAX_SIDEBAR_WIDTH}"),
            ));
        }
        let border_style = match root.tui.border_style {
            None => None,
            Some(ref s) => Some(BorderStyle::parse_str(s).ok_or_else(|| {
                err(
                    Some("tui.border_style"),
                    format!(
                        "unknown border style {s:?}; expected \"rounded\", \"plain\" or \"ascii\""
                    ),
                )
            })?),
        };
        let layout_preset = match root.tui.layout_preset {
            None => None,
            Some(ref s) => Some(LayoutPreset::parse_str(s).ok_or_else(|| {
                err(
                    Some("tui.layout_preset"),
                    format!("unknown layout preset {s:?}; expected \"standard\", \"focus\", \"wide\" or \"review\""),
                )
            })?),
        };
        let tui = PartialTui {
            sidebar_open: root.tui.sidebar_open,
            sidebar_width: root.tui.sidebar_width,
            border_style,
            ascii_only: root.tui.ascii_only,
            show_top_bar: root.tui.show_top_bar,
            show_tab_bar: root.tui.show_tab_bar,
            show_footer: root.tui.show_footer,
            mouse: root.tui.mouse,
            attention_notify: root.tui.attention_notify,
            layout_preset,
        };

        let preset = match root.theme.preset {
            None => None,
            Some(ref s) => Some(ThemePreset::parse_str(s).ok_or_else(|| {
                err(
                    Some("theme.preset"),
                    format!(
                        "unknown theme preset {s:?}; expected \"dark\", \"light\", \"catppuccin-mocha\", \"catppuccin-latte\" or \"ansi\""
                    ),
                )
            })?),
        };
        let color_depth = match root.theme.color_depth {
            None => None,
            Some(ref s) => Some(ColorDepth::parse_str(s).ok_or_else(|| {
                err(
                    Some("theme.color_depth"),
                    format!(
                        "unknown color depth {s:?}; expected \"auto\", \"truecolor\", \"256\" or \"16\""
                    ),
                )
            })?),
        };
        let theme = PartialTheme {
            preset,
            color_depth,
            bar_bg: parse_opt_hex(root.theme.bar_bg, file, "theme.bar_bg")?,
            bar_fg: parse_opt_hex(root.theme.bar_fg, file, "theme.bar_fg")?,
            accent_pty: parse_opt_hex(root.theme.accent_pty, file, "theme.accent_pty")?,
            accent_nav: parse_opt_hex(root.theme.accent_nav, file, "theme.accent_nav")?,
            accent_prefix: parse_opt_hex(root.theme.accent_prefix, file, "theme.accent_prefix")?,
            border_inactive: parse_opt_hex(
                root.theme.border_inactive,
                file,
                "theme.border_inactive",
            )?,
            selection_bg: parse_opt_hex(root.theme.selection_bg, file, "theme.selection_bg")?,
            selection_fg: parse_opt_hex(root.theme.selection_fg, file, "theme.selection_fg")?,
        };

        let profile = match root.keymap.profile {
            None => None,
            Some(ref s) => Some(KeymapProfile::parse_str(s).ok_or_else(|| {
                err(
                    Some("keymap.profile"),
                    format!("unknown keymap profile {s:?}; expected \"default\" or \"vim-k9s\""),
                )
            })?),
        };
        let norm = |o: Option<String>| o.map(|s| s.trim().to_ascii_lowercase());
        let keymap = PartialKeymap {
            profile,
            prefix: norm(root.keymap.prefix),
            new_session: norm(root.keymap.new_session),
            detach: norm(root.keymap.detach),
            toggle_sidebar: norm(root.keymap.toggle_sidebar),
            focus_nav: norm(root.keymap.focus_nav),
            next_session: norm(root.keymap.next_session),
            prev_session: norm(root.keymap.prev_session),
            stop_session: norm(root.keymap.stop_session),
            reload_config: norm(root.keymap.reload_config),
            split_vertical: norm(root.keymap.split_vertical),
            split_horizontal: norm(root.keymap.split_horizontal),
            next_pane: norm(root.keymap.next_pane),
            zoom_pane: norm(root.keymap.zoom_pane),
        };

        let mut vendors = BTreeMap::new();
        for (name, rv) in root.vendors {
            validate_slug(&name).map_err(|m| err(Some("vendors"), m))?;
            if let Some(ref cmd) = rv.command
                && (cmd.trim().is_empty() || cmd.contains('\0'))
            {
                return Err(err(
                    Some(&format!("vendors.{name}.command")),
                    "command must be a non-empty string with no NUL bytes".into(),
                ));
            }
            let unnamed = |mode: &String| {
                mode.is_empty() || mode.len() > 128 || mode.chars().any(char::is_control)
            };
            if rv.acp_mode.as_ref().is_some_and(unnamed) {
                return Err(err(
                    Some(&format!("vendors.{name}.acp_mode")),
                    "acp_mode must name a permission mode of the agent".into(),
                ));
            }
            let mut acp_modes = rv.acp_modes.as_ref().map(|_| BTreeMap::new());
            for (level, mode) in rv.acp_modes.into_iter().flatten() {
                let bad = |why: String| err(Some(&format!("vendors.{name}.acp_modes")), why);
                let level = parse_ceiling(&level).map_err(&bad)?;
                if unnamed(&mode) {
                    return Err(bad("each level must name a mode of the agent".into()));
                }
                let modes = acp_modes.get_or_insert_default();
                if modes.values().any(|m| *m == mode) {
                    return Err(bad(format!("{mode:?} cannot be the mode of two levels")));
                }
                modes.insert(level, mode);
            }
            let skills_mode = match rv.skills_mode {
                None => None,
                Some(ref s) => Some(VendorSkillsMode::parse_str(s).ok_or_else(|| {
                    err(
                        Some(&format!("vendors.{name}.skills_mode")),
                        format!(
                            "unknown skills_mode {s:?}; expected \"native\", \"instructions\" or \"prompt\""
                        ),
                    )
                })?),
            };
            vendors.insert(
                name,
                PartialVendor {
                    command: rv.command,
                    args: rv.args,
                    default_model: rv.default_model,
                    model_flag: rv.model_flag,
                    skills_mode,
                    acp_mode: rv.acp_mode,
                    acp_modes,
                    disabled: rv.disabled,
                },
            );
        }

        let mut roles = BTreeMap::new();
        for (name, rr) in root.roles {
            validate_slug(&name).map_err(|m| err(Some("roles"), m))?;
            let resource_role = match rr.resource_role {
                None => None,
                Some(ref s) => Some(RoleResourceTier::parse_str(s).ok_or_else(|| {
                    err(
                        Some(&format!("roles.{name}.resource_role")),
                        format!(
                            "unknown resource_role {s:?}; expected \"lead\", \"active\", \"worker\" or \"idle\""
                        ),
                    )
                })?),
            };
            let permission_ceiling = rr.permission_ceiling.as_deref();
            let permission_ceiling = permission_ceiling
                .map(parse_ceiling)
                .transpose()
                .map_err(|why| err(Some(&format!("roles.{name}.permission_ceiling")), why))?;
            roles.insert(
                name,
                PartialRole {
                    vendor: rr.vendor,
                    model: rr.model,
                    fallback: rr.fallback,
                    must_differ_from: rr.must_differ_from,
                    worktree: rr.worktree,
                    can_spawn: rr.can_spawn,
                    resource_role,
                    permission_ceiling,
                    read_only_default: rr.read_only_default,
                    required_capabilities: rr.required_capabilities,
                    skills: rr.skills,
                    prompt: rr.prompt,
                },
            );
        }

        let skills = PartialSkills {
            global: root.skills.global,
            disabled: root.skills.disabled,
            auto_detect_language: root.skills.auto_detect_language,
        };

        if root.mesh.ssh_port == Some(0) {
            return Err(err(
                Some("mesh.ssh_port"),
                "must be a port from 1 to 65535".to_string(),
            ));
        }
        if let Some(addr) = &root.mesh.client_bind
            && !addr
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| a.port() != 0)
        {
            return Err(err(
                Some("mesh.client_bind"),
                "expected IP:PORT with nonzero port".into(),
            ));
        }
        if root.mesh.port == Some(0) {
            return Err(err(
                Some("mesh.port"),
                "must be a port from 1 to 65535".to_string(),
            ));
        }
        if let Some(ip_str) = &root.mesh.bind {
            let ok = !ip_str.chars().any(|c| c.is_whitespace() || c.is_control())
                && ip_str
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| !ip.is_unspecified() && !ip.is_multicast());
            if !ok {
                return Err(err(
                    Some("mesh.bind"),
                    "must be a specific IPv4 or IPv6 address (for example 10.8.0.1)".to_string(),
                ));
            }
        }
        let advertise = match root.mesh.advertise {
            None => None,
            Some(list) => {
                if list.len() > MAX_MESH_RELAYS {
                    return Err(err(
                        Some("mesh.advertise"),
                        format!("at most {MAX_MESH_RELAYS} advertised addresses"),
                    ));
                }
                for a in &list {
                    let ok = !a.chars().any(|c| c.is_whitespace() || c.is_control())
                        && a.parse::<std::net::SocketAddr>().is_ok_and(|sa| {
                            sa.port() != 0 && !sa.ip().is_unspecified() && !sa.ip().is_multicast()
                        });
                    if !ok {
                        return Err(err(
                            Some("mesh.advertise"),
                            format!(
                                "invalid advertised address {a:?}: must be IP:port with a non-zero specific IP"
                            ),
                        ));
                    }
                }
                Some(list)
            }
        };
        if let Some(path) = &root.mesh.relay_ca
            && (!path.starts_with('/') || path.len() > 4096 || path.chars().any(|c| c.is_control()))
        {
            return Err(err(
                Some("mesh.relay_ca"),
                "must be an absolute path to a PEM file".to_string(),
            ));
        }
        let mesh = PartialMesh {
            client_bind: root.mesh.client_bind,
            enabled: root.mesh.enabled,
            ssh_port: root.mesh.ssh_port,
            relay_ca: root.mesh.relay_ca,
            port: root.mesh.port,
            bind: root.mesh.bind,
            advertise,
            relays: match root.mesh.relays {
                None => None,
                Some(list) => {
                    if list.len() > MAX_MESH_RELAYS {
                        return Err(err(
                            Some("mesh.relays"),
                            format!("at most {MAX_MESH_RELAYS} relays"),
                        ));
                    }
                    for r in &list {
                        if !r.starts_with("https://")
                            || r.len() > 256
                            || r.chars().any(|c| c.is_whitespace() || c.is_control())
                        {
                            return Err(err(
                                Some("mesh.relays"),
                                format!("relay {r:?} must be an https:// URL without spaces"),
                            ));
                        }
                    }
                    Some(list)
                }
            },
            allowed: match root.mesh.allowed {
                None => None,
                Some(list) => {
                    if list.len() > MAX_MESH_PEERS {
                        return Err(err(
                            Some("mesh.allowed"),
                            format!("at most {MAX_MESH_PEERS} peers"),
                        ));
                    }
                    let mut out = Vec::with_capacity(list.len());
                    for id in list {
                        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(err(
                                Some("mesh.allowed"),
                                format!("peer id {id:?} must be 64 hexadecimal characters"),
                            ));
                        }
                        out.push(id.to_ascii_lowercase());
                    }
                    Some(out)
                }
            },
        };
        let mut machines = BTreeMap::new();
        for (name, rm) in root.machines {
            validate_slug(&name).map_err(|m| err(Some("machines"), m))?;
            let addr = rm.address.ok_or_else(|| {
                err(
                    Some(&format!("machines.{name}.address")),
                    "address is required (private WireGuard IP)".into(),
                )
            })?;
            let addr = validate_private_wireguard_address(&addr)
                .map_err(|m| err(Some(&format!("machines.{name}.address")), m))?
                .to_string();
            for (field, value) in [
                ("user", rm.user.as_deref()),
                ("wireguard_iface", rm.wireguard_iface.as_deref()),
            ] {
                if let Some(value) = value
                    && !valid_ssh_component(value)
                {
                    return Err(err(Some(&format!("machines.{name}.{field}")),
                        "expected an SSH name using ASCII letters, digits, dot, underscore or hyphen, without a leading hyphen".into()));
                }
            }
            // SSH passes the command through the remote shell, even with separate argv entries.
            if let Some(bin) = rm.remote_poimen_bin.as_deref()
                && !bin
                    .strip_prefix('/')
                    .unwrap_or(bin)
                    .split('/')
                    .all(valid_ssh_component)
            {
                return Err(err(Some(&format!("machines.{name}.remote_poimen_bin")),
                    "expected an executable name or path without spaces, parent traversal or shell syntax".into()));
            }
            let port = rm.port.unwrap_or(22);
            if port == 0 {
                return Err(err(
                    Some(&format!("machines.{name}.port")),
                    "port must be in 1..=65535".into(),
                ));
            }
            let role = match rm.role {
                None => MachineRole::Spoke,
                Some(ref s) => MachineRole::parse_str(s).ok_or_else(|| {
                    err(
                        Some(&format!("machines.{name}.role")),
                        format!("unknown machine role {s:?}; expected \"hub\" or \"spoke\""),
                    )
                })?,
            };
            machines.insert(
                name.clone(),
                MachineSpec {
                    name,
                    address: addr,
                    port,
                    role,
                    user: rm.user,
                    wireguard_iface: rm.wireguard_iface,
                    remote_poimen_bin: rm.remote_poimen_bin,
                },
            );
        }

        let mut patterns = BTreeMap::new();
        for (name, rp) in root.patterns {
            validate_slug(&name).map_err(|m| err(Some("patterns"), m))?;
            let steps: Vec<PatternStep> = rp
                .steps
                .unwrap_or_default()
                .into_iter()
                .map(|s| PatternStep {
                    role: s.role,
                    task_hint: s.task_hint,
                })
                .collect();
            if steps.is_empty() {
                return Err(err(
                    Some(&format!("patterns.{name}.steps")),
                    "pattern must declare at least one role step".into(),
                ));
            }
            patterns.insert(
                name.clone(),
                PatternSpec {
                    name,
                    description: rp.description.unwrap_or_default(),
                    steps,
                    builtin: false,
                },
            );
        }

        Ok(Partial {
            validation,
            default_shell_profile: root.session.default_shell_profile,
            max_concurrent: root.session.max_concurrent,
            default_provider: root.agents.default_provider,
            scrollback_lines: root.terminal.scrollback_lines,
            history_bytes: root.terminal.history_bytes,
            max_paste_bytes: root.terminal.max_paste_bytes,
            confirm_multiline_paste: root.terminal.confirm_multiline_paste,
            shell_profiles,
            tui,
            theme,
            keymap,
            vendors,
            roles,
            skills,
            machines,
            patterns,
            mesh,
            threads_quota_mib: root.threads.quota_mib,
            threads_ceiling,
            plugins: BTreeMap::new(),
            autonomy: BTreeMap::new(),
            worktree: crate::worktree::PartialWorktreeConfig::default(),
            flow: crate::flow::FlowPatch::default(),
        })
    }

    pub(crate) fn check_validation(
        &self,
        prior: Option<ValidationMode>,
        file: &str,
    ) -> Result<(), ConfigError> {
        use ValidationMode::*;
        if matches!(
            (prior, self.validation),
            (Some(Adaptive), Some(Explicit(_))) | (Some(Explicit(_)), Some(Adaptive))
        ) {
            return Err(ConfigError {
                file: file.into(),
                key: Some("validation".into()),
                message: "adaptive and explicit validation settings conflict".into(),
            });
        }
        Ok(())
    }

    /// Overlay another `Partial` onto `self` (used to combine multiple `poimen.setup()` calls).
    pub(crate) fn merge(mut self, other: Partial) -> Partial {
        self.validation = other.validation.or(self.validation);
        if other.default_shell_profile.is_some() {
            self.default_shell_profile = other.default_shell_profile;
        }
        if other.max_concurrent.is_some() {
            self.max_concurrent = other.max_concurrent;
        }
        if other.default_provider.is_some() {
            self.default_provider = other.default_provider;
        }
        if other.scrollback_lines.is_some() {
            self.scrollback_lines = other.scrollback_lines;
        }
        if other.history_bytes.is_some() {
            self.history_bytes = other.history_bytes;
        }
        if other.max_paste_bytes.is_some() {
            self.max_paste_bytes = other.max_paste_bytes;
        }
        if other.confirm_multiline_paste.is_some() {
            self.confirm_multiline_paste = other.confirm_multiline_paste;
        }
        for (k, v) in other.shell_profiles {
            self.shell_profiles.insert(k, v);
        }
        if other.tui.sidebar_open.is_some() {
            self.tui.sidebar_open = other.tui.sidebar_open;
        }
        if other.tui.sidebar_width.is_some() {
            self.tui.sidebar_width = other.tui.sidebar_width;
        }
        if other.tui.border_style.is_some() {
            self.tui.border_style = other.tui.border_style;
        }
        if other.tui.ascii_only.is_some() {
            self.tui.ascii_only = other.tui.ascii_only;
        }
        if other.tui.show_top_bar.is_some() {
            self.tui.show_top_bar = other.tui.show_top_bar;
        }
        if other.tui.show_tab_bar.is_some() {
            self.tui.show_tab_bar = other.tui.show_tab_bar;
        }
        if other.tui.attention_notify.is_some() {
            self.tui.attention_notify = other.tui.attention_notify;
        }
        if other.tui.show_footer.is_some() {
            self.tui.show_footer = other.tui.show_footer;
        }
        if other.tui.mouse.is_some() {
            self.tui.mouse = other.tui.mouse;
        }
        if other.tui.layout_preset.is_some() {
            self.tui.layout_preset = other.tui.layout_preset;
        }
        if other.theme.preset.is_some() {
            self.theme.preset = other.theme.preset;
        }
        if other.theme.color_depth.is_some() {
            self.theme.color_depth = other.theme.color_depth;
        }
        if other.theme.bar_bg.is_some() {
            self.theme.bar_bg = other.theme.bar_bg;
        }
        if other.theme.bar_fg.is_some() {
            self.theme.bar_fg = other.theme.bar_fg;
        }
        if other.theme.accent_pty.is_some() {
            self.theme.accent_pty = other.theme.accent_pty;
        }
        if other.theme.accent_nav.is_some() {
            self.theme.accent_nav = other.theme.accent_nav;
        }
        if other.theme.accent_prefix.is_some() {
            self.theme.accent_prefix = other.theme.accent_prefix;
        }
        if other.theme.border_inactive.is_some() {
            self.theme.border_inactive = other.theme.border_inactive;
        }
        if other.theme.selection_bg.is_some() {
            self.theme.selection_bg = other.theme.selection_bg;
        }
        if other.theme.selection_fg.is_some() {
            self.theme.selection_fg = other.theme.selection_fg;
        }
        if other.keymap.profile.is_some() {
            self.keymap.profile = other.keymap.profile;
        }
        if other.keymap.prefix.is_some() {
            self.keymap.prefix = other.keymap.prefix;
        }
        if other.keymap.new_session.is_some() {
            self.keymap.new_session = other.keymap.new_session;
        }
        if other.keymap.detach.is_some() {
            self.keymap.detach = other.keymap.detach;
        }
        if other.keymap.toggle_sidebar.is_some() {
            self.keymap.toggle_sidebar = other.keymap.toggle_sidebar;
        }
        if other.keymap.focus_nav.is_some() {
            self.keymap.focus_nav = other.keymap.focus_nav;
        }
        if other.keymap.next_session.is_some() {
            self.keymap.next_session = other.keymap.next_session;
        }
        if other.keymap.prev_session.is_some() {
            self.keymap.prev_session = other.keymap.prev_session;
        }
        if other.keymap.stop_session.is_some() {
            self.keymap.stop_session = other.keymap.stop_session;
        }
        if other.keymap.reload_config.is_some() {
            self.keymap.reload_config = other.keymap.reload_config;
        }
        if other.keymap.split_vertical.is_some() {
            self.keymap.split_vertical = other.keymap.split_vertical;
        }
        if other.keymap.split_horizontal.is_some() {
            self.keymap.split_horizontal = other.keymap.split_horizontal;
        }
        if other.keymap.next_pane.is_some() {
            self.keymap.next_pane = other.keymap.next_pane;
        }
        if other.keymap.zoom_pane.is_some() {
            self.keymap.zoom_pane = other.keymap.zoom_pane;
        }
        for (k, v) in other.vendors {
            let entry = self.vendors.entry(k).or_default();
            if v.command.is_some() {
                entry.command = v.command;
            }
            if v.args.is_some() {
                entry.args = v.args;
            }
            if v.default_model.is_some() {
                entry.default_model = v.default_model;
            }
            if v.model_flag.is_some() {
                entry.model_flag = v.model_flag;
            }
            if v.skills_mode.is_some() {
                entry.skills_mode = v.skills_mode;
            }
            if v.acp_mode.is_some() {
                entry.acp_mode = v.acp_mode;
            }
            if v.acp_modes.is_some() {
                entry.acp_modes = v.acp_modes;
            }
            if v.disabled.is_some() {
                entry.disabled = v.disabled;
            }
        }
        for (k, r) in other.roles {
            let entry = self.roles.entry(k).or_default();
            if r.vendor.is_some() {
                entry.vendor = r.vendor;
            }
            if r.model.is_some() {
                entry.model = r.model;
            }
            if r.fallback.is_some() {
                entry.fallback = r.fallback;
            }
            if r.must_differ_from.is_some() {
                entry.must_differ_from = r.must_differ_from;
            }
            if r.worktree.is_some() {
                entry.worktree = r.worktree;
            }
            if r.can_spawn.is_some() {
                entry.can_spawn = r.can_spawn;
            }
            if r.resource_role.is_some() {
                entry.resource_role = r.resource_role;
            }
            if r.permission_ceiling.is_some() {
                entry.permission_ceiling = r.permission_ceiling;
            }
            if r.read_only_default.is_some() {
                entry.read_only_default = r.read_only_default;
            }
            if r.required_capabilities.is_some() {
                entry.required_capabilities = r.required_capabilities;
            }
            if r.skills.is_some() {
                entry.skills = r.skills;
            }
            if r.prompt.is_some() {
                entry.prompt = r.prompt;
            }
        }
        if other.skills.global.is_some() {
            self.skills.global = other.skills.global;
        }
        if other.skills.disabled.is_some() {
            self.skills.disabled = other.skills.disabled;
        }
        if other.skills.auto_detect_language.is_some() {
            self.skills.auto_detect_language = other.skills.auto_detect_language;
        }
        for (k, v) in other.machines {
            self.machines.insert(k, v);
        }
        for (k, v) in other.patterns {
            self.patterns.insert(k, v);
        }
        if other.mesh.client_bind.is_some() {
            self.mesh.client_bind = other.mesh.client_bind;
        }
        if other.mesh.enabled.is_some() {
            self.mesh.enabled = other.mesh.enabled;
        }
        if other.mesh.relays.is_some() {
            self.mesh.relays = other.mesh.relays;
        }
        if other.mesh.allowed.is_some() {
            self.mesh.allowed = other.mesh.allowed;
        }
        if other.mesh.ssh_port.is_some() {
            self.mesh.ssh_port = other.mesh.ssh_port;
        }
        if other.mesh.relay_ca.is_some() {
            self.mesh.relay_ca = other.mesh.relay_ca;
        }
        if other.mesh.port.is_some() {
            self.mesh.port = other.mesh.port;
        }
        if other.mesh.bind.is_some() {
            self.mesh.bind = other.mesh.bind;
        }
        if other.mesh.advertise.is_some() {
            self.mesh.advertise = other.mesh.advertise;
        }
        if other.threads_quota_mib.is_some() {
            self.threads_quota_mib = other.threads_quota_mib;
        }
        if other.threads_ceiling.is_some() {
            self.threads_ceiling = other.threads_ceiling;
        }
        self
    }

    /// Overlay the keys this document sets onto `base`.
    pub(crate) fn apply(self, mut base: Config) -> Config {
        for (name, pv) in self.vendors {
            if let Some(existing) = base.vendors.get_mut(&name) {
                if let Some(cmd) = pv.command {
                    existing.command = cmd;
                }
                if let Some(args) = pv.args {
                    existing.args = args;
                }
                if pv.default_model.is_some() {
                    existing.default_model = pv.default_model;
                }
                if pv.model_flag.is_some() {
                    existing.model_flag = pv.model_flag;
                }
                if let Some(mode) = pv.skills_mode {
                    existing.skills_mode = mode;
                }
                if pv.acp_mode.is_some() {
                    existing.acp_mode = pv.acp_mode;
                }
                if let Some(modes) = pv.acp_modes {
                    existing.acp_modes = modes;
                }
                if let Some(dis) = pv.disabled {
                    existing.disabled = dis;
                }
            } else {
                base.vendors.insert(
                    name.clone(),
                    VendorSpec {
                        name: name.clone(),
                        command: pv.command.unwrap_or(name),
                        args: pv.args.unwrap_or_default(),
                        default_model: pv.default_model,
                        model_flag: pv.model_flag,
                        skills_mode: pv.skills_mode.unwrap_or_default(),
                        acp_mode: pv.acp_mode,
                        acp_modes: pv.acp_modes.unwrap_or_default(),
                        disabled: pv.disabled.unwrap_or(false),
                        builtin: false,
                    },
                );
            }
        }
        for (name, pr) in self.roles {
            if let Some(existing) = base.roles.get_mut(&name) {
                if let Some(v) = pr.vendor {
                    existing.vendor = v;
                }
                if pr.model.is_some() {
                    existing.model = pr.model;
                }
                if let Some(fb) = pr.fallback {
                    existing.fallback = fb;
                }
                if pr.must_differ_from.is_some() {
                    existing.must_differ_from = pr.must_differ_from;
                }
                if let Some(wt) = pr.worktree {
                    existing.worktree = wt;
                }
                if let Some(cs) = pr.can_spawn {
                    existing.can_spawn = cs;
                }
                if let Some(rr) = pr.resource_role {
                    existing.resource_role = rr;
                }
                if let Some(pc) = pr.permission_ceiling {
                    existing.permission_ceiling = pc;
                }
                if let Some(ro) = pr.read_only_default {
                    existing.read_only_default = ro;
                }
                if let Some(req) = pr.required_capabilities {
                    existing.required_capabilities = req;
                }
                if let Some(sk) = pr.skills {
                    existing.skills = sk;
                }
                if pr.prompt.is_some() {
                    existing.prompt = pr.prompt;
                }
            } else {
                base.roles.insert(
                    name.clone(),
                    RoleSpec {
                        name,
                        vendor: pr.vendor.unwrap_or_else(|| "claude".to_string()),
                        model: pr.model,
                        fallback: pr.fallback.unwrap_or_default(),
                        must_differ_from: pr.must_differ_from,
                        worktree: pr.worktree.unwrap_or(false),
                        can_spawn: pr.can_spawn.unwrap_or(false),
                        resource_role: pr.resource_role.unwrap_or(RoleResourceTier::Worker),
                        permission_ceiling: pr.permission_ceiling.unwrap_or_default(),
                        read_only_default: pr.read_only_default.unwrap_or(false),
                        required_capabilities: pr.required_capabilities.unwrap_or_default(),
                        skills: pr.skills.unwrap_or_default(),
                        prompt: pr.prompt,
                        builtin: false,
                    },
                );
            }
        }
        for (name, m) in self.machines {
            base.machines.insert(name, m);
        }
        for (name, p) in self.patterns {
            base.patterns.insert(name, p);
        }
        // Replace a named profile as a unit so arguments never leak to a new program.
        base.shell_profiles.extend(self.shell_profiles);
        base.plugins.extend(self.plugins);
        base.autonomy.extend(self.autonomy);
        let skills = SkillsConfig {
            global: self.skills.global.unwrap_or(base.skills.global),
            disabled: self.skills.disabled.unwrap_or(base.skills.disabled),
            auto_detect_language: self
                .skills
                .auto_detect_language
                .unwrap_or(base.skills.auto_detect_language),
        };
        let worktree = self.worktree.apply(base.worktree);
        Config {
            validation: self.validation.unwrap_or(base.validation),
            session: Session {
                default_shell_profile: self
                    .default_shell_profile
                    .or(base.session.default_shell_profile),
                max_concurrent: self.max_concurrent.unwrap_or(base.session.max_concurrent),
            },
            agents: Agents {
                default_provider: self.default_provider.or(base.agents.default_provider),
            },
            terminal: Terminal {
                scrollback_lines: self
                    .scrollback_lines
                    .unwrap_or(base.terminal.scrollback_lines),
                history_bytes: self.history_bytes.or(base.terminal.history_bytes),
                max_paste_bytes: self
                    .max_paste_bytes
                    .unwrap_or(base.terminal.max_paste_bytes),
                confirm_multiline_paste: self
                    .confirm_multiline_paste
                    .unwrap_or(base.terminal.confirm_multiline_paste),
            },
            shell_profiles: base.shell_profiles,
            tui: TuiConfig {
                sidebar_open: self.tui.sidebar_open.unwrap_or(base.tui.sidebar_open),
                sidebar_width: self.tui.sidebar_width.or(base.tui.sidebar_width),
                border_style: self.tui.border_style.unwrap_or(base.tui.border_style),
                ascii_only: self.tui.ascii_only.unwrap_or(base.tui.ascii_only),
                show_top_bar: self.tui.show_top_bar.unwrap_or(base.tui.show_top_bar),
                show_tab_bar: self.tui.show_tab_bar.or(base.tui.show_tab_bar),
                show_footer: self.tui.show_footer.unwrap_or(base.tui.show_footer),
                mouse: self.tui.mouse.unwrap_or(base.tui.mouse),
                attention_notify: self
                    .tui
                    .attention_notify
                    .unwrap_or(base.tui.attention_notify),
                layout_preset: self.tui.layout_preset.unwrap_or(base.tui.layout_preset),
            },
            theme: ThemeConfig {
                preset: self.theme.preset.unwrap_or(base.theme.preset),
                color_depth: self.theme.color_depth.unwrap_or(base.theme.color_depth),
                bar_bg: self.theme.bar_bg.or(base.theme.bar_bg),
                bar_fg: self.theme.bar_fg.or(base.theme.bar_fg),
                accent_pty: self.theme.accent_pty.or(base.theme.accent_pty),
                accent_nav: self.theme.accent_nav.or(base.theme.accent_nav),
                accent_prefix: self.theme.accent_prefix.or(base.theme.accent_prefix),
                border_inactive: self.theme.border_inactive.or(base.theme.border_inactive),
                selection_bg: self.theme.selection_bg.or(base.theme.selection_bg),
                selection_fg: self.theme.selection_fg.or(base.theme.selection_fg),
            },
            keymap: KeymapConfig {
                profile: self.keymap.profile.unwrap_or(base.keymap.profile),
                prefix: self.keymap.prefix.unwrap_or(base.keymap.prefix),
                new_session: self.keymap.new_session.unwrap_or(base.keymap.new_session),
                detach: self.keymap.detach.unwrap_or(base.keymap.detach),
                toggle_sidebar: self
                    .keymap
                    .toggle_sidebar
                    .unwrap_or(base.keymap.toggle_sidebar),
                focus_nav: self.keymap.focus_nav.unwrap_or(base.keymap.focus_nav),
                next_session: self.keymap.next_session.unwrap_or(base.keymap.next_session),
                prev_session: self.keymap.prev_session.unwrap_or(base.keymap.prev_session),
                stop_session: self.keymap.stop_session.unwrap_or(base.keymap.stop_session),
                reload_config: self
                    .keymap
                    .reload_config
                    .unwrap_or(base.keymap.reload_config),
                split_vertical: self
                    .keymap
                    .split_vertical
                    .unwrap_or(base.keymap.split_vertical),
                split_horizontal: self
                    .keymap
                    .split_horizontal
                    .unwrap_or(base.keymap.split_horizontal),
                next_pane: self.keymap.next_pane.unwrap_or(base.keymap.next_pane),
                zoom_pane: self.keymap.zoom_pane.unwrap_or(base.keymap.zoom_pane),
            },
            vendors: base.vendors,
            roles: base.roles,
            skills,
            machines: base.machines,
            patterns: base.patterns,
            mesh: Mesh {
                client_bind: self.mesh.client_bind.or(base.mesh.client_bind),
                enabled: self.mesh.enabled.unwrap_or(base.mesh.enabled),
                relays: self.mesh.relays.unwrap_or(base.mesh.relays),
                allowed: self.mesh.allowed.unwrap_or(base.mesh.allowed),
                ssh_port: self.mesh.ssh_port.or(base.mesh.ssh_port),
                relay_ca: self.mesh.relay_ca.or(base.mesh.relay_ca),
                port: self.mesh.port.or(base.mesh.port),
                bind: self.mesh.bind.or(base.mesh.bind),
                advertise: self.mesh.advertise.unwrap_or(base.mesh.advertise),
            },
            threads: Threads {
                quota_mib: self.threads_quota_mib.unwrap_or(base.threads.quota_mib),
                permission_ceiling: self
                    .threads_ceiling
                    .unwrap_or(base.threads.permission_ceiling),
            },
            plugins: base.plugins,
            autonomy: base.autonomy,
            worktree,
            flow: self.flow.apply(base.flow),
        }
    }
}

impl Config {
    /// Parse and validate one document on its own. `file` is only used in diagnostics.
    pub fn parse(text: &str, file: &str) -> Result<Config, ConfigError> {
        let config = Partial::parse(text, file)?.apply(Config::default());
        config.check_default_profile(file)?;
        config.keymap.validate(file)?;
        Ok(config)
    }

    /// The default shell profile, when set, must name a configured profile.
    pub(crate) fn check_default_profile(&self, file: &str) -> Result<(), ConfigError> {
        match &self.session.default_shell_profile {
            Some(name) if !self.shell_profiles.contains_key(name) => Err(ConfigError {
                file: file.to_owned(),
                key: Some("session.default_shell_profile".into()),
                message: format!("unknown profile {name:?}"),
            }),
            _ => Ok(()),
        }
    }
}

fn valid_ssh_component(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
