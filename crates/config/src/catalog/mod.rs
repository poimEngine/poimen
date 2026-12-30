//! Shared local catalog for the two clients. No daemon handle or launch path.
//! A confirmation rebuilds the proposal from disk, including all policy layers.
mod flows;
mod roles;
mod templates;

use crate::{
    Config, SkillDoc, export_role_toml,
    load::{euid, read_limited, read_project, read_user_files, write_private},
    load_skill_catalog, parse_skill_md, project_skills_dir,
    skills::{MAX_SKILL_BYTES, check_directory, check_root},
    user_skills_dir, validate_slug,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub use flows::{load_reference, load_reference_at};
pub use templates::{REAL_V2_PATTERN_NAMES, starters as builtin_typed_templates};

pub const USAGE: &str = "catalog list [role|skill|pattern] | show KIND NAME | export KIND NAME FILE | import role FILE | import skill|pattern NAME FILE | copy KIND SOURCE NAME | assign PATTERN NODE ROLE [--user|--project]";

#[derive(Debug, Serialize)]
pub struct Report {
    pub status: &'static str,
    pub scope: &'static str,
    pub lines: Vec<String>,
    pub imported: Vec<String>,
    pub path: Option<PathBuf>,
    pub receipt: Option<String>,
}

#[derive(Clone, Copy)]
pub enum Review<'a> {
    Preview,
    Accept(&'a str),
    /// Preserve the original role import command for brand-new names only.
    NewRolesOnly,
}

type Source = Option<(String, String)>;

struct Catalog<'a> {
    root: &'a Path,
    cwd: &'a Path,
    project: bool,
    user: Source,
    lua: Source,
    repo: Source,
    cfg: Config,
    skills: BTreeMap<String, SkillDoc>,
}

struct Proposal {
    names: Vec<String>,
    repeats: bool,
    path: PathBuf,
    content: String,
    lines: Vec<String>,
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn read(path: &Path, max: u64) -> Result<String, String> {
    read_limited(path, max, None).map_err(|e| format!("{}: {e}", path.display()))
}

fn fingerprint(parts: &[&[u8]]) -> String {
    let mut sha = Sha256::new();
    for part in parts {
        sha.update((part.len() as u64).to_le_bytes());
        sha.update(part);
    }
    format!("{:x}", sha.finalize())
}

fn source(src: &Source) -> Option<(&str, &str)> {
    src.as_ref()
        .map(|(text, path)| (text.as_str(), path.as_str()))
}

fn precedence(name: &str, before: &[&str], target: &str) -> String {
    let mut after = before.to_vec();
    if !after.contains(&target) {
        after.push(target);
    }
    after.sort_by_key(|s| match *s {
        "project" => 0,
        "user Lua" => 1,
        "user" => 2,
        _ => 3,
    });
    format!(
        "{name}  {} -> {}",
        if before.is_empty() {
            "new".into()
        } else {
            before.join(" > ")
        },
        after.join(" > ")
    )
}

impl<'a> Catalog<'a> {
    fn open(root: &'a Path, cwd: &'a Path, project: bool) -> Result<Self, String> {
        let (user, lua) = read_user_files(root, euid()).map_err(error)?;
        let repo = read_project(&cwd.join(".poimen/config.toml")).map_err(error)?;
        let cfg = crate::resolve_with_lua(source(&user), source(&lua), source(&repo))
            .map_err(error)?
            .config;
        let skills = load_skill_catalog(
            Some(&user_skills_dir(root)),
            Some(&project_skills_dir(cwd)),
            &cfg.skills,
        )?;
        Ok(Self {
            root,
            cwd,
            project,
            user,
            lua,
            repo,
            cfg,
            skills,
        })
    }

    fn scope(&self) -> &'static str {
        if self.project { "project" } else { "user" }
    }

    fn base(&self) -> PathBuf {
        if self.project {
            self.cwd.join(".poimen")
        } else {
            self.root.join("poimen")
        }
    }

    fn skill(&self, name: &str) -> Result<&SkillDoc, String> {
        self.skills
            .get(name)
            .ok_or_else(|| format!("unknown skill {name}"))
    }

