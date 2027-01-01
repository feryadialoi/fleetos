//! The files of a git folder, kept as a commit under `refs/fleetos/` (specs/rewind.md R-001).
//! The index, the branches and the files are only read, and what git ignores stays out. Each file
//! is stored with its own bytes: no filter, no end-of-line rule and no hook of the repository
//! runs.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

/// How long keeping the files may take before a turn goes on without.
pub const LIMIT: Duration = Duration::from_secs(10);
/// The most files of a folder, and the most bytes of one and of all new ones.
const FILES: usize = 100_000;
const FILE_BYTES: u64 = 20 << 20;
const NEW_BYTES: u64 = 1 << 30;
/// The tasks whose files are kept for each worker.
const KEPT: usize = 50;

const LINK: &str = "120000";

/// A file as a commit has it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub mode: String,
    pub oid: String,
}

pub type Tree = BTreeMap<String, Entry>;

/// What says that a file is as it was when it was hashed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    size: u64,
    changed: (i64, i64, i64, i64),
    ino: u64,
}

/// The hashes of the files seen, by folder, so that a turn reads only what changed.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<PathBuf, Seen>>);

/// The stamp and hash of each file of one folder.
type Seen = HashMap<String, (Stamp, String)>;

impl Cache {
    fn of(&self, root: &Path) -> Seen {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).get(root).cloned().unwrap_or_default()
    }

    fn set(&self, root: &Path, seen: Seen) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(root.to_owned(), seen);
    }
}

pub struct Snapshot {
    pub commit: String,
    /// Files that are there and are not in the commit.
    pub skipped: Vec<String>,
}

/// Git in `root`, without anything a repository's config could make it run. Ends with the call
/// that waits for it.
async fn git(root: &Path, args: &[&str], index: Option<&Path>, stdin: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    let mut c = Command::new("git");
    c.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-C"])
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .envs([("GIT_AUTHOR_NAME", "FleetOS"), ("GIT_AUTHOR_EMAIL", "fleetos@localhost")])
        .envs([("GIT_COMMITTER_NAME", "FleetOS"), ("GIT_COMMITTER_EMAIL", "fleetos@localhost")])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(index) = index {
        c.env("GIT_INDEX_FILE", index);
    }
    let mut child = c.spawn().map_err(|e| format!("git: {e}"))?;
    let pipe = child.stdin.take();
    // Written while its output is read: either may fill a pipe.
    let write = async {
        if let (Some(mut pipe), Some(bytes)) = (pipe, stdin) {
            let _ = pipe.write_all(&bytes).await;
        }
    };
    let (_, out) = tokio::join!(write, child.wait_with_output());
    let out = out.map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!("git {}: {}", args.first().unwrap_or(&""), said.trim().lines().last().unwrap_or("it failed")))
}

fn line(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_owned()
}

/// The top folder of the repository `cwd` is in.
pub async fn root_of(cwd: &Path) -> Option<PathBuf> {
    let top = line(git(cwd, &["rev-parse", "--show-toplevel"], None, None).await.ok()?);
    (!top.is_empty()).then(|| PathBuf::from(top))
}

/// A file found in the folder, before it is hashed.
struct Found {
    path: String,
    mode: &'static str,
    stamp: Stamp,
}

/// The files of `listed` that are there, and those that cannot be kept.
fn stat(root: &Path, listed: Vec<u8>) -> Result<(Vec<Found>, Vec<String>), String> {
    let (mut found, mut skipped) = (Vec::new(), Vec::new());
    let mut names: Vec<&[u8]> = listed.split(|b| *b == 0).filter(|n| !n.is_empty()).collect();
    names.sort_unstable();
    names.dedup();
    if names.len() > FILES {
        return Err(format!("the folder has more than {FILES} files"));
    }
    for name in names {
        let path = Path::new(std::ffi::OsStr::from_bytes(name));
        // Gone, or a folder: a submodule or a repository of its own.
        let Ok(meta) = fs::symlink_metadata(root.join(path)) else { continue };
        if meta.is_dir() {
            continue;
        }
        let text = std::str::from_utf8(name).ok().filter(|t| !t.contains('\n'));
        let mode = match meta.file_type() {
            t if t.is_symlink() => LINK,
            t if t.is_file() && meta.permissions().mode() & 0o111 != 0 => "100755",
            t if t.is_file() => "100644",
            _ => continue,
        };
        match text {
            Some(text) if meta.len() <= FILE_BYTES => {
                let stamp = Stamp {
                    size: meta.len(),
                    changed: (meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()),
                    ino: meta.ino(),
                };
                found.push(Found { path: text.to_owned(), mode, stamp });
            }
            _ => skipped.push(String::from_utf8_lossy(name).into_owned()),
        }
    }
    Ok((found, skipped))
}

