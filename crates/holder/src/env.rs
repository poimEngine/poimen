//! Authoritative `POIMEN_*` caller-context environment injection for managed PTYs.

use poimen_domain::topology::{POIMEN_ENV_VARS, PaneContext};
use portable_pty::CommandBuilder;

/// Strip any caller-supplied `POIMEN_*` variables and inject the authoritative pane context.
///
/// Removing all Poimen-owned keys before inserting ensures a parent shell or caller cannot
/// spoof or shadow `POIMEN_ENV`, `POIMEN_MACHINE_ID`, `POIMEN_WORKSPACE_ID`, `POIMEN_TAB_ID`,
/// `POIMEN_PANE_ID`, or `POIMEN_SOCKET`.
pub fn apply_pane_context(cmd: &mut CommandBuilder, ctx: &PaneContext) {
    for var in POIMEN_ENV_VARS {
        cmd.env_remove(var);
    }
    for (key, value) in ctx.to_env_pairs() {
        cmd.env(key, value);
    }
}
