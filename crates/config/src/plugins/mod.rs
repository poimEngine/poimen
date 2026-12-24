//! Local Lua plugins: `<root>/poimen/plugins/<id>/{plugin.toml,main.lua}` (#175).
//!
//! This module only reads and validates. Nothing here runs plugin code, and a valid plugin that the
//! user file enables is still inactive until the operator approves it on this machine (#178).

use crate::load::{MAX_FILE_BYTES, check_private, err, not_found, read_text, user_dir, user_file};
use crate::roles::{load_or_init_toml_table, save_toml_table_private};
use crate::schema::ConfigError;
use crate::skills::validate_slug;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const API_VERSION: u32 = 1;
/// The largest `main.lua` that `check` accepts.
pub const MAX_CODE_BYTES: u64 = MAX_FILE_BYTES;
const MANIFEST_FILE: &str = "plugin.toml";
const ENTRY_FILE: &str = "main.lua";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    SessionsRead,
    UiNotify,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionsRead => "sessions.read",
            Self::UiNotify => "ui.notify",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::SessionsRead, Self::UiNotify]
            .into_iter()
            .find(|p| p.as_str() == name)
    }
}

/// What a permission lets a plugin do, in words for the person who approves it.
pub fn explain(permission: &str) -> &'static str {
    match Permission::parse(permission) {
        Some(Permission::SessionsRead) => "know when a session ends (not what it shows or runs)",
        Some(Permission::UiNotify) => "show you one short notice per event",
        None => "use a permission that this version does not know",
    }
}

/// A plugin whose files passed validation. It says nothing about approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub id: String,
    pub version: String,
    pub permissions: BTreeSet<Permission>,
    /// The exact text that was validated. Approve and run these, never a second read of the files.
    pub manifest: String,
    pub code: String,
}

impl Plugin {
    /// SHA-256 of the manifest and the code, each after its length, in hexadecimal. This is what
    /// the operator approves.
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for text in [&self.manifest, &self.code] {
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text);
        }
        format!("{:x}", hash.finalize())
    }
}

/// Write `[plugins.<id>] enabled` in the user's `config.toml`. The other sections are kept, but not
/// the comments. A result that is not a valid configuration is not written.
pub fn set_enabled(root: &Path, id: &str, enabled: bool) -> io::Result<()> {
    let bad = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
    validate_slug(id).map_err(bad)?;
    let path = user_file(root);
    let mut doc = load_or_init_toml_table(&path)?;
    let mut entry = toml::Table::new();
    entry.insert("enabled".into(), toml::Value::Boolean(enabled));
    doc.entry("plugins")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| bad("[plugins] must be a table".into()))?
        .insert(id.into(), toml::Value::Table(entry));
    let text = toml::to_string_pretty(&doc).map_err(io::Error::other)?;
    crate::Config::parse(&text, &path.display().to_string()).map_err(|e| bad(e.to_string()))?;
    save_toml_table_private(&path, &doc)
}

#[derive(Deserialize)]
struct ApiProbe {
    api: Option<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    version: String,
    #[serde(rename = "api")]
    _api: u32,
    entry: String,
    permissions: Vec<String>,
}

/// `<root>/poimen/plugins`, or `None` when it does not exist.
fn plugins_dir(root: &Path, euid: u32) -> Result<Option<PathBuf>, ConfigError> {
    let Some(dir) = user_dir(root, euid)?.map(|d| d.join("plugins")) else {
        return Ok(None);
    };
    match fs::symlink_metadata(&dir) {
        Ok(m) => check_private(&dir, &m, true, euid).map(|()| Some(dir)),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(err(&dir, e.to_string())),
    }
}

/// Validate one plugin by id, without running it.
pub fn check(root: &Path, id: &str, euid: u32) -> Result<Plugin, ConfigError> {
    // Before touching the disk: a valid id is a single path component.
    validate_slug(id).map_err(|m| ConfigError {
        file: root.join("poimen/plugins").display().to_string(),
        key: Some("id".into()),
        message: m,
    })?;
    let dir = plugins_dir(root, euid)?
        .unwrap_or_else(|| root.join("poimen/plugins"))
        .join(id);
    let inspect = |path: &Path, is_dir| {
        let meta = fs::symlink_metadata(path).map_err(|e| err(path, e.to_string()))?;
        check_private(path, &meta, is_dir, euid)
    };
    let read = |name: &str| {
        let path = dir.join(name);
        inspect(&path, false)?;
        read_text(&path, Some(euid)).map(|text| (path, text))
    };
    inspect(&dir, true)?;
    let (manifest_path, manifest) = read(MANIFEST_FILE)?;
    let (version, permissions) = parse_manifest(&manifest, id, &manifest_path)?;
    let (code_path, code) = read(ENTRY_FILE)?;
    if code.starts_with('\x1b') {
        return Err(err(&code_path, "must be Lua source, not compiled code"));
    }
    Ok(Plugin {
        id: id.to_owned(),
        version,
        permissions,
        manifest,
        code,
    })
}

fn parse_manifest(
    text: &str,
    id: &str,
    path: &Path,
) -> Result<(String, BTreeSet<Permission>), ConfigError> {
    let bad = |key: &str, message: String| ConfigError {
        file: path.display().to_string(),
        key: Some(key.to_owned()),
        message,
    };
    // The API goes first: a manifest for a newer one may have keys this build does not know.
    let probe: ApiProbe = toml::from_str(text).map_err(|e| err(path, e.to_string()))?;
    match probe.api {
        Some(toml::Value::Integer(v)) if v == i64::from(API_VERSION) => {}
        Some(v) => {
            return Err(bad(
                "api",
                format!("unsupported value {v}; this build supports {API_VERSION}"),
            ));
        }
        None => {
            return Err(bad(
                "api",
                format!("missing; this build supports {API_VERSION}"),
            ));
        }
    }
    let raw: RawManifest = toml::from_str(text).map_err(|e| err(path, e.to_string()))?;
    if raw.id != id {
        return Err(bad(
            "id",
            format!("{:?} must match its directory, {id:?}", raw.id),
        ));
    }
    semver::Version::parse(&raw.version).map_err(|e| {
        bad(
            "version",
            format!("{:?} is not a semantic version: {e}", raw.version),
        )
    })?;
    if raw.entry != ENTRY_FILE {
        return Err(bad(
            "entry",
            format!("{:?} is not allowed; it must be {ENTRY_FILE:?}", raw.entry),
        ));
    }
    let mut permissions = BTreeSet::new();
    for name in raw.permissions {
        let p = Permission::parse(&name)
            .ok_or_else(|| bad("permissions", format!("unknown permission {name:?}")))?;
        if !permissions.insert(p) {
            return Err(bad("permissions", format!("{name:?} is repeated")));
        }
    }
    Ok((raw.version, permissions))
}

/// Validate every plugin directory. Each one has its own result, so a broken plugin does not hide
/// the rest. Regular files and names starting with a dot are ignored.
pub fn discover(
    root: &Path,
    euid: u32,
) -> Result<BTreeMap<String, Result<Plugin, ConfigError>>, ConfigError> {
    let mut found = BTreeMap::new();
    let Some(dir) = plugins_dir(root, euid)? else {
        return Ok(found);
    };
    let fail = |e: std::io::Error| err(&dir, e.to_string());
    for entry in fs::read_dir(&dir).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || entry.file_type().map_err(fail)?.is_file() {
            continue;
        }
        let result = check(root, &name, euid);
        found.insert(name, result);
    }
    Ok(found)
}
