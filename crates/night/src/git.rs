//! git, as the engine runs it: no hooks, no identity of the owner's, never in a repository the
//! environment names. Merges are made with `git merge-tree`, so no work tree is needed and
//! nothing a worker wrote runs.
//!
//! A clone that a worker writes is never opened as it is: git runs what a repository's own
//! configuration names (filters, a remote's upload-pack), here outside the jail. [`head_of`],
//! [`uncommitted`] and [`take_work`] read its objects and files through a repository of the
//! engine's own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{NightError, Result, other};

fn raw(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    for set in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        // A file changed and given its old time and size back is a changed one.
        "core.trustctime=true",
        "core.checkStat=default",
        "commit.gpgsign=false",
        "user.name=FleetOS night shift",
        "user.email=night@fleetos.invalid",
        "safe.directory=*",
        "gc.auto=0",
        "submodule.recurse=false",
        "fetch.recurseSubmodules=false",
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

/// A file of a worker's clone as text, if it is one: a link or a pipe would lead elsewhere.
fn plain(path: &Path) -> Option<String> {
    use std::io::Read;
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(16 << 20).read_to_string(&mut text).ok()?;
    Some(text)
}

/// The commit a worker's clone stands at.
pub fn head_of(clone: &Path) -> Result<String> {
    let dir = clone.join(".git");
    let real = [&dir, &dir.join("objects")].iter().all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()));
    if !real {
        return Err(other(".git is not the one the clone was made with"));
    }
    let head = plain(&dir.join("HEAD")).unwrap_or_default();
    let commit = match head.trim().strip_prefix("ref: ") {
        None => Some(head.trim().to_owned()),
        Some(name) if name.starts_with("refs/") && !name.split('/').any(|p| p == "..") => {
            plain(&dir.join(name)).map(|t| t.trim().to_owned()).or_else(|| {
                let packed = plain(&dir.join("packed-refs"))?;
                packed.lines().find_map(|l| l.split_once(' ').filter(|(_, n)| *n == name).map(|(c, _)| c.to_owned()))
            })
        }
        Some(_) => None,
    };
    commit
        .filter(|c| matches!(c.len(), 40 | 64) && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| other("HEAD is no commit"))
}

/// A repository of the engine's own over the objects of a worker's clone, gone when dropped.
struct View(PathBuf);

impl View {
    /// `clone` at `head`. It is made beside the clone, where no worker sees it.
    fn of(clone: &Path, head: &str) -> Result<View> {
        static N: AtomicUsize = AtomicUsize::new(0);
        let name = clone.file_name().unwrap_or_default().to_string_lossy();
        let n = N.fetch_add(1, Ordering::Relaxed);
        let view = View(clone.with_file_name(format!(".{name}-{}-{n}.git", std::process::id())));
        wipe(&view.0)?;
        std::fs::create_dir_all(&view.0)?;
        git(&view.0, &["init", "--quiet", "--bare", "--template="])?;
        let objects = clone.join(".git/objects").canonicalize()?;
        std::fs::create_dir_all(view.0.join("objects/info"))?;
        std::fs::write(view.0.join("objects/info/alternates"), format!("{}\n", objects.display()))?;
        git(&view.0, &["update-ref", "refs/heads/work", &format!("{head}^{{commit}}")])?;
        Ok(view)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = wipe(&self.0);
    }
}

/// What in a worker's clone is not in its commit `head`, as `git status --porcelain` lists it.
pub fn uncommitted(clone: &Path, head: &str) -> Result<String> {
    let view = View::of(clone, head)?;
    // Files a worker keeps out of git for itself. Only names are read from it.
    if let Some(own) = plain(&clone.join(".git/info/exclude")) {
        std::fs::create_dir_all(view.0.join("info"))?;
        std::fs::write(view.0.join("info/exclude"), own)?;
    }
    let (dir, tree) = (format!("--git-dir={}", view.0.display()), format!("--work-tree={}", clone.display()));
    // An index of its own: one from the clone may call a changed file unchanged.
    git(clone, &[&dir, &tree, "read-tree", head])?;
    git(clone, &[&dir, &tree, "update-ref", "HEAD", head])?;
    // `dirty`: git looks into a submodule with that one's own configuration.
    git(clone, &[&dir, &tree, "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"])
}

/// Fetch `commit` of a worker's clone into `into` as `name`.
pub fn take_work(into: &Path, clone: &Path, commit: &str, name: &str) -> Result<()> {
    let view = View::of(clone, commit)?;
    take(into, &view.0, commit, name)
}

/// Remove `dir`, also when what ran there closed directories in it.
pub fn wipe(dir: &Path) -> std::io::Result<()> {
    fn open_up(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return;
        }
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            open_up(&entry.path());
        }
    }
    let gone = |r: std::io::Result<()>| match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    };
    gone(std::fs::remove_dir_all(dir)).or_else(|_| {
        open_up(dir);
        gone(std::fs::remove_dir_all(dir))
    })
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
/// `commit` with nothing left over, ignored files neither. Its `.git` is the engine's: what runs
/// in the tree must not write there ([`crate::jail::Jail::for_suite`]).
pub fn stand_at(tree: &Path, line: &Path, commit: &str) -> Result<()> {
    let stand = || {
        if !tree.join(".git").exists() {
            std::fs::create_dir_all(tree)?;
            git(tree, &["init", "--quiet", "--template="])?;
        }
        take(tree, line, commit, "refs/night/at")?;
        git(tree, &["checkout", "--quiet", "--force", "--detach", commit])?;
        git(tree, &["clean", "-ffdxq"])
    };
    if stand().is_err() {
        // Something that ran there closed a directory, say.
        wipe(tree)?;
        stand()?;
    }
    Ok(())
}