async fn take(root: &Path, scratch: &Path, cache: &Cache) -> Result<Snapshot, String> {
    let listed = git(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"], None, None).await?;
    let began = SystemTime::now();
    let at = root.to_owned();
    let (found, skipped) =
        tokio::task::spawn_blocking(move || stat(&at, listed)).await.map_err(|e| e.to_string())??;
    let seen = cache.of(root);
    let mut oids: Vec<Option<String>> =
        found.iter().map(|f| seen.get(&f.path).filter(|s| s.0 == f.stamp).map(|s| s.1.clone())).collect();
    let new: Vec<usize> = (0..found.len()).filter(|i| oids[*i].is_none() && found[*i].mode != LINK).collect();
    let bytes: u64 = new.iter().map(|i| found[*i].stamp.size).sum();
    if bytes > NEW_BYTES {
        return Err("the folder has more than 1 GiB to keep".into());
    }
    if !new.is_empty() {
        let names: String = new.iter().map(|i| format!("{}\n", found[*i].path)).collect();
        let out = git(root, &["hash-object", "-w", "--no-filters", "--stdin-paths"], None, Some(names.into_bytes())).await?;
        let out = line(out);
        let got: Vec<&str> = out.lines().collect();
        if got.len() != new.len() {
            return Err("git did not hash every file".into());
        }
        for (i, oid) in new.iter().zip(got) {
            oids[*i] = Some(oid.to_owned());
        }
    }
    // The text of a link is what is kept of it, not the file it leads to.
    for (i, f) in found.iter().enumerate() {
        if f.mode != LINK || oids[i].is_some() {
            continue;
        }
        let target = fs::read_link(root.join(&f.path)).map_err(|e| e.to_string())?;
        let target = target.as_os_str().as_bytes().to_vec();
        oids[i] = Some(line(git(root, &["hash-object", "-w", "--no-filters", "--stdin"], None, Some(target)).await?));
    }
    let mut info = Vec::new();
    for (f, oid) in found.iter().zip(&oids) {
        let oid = oid.as_deref().ok_or("a file was not hashed")?;
        info.extend(format!("{} {oid}\t{}\0", f.mode, f.path).into_bytes());
    }
    fs::create_dir_all(scratch).map_err(|e| e.to_string())?;
    let index = scratch.join(format!("{}.index", Uuid::now_v7().simple()));
    let made = async {
        git(root, &["update-index", "-z", "--index-info"], Some(&index), Some(info)).await?;
        let tree = line(git(root, &["write-tree"], Some(&index), None).await?);
        Ok::<_, String>(line(git(root, &["commit-tree", &tree, "-m", "files kept by FleetOS"], None, None).await?))
    }
    .await;
    let _ = fs::remove_file(&index);
    let commit = made?;
    // A file written in the last moments may be written again within the same stamp.
    let settled = began.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) - 2;
    let next = found
        .into_iter()
        .zip(oids)
        .filter_map(|(f, oid)| (f.stamp.changed.0 < settled).then(|| Some((f.path, (f.stamp, oid?))))?)
        .collect();
    cache.set(root, next);
    Ok(Snapshot { commit, skipped })
}

