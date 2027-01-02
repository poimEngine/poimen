//! Atomic user-scope TOML editor for TUI appearance, theme, keymap profile, and layout preferences (#649).

use crate::roles::{load_or_init_toml_table, save_toml_table_private};
use crate::schema::{BorderStyle, ColorDepth, Config, KeymapProfile, LayoutPreset, ThemePreset};
use std::io;
use std::path::Path;

/// One user-scoped UI preference update persisted atomically into `~/.config/poimen/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserPrefEdit {
    ThemePreset(ThemePreset),
    ColorDepth(ColorDepth),
    KeymapProfile(KeymapProfile),
    LayoutPreset(LayoutPreset),
    BorderStyle(BorderStyle),
    ShowTabBar(Option<bool>),
    ShowFooter(bool),
    AsciiOnly(bool),
    Mouse(bool),
}

fn ensure_table<'a>(root: &'a mut toml::Table, section: &str) -> io::Result<&'a mut toml::Table> {
    root.entry(section.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("[{section}] must be a table"),
            )
        })
}

/// Apply one or more TUI/Theme/Keymap edits to the user's `config.toml` (`0600`), validating the
/// full resulting TOML document before persisting and preserving all unrelated sections.
pub fn edit_user_prefs(
    path: &Path,
    edits: impl IntoIterator<Item = UserPrefEdit>,
) -> io::Result<Config> {
    let mut root = load_or_init_toml_table(path)?;
    for edit in edits {
        match edit {
            UserPrefEdit::ThemePreset(preset) => {
                let tbl = ensure_table(&mut root, "theme")?;
                tbl.insert("preset".into(), toml::Value::String(preset.as_str().into()));
            }
            UserPrefEdit::ColorDepth(depth) => {
                let tbl = ensure_table(&mut root, "theme")?;
                tbl.insert(
                    "color_depth".into(),
                    toml::Value::String(depth.as_str().into()),
                );
            }
            UserPrefEdit::KeymapProfile(profile) => {
                let tbl = ensure_table(&mut root, "keymap")?;
                tbl.insert(
                    "profile".into(),
                    toml::Value::String(profile.as_str().into()),
                );
            }
            UserPrefEdit::LayoutPreset(preset) => {
                let tbl = ensure_table(&mut root, "tui")?;
                tbl.insert(
                    "layout_preset".into(),
                    toml::Value::String(preset.as_str().into()),
                );
            }
            UserPrefEdit::BorderStyle(style) => {
                let tbl = ensure_table(&mut root, "tui")?;
                tbl.insert(
                    "border_style".into(),
                    toml::Value::String(style.as_str().into()),
                );
            }
            UserPrefEdit::ShowTabBar(opt) => {
                let tbl = ensure_table(&mut root, "tui")?;
                if let Some(show) = opt {
                    tbl.insert("show_tab_bar".into(), toml::Value::Boolean(show));
                } else {
                    tbl.remove("show_tab_bar");
                }
            }
            UserPrefEdit::ShowFooter(show) => {
                let tbl = ensure_table(&mut root, "tui")?;
                tbl.insert("show_footer".into(), toml::Value::Boolean(show));
            }
            UserPrefEdit::AsciiOnly(ascii) => {
                let tbl = ensure_table(&mut root, "tui")?;
                tbl.insert("ascii_only".into(), toml::Value::Boolean(ascii));
            }
            UserPrefEdit::Mouse(mouse) => {
                let tbl = ensure_table(&mut root, "tui")?;
                tbl.insert("mouse".into(), toml::Value::Boolean(mouse));
            }
        }
    }
    let text = toml::to_string_pretty(&root).map_err(io::Error::other)?;
    let parsed = Config::parse(&text, &path.display().to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    save_toml_table_private(path, &root)?;
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_user_prefs_persists_themes_profiles_and_preserves_other_sections() {
        let dir = std::env::temp_dir().join(format!("poimen-tui-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&dir).unwrap();
        crate::load::write_private(
            &path,
            b"schema_version = 1\n[terminal]\nscrollback_lines = 4200\n",
            true,
        )
        .unwrap();

        let cfg = edit_user_prefs(
            &path,
            [
                UserPrefEdit::ThemePreset(ThemePreset::CatppuccinLatte),
                UserPrefEdit::ColorDepth(ColorDepth::Ansi256),
                UserPrefEdit::KeymapProfile(KeymapProfile::VimK9s),
                UserPrefEdit::LayoutPreset(LayoutPreset::Wide),
                UserPrefEdit::ShowTabBar(Some(true)),
            ],
        )
        .unwrap();

        assert_eq!(cfg.terminal.scrollback_lines, 4200);
        assert_eq!(cfg.theme.preset, ThemePreset::CatppuccinLatte);
        assert_eq!(cfg.theme.color_depth, ColorDepth::Ansi256);
        assert_eq!(cfg.keymap.profile, KeymapProfile::VimK9s);
        assert_eq!(cfg.tui.layout_preset, LayoutPreset::Wide);
        assert_eq!(cfg.tui.show_tab_bar, Some(true));

        let reloaded = Config::parse(&std::fs::read_to_string(&path).unwrap(), "test").unwrap();
        assert_eq!(reloaded.theme.preset, ThemePreset::CatppuccinLatte);
        assert_eq!(reloaded.keymap.profile, KeymapProfile::VimK9s);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
