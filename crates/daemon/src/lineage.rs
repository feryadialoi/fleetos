//! Process ancestry, used to find which endpoint a hook belongs to (DESIGN.md section 8).
//!
//! An agent starts its `fleetos mcp` server as a direct child, and its hooks as children too
//! (sometimes through a shell). So the agent is the MCP server's parent, and that parent must
//! appear among a hook's first ancestors. `fleetos mcp` registers its ancestry; `fleetos hook` sends
//! its own.
//!
//! Looking further up is wrong: a terminal multiplexer that starts agents without a shell (Rex,
//! tmux) is the grandparent of every agent's MCP server, so it would match any session.

use std::collections::HashMap;
use std::process::Command;

/// How far above a hook its agent may sit: the hook itself, a shell, the agent.
pub const HOOK_LEVEL: usize = 2;
/// Where the agent sits above `fleetos mcp`: its parent.
pub const MCP_LEVEL: usize = 1;

/// This process followed by its ancestors, nearest first, stopping before pid 1. Empty when the
/// process table cannot be read.
pub fn ancestry() -> Vec<u32> {
    let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    chain(
        std::process::id(),
        &parse(&String::from_utf8_lossy(&out.stdout)),
    )
}

/// `pid`'s chain (itself, then its ancestors nearest first, stopping before pid 1) and its
/// process group, from the process table. `None` when the table cannot be read.
pub fn chain_of(pid: u32) -> Option<(Vec<u32>, Option<u32>)> {
    // Without a `ps` of the whole table where the kernel tells of one process: a night asks this
    // for each connection.
    if cfg!(target_os = "linux") && std::path::Path::new("/proc/self/stat").exists() {
        let (ppid, pgid) = stat(pid)?;
        let mut chain = vec![pid];
        let mut above = ppid;
        while above > 1 && !chain.contains(&above) {
            chain.push(above);
            let Some((next, _)) = stat(above) else { break };
            above = next;
        }
        return Some((chain, Some(pgid)));
    }
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let pgid = text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()?.parse::<u32>().ok()? == pid)
            .then(|| it.nth(1)?.parse().ok())
            .flatten()
    });
    Some((chain(pid, &parse(&text)), pgid))
}

/// The parent and process group of `pid`, from `/proc`.
fn stat(pid: u32) -> Option<(u32, u32)> {
    let text = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let text = String::from_utf8_lossy(&text);
    // After the name, which may itself hold spaces and brackets, and the state.
    let mut fields = text.rsplit_once(')')?.1.split_whitespace().skip(1);
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

fn parse(ps: &str) -> HashMap<u32, u32> {
    ps.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect()
}

fn chain(start: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut out = vec![start];
    let mut pid = start;
    while let Some(&ppid) = parents.get(&pid) {
        if ppid <= 1 || out.contains(&ppid) {
            break;
        }
        out.push(ppid);
        pid = ppid;
    }
    out
}

/// The candidate whose agent (the parent of its `fleetos mcp`) is nearest above `hook`, within
/// `HOOK_LEVEL`. Ties go to the candidate listed last (the most recent registration).
pub fn nearest<'a>(
    hook: &[u32],
    candidates: impl IntoIterator<Item = (&'a str, &'a [u32])>,
) -> Option<&'a str> {
    let mut best: Option<((usize, usize), &str)> = None;
    for (name, chain) in candidates {
        let Some(score) = hook
            .iter()
            .take(HOOK_LEVEL + 1)
            .enumerate()
            .find_map(|(i, pid)| {
                chain
                    .iter()
                    .take(MCP_LEVEL + 1)
                    .position(|p| p == pid)
                    .map(|j| (i, j))
            })
        else {
            continue;
        };
        if best.is_none_or(|(b, _)| score <= b) {
            best = Some((score, name));
        }
    }
    best.map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_walks_to_before_init() {
        let t = parse("  1 0\n 10 1\n 20 10\n 30 20\n junk\n");
        assert_eq!(chain(30, &t), vec![30, 20, 10]);
        assert_eq!(chain(99, &t), vec![99]);
    }

    #[test]
    fn chain_of_this_process_matches_its_ancestry_and_group() {
        let (chain, pgid) = chain_of(std::process::id()).expect("process table");
        assert_eq!(chain, ancestry());
        assert!(pgid.is_some());
    }

    #[test]
    fn ancestry_of_this_process_starts_with_it() {
        let a = ancestry();
        assert_eq!(a.first(), Some(&std::process::id()));
    }

    #[test]
    fn nearest_matches_the_agent_not_the_terminal() {
        // Two claude sessions (100, 200) under shells (11, 21) in one terminal (5).
        let mcp_a: &[u32] = &[101, 100, 11, 5];
        let mcp_b: &[u32] = &[201, 200, 21, 5];
        let eps = [("a", mcp_a), ("b", mcp_b)];
        // A hook run by session b directly, and one through a shell.
        assert_eq!(nearest(&[300, 200, 21, 5], eps), Some("b"));
        assert_eq!(nearest(&[301, 302, 100, 11, 5], eps), Some("a"));
        // A session without fleetos (400) only shares the terminal: no match.
        assert_eq!(nearest(&[401, 400, 41, 5], eps), None);
        // Agents a terminal multiplexer (9) starts without a shell share it as grandparent.
        // A hook of session 600, whose own fleetos mcp has not registered yet, must not match.
        let mcp_c: &[u32] = &[501, 500, 9];
        assert_eq!(nearest(&[601, 600, 9], [("c", mcp_c)]), None);
        assert_eq!(nearest(&[502, 500, 9], [("c", mcp_c)]), Some("c"));
        // Two registrations under one agent: the later one wins.
        let again: &[u32] = &[102, 100, 11, 5];
        assert_eq!(
            nearest(&[300, 100], [("a", mcp_a), ("a2", again)]),
            Some("a2")
        );
    }
}