/// Keep the files of the repository at `root` as they are, within `limit`.
pub async fn snapshot(root: &Path, scratch: &Path, cache: &Cache, limit: Duration) -> Result<Snapshot, String> {
    let start = Instant::now();
    let both = async {
        match take(root, scratch, cache).await {
            // An object the cache counted on may be gone: hash everything again.
            Err(_) if !cache.of(root).is_empty() && start.elapsed() < limit / 2 => {
                cache.set(root, HashMap::new());
                take(root, scratch, cache).await
            }
            got => got,
        }
    };
    tokio::time::timeout(limit, both)
        .await
        .unwrap_or_else(|_| Err(format!("it took more than {} seconds", limit.as_secs())))
}

/// `name` as one part of a ref.
fn part(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' }).collect()
}

/// Hold `commit` for `worker`'s `task`, and let go of all but the last [`KEPT`] tasks.
pub async fn hold(root: &Path, worker: &str, task: &str, step: &str, commit: &str) {
    let name = format!("refs/fleetos/{}/{}/{}-{}", part(worker), part(task), part(step), Uuid::now_v7().simple());
    if let Err(e) = git(root, &["update-ref", &name, commit], None, None).await {
        eprintln!("fleetosd: {e}");
        return;
    }
    let refs = refs_of(root, worker).await;
    // Task ids begin with their time, so their order is their age.
    let mut tasks: Vec<&str> = refs.iter().filter_map(|r| r.split('/').nth(3)).collect();
    tasks.sort_unstable();
    tasks.dedup();
    let old: Vec<&str> = tasks.iter().rev().skip(KEPT).copied().collect();
    let gone: Vec<&String> = refs.iter().filter(|r| r.split('/').nth(3).is_some_and(|t| old.contains(&t))).collect();
    delete(root, &gone).await;
}

async fn refs_of(root: &Path, worker: &str) -> Vec<String> {
    let under = format!("refs/fleetos/{}/", part(worker));
    let out = git(root, &["for-each-ref", "--format=%(refname)", &under], None, None).await;
    out.map(|o| String::from_utf8_lossy(&o).lines().map(str::to_owned).collect()).unwrap_or_default()
}

async fn delete(root: &Path, refs: &[&String]) {
    if refs.is_empty() {
        return;
    }
    let input: String = refs.iter().map(|r| format!("delete {r}\n")).collect();
    if let Err(e) = git(root, &["update-ref", "--stdin"], None, Some(input.into_bytes())).await {
        eprintln!("fleetosd: {e}");
    }
}

/// Let go of all that was kept for `worker`.
pub async fn forget(root: &Path, worker: &str) {
    let refs = refs_of(root, worker).await;
    delete(root, &refs.iter().collect::<Vec<_>>()).await;
}

/// The files of a commit.
pub async fn tree(root: &Path, commit: &str) -> Result<Tree, String> {
    let out = git(root, &["ls-tree", "-r", "-z", "--full-tree", commit], None, None).await?;
    Ok(out
        .split(|b| *b == 0)
        .filter_map(|row| {
            let row = std::str::from_utf8(row).ok()?;
            let (head, path) = row.split_once('\t')?;
            let mut head = head.split(' ');
            let (mode, _, oid) = (head.next()?, head.next()?, head.next()?);
            Some((path.to_owned(), Entry { mode: mode.to_owned(), oid: oid.to_owned() }))
        })
        .collect())
}

/// The paths that differ between two trees.
pub fn differ<'a>(a: &'a Tree, b: &'a Tree) -> impl Iterator<Item = &'a String> {
    let removed_or_changed = a.iter().filter(|(p, e)| b.get(*p) != Some(e)).map(|(p, _)| p);
    removed_or_changed.chain(b.keys().filter(|p| !a.contains_key(*p)))
}

pub async fn blob(root: &Path, oid: &str) -> Result<Vec<u8>, String> {
    git(root, &["cat-file", "blob", oid], None, None).await
}