    fn skill_edit(&self, name: &str, content: String) -> Result<Proposal, String> {
        validate_slug(name)?;
        if name == "_global" || content.len() as u64 > MAX_SKILL_BYTES {
            return Err("reserved skill name or document exceeds 64 KiB".into());
        }
        let base = self.base().join("skills");
        let dir = base.join(name);
        check_root(&base).map_err(error)?;
        check_directory(&dir).map_err(error)?;
        let path = dir.join("SKILL.md");
        let (_, description, _) = parse_skill_md(name, &content, &path)?;
        let old = self.skills.get(name);
        if self.project
            && (old.is_some_and(|s| s.is_global)
                || self.cfg.skills.global.iter().any(|s| s == name))
        {
            return Err(format!(
                "project skill {name} cannot replace a global skill"
            ));
        }
        if !self.project
            && base
                .join("_global")
                .join(name)
                .join("SKILL.md")
                .try_exists()
                .map_err(error)?
        {
            return Err(format!("skill {name} is already installed in _global"));
        }
        let layers = old.map(skill_layers).unwrap_or_default();
        let lines = vec![
            precedence(name, &layers, self.scope()),
            format!("  {description}"),
            format!(
                "  disabled = {}",
                self.cfg.skills.disabled.iter().any(|s| s == name)
            ),
        ];
        Ok(Proposal {
            names: vec![name.into()],
            repeats: old.is_some(),
            path,
            content,
            lines,
        })
    }

    fn prepare(&self, args: &[&str]) -> Result<Proposal, String> {
        match args {
            ["import", "role", file] => {
                self.role_edit(&read(Path::new(file), crate::load::MAX_FILE_BYTES)?)
            }
            ["import", "skill", name, file] => {
                self.skill_edit(name, read(Path::new(file), MAX_SKILL_BYTES)?)
            }
            ["import", "pattern", name, file] => {
                self.flow_edit(name, crate::patterns::load(Path::new(file))?)
            }
            ["copy", "role", from, name] => {
                validate_slug(name)?;
                let mut role = self.role(from)?.clone();
                role.name = name.to_string();
                role.can_spawn = false;
                role.permission_ceiling =
                    role.permission_ceiling.min(crate::PermissionCeiling::Edit);
                if role.resource_role == crate::RoleResourceTier::Lead {
                    role.resource_role = crate::RoleResourceTier::Worker;
                }
                self.role_edit(&export_role_toml(&role)?)
            }
            ["copy", "skill", from, name] => {
                let mut skill = self.skill(from)?.clone();
                skill.name = name.to_string();
                self.skill_edit(name, skill.to_markdown())
            }
            ["copy", "pattern", from, name] => {
                let from = from.strip_prefix('@').unwrap_or(from);
                let name = name.strip_prefix('@').unwrap_or(name);
                self.flow_edit(name, self.flow(from)?.0)
            }
            ["assign", name, node, role] => {
                let name = name.strip_prefix('@').unwrap_or(name);
                let mut graph = self.flow(name)?.0;
                let step = graph
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == *node)
                    .ok_or_else(|| format!("unknown node {node}"))?;
                step.role = role.to_string();
                self.flow_edit(name, graph)
            }
            _ => Err(USAGE.into()),
        }
    }

    fn inspect(&self, args: &[&str]) -> Result<Vec<String>, String> {
        match args {
            ["list", "role"] => Ok(self.cfg.roles.keys().cloned().collect()),
            ["list", "skill"] => Ok(self
                .skills
                .values()
                .map(|s| format!("{}  {}", s.name, skill_layers(s).join(" > ")))
                .collect()),
            [] | ["list"] | ["list", "pattern"] => self.pattern_list(),
            ["show", "role", name] => Ok(vec![
                format!(
                    "{}  {}",
                    name,
                    self.role_layers()?
                        .get(*name)
                        .cloned()
                        .unwrap_or_default()
                        .join(" > ")
                ),
                roles::summary(self.role(name)?),
            ]),
            ["show", "skill", name] => {
                let doc = self.skill(name)?;
                Ok(vec![
                    format!("{}  {}", name, skill_layers(doc).join(" > ")),
                    doc.description.clone(),
                    format!("global = {}  disabled = {}", doc.is_global, doc.is_disabled),
                ])
            }
            ["show", "pattern", name] => {
                let name = name.strip_prefix('@').unwrap_or(name);
                let (graph, tiers) = self.flow(name)?;
                let mut lines = vec![format!("@{name}  {}", tiers.join(" > "))];
                lines.extend(self.describe(&graph)?);
                Ok(lines)
            }
            _ => Err(USAGE.into()),
        }
    }

    fn export(&self, kind: &str, name: &str, path: &Path) -> Result<(), String> {
        let data = match kind {
            "role" => export_role_toml(self.role(name)?)?.into_bytes(),
            "skill" => self.skill(name)?.to_markdown().into_bytes(),
            "pattern" => {
                let name = name.strip_prefix('@').unwrap_or(name);
                let (graph, _) = self.flow(name)?;
                match path.extension().and_then(|e| e.to_str()) {
                    Some("json") => graph.to_json()?,
                    Some("toml") => toml::to_string_pretty(&graph).map_err(error)?.into_bytes(),
                    _ => return Err("export a pattern to .json or .toml".into()),
                }
            }
            _ => return Err(USAGE.into()),
        };
        export_new(path, &data)
    }

    fn review(&self, args: &[&str], review: Review<'_>, report: &mut Report) -> Result<(), String> {
        let edit = self.prepare(args)?;
        let limit = poimen_domain::flow::MAX_DOCUMENT_BYTES as u64;
        let old = match read_limited(&edit.path, limit, None) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(error(e)),
        };
        if matches!(args, ["import" | "copy", "role", ..]) {
            let original = if self.project { &self.repo } else { &self.user };
            if old.as_deref() != source(original).map(|s| s.0) {
                return Err("configuration changed during review".into());
            }
        }
        // Include hidden layers and the effective dependency set. Neither the
        // raw documents nor private prompts are returned in a review.
        let mut digest = Sha256::new();
        for src in [&self.user, &self.lua, &self.repo] {
            digest.update(fingerprint(&[src.as_ref().map_or("", |s| &s.0).as_bytes()]));
        }
        for skill in self.skills.values() {
            digest.update(fingerprint(&[
                skill.name.as_bytes(),
                skill.description.as_bytes(),
                skill.body.as_bytes(),
                skill.tier.as_str().as_bytes(),
            ]));
        }
        let receipt = fingerprint(&[
            b"poimen/catalog/v1",
            self.cwd.as_os_str().as_encoded_bytes(),
            edit.path.as_os_str().as_encoded_bytes(),
            args.join("\0").as_bytes(),
            &digest.finalize(),
            &[old.is_some() as u8],
            old.as_deref().unwrap_or("").as_bytes(),
            edit.lines.join("\n").as_bytes(),
            edit.content.as_bytes(),
        ]);
        report.lines = edit.lines;
        report.path = Some(edit.path.clone());
        let approved = match review {
            Review::Accept(value) if value != receipt => {
                return Err("stale catalog review, preview the change again".into());
            }
            Review::Accept(_) => true,
            Review::NewRolesOnly => matches!(args, ["import", "role", _]) && !edit.repeats,
            Review::Preview => false,
        };
        if approved {
            write_private(&edit.path, edit.content.as_bytes(), old.is_some()).map_err(error)?;
            report.status = "saved";
            report.imported = edit.names;
        } else {
            report.lines.insert(
                0,
                format!("Target {} | highest precedence first", self.scope()),
            );
            report.status = "waiting";
            report.receipt = Some(receipt);
        }
        Ok(())
    }
}

