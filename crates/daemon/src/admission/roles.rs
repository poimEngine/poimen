//! Keep only user-level reservation tiers. Project settings and client-supplied
//! resource tiers must never grant a Lead reservation.
use super::estimate;
use poimen_config::{RoleResourceTier, config_root, load, user_file, user_lua_file};
use poimen_sdk::{AdmissionRequest, ResourceRole};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct RoleCache(Mutex<Option<Entry>>);

struct Entry {
    stamp: Stamp,
    tiers: BTreeMap<String, RoleResourceTier>,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

type Stamp = [Option<FileStamp>; 4];

fn stamp(root: &Path) -> std::io::Result<Stamp> {
    let inspect = |metadata: std::io::Result<fs::Metadata>| match metadata {
        Ok(m) => Ok(Some(FileStamp {
            device: m.dev(),
            inode: m.ino(),
            modified: (m.mtime(), m.mtime_nsec()),
            // Also invalidate on ownership and permission changes.
            changed: (m.ctime(), m.ctime_nsec()),
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    Ok([
        inspect(fs::metadata(root))?,
        inspect(fs::symlink_metadata(root.join("poimen")))?,
        inspect(fs::symlink_metadata(user_file(root)))?,
        inspect(fs::symlink_metadata(user_lua_file(root)))?,
    ])
}

impl RoleCache {
    pub(crate) fn request(&self, name: Option<&str>, trusted: bool) -> AdmissionRequest {
        // Ignore a panel's POIMEN_ROLE before touching the cache or running Lua.
        let Some(name) = name.filter(|_| trusted) else {
            return estimate(ResourceRole::Active);
        };
        let tier = config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .ok()
        .and_then(|root| self.tier(&root, name));
        estimate(match tier {
            Some(RoleResourceTier::Lead) => ResourceRole::Lead,
            Some(RoleResourceTier::Active) => ResourceRole::Active,
            Some(RoleResourceTier::Idle) => ResourceRole::Idle,
            _ => ResourceRole::Worker,
        })
    }

    fn tier(&self, root: &Path, name: &str) -> Option<RoleResourceTier> {
        let mut cached = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let before = stamp(root).ok()?;
        if let Some(entry) = &*cached
            && entry.stamp == before
        {
            return entry.tiers.get(name).copied();
        }
        // Never reuse a previous Lead grant on an invalid or concurrent edit.
        *cached = None;
        let config = load(root, None, poimen_local::current_uid()).ok()?.config;
        if stamp(root).ok()? != before {
            return None;
        }
        let tiers = config
            .roles
            .into_iter()
            .map(|(key, role)| (key, role.resource_role))
            .collect();
        let entry = cached.insert(Entry {
            stamp: before,
            tiers,
        });
        entry.tiers.get(name).copied()
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    #[test]
    fn a_pane_cannot_name_its_own_reservation_tier() {
        // An unknown role is a Worker for a trusted caller, so the difference below can only
        // come from the client's claim being ignored.
        let roles = RoleCache::default();
        let trusted = roles.request(Some("no-such-role"), true);
        let pane = roles.request(Some("no-such-role"), false);
        assert_eq!(trusted.role, ResourceRole::Worker);
        assert_eq!(pane, roles.request(None, true));
        assert_eq!(pane.role, ResourceRole::Active);
    }

    #[test]
    fn user_config_replacement_lua_and_permissions_invalidate_tiers() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("role-cache-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let roles = RoleCache::default();
        let brain = || roles.tier(&root, "brain");
        assert_eq!(brain(), Some(RoleResourceTier::Lead));
        let dir = root.join("poimen");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = user_file(&root);
        let write = |tier| {
            let tmp = dir.join("config.new");
            fs::write(
                &tmp,
                format!("schema_version=1\n[roles.brain]\nresource_role='{tier}'\n"),
            )
            .unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).unwrap();
            fs::rename(&tmp, &path).unwrap();
        };
        write("active");
        assert_eq!(brain(), Some(RoleResourceTier::Active));
        assert_eq!(brain(), Some(RoleResourceTier::Active));
        write("lead");
        assert_eq!(brain(), Some(RoleResourceTier::Lead));
        fs::write(user_lua_file(&root), "invalid lua !").unwrap();
        fs::set_permissions(user_lua_file(&root), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(brain(), None);
        fs::remove_file(user_lua_file(&root)).unwrap();
        assert_eq!(brain(), Some(RoleResourceTier::Lead));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(brain(), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
