//! Find and read the configuration files, refusing files that other users could have changed.

use crate::lua::default_lua_template;
use crate::resolve::{Resolved, resolve_with_lua};
use crate::schema::{ConfigError, default_template};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Configuration files are small; anything bigger is a mistake or an attack.
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024;

static SAFE_MODE: AtomicBool = AtomicBool::new(false);

/// For this process only: do not read `init.lua` and do not start plugins (`poimen --safe-mode`).
pub fn enter_safe_mode() {
    SAFE_MODE.store(true, Ordering::Relaxed);
}

pub fn safe_mode() -> bool {
    SAFE_MODE.load(Ordering::Relaxed)
}

pub(crate) fn err(path: &Path, message: impl Into<String>) -> ConfigError {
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

pub(crate) fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub(crate) fn private_directory(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let handle = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir)?;
    if handle.metadata()?.uid() != euid() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unexpected directory owner",
        ));
    }
    handle.set_permissions(fs::Permissions::from_mode(0o700))
}

/// Publish private files without truncating links, special files or an existing file on failure.
pub(crate) fn write_private(path: &Path, content: &[u8], force: bool) -> io::Result<()> {
    let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
    private_directory(dir)?;
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() || m.uid() != euid() || m.nlink() != 1 => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "expected an owned regular file without links",
            ));
        }
        Ok(_) if !force => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "already exists; pass --force to overwrite it",
            ));
        }
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        f.write_all(content)?;
        f.sync_all()?;
        if force {
            fs::rename(&tmp, path)
        } else {
            fs::hard_link(&tmp, path)
        }
    })();
    if result.is_err() || !force {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn write_template(path: PathBuf, content: &str, force: bool) -> Result<PathBuf, ConfigError> {
    write_private(&path, content.as_bytes(), force).map_err(|e| err(&path, e.to_string()))?;
    Ok(path)
}

pub fn write_default_user_config(root: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    write_template(user_file(root), default_template(), force)
}

pub fn write_default_user_lua(root: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    write_template(user_lua_file(root), default_lua_template(), force)
}

pub(crate) fn not_found(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// `<root>/poimen` once it is known to be safe, or `None` when it does not exist.
pub(crate) fn user_dir(root: &Path, euid: u32) -> Result<Option<PathBuf>, ConfigError> {
    // The configuration root is chosen by the user and may be a symlink. Its mode is not checked: on systems
    // with user-private groups a plain `mkdir` yields 775 and that is normal. It must be ours.
    let meta = match fs::metadata(root) {
        Ok(m) => m,
        Err(e) if not_found(&e) => return Ok(None),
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
        Ok(m) => check_private(&dir, &m, true, euid).map(|()| Some(dir)),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(err(&dir, e.to_string())),
    }
}

/// Read optional user TOML and optional user `init.lua`, both enforcing strict private ownership.
#[allow(clippy::type_complexity)]
pub(crate) fn read_user_files(
    root: &Path,
    euid: u32,
) -> Result<(Option<(String, String)>, Option<(String, String)>), ConfigError> {
    if user_dir(root, euid)?.is_none() {
        return Ok((None, None));
    }

    let toml_file = user_file(root);
    let toml = match fs::symlink_metadata(&toml_file) {
        Ok(m) => {
            check_private(&toml_file, &m, false, euid)?;
            Some((
                read_text(&toml_file, Some(euid))?,
                toml_file.display().to_string(),
            ))
        }
        Err(e) if not_found(&e) => None,
        Err(e) => return Err(err(&toml_file, e.to_string())),
    };

    if safe_mode() {
        return Ok((toml, None));
    }
    let lua_file = user_lua_file(root);
    let lua = match fs::symlink_metadata(&lua_file) {
        Ok(m) => {
            check_private(&lua_file, &m, false, euid)?;
            Some((
                read_text(&lua_file, Some(euid))?,
                lua_file.display().to_string(),
            ))
        }
        Err(e) if not_found(&e) => None,
        Err(e) => return Err(err(&lua_file, e.to_string())),
    };

    Ok((toml, lua))
}

pub(crate) fn check_private(
    path: &Path,
    m: &fs::Metadata,
    dir: bool,
    euid: u32,
) -> Result<(), ConfigError> {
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

/// Bound the actual read even if the file grows between stat and read.
pub(crate) fn read_limited(path: &Path, limit: u64, owner: Option<u32>) -> io::Result<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || owner
            .is_some_and(|uid| meta.uid() != uid || meta.mode() & 0o022 != 0 || meta.nlink() != 1)
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected a regular file with safe permissions",
        ));
    }
    let too_large = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("over the {limit} byte limit"),
        )
    };
    if meta.len() > limit {
        return Err(too_large());
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(text)
}

pub(crate) fn read_text(path: &Path, owner: Option<u32>) -> Result<String, ConfigError> {
    read_limited(path, MAX_FILE_BYTES, owner).map_err(|e| err(path, e.to_string()))
}

/// The project file may be changed by anyone who can edit the repository, so it can only tighten limits.
/// It must be a regular file, not a link, and small.
pub(crate) fn read_project(file: &Path) -> Result<Option<(String, String)>, ConfigError> {
    if let Some(dir) = file.parent()
        && dir.file_name() == Some(OsStr::new(".poimen"))
        && fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink())
    {
        return Err(err(
            dir,
            "project configuration must be a directory, not a link",
        ));
    }
    match fs::symlink_metadata(file) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            Err(err(file, "must be a regular file, not a link"))
        }
        Ok(_) => read_text(file, None).map(|t| Some((t, file.display().to_string()))),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(err(file, e.to_string())),
    }
}

/// Read and resolve the user TOML, optional user `init.lua`, and optional project TOML.
pub fn load(root: &Path, project_file: Option<&Path>, euid: u32) -> Result<Resolved, ConfigError> {
    let project = project_file.map(read_project).transpose()?.flatten();
    resolve_project(
        root,
        euid,
        project.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
    )
}

/// Validate a proposed project edit with the same user files as the next load.
pub(crate) fn resolve_project(
    root: &Path,
    euid: u32,
    project: Option<(&str, &str)>,
) -> Result<Resolved, ConfigError> {
    if let Some((text, file)) = project
        && text.len() as u64 > MAX_FILE_BYTES
    {
        return Err(err(Path::new(file), "project configuration exceeds 64 KiB"));
    }
    let (user_toml, user_lua) = read_user_files(root, euid)?;
    resolve_with_lua(
        user_toml.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
        user_lua.as_ref().map(|(t, f)| (t.as_str(), f.as_str())),
        project,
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
