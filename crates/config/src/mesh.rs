//! Editing `[mesh]` in the user's `config.toml` for `poimen mesh enable|disable` (#240, "red fácil").
//! The edit goes through the same checks as a hand edit: the result must parse as a valid
//! configuration, or nothing is written. Only the user file is ever written here.
use crate::roles::{load_or_init_toml_table, save_toml_table_private};
use std::io;
use std::path::Path;

/// Optional edits to `[mesh]` in the user's `config.toml`.
#[derive(Debug, Default, Clone)]
pub struct MeshPatch {
    pub enabled: bool,
    pub relays: Option<Vec<String>>,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub advertise: Option<Vec<String>>,
}

/// Summary of the `[mesh]` section written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshWritten {
    pub enabled: bool,
    pub relays: Vec<String>,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub advertise: Vec<String>,
}

/// Turn the network link on or off, and optionally replace the list of relays. Other sections of
/// the file are kept (comments are not: the file is rewritten from its parsed form, as every other
/// `poimen` command that edits it does). Returns the `[mesh]` section as written.
pub fn set_mesh_in_toml(
    path: &Path,
    enabled: bool,
    relays: Option<Vec<String>>,
) -> io::Result<(bool, Vec<String>)> {
    let written = set_mesh_options_in_toml(
        path,
        MeshPatch {
            enabled,
            relays,
            ..Default::default()
        },
    )?;
    Ok((written.enabled, written.relays))
}

/// Apply `patch` to `[mesh]` in the user's `config.toml`, validating the resulting file with the
/// same rules as a hand edit before saving.
pub fn set_mesh_options_in_toml(path: &Path, patch: MeshPatch) -> io::Result<MeshWritten> {
    let mut edits = vec![MeshOption::Enabled(patch.enabled)];
    if let Some(list) = patch.relays {
        edits.push(MeshOption::Relays(list));
    }
    if patch.port.is_some() {
        edits.push(MeshOption::Port(patch.port));
    }
    if patch.bind.is_some() {
        edits.push(MeshOption::Bind(patch.bind));
    }
    if let Some(list) = patch.advertise {
        edits.push(MeshOption::Advertise(list));
    }
    edit_mesh_options(path, edits)
}

/// Individual user settings. Clearing a fixed port or bind address restores automatic selection.
pub enum MeshOption {
    Enabled(bool),
    Relays(Vec<String>),
    Port(Option<u16>),
    Bind(Option<String>),
    Advertise(Vec<String>),
}

/// Edit only the selected fields, preserving other settings even if another client changed them.
pub fn edit_mesh_options(
    path: &Path,
    edits: impl IntoIterator<Item = MeshOption>,
) -> io::Result<MeshWritten> {
    let mut root = load_or_init_toml_table(path)?;
    let mesh = root
        .entry("mesh".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "[mesh] must be a table"))?;
    let list = |items: Vec<String>| {
        toml::Value::Array(items.into_iter().map(toml::Value::String).collect())
    };
    for edit in edits {
        let (key, value) = match edit {
            MeshOption::Enabled(on) => ("enabled", Some(toml::Value::Boolean(on))),
            MeshOption::Port(port) => ("port", port.map(|p| toml::Value::Integer(i64::from(p)))),
            MeshOption::Bind(ip) => ("bind", ip.map(toml::Value::String)),
            MeshOption::Relays(items) => ("relays", Some(list(items))),
            MeshOption::Advertise(items) => ("advertise", Some(list(items))),
        };
        if let Some(value) = value {
            mesh.insert(key.into(), value);
        } else {
            mesh.remove(key);
        }
    }
    // Refuse what a hand edit would be refused: a bad relay, port, bind, advertise or broken file.
    let text = toml::to_string_pretty(&root).map_err(io::Error::other)?;
    let parsed = crate::Config::parse(&text, &path.display().to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    save_toml_table_private(path, &root)?;
    Ok(MeshWritten {
        enabled: parsed.mesh.enabled,
        relays: parsed.mesh.relays,
        port: parsed.mesh.port,
        bind: parsed.mesh.bind,
        advertise: parsed.mesh.advertise,
    })
}
