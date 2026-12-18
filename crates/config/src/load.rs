//! Find and read the configuration files, refusing files that other users could have changed.

use crate::lua::default_lua_template;
use crate::resolve::{Resolved, resolve_with_lua};
use crate::schema::{ConfigError, default_template};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Configuration files are small; anything bigger is a mistake or an attack.
const MAX_FILE_BYTES: u64 = 64 * 1024;

fn err(path: &Path, message: impl Into<String>) -> ConfigError {
    ConfigError {
        file: path.display().to_string(),
        key: None,
        message: message.into(),
    }
}

/// `$XDG_CONFIG_HOME` when it is an absolute path, otherwise `$HOME/.config`.
pub fn config_root(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    let abs = |v: &OsStr| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
    xdg_config_home
        .and_then(abs)
        .or_else(|| home.and_then(abs).map(|h| h.join(".config")))
        .ok_or_else(|| ConfigError {
            file: "environment".into(),
            key: None,
            message: "neither XDG_CONFIG_HOME nor HOME is an absolute path".into(),
        })
}

/// The user file lives at `<root>/poimen/config.toml`.
pub fn user_file(root: &Path) -> PathBuf {
    root.join("poimen").join("config.toml")
}

/// Optional user-scope Lua configuration file (`<root>/poimen/init.lua`, issue #100).
pub fn user_lua_file(root: &Path) -> PathBuf {
    root.join("poimen").join("init.lua")
}

/// Write the starter `config.toml` under `<root>/poimen/config.toml` with private `0700`/`0600` modes.
pub fn write_default_user_config(root: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    let dir = root.join("poimen");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| err(&dir, e.to_string()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| err(&dir, e.to_string()))?;

    let path = user_file(root);
    if path.exists() && !force {
        return Err(err(&path, "already exists; pass --force to overwrite it"));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| err(&path, e.to_string()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|e| err(&path, e.to_string()))?;
    f.write_all(default_template().as_bytes())
        .map_err(|e| err(&path, e.to_string()))?;
    f.sync_all().map_err(|e| err(&path, e.to_string()))?;
    Ok(path)
}

/// Write the starter `init.lua` under `<root>/poimen/init.lua` with private `0700`/`0600` modes.
pub fn write_default_user_lua(root: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    let dir = root.join("poimen");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| err(&dir, e.to_string()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| err(&dir, e.to_string()))?;

    let path = user_lua_file(root);
    if path.exists() && !force {
        return Err(err(&path, "already exists; pass --force to overwrite it"));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| err(&path, e.to_string()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|e| err(&path, e.to_string()))?;
    f.write_all(default_lua_template().as_bytes())
        .map_err(|e| err(&path, e.to_string()))?;
    f.sync_all().map_err(|e| err(&path, e.to_string()))?;
    Ok(path)
}

fn not_found(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Read optional user TOML and optional user `init.lua`, both enforcing strict private ownership.
#[allow(clippy::type_complexity)]
fn read_user_files(
    root: &Path,
    euid: u32,
) -> Result<(Option<(String, String)>, Option<(String, String)>), ConfigError> {
    // The configuration root is chosen by the user and may be a symlink. Its mode is not checked: on systems
    // with user-private groups a plain `mkdir` yields 775 and that is normal. It must be ours.
    let meta = match fs::metadata(root) {
        Ok(m) => m,
        Err(e) if not_found(&e) => return Ok((None, None)),
        Err(e) => return Err(err(root, e.to_string())),
    };
    if !meta.is_dir() || meta.uid() != euid {
        return Err(err(
            root,
            "the configuration root must be a directory owned by the current user",
        ));
    }

    // Below the root, everything that can define an executable or execute Lua must be ours and closed to group and others.
    let dir = root.join("poimen");
    match fs::symlink_metadata(&dir) {
        Ok(m) => check_private(&dir, &m, true, euid)?,
        Err(e) if not_found(&e) => return Ok((None, None)),
        Err(e) => return Err(err(&dir, e.to_string())),
    }

    let toml_file = user_file(root);
    let toml = match fs::symlink_metadata(&toml_file) {
        Ok(m) => {
            check_private(&toml_file, &m, false, euid)?;
            Some((read_text(&toml_file)?, toml_file.display().to_string()))
        }
        Err(e) if not_found(&e) => None,
        Err(e) => return Err(err(&toml_file, e.to_string())),
    };

    let lua_file = user_lua_file(root);
    let lua = match fs::symlink_metadata(&lua_file) {
        Ok(m) => {
            check_private(&lua_file, &m, false, euid)?;
            Some((read_text(&lua_file)?, lua_file.display().to_string()))
        }
        Err(e) if not_found(&e) => None,
        Err(e) => return Err(err(&lua_file, e.to_string())),
    };

    Ok((toml, lua))
}

fn check_private(path: &Path, m: &fs::Metadata, dir: bool, euid: u32) -> Result<(), ConfigError> {
    let kind = if dir { "directory" } else { "regular file" };
    if m.file_type().is_symlink() || m.is_dir() != dir || (!dir && !m.is_file()) {
        return Err(err(
            path,
            format!("must be a real {kind}, not a link or another file type"),
        ));
    }
    if m.uid() != euid {
        return Err(err(path, "must be owned by the current user"));
    }
    if m.mode() & 0o022 != 0 {
        return Err(err(
            path,
            format!(
                "is writable by group or others (mode {:o}); run `chmod go-w {}`",
                m.mode() & 0o777,
                path.display()
            ),
        ));
    }
    Ok(())
}

fn read_text(path: &Path) -> Result<String, ConfigError> {
    let len = fs::metadata(path)
        .map_err(|e| err(path, e.to_string()))?
        .len();
    if len > MAX_FILE_BYTES {
        return Err(err(
            path,
            format!("{len} bytes is over the {MAX_FILE_BYTES} byte limit"),
        ));
    }
    fs::read_to_string(path).map_err(|e| err(path, e.to_string()))
}

/// The project file may be changed by anyone who can edit the repository, so it can only tighten limits.
/// It must be a regular file, not a link, and small.
fn read_project(file: &Path) -> Result<Option<(String, String)>, ConfigError> {
    match fs::symlink_metadata(file) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            Err(err(file, "must be a regular file, not a link"))
        }
        Ok(_) => read_text(file).map(|t| Some((t, file.display().to_string()))),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(err(file, e.to_string())),
    }
}

/// Read and resolve the user TOML, optional user `init.lua`, and optional project TOML.
pub fn load(root: &Path, project_file: Option<&Path>, euid: u32) -> Result<Resolved, ConfigError> {
    let (user_toml, user_lua) = read_user_files(root, euid)?;
    let project = project_file.map(read_project).transpose()?.flatten();
    resolve_with_lua(
        user_toml.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
        user_lua.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
        project.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
    )
}

/// The configuration in use. A reload that fails leaves the last valid one in place.
#[derive(Debug, Clone)]
pub struct Current(Resolved);

impl Current {
    pub fn load(root: &Path, project_file: Option<&Path>, euid: u32) -> Result<Self, ConfigError> {
        load(root, project_file, euid).map(Current)
    }

    pub fn get(&self) -> &Resolved {
        &self.0
    }

    pub fn reload(
        &mut self,
        root: &Path,
        project_file: Option<&Path>,
        euid: u32,
    ) -> Result<(), ConfigError> {
        self.0 = load(root, project_file, euid)?;
        Ok(())
    }
}