/// `path` under `root`, when it leads nowhere else: no `..`, and no folder that is a link.
fn inside(root: &Path, path: &str) -> Result<PathBuf, String> {
    let rel = Path::new(path);
    let plain = rel.components().all(|c| matches!(c, Component::Normal(n) if n != ".git"));
    if !plain || path.is_empty() {
        return Err("its name leads outside the folder".into());
    }
    let mut at = root.to_owned();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        at.push(part);
        if fs::symlink_metadata(&at).is_ok_and(|m| !m.is_dir()) {
            return Err("a folder on its way is a link or a file now".into());
        }
    }
    Ok(root.join(rel))
}

/// What is at `path` now: its mode and bytes; none when nothing is.
pub fn read(root: &Path, path: &str) -> Result<Option<(String, Vec<u8>)>, String> {
    let full = inside(root, path)?;
    let Ok(meta) = fs::symlink_metadata(&full) else { return Ok(None) };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(&full).map_err(|e| e.to_string())?;
        return Ok(Some((LINK.into(), target.as_os_str().as_bytes().to_vec())));
    }
    if !meta.is_file() {
        return Err("it is a folder now".into());
    }
    let mode = if meta.permissions().mode() & 0o111 != 0 { "100755" } else { "100644" };
    Ok(Some((mode.into(), fs::read(&full).map_err(|e| e.to_string())?)))
}

