//! git, as the engine runs it: no hooks, no identity of the owner's, never in a repository the
//! environment names. Merges are made with `git merge-tree`, so no work tree is needed and
//! nothing a worker wrote runs.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::{NightError, Result};

fn raw(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    for set in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "commit.gpgsign=false",
        "user.name=FleetOS night shift",
        "user.email=night@fleetos.invalid",
        "safe.directory=*",
        "gc.auto=0",
        // The journal is synced, and names commits: they must outlive a power cut as well.
        "core.fsync=committed",
        "advice.detachedHead=false",
    ] {
        c.args(["-c", set]);
    }
    c.args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    Ok(c.output()?)
}

fn failed(args: &[&str], out: &Output) -> NightError {
    NightError::Git {
        args: args.join(" "),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    }
}

/// Run git in `dir` and give its output, trimmed at the end.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = raw(dir, args)?;
    if !out.status.success() {
        return Err(failed(args, &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

/// Whether git ends well, for the commands that answer with their status.
pub fn holds(dir: &Path, args: &[&str]) -> bool {
    raw(dir, args).is_ok_and(|o| o.status.success())
}

pub fn commit_of(dir: &Path, rev: &str) -> Result<String> {
    git(dir, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])
}

pub fn merge_base(dir: &Path, a: &str, b: &str) -> Result<String> {
    git(dir, &["merge-base", a, b])
}

/// Fetch `commit` of the repository `from` into `into` as `name`.
pub fn take(into: &Path, from: &Path, commit: &str, name: &str) -> Result<()> {
    let from = from.display().to_string();
    git(into, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &from, &format!("+{commit}:{name}")])?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merged {
    Clean(String),
    /// The files git could not merge.
    Conflict(Vec<String>),
}

/// Merge `theirs` into `ours` as a new commit with `message`, moving no branch. With `base`,
/// the change from `base` to `theirs` is applied, which is how a landed merge is taken out.
pub fn merge(dir: &Path, ours: &str, theirs: &str, base: Option<&str>, message: &str) -> Result<Merged> {
    let mut args = vec!["merge-tree", "--write-tree", "--name-only", "--no-messages"];
    let with_base = base.map(|b| format!("--merge-base={b}"));
    args.extend(with_base.as_deref());
    args.extend([ours, theirs]);
    let out = raw(dir, &args)?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = text.lines();
    let tree = lines.next().unwrap_or("").to_owned();
    match out.status.code() {
        Some(0) => {
            let mut args = vec!["commit-tree", &tree, "-m", message, "-p", ours];
            if base.is_none() {
                args.extend(["-p", theirs]);
            }
            Ok(Merged::Clean(git(dir, &args)?))
        }
        Some(1) if !tree.is_empty() => {
            let mut files: Vec<String> = lines.filter(|l| !l.is_empty()).map(str::to_owned).collect();
            files.dedup();
            Ok(Merged::Conflict(files))
        }
        _ => Err(failed(&args, &out)),
    }
}

/// The tree git makes of `theirs` merged into `ours`, and the files in it that it could not merge.
pub fn merged_tree(dir: &Path, ours: &str, theirs: &str) -> Result<(String, Vec<String>)> {
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", ours, theirs];
    let out = raw(dir, &args)?;
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(failed(&args, &out));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut parts = text.split('\0').map(|p| p.trim_matches('\n').to_owned()).filter(|p| !p.is_empty());
    let tree = parts.next().ok_or_else(|| failed(&args, &out))?;
    Ok((tree, parts.collect()))
}

/// Make the work tree at `tree`, a clone of `line` that shares nothing with it, stand at
/// `commit` with nothing left over but ignored files.
pub fn stand_at(tree: &Path, line: &Path, commit: &str) -> Result<()> {
    if !tree.join(".git").exists() {
        std::fs::create_dir_all(tree)?;
        git(tree, &["init", "--quiet"])?;
    }
    take(tree, line, commit, "refs/night/at")?;
    git(tree, &["checkout", "--quiet", "--force", "--detach", commit])?;
    git(tree, &["clean", "-ffdq"])?;
    Ok(())
}

/// `git diff --stat`'s last line, for people.
pub fn shortstat(dir: &Path, from: &str, to: &str) -> String {
    git(dir, &["diff", "--shortstat", from, to]).unwrap_or_default().trim().to_owned()
}
