//! LazyVim / Vim `:` command-line parser for `poimen tui`.

/// Parsed command executed from the `:` LazyVim command bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    NewWorkspace,
    NewTab,
    NextTab,
    PrevTab,
    SplitVertical,
    SplitHorizontal,
    StartAgent {
        name: String,
        program: Option<String>,
        args: Vec<String>,
    },
    JumpNextAttention,
    ToggleZoom,
    ToggleSidebar,
    ReloadConfig,
    StopSession,
    Detach,
    Help,
}

/// Parse a `:` command string entered in the bottom LazyVim command bar.
pub fn parse_command(raw: &str) -> Result<PaletteCommand, String> {
    let trimmed = raw.trim().trim_start_matches(':').trim();
    if trimmed.is_empty() {
        return Err("empty command (try :help)".to_string());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts[0] {
        "ws" | "workspace" => match parts.get(1).copied() {
            Some("new" | "n" | "create") | None => Ok(PaletteCommand::NewWorkspace),
            Some(other) => Err(format!("unknown workspace command {other:?} (try :ws new)")),
        },
        "wsnew" => Ok(PaletteCommand::NewWorkspace),
        "tab" => match parts.get(1).copied() {
            Some("new" | "n" | "create") | None => Ok(PaletteCommand::NewTab),
            Some("next" | "l") => Ok(PaletteCommand::NextTab),
            Some("prev" | "h") => Ok(PaletteCommand::PrevTab),
            Some(other) => Err(format!(
                "unknown tab command {other:?} (try :tab new|next|prev)"
            )),
        },
        "tabnew" | "tn" => Ok(PaletteCommand::NewTab),
        "tabn" | "tabnext" | "bn" => Ok(PaletteCommand::NextTab),
        "tabp" | "tabprev" | "bp" => Ok(PaletteCommand::PrevTab),
        "vsplit" | "vs" | "vsp" => Ok(PaletteCommand::SplitVertical),
        "split" | "sp" | "hsplit" => Ok(PaletteCommand::SplitHorizontal),
        "agent" => {
            let Some(&name) = parts.get(1) else {
                return Err("usage: :agent <name> [command...]".to_string());
            };
            let program = parts.get(2).map(|s| (*s).to_string());
            let args = if parts.len() > 3 {
                parts[3..].iter().map(|s| (*s).to_string()).collect()
            } else {
                Vec::new()
            };
            Ok(PaletteCommand::StartAgent {
                name: name.to_string(),
                program,
                args,
            })
        }
        "nb" | "next-blocked" | "attention" => Ok(PaletteCommand::JumpNextAttention),
        "zoom" | "z" => Ok(PaletteCommand::ToggleZoom),
        "neotree" | "explorer" | "tree" | "sidebar" => Ok(PaletteCommand::ToggleSidebar),
        "reload" | "source" => Ok(PaletteCommand::ReloadConfig),
        "stop" | "bd" | "close" => Ok(PaletteCommand::StopSession),
        "q" | "qa" | "quit" | "detach" => Ok(PaletteCommand::Detach),
        "help" | "h" => Ok(PaletteCommand::Help),
        other => Err(format!(
            "unknown command :{other} (try :ws new, :tabnew, :agent <name>, :vs, :sp, :nb, :zoom, :reload, :q)"
        )),
    }
}
