//! Small ASCII marks that say what runs in a terminal: an AI agent's provider or the foreground process (#212).
//!
//! Marks are 2-3 plain ASCII letters shown as `[Cl]`, valid in `--ascii` and at 80x24. An unknown
//! process gets no mark rather than a wrong one.

use std::collections::HashMap;

/// Mark for a registered agent's provider; unknown providers get the generic agent mark.
pub fn provider_mark(provider: &str) -> &'static str {
    match provider.to_ascii_lowercase().as_str() {
        "claude" => "Cl",
        "codex" => "Cx",
        "gemini" => "Gm",
        _ => "AI",
    }
}

/// Mark for a process name (`comm`), or `None` when it is not one we recognise.
pub fn process_mark(comm: &str) -> Option<&'static str> {
    Some(match comm {
        "claude" => "Cl",
        "codex" => "Cx",
        "gemini" => "Gm",
        "go" | "gopls" | "dlv" => "Go",
        "cargo" | "rustc" | "rustup" | "rust-analyzer" => "Rs",
        "python" | "Python" | "python3" | "pypy3" | "uv" | "pip" => "Py",
        "node" | "npm" | "npx" | "pnpm" | "yarn" | "deno" | "bun" => "Js",
        "vim" | "nvim" | "vi" => "vi",
        "git" | "lazygit" => "git",
        "ssh" | "mosh-client" => "ssh",
        "docker" | "podman" => "dk",
        "make" | "cmake" | "ninja" => "mk",
        _ => return None,
    })
}

fn is_shell(comm: &str) -> bool {
    matches!(comm, "bash" | "zsh" | "fish" | "sh" | "dash" | "ksh" | "nu")
}

/// `pid -> (parent pid, comm)` for every visible process.
pub type ProcTable = HashMap<u32, (u32, String)>;

pub fn read_proc_table() -> ProcTable {
    poimen_local::process::processes()
        .into_iter()
        .map(|p| (p.pid, (p.parent, p.name)))
        .collect()
}

/// Mark for what runs under `root` (the terminal's first process): the deepest recognised
/// descendant wins, so `bash -> cargo -> rustc` shows `Rs`. A shell with no children shows `sh`.
pub fn foreground_mark(root: u32, table: &ProcTable) -> Option<&'static str> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, (ppid, _)) in table {
        children.entry(*ppid).or_default().push(pid);
    }
    let mut best: Option<(usize, u32, &'static str)> = None;
    let mut queue = vec![(root, 0usize)];
    let mut seen = 0;
    while let Some((pid, depth)) = queue.pop() {
        seen += 1;
        if seen > 512 {
            break;
        }
        if let Some((_, comm)) = table.get(&pid)
            && let Some(mark) = process_mark(comm)
            && best.is_none_or(|(d, p, _)| (depth, pid) > (d, p))
        {
            best = Some((depth, pid, mark));
        }
        for &c in children.get(&pid).into_iter().flatten() {
            queue.push((c, depth + 1));
        }
    }
    if let Some((_, _, mark)) = best {
        return Some(mark);
    }
    let (_, comm) = table.get(&root)?;
    (is_shell(comm) && !children.contains_key(&root)).then_some("sh")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> ProcTable {
        rows.iter()
            .map(|&(p, pp, c)| (p, (pp, c.to_string())))
            .collect()
    }

    #[test]
    fn providers_and_processes_have_marks_and_unknowns_have_none() {
        assert_eq!(provider_mark("Claude"), "Cl");
        assert_eq!(provider_mark("codex"), "Cx");
        assert_eq!(provider_mark("gemini"), "Gm");
        assert_eq!(provider_mark("acme"), "AI");
        assert_eq!(process_mark("go"), Some("Go"));
        assert_eq!(process_mark("rustc"), Some("Rs"));
        assert_eq!(process_mark("claude"), Some("Cl"));
        assert_eq!(process_mark("htop-unknown"), None);
        assert!(
            [
                "Cl", "Cx", "Gm", "AI", "Go", "Rs", "Py", "Js", "vi", "git", "ssh", "dk", "mk",
                "sh"
            ]
            .iter()
            .all(|m| m.is_ascii() && m.len() <= 3)
        );
    }

    #[test]
    fn deepest_recognised_descendant_wins_and_idle_shell_is_sh() {
        let t = table(&[(10, 1, "bash"), (11, 10, "cargo"), (12, 11, "rustc")]);
        assert_eq!(foreground_mark(10, &t), Some("Rs"));
        let t = table(&[(10, 1, "bash"), (11, 10, "go"), (12, 11, "main")]);
        assert_eq!(foreground_mark(10, &t), Some("Go"));
        let t = table(&[(10, 1, "bash")]);
        assert_eq!(foreground_mark(10, &t), Some("sh"));
        let t = table(&[(10, 1, "bash"), (11, 10, "mystery")]);
        assert_eq!(
            foreground_mark(10, &t),
            None,
            "unknown process: no mark, not a wrong one"
        );
        assert_eq!(foreground_mark(99, &ProcTable::new()), None);
    }

    #[test]
    fn a_suspended_agent_keeps_its_mark_under_the_shell() {
        // Ctrl+Z stops the agent but leaves it in the shell's tree, so the pane keeps its identity.
        let t = table(&[(10, 1, "zsh"), (11, 10, "claude")]);
        assert_eq!(
            foreground_mark(10, &t),
            Some(process_mark("claude").unwrap())
        );
    }

    #[test]
    fn proc_table_reads_this_process() {
        assert!(read_proc_table().contains_key(&std::process::id()));
    }
}
