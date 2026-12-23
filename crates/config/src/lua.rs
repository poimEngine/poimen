//! Optional user-scope Lua configuration layer (`~/.config/poimen/init.lua`, Neovim-style).
//!
//! Evaluated after `config.toml` and strictly restricted to user scope (project `.poimen/` directories
//! never execute Lua). Supports both `poimen.setup({ ... })` and returning a configuration table.

use crate::schema::{ConfigError, Partial, raw};
use mlua::{ChunkMode, HookTriggers, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, Value};
use std::cell::RefCell;
use std::rc::Rc;

/// Commented Neovim-style starter `init.lua` for `poimen config init --lua`.
pub fn default_lua_template() -> &'static str {
    r##"-- Poimen user Lua configuration (~/.config/poimen/init.lua)
-- Evaluated after config.toml (user scope only; never executed from project repos).
-- Reload live inside `poimen tui` with Ctrl-b r (or your custom reload_config key).

poimen.setup({
  tui = {
    sidebar_open = true,
    border_style = "rounded", -- "rounded" | "plain" | "ascii"
  },
  theme = {
    preset = "dark", -- "dark" | "light" | "ansi"
    -- accent_pty = "#2e8b57",
    -- bar_bg = "#181e2a",
  },
  keymap = {
    prefix = "ctrl-b", -- e.g. "ctrl-b", "ctrl-a", "ctrl-space" (never "ctrl-c")
    reload_config = "r",
    split_vertical = "v",   -- e.g. "v" or "%"
    split_horizontal = "s", -- e.g. "s" or "\""
    next_pane = "o",
    zoom_pane = "z",
  },
})
"##
}

const LUA_MEMORY_BYTES: usize = 8 * 1024 * 1024;
const LUA_INSTRUCTIONS: u32 = 250_000;
const MAX_SETUP_CALLS: usize = 64;

/// A Lua state with an 8 MiB heap and an environment with nothing that reaches outside it.
/// `init.lua` and the plugin processes share it. The caller limits the time.
pub fn restricted_lua() -> mlua::Result<(Lua, Table)> {
    let lua = Lua::new_with(
        StdLib::MATH | StdLib::STRING | StdLib::TABLE | StdLib::UTF8,
        LuaOptions::default(),
    )?;
    lua.set_memory_limit(LUA_MEMORY_BYTES)?;
    // Give the chunk its own globals. In particular, keep file loaders, protected
    // calls (which could catch the budget error), and coroutines out of scope.
    let env = lua.create_table()?;
    for name in [
        "assert", "error", "ipairs", "next", "pairs", "select", "tonumber", "tostring", "type",
        "math", "string", "table", "utf8",
    ] {
        env.set(name, lua.globals().get::<Value>(name)?)?;
    }
    Ok((lua, env))
}

fn config_runtime() -> mlua::Result<(Lua, Table)> {
    let (lua, env) = restricted_lua()?;
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(LUA_INSTRUCTIONS),
        |_, _| Err(mlua::Error::runtime("init.lua instruction limit exceeded")),
    );
    Ok((lua, env))
}

pub(crate) fn eval_lua(source: &str, file: &str) -> Result<Partial, ConfigError> {
    let (lua, env) = config_runtime().map_err(|e| ConfigError {
        file: file.to_owned(),
        key: None,
        message: format!("lua init failed: {e}"),
    })?;
    let collected: Rc<RefCell<Vec<Partial>>> = Rc::new(RefCell::new(Vec::new()));
    let validation_err: Rc<RefCell<Option<ConfigError>>> = Rc::new(RefCell::new(None));

    let collected_cb = collected.clone();
    let err_cb = validation_err.clone();
    let file_owned = file.to_owned();

    let setup_fn = lua
        .create_function(move |lua, val: Value| {
            // The converted patches are Rust allocations outside the Lua heap.
            if collected_cb.borrow().len() >= MAX_SETUP_CALLS {
                return Err(mlua::Error::runtime("too many poimen.setup calls"));
            }
            let patch: raw::Patch = lua
                .from_value(val)
                .map_err(|e| mlua::Error::external(e.to_string()))?;
            match Partial::from_raw_patch(patch, &file_owned) {
                Ok(partial) => {
                    collected_cb.borrow_mut().push(partial);
                    Ok(())
                }
                Err(ce) => {
                    let msg = ce.to_string();
                    *err_cb.borrow_mut() = Some(ce);
                    Err(mlua::Error::external(msg))
                }
            }
        })
        .map_err(|e| ConfigError {
            file: file.to_owned(),
            key: None,
            message: format!("lua init failed: {e}"),
        })?;

    let poimen_tbl = lua.create_table().map_err(|e| ConfigError {
        file: file.to_owned(),
        key: None,
        message: format!("lua init failed: {e}"),
    })?;
    poimen_tbl.set("setup", setup_fn).map_err(|e| ConfigError {
        file: file.to_owned(),
        key: None,
        message: format!("lua init failed: {e}"),
    })?;
    env.set("poimen", poimen_tbl).map_err(|e| ConfigError {
        file: file.to_owned(),
        key: None,
        message: format!("lua init failed: {e}"),
    })?;

    let returned: Value = match lua
        .load(source)
        .set_mode(ChunkMode::Text)
        .set_environment(env)
        .set_name(file)
        .eval()
    {
        Ok(v) => v,
        Err(e) => {
            if let Some(ce) = validation_err.borrow_mut().take() {
                return Err(ce);
            }
            return Err(ConfigError {
                file: file.to_owned(),
                key: None,
                message: format!("lua error: {e}"),
            });
        }
    };

    let mut merged = Partial::default();
    for p in collected.borrow_mut().drain(..) {
        p.check_validation(merged.validation, file)?;
        merged = merged.merge(p);
    }

    if let Value::Table(_) = returned {
        let patch: raw::Patch = lua.from_value(returned).map_err(|e| ConfigError {
            file: file.to_owned(),
            key: None,
            message: format!("lua returned invalid config table: {e}"),
        })?;
        let partial = Partial::from_raw_patch(patch, file)?;
        partial.check_validation(merged.validation, file)?;
        merged = merged.merge(partial);
    }

    Ok(merged)
}