/// Make `path` what `want` says: these bytes with this mode, or nothing. The new file takes the
/// place of the old one in one step, so that it is never half written.
pub fn write(root: &Path, path: &str, want: Option<(&str, &[u8])>) -> Result<(), String> {
    let full = inside(root, path)?;
    let say = |e: std::io::Error| e.to_string();
    let Some((mode, bytes)) = want else {
        fs::remove_file(&full).map_err(say)?;
        // The folders it leaves empty were made for it.
        let mut at = full.parent();
        while let Some(dir) = at.filter(|d| *d != root) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
            at = dir.parent();
        }
        return Ok(());
    };
    let dir = full.parent().ok_or("it has no folder")?;
    fs::create_dir_all(dir).map_err(say)?;
    let temp = dir.join(format!(".fleetos-{}", Uuid::now_v7().simple()));
    let done = (|| {
        if mode == LINK {
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(bytes), &temp)?;
        } else {
            // The rights it has stay, but for whether it runs.
            let old = fs::symlink_metadata(&full).ok().filter(|m| m.is_file()).map(|m| m.permissions().mode() & 0o777);
            let rights = match (old, mode == "100755") {
                (Some(o), true) => o | ((o & 0o444) >> 2),
                (Some(o), false) => o & !0o111,
                (None, true) => 0o755,
                (None, false) => 0o644,
            };
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
            file.write_all(bytes)?;
            file.set_permissions(fs::Permissions::from_mode(rights))?;
        }
        fs::rename(&temp, &full)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&temp);
    }
    done.map_err(say)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    // spec: rewind.AC-001
    #[tokio::test]
    async fn keeping_changes_nothing_and_has_staged_changed_and_new_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("scratch");
        let root = dir.path().canonicalize().expect("real");
        let put = |name: &str, text: &[u8]| fs::write(root.join(name), text).expect("write");
        run(&root, &["init", "-q"]);
        // Rules that would change the bytes or run a program: neither happens.
        put(".gitattributes", b"*.txt text eol=crlf filter=boom\n");
        run(&root, &["config", "filter.boom.clean", "touch ran; cat"]);
        put(".gitignore", b"ignored\n");
        put("changed.txt", b"one\n");
        put("same", b"same\n");
        run(&root, &["add", "-A"]);
        run(&root, &["commit", "-qm", "first"]);
        let _ = fs::remove_file(root.join("ran"));
        put("staged.txt", b"staged\r\n");
        run(&root, &["add", "staged.txt"]);
        let _ = fs::remove_file(root.join("ran"));
        put("changed.txt", b"two\n");
        put("new file.txt", b"new\n");
        put("ignored", b"no\n");
        std::os::unix::fs::symlink("same", root.join("link")).expect("link");
        fs::create_dir(root.join("sub")).expect("sub");
        put("sub/run.sh", b"#!/bin/sh\n");
        fs::set_permissions(root.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).expect("mode");
        let index = fs::read(root.join(".git/index")).expect("index");
        let refs = run(&root, &["for-each-ref"]);
        let cache = Cache::default();
        snapshot(&root.join("."), scratch.path(), &cache, LIMIT).await.expect("kept");
        assert!(!root.join("ran").exists(), "a program of the repository ran");
        assert_eq!(fs::read(root.join(".git/index")).expect("index"), index, "the index changed");
        assert_eq!(run(&root, &["for-each-ref"]), refs);
        // Asked of a folder inside it, the repository is the same one.
        assert_eq!(root_of(&root.join("sub")).await, Some(root.clone()));
        // A repository inside and a working tree of this one do not break it.
        fs::create_dir(root.join("nested")).expect("nested");
        run(&root.join("nested"), &["init", "-q"]);
        put("nested/inner", b"theirs\n");
        let beside = tempfile::tempdir().expect("beside");
        let tree_at = beside.path().join("wt");
        run(&root, &["worktree", "add", "-q", "--detach", tree_at.to_str().expect("path")]);
        let there = root_of(&tree_at).await.expect("a working tree");
        assert!(snapshot(&there, scratch.path(), &Cache::default(), LIMIT).await.is_ok());
        let shot = snapshot(&root, scratch.path(), &Cache::default(), LIMIT).await.expect("with a repository inside");
        let files = tree(&root, &shot.commit).await.expect("tree");
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(names, [".gitattributes", ".gitignore", "changed.txt", "link", "new file.txt", "same", "staged.txt", "sub/run.sh"]);
        assert_eq!(blob(&root, &files["staged.txt"].oid).await.expect("blob"), b"staged\r\n", "its own bytes");
        assert_eq!(blob(&root, &files["link"].oid).await.expect("blob"), b"same");
        assert_eq!((files["link"].mode.as_str(), files["sub/run.sh"].mode.as_str()), (LINK, "100755"));
        // A second time, with what the first read remembered.
        put("changed.txt", b"three\n");
        let again = snapshot(&root, scratch.path(), &cache, LIMIT).await.expect("again");
        let next = tree(&root, &again.commit).await.expect("tree");
        assert_eq!(differ(&files, &next).collect::<Vec<_>>(), ["changed.txt"]);
        assert!(snapshot(&root, scratch.path(), &cache, Duration::ZERO).await.is_err(), "no bound on the time");
        assert_eq!(fs::read_dir(scratch.path()).expect("scratch").count(), 0, "an index was left");
    }

    #[tokio::test]
    async fn a_file_too_large_is_said_to_be_skipped_and_old_tasks_are_let_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("real");
        run(&root, &["init", "-q"]);
        fs::File::create(root.join("huge")).and_then(|f| f.set_len(FILE_BYTES + 1)).expect("huge");
        let shot = snapshot(&root, &root.join(".git/scratch"), &Cache::default(), LIMIT).await.expect("kept");
        assert_eq!(shot.skipped, ["huge"]);
        assert!(tree(&root, &shot.commit).await.expect("tree").is_empty());
        for i in 0..KEPT + 3 {
            hold(&root, "claude.a b", &format!("task{i:03}"), "start", &shot.commit).await;
        }
        let refs = refs_of(&root, "claude.a b").await;
        assert_eq!(refs.len(), KEPT, "{refs:?}");
        assert!(!refs.iter().any(|r| r.contains("task002")) && refs.iter().any(|r| r.contains("task003")));
        forget(&root, "claude.a b").await;
        assert!(refs_of(&root, "claude.a b").await.is_empty());
    }

    #[test]
    fn nothing_is_written_outside_the_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).expect("link");
        for path in ["../x", "/etc/x", ".git/config", "a/../../x", "out/x", ""] {
            assert!(write(dir.path(), path, Some(("100644", b"x"))).is_err(), "{path}");
        }
        assert_eq!(fs::read_dir(outside.path()).expect("outside").count(), 0);
    }
}