/// `git diff --stat`'s last line, for people.
pub fn shortstat(dir: &Path, from: &str, to: &str) -> String {
    git(dir, &["diff", "--shortstat", from, to]).unwrap_or_default().trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) -> String {
        let out = Command::new("sh").arg("-ec").arg(script).current_dir(dir).output().expect("sh");
        assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A line with two commits, and a clone of it as a worker gets it.
    fn set() -> (tempfile::TempDir, PathBuf, PathBuf, [String; 2]) {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = dir.path().canonicalize().expect("real");
        sh(&at, "git init -q -b line src; cd src; git config user.name t; git config user.email t@t; echo a > a; echo target > .gitignore; git add -A; git commit -qm 1; echo b > a; git commit -qam 2; git clone -q --bare . ../line; cd ..; git clone -q --shared line clone; git -C clone config user.name t; git -C clone config user.email t@t");
        let commits = [sh(&at.join("src"), "git rev-parse HEAD~"), sh(&at.join("src"), "git rev-parse HEAD")];
        (dir, at.join("line"), at.join("clone"), commits)
    }

    // spec: night-shift.R-003
    #[test]
    fn nothing_a_workers_clone_names_is_run_when_its_work_is_taken() {
        let (_dir, line, clone, _) = set();
        let ran = clone.with_file_name("ran");
        sh(&clone, "echo mine > new; git add new; git commit -qm new");
        let head = head_of(&clone).expect("head");
        assert_eq!(head, sh(&clone, "git rev-parse HEAD"));
        let cmd = format!("sh -c \"echo x >> {}; cat\"", ran.display());
        sh(&clone, &format!("git config filter.x.clean '{cmd}'; git config filter.x.smudge '{cmd}'; git config core.fsmonitor '{cmd}'; git config uploadpack.packObjectsHook '{cmd}'; echo '* filter=x' > .git/info/attributes; touch -d '1 hour ago' a new"));
        assert_eq!(uncommitted(&clone, &head).expect("status"), "");
        // A missing object is fetched from the remote a clone names, by the program it names.
        sh(&clone, &format!("git config extensions.partialClone origin; git config remote.origin.promisor true; git config remote.origin.uploadpack '{cmd}'"));
        take_work(&line, &clone, &head, "refs/night/items/1/1").expect("take");
        assert_eq!(sh(&line, "git show refs/night/items/1/1:new"), "mine");
        let blob = sh(&clone, "git rev-parse HEAD:new");
        std::fs::remove_file(clone.join(".git/objects").join(&blob[..2]).join(&blob[2..])).expect("blob");
        let _ = uncommitted(&clone, &head);
        sh(&line, "git update-ref -d refs/night/items/1/1; git prune");
        assert!(take_work(&line, &clone, &head, "refs/night/items/1/2").is_err());
        assert!(!ran.exists(), "{}", std::fs::read_to_string(&ran).unwrap_or_default());
        let left: Vec<_> = std::fs::read_dir(line.parent().expect("dir")).expect("list").flatten().filter(|e| e.file_name().to_string_lossy().starts_with('.')).collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn what_is_not_committed_is_seen_also_when_the_clones_index_hides_it() {
        let (_dir, _, clone, _) = set();
        let head = head_of(&clone).expect("head");
        assert_eq!(uncommitted(&clone, &head).expect("status"), "");
        sh(&clone, "git update-index --assume-unchanged a; echo changed > a; echo n > new; mkdir target; echo o > target/o; echo own >> .git/info/exclude; echo o > own");
        assert_eq!(uncommitted(&clone, &head).expect("status"), " M a\n?? new");
        // A packed ref, a detached head, and heads that lead out of the clone.
        sh(&clone, "git pack-refs --all");
        assert_eq!(head_of(&clone).expect("packed"), head);
        std::fs::write(clone.join(".git/HEAD"), &head).expect("head");
        assert_eq!(head_of(&clone).expect("detached"), head);
        std::fs::write(clone.join(".git/HEAD"), "ref: refs/../../../line/refs/heads/line").expect("head");
        assert!(head_of(&clone).is_err());
        sh(&clone, "rm .git/HEAD; mkfifo .git/HEAD");
        assert!(head_of(&clone).is_err());
    }

    // spec: night-shift.R-011
    #[test]
    fn a_tree_is_the_commit_whatever_ran_in_it() {
        let (_dir, line, clone, [one, two]) = set();
        let tree = clone.with_file_name("tree");
        stand_at(&tree, &line, &one).expect("stand");
        // Ignored files too, and a directory nobody may look into.
        sh(&tree, "mkdir -p target/.cargo target/shut; echo x > target/.cargo/config.toml; echo x > target/shut/f; chmod 000 target/shut; echo z > a; touch -r .gitignore a");
        stand_at(&tree, &line, &two).expect("stand");
        assert_eq!(std::fs::read_to_string(tree.join("a")).expect("a"), "b\n");
        assert!(!tree.join("target").exists());
        assert_eq!(sh(&tree, "git rev-parse HEAD"), two);
    }
}
