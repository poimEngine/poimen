//! Editing `[mesh]` in the user's `config.toml` for `poimen mesh enable|disable` (#240, "red fácil").
//! The edit goes through the same checks as a hand edit: the result must parse as a valid
//! configuration, or nothing is written. Only the user file is ever written here.
use crate::roles::{load_or_init_toml_table, save_toml_table_private};
use std::io;
use std::path::Path;

/// Turn the network link on or off, and optionally replace the list of relays. Other sections of
/// the file are kept (comments are not: the file is rewritten from its parsed form, as every other
/// `poimen` command that edits it does). Returns the `[mesh]` section as written.
pub fn set_mesh_in_toml(
    path: &Path,
    enabled: bool,
    relays: Option<Vec<String>>,
) -> io::Result<(bool, Vec<String>)> {
    let mut root = load_or_init_toml_table(path)?;
    let mesh = root
        .entry("mesh".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "[mesh] must be a table"))?;
    mesh.insert("enabled".into(), toml::Value::Boolean(enabled));
    if let Some(list) = relays {
        mesh.insert(
            "relays".into(),
            toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
        );
    }
    let relays: Vec<String> = mesh
        .get("relays")
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Refuse what a hand edit would be refused: a bad relay, a broken file.
    let text = toml::to_string_pretty(&root).map_err(io::Error::other)?;
    crate::Config::parse(&text, &path.display().to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    save_toml_table_private(path, &root)?;
    Ok((enabled, relays))
}
