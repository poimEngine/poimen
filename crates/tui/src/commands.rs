//! LazyVim / Vim `:` command-line parser for `poimen tui`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameLevel {
    Workspace,
    Tab,
    Pane,
}

/// Parsed command executed from the `:` LazyVim command bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    OpenActions,
    /// `:find [pattern]`: open the pane history, searching when a pattern is given.
    Find(Option<String>),
    /// `:resize < | > | + | - | =`: narrower, wider, taller, shorter or equal panes.
    Resize(Option<(crate::split::SplitAxis, bool)>),
    NewWorkspace,
    NewTab,
    RenameTab,
    RenameWorkspace,
    CloseTab,
    CloseWorkspace,
    NextPane,
    NextTab,
    PrevTab,
    SplitVertical,
    SplitHorizontal,
    StartAgent {
        name: String,
        program: Option<String>,
        args: Vec<String>,
    },
    SpawnRole {
        choices: std::collections::BTreeMap<String, bool>,
        role: String,
        task: Option<String>,
    },
    OpenRolesOverlay,
    CreateRole {
        name: String,
        vendor: String,
        skills: Vec<String>,
    },
    RoleAddSkill {
        role: String,
        skill: String,
    },
    OpenSkillsOverlay,
    CreateSkill {
        name: String,
        description: Option<String>,
    },
    ToggleSkillGlobal {
        skill: String,
    },
    SendCtrlBackslash,
    ToggleReadOnly,
    Intervene,
    OpenChangesOverlay,
    GitCommit {
        message: String,
    },
    OpenTasksOverlay,
    OpenMachinesOverlay,
    OpenNetwork,
    OpenSsh(Option<String>),
    OpenPluginsOverlay,
    /// `:remote MACHINE SESSION [write]`: a terminal on another machine of the network.
    RemoteTerminal {
        machine: String,
        session: String,
        write: bool,
    },
    Work(Vec<String>),
    /// `:chat [workspace]`: the conversations with agents.
    Chat(Option<String>),
    /// `:issue <URL> [role]`: preview an external issue and existing threads/PRs before starting.
    IssuePreview {
        issue_url: String,
        role: String,
    },
    Catalog(Vec<String>),
    OpenPatternsOverlay,
    OpenBacklogOverlay,
    OpenRunsOverlay,
    OpenEventsOverlay,
    OpenAccountsOverlay,
    /// `:fanout`: one task given to several agents, compared side by side.
    OpenFanout,
    RunPattern {
        name: String,
        task: Option<String>,
    },
    /// Name the workspace, tab or terminal in focus; `None` clears the name.
    Rename {
        level: RenameLevel,
        name: Option<String>,
    },
    JumpNextAttention,
    ToggleZoom,
    ToggleSidebar,
    ToggleSummary,
    /// `:config` / `:themes` / `:settings` (`07`, `07.31`, `#649`).
    OpenConfig(Option<String>),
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
        "actions" if parts.len() == 1 => Ok(PaletteCommand::OpenActions),
        "ws" | "workspace" => match parts.get(1).copied() {
            Some("new" | "n" | "create") | None => Ok(PaletteCommand::NewWorkspace),
            Some("close") if parts.len() == 2 => Ok(PaletteCommand::CloseWorkspace),
            Some("rename") if parts.len() == 2 => Ok(PaletteCommand::RenameWorkspace),
            Some("rename") => Ok(PaletteCommand::Rename {
                level: RenameLevel::Workspace,
                name: Some(parts[2..].join(" ")),
            }),
            Some(other) => Err(format!(
                "unknown workspace command {other:?} (try :ws new|rename|close)"
            )),
        },
        "rename" | "rn" => {
            let (level, rest) = match parts.get(1).copied() {
                Some("ws" | "workspace") => (RenameLevel::Workspace, &parts[2..]),
                Some("tab") => (RenameLevel::Tab, &parts[2..]),
                Some("pane" | "term" | "terminal") => (RenameLevel::Pane, &parts[2..]),
                _ => (RenameLevel::Pane, &parts[1..]),
            };
            let name = rest.join(" ");
            Ok(PaletteCommand::Rename {
                level,
                name: Some(name).filter(|n| !n.is_empty()),
            })
        }
        "pane" if parts.get(1) == Some(&"next") && parts.len() == 2 => Ok(PaletteCommand::NextPane),
        "wsnew" => Ok(PaletteCommand::NewWorkspace),
        "tab" => match parts.get(1).copied() {
            Some("new" | "n" | "create") | None => Ok(PaletteCommand::NewTab),
            Some("close") if parts.len() == 2 => Ok(PaletteCommand::CloseTab),
            Some("rename") if parts.len() == 2 => Ok(PaletteCommand::RenameTab),
            Some("rename") => Ok(PaletteCommand::Rename {
                level: RenameLevel::Tab,
                name: Some(parts[2..].join(" ")),
            }),
            Some("next" | "l") => Ok(PaletteCommand::NextTab),
            Some("prev" | "h") => Ok(PaletteCommand::PrevTab),
            Some(other) => Err(format!(
                "unknown tab command {other:?} (try :tab new|next|prev|rename|close)"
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
        "spawn" => {
            let Some(&role) = parts.get(1) else {
                return Err("usage: :spawn <role> [task...]".to_string());
            };
            let mut rest = &parts[2..];
            let mut choices = std::collections::BTreeMap::new();
            while let [flag @ ("--skill" | "--no-skill"), tail @ ..] = rest {
                let [name, tail @ ..] = tail else {
                    return Err(format!("{flag} requires a skill name"));
                };
                poimen_config::validate_slug(name)?;
                choices.insert((*name).to_string(), *flag == "--skill");
                rest = tail;
            }
            let task = (!rest.is_empty()).then(|| rest.join(" "));
            Ok(PaletteCommand::SpawnRole {
                choices,
                role: role.to_string(),
                task,
            })
        }
        "role" | "roles" => match parts.get(1).copied() {
            None | Some("list" | "ls") => Ok(PaletteCommand::OpenRolesOverlay),
            Some("new" | "create") => {
                let Some(&name) = parts.get(2) else {
                    return Err("usage: :role new <name> [vendor] [skills...]".to_string());
                };
                let vendor = parts.get(3).copied().unwrap_or("claude").to_string();
                let skills = if parts.len() > 4 {
                    parts[4..]
                        .iter()
                        .flat_map(|s| s.split(','))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                } else {
                    Vec::new()
                };
                Ok(PaletteCommand::CreateRole {
                    name: name.to_string(),
                    vendor,
                    skills,
                })
            }
            Some("add-skill" | "attach") => {
                let (Some(&role), Some(&skill)) = (parts.get(2), parts.get(3)) else {
                    return Err("usage: :role add-skill <role> <skill>".to_string());
                };
                Ok(PaletteCommand::RoleAddSkill {
                    role: role.to_string(),
                    skill: skill.to_string(),
                })
            }
            Some(other) => Err(format!(
                "unknown role command {other:?} (try :role list | :role new <name> [vendor] | :role add-skill <role> <skill>)"
            )),
        },
        "skill" | "skills" => match parts.get(1).copied() {
            None | Some("list" | "ls") => Ok(PaletteCommand::OpenSkillsOverlay),
            Some("new" | "create") => {
                let Some(&name) = parts.get(2) else {
                    return Err("usage: :skill new <name> [description...]".to_string());
                };
                let description = if parts.len() > 3 {
                    Some(parts[3..].join(" "))
                } else {
                    None
                };
                Ok(PaletteCommand::CreateSkill {
                    name: name.to_string(),
                    description,
                })
            }
            Some("add" | "attach") => {
                let (Some(&skill), Some(&role)) = (parts.get(2), parts.get(3)) else {
                    return Err("usage: :skill add <skill> <role>".to_string());
                };
                Ok(PaletteCommand::RoleAddSkill {
                    role: role.to_string(),
                    skill: skill.to_string(),
                })
            }
            Some("global") => {
                let Some(&skill) = parts.get(2) else {
                    return Err("usage: :skill global <skill>".to_string());
                };
                Ok(PaletteCommand::ToggleSkillGlobal {
                    skill: skill.to_string(),
                })
            }
            Some(other) => Err(format!(
                "unknown skill command {other:?} (try :skill list | :skill new <name> | :skill add <skill> <role> | :skill global <skill>)"
            )),
        },
        "send-sigquit" | "sigquit" | "send-ctrl-backslash" => Ok(PaletteCommand::SendCtrlBackslash),
        "ro" | "readonly" | "lock" => Ok(PaletteCommand::ToggleReadOnly),
        "intervene" | "rw" | "unlock" => Ok(PaletteCommand::Intervene),
        "diff" | "changes" | "git" | "gs" => Ok(PaletteCommand::OpenChangesOverlay),
        "commit" => {
            if parts.len() < 2 {
                return Err("usage: :commit <message>".to_string());
            }
            Ok(PaletteCommand::GitCommit {
                message: parts[1..].join(" "),
            })
        }
        "tasks" | "top" | "lowmem" | "ps" => Ok(PaletteCommand::OpenTasksOverlay),
        "mesh" | "network" if parts.len() == 1 => Ok(PaletteCommand::OpenNetwork),
        "ssh" => match parts[1..] {
            [] => Ok(PaletteCommand::OpenSsh(None)),
            [dest] => Ok(PaletteCommand::OpenSsh(Some(dest.to_string()))),
            _ => Err("usage: :ssh [user@host:port]".into()),
        },
        "hosts" | "machines" | "wg" => Ok(PaletteCommand::OpenMachinesOverlay),
        "plugins" | "plugin" => Ok(PaletteCommand::OpenPluginsOverlay),
        "remote" | "rt" => match parts[1..] {
            [machine, session] => Ok(PaletteCommand::RemoteTerminal {
                machine: machine.to_string(),
                session: session.to_string(),
                write: false,
            }),
            [machine, session, "write"] => Ok(PaletteCommand::RemoteTerminal {
                machine: machine.to_string(),
                session: session.to_string(),
                write: true,
            }),
            _ => Err("usage: :remote <machine id prefix> <session> [write]".to_string()),
        },
        "work" => Ok(PaletteCommand::Work(
            parts[1..].iter().map(|s| s.to_string()).collect(),
        )),
        "chat" | "chats" => match parts[1..] {
            [] => Ok(PaletteCommand::Chat(None)),
            [workspace] => Ok(PaletteCommand::Chat(Some(workspace.to_string()))),
            _ => Err("usage: :chat [workspace]".to_string()),
        },
        "issue" => match parts[1..] {
            [url] => Ok(PaletteCommand::IssuePreview {
                issue_url: (*url).to_string(),
                role: "coder".to_string(),
            }),
            [url, role] => Ok(PaletteCommand::IssuePreview {
                issue_url: (*url).to_string(),
                role: (*role).to_string(),
            }),
            _ => Err("usage: :issue <URL> [role]".to_string()),
        },
        "catalog" => Ok(PaletteCommand::Catalog(
            parts[1..].iter().map(|s| s.to_string()).collect(),
        )),
        "patterns" => Ok(PaletteCommand::OpenPatternsOverlay),
        "accounts" | "account" | "cuentas" | "usage" | "uso" | "quota" => {
            Ok(PaletteCommand::OpenAccountsOverlay)
        }
        "fanout" | "compare" | "race" => Ok(PaletteCommand::OpenFanout),
        "backlog" | "todo" => Ok(PaletteCommand::OpenBacklogOverlay),
        "runs" => Ok(PaletteCommand::OpenRunsOverlay),
        "events" | "topics" => Ok(PaletteCommand::OpenEventsOverlay),
        "pattern" => match parts.get(1).copied() {
            None | Some("list" | "ls") => Ok(PaletteCommand::OpenPatternsOverlay),
            Some("run" | "start") => {
                let Some(&name) = parts.get(2) else {
                    return Err("usage: :pattern run <name> [task...]".to_string());
                };
                let task = if parts.len() > 3 {
                    Some(parts[3..].join(" "))
                } else {
                    None
                };
                Ok(PaletteCommand::RunPattern {
                    name: name.to_string(),
                    task,
                })
            }
            Some(other) => Err(format!(
                "unknown pattern command {other:?} (try :pattern list | :pattern run <name> [task])"
            )),
        },
        "find" | "history" | "hist" => {
            let rest = trimmed[parts[0].len()..].trim();
            Ok(PaletteCommand::Find(
                (!rest.is_empty()).then(|| rest.to_string()),
            ))
        }
        "resize" => {
            use crate::split::SplitAxis::{Horizontal, Vertical};
            match parts.get(1).copied() {
                Some("=" | "equal") => Ok(PaletteCommand::Resize(None)),
                Some(">" | "wider") => Ok(PaletteCommand::Resize(Some((Vertical, true)))),
                Some("<" | "narrower") => Ok(PaletteCommand::Resize(Some((Vertical, false)))),
                Some("+" | "taller") => Ok(PaletteCommand::Resize(Some((Horizontal, true)))),
                Some("-" | "shorter") => Ok(PaletteCommand::Resize(Some((Horizontal, false)))),
                _ => Err("usage: :resize < | > | + | - | =".to_string()),
            }
        }
        "nb" | "next-blocked" | "attention" | "inbox" | "bandeja" => {
            Ok(PaletteCommand::JumpNextAttention)
        }
        "zoom" | "z" => Ok(PaletteCommand::ToggleZoom),
        "neotree" | "explorer" | "tree" | "sidebar" => Ok(PaletteCommand::ToggleSidebar),
        "summary" | "info" | "inspect" | "session" => Ok(PaletteCommand::ToggleSummary),
        "config" | "settings" | "prefs" => Ok(PaletteCommand::OpenConfig(
            parts.get(1).map(|s| (*s).to_string()),
        )),
        "theme" | "themes" | "temas" => Ok(PaletteCommand::OpenConfig(Some("themes".into()))),
        "reload" | "source" => Ok(PaletteCommand::ReloadConfig),
        "stop" | "bd" | "close" => Ok(PaletteCommand::StopSession),
        "q" | "qa" | "quit" | "detach" => Ok(PaletteCommand::Detach),
        "help" | "h" | "?" => Ok(PaletteCommand::Help),
        other => Err(format!(
            "unknown command :{other} (try :spawn <role>, :role list, :skill list, :ws new, :tabnew, :send-sigquit, :help)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{PaletteCommand, parse_command};

    #[test]
    fn palette_aliases_open_fanout() {
        for name in [":fanout", "compare", ":race"] {
            assert_eq!(
                parse_command(name),
                Ok(PaletteCommand::OpenFanout),
                "{name}"
            );
        }
    }

    #[test]
    fn find_keeps_the_pattern_spaces() {
        assert_eq!(parse_command(":find"), Ok(PaletteCommand::Find(None)));
        assert_eq!(
            parse_command(":find error:  disk full"),
            Ok(PaletteCommand::Find(Some("error:  disk full".into())))
        );
    }

    #[test]
    fn resize_takes_a_direction_or_equal() {
        use crate::split::SplitAxis::{Horizontal, Vertical};
        assert_eq!(parse_command(":resize ="), Ok(PaletteCommand::Resize(None)));
        assert_eq!(
            parse_command(":resize wider"),
            Ok(PaletteCommand::Resize(Some((Vertical, true))))
        );
        assert_eq!(
            parse_command(":resize -"),
            Ok(PaletteCommand::Resize(Some((Horizontal, false))))
        );
        assert!(parse_command(":resize").is_err());
    }

    #[test]
    fn issue_command_parses_url_and_optional_role() {
        assert_eq!(
            parse_command(":issue https://github.com/poimEngine/poimen/issues/346"),
            Ok(PaletteCommand::IssuePreview {
                issue_url: "https://github.com/poimEngine/poimen/issues/346".to_string(),
                role: "coder".to_string(),
            })
        );
        assert_eq!(
            parse_command("issue https://github.com/poimEngine/poimen/issues/346 reviewer"),
            Ok(PaletteCommand::IssuePreview {
                issue_url: "https://github.com/poimEngine/poimen/issues/346".to_string(),
                role: "reviewer".to_string(),
            })
        );
        assert!(parse_command(":issue").is_err());
        assert!(parse_command(":issue a b c").is_err());
    }
}