/// Write an explicit export without changing directory permissions or following an existing link.
pub fn export_new(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(error)?;
    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(error(e));
    }
    Ok(())
}

fn skill_layers(s: &SkillDoc) -> Vec<&'static str> {
    std::iter::once(s.tier)
        .chain(s.shadowed_tiers.iter().rev().copied())
        .map(|t| t.as_str())
        .collect()
}

pub fn run(root: &Path, cwd: &Path, args: &[String], review: Review<'_>) -> Result<Report, String> {
    let mut words = Vec::with_capacity(args.len());
    let mut scope: Option<bool> = None;
    for arg in args {
        match arg.as_str() {
            "--project" => {
                if scope.replace(true).is_some() {
                    return Err(USAGE.into());
                }
            }
            "--user" => {
                if scope.replace(false).is_some() {
                    return Err(USAGE.into());
                }
            }
            other if other.starts_with("--") => return Err(USAGE.into()),
            other => words.push(other),
        }
    }
    let project = scope.unwrap_or(false);
    let catalog = Catalog::open(root, cwd, project)?;
    let mut report = Report {
        status: "ok",
        scope: catalog.scope(),
        lines: Vec::new(),
        imported: Vec::new(),
        path: None,
        receipt: None,
    };
    match words.as_slice() {
        ["import" | "copy" | "assign", ..] => catalog.review(&words, review, &mut report)?,
        _ if matches!(review, Review::Accept(_)) => return Err(USAGE.into()),
        ["export", kind, name, path] => {
            catalog.export(kind, name, Path::new(path))?;
            report
                .lines
                .push(format!("Exported {kind} {name} to {path}"));
            report.path = Some(path.into());
        }
        _ => report.lines = catalog.inspect(&words)?,
    }
    Ok(report)
}
