//! Keeps a worker inside its clone and away from the checker (specs/night-shift.md R-003, R-004).
//!
//! A [`Jail`] is three lists of paths, and the deepest listed path decides: a clone listed in
//! `write` below a home listed in `hide` is there and may be written. [`run`] applies it and
//! becomes the program, so its pid, stdio and process group are those of `fleetos jail`.
//!
//! - **Linux**: a mount namespace whose whole tree is read-only, with the listed paths mounted
//!   over it, then a second user namespace inside: there the kernel holds every one of those
//!   mounts locked, for this process and for any namespace it makes itself.
//! - **macOS**: `sandbox-exec` with a generated profile. Written from its documentation and only
//!   ever tested as text: it has not run on a Mac.
//!
//! What it does not do: it does not close the network, before Linux 6.12 and on a Mac it does not
//! stop signals to the user's other processes, and it cannot tell a hard link that was in a `write` path before from
//! any other file. A clone must so be made with `git clone --no-hardlinks`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{NightError, Places, Result, other};

/// What a jailed process may do with files. Reading is allowed everywhere but `hide`; writing
/// nowhere but `write`. The deepest listed path decides.
///
/// A path in two lists is the process's own: in `hide` and `write`, a directory that starts empty
/// and ends with it (`/tmp`); in `keep` and `write`, a file it reads as it is and whose changes
/// stay its own (`~/.claude.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jail {
    pub write: Vec<PathBuf>,
    /// Below a `write` path, but read-only all the same: `~/.claude/settings.json`.
    pub keep: Vec<PathBuf>,
    /// Not even readable.
    pub hide: Vec<PathBuf>,
}

/// Where one agent of a night sits.
#[derive(Debug, Clone, Copy)]
pub struct Seat<'a> {
    /// Its agent kind: `claude`.
    pub kind: &'a str,
    /// The clone it works in.
    pub dir: &'a Path,
    pub night: &'a Places,
    /// `$FLEETOS_HOME`.
    pub home: &'a Path,
    /// The user's home directory, where its CLI keeps its state.
    pub user: &'a Path,
}

/// What of `~/.claude` a session writes for itself. All else there is kept as it is: a later
/// session outside the jail obeys or runs it (settings, skills, the scripts of hooks).
const CLAUDE_STATE: [&str; 12] = [
    ".credentials.json", ".last-cleanup", ".update.lock", ".oauth_refresh.lock", "cache",
    "ide", "mcp-needs-auth-cache.json", "projects", "state", "stats-cache.json", "statsig",
    "telemetry",
];

/// What of `~/.claude` holds one session's work beside its transcript. Each jailed session gets
/// its own, so none reads another's, a checker's least of all.
const CLAUDE_OWN: [&str; 13] = [
    "backups", "debug", "file-history", "image-cache", "jobs", "paste-cache", "plans",
    "session-env", "sessions", "shell-snapshots", "tasks", "teams", "todos",
];

/// What of `~/.claude` is kept even when it is not there yet.
const CLAUDE_KEPT: [&str; 13] = [
    "CLAUDE.md", "agents", "commands", "hooks", "keybindings.json", "output-styles", "plugins",
    "remote-settings.json", "rules", "settings.json", "settings.local.json", "skills",
    "workflows",
];

/// The user's logins to other machines and to code hosts: nothing of a night may reach a remote
/// (R-016), and `ssh localhost` would be a way out.
const LOGINS: [&str; 6] = [
    ".ssh", ".gnupg", ".config/gh", ".git-credentials", ".config/git/credentials", ".netrc",
];

/// What of `/run` is shown: name resolution and, on NixOS, the system itself. The rest holds
/// the sockets of docker, systemd and D-Bus, any of which runs a command outside.
const RUN_SHOWN: [&str; 7] = [
    "/run/systemd/resolve", "/run/resolvconf", "/run/NetworkManager/resolv.conf", "/run/nscd",
    "/run/current-system", "/run/wrappers", "/run/opengl-driver",
];

/// The directory name claude keeps the transcripts of sessions in `dir` under.
fn claude_slug(dir: &Path) -> Result<String> {
    let (real, _) = resolve(dir)?;
    let slug: String = real
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // Claude cuts a longer one and adds a hash of its own.
    if slug.len() > 200 {
        return Err(other(format!("{} is too long a path for a claude worker", real.display())));
    }
    Ok(slug)
}

/// A directory of `user`'s, elsewhere when `var` of this very user's environment says so.
fn moved(var: &str, user: &Path, usual: &str) -> PathBuf {
    let own = std::env::var_os("HOME").is_some_and(|h| Path::new(&h) == user);
    let at = std::env::var_os(var).filter(|_| own).map(PathBuf::from);
    at.filter(|p| p.is_absolute()).unwrap_or_else(|| user.join(usual))
}

/// Where `kind` keeps its state, and what in there it obeys or runs.
fn state_of(kind: &str, user: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let below = |dir: &Path, names: &[&str]| names.iter().map(|n| dir.join(n)).collect();
    Ok(match kind {
        "claude" => (vec![moved("CLAUDE_CONFIG_DIR", user, ".claude")], Vec::new()),
        "codex" => {
            let dir = moved("CODEX_HOME", user, ".codex");
            let kept = below(&dir, &[
                "config.toml", "AGENTS.md", "AGENTS.override.md", "agents", "hooks", "hooks.json",
                "plugins", "prompts", "rules", "skills",
            ]);
            (vec![dir], kept)
        }
        "pi" => {
            let dir = moved("PI_CODING_AGENT_DIR", user, ".pi/agent");
            let kept = below(&dir, &[
                "settings.json", "mcp.json", "models.json", "AGENTS.md", "SYSTEM.md",
                "APPEND_SYSTEM.md", "extensions", "git", "npm", "prompts", "skills", "themes",
            ]);
            (vec![dir], kept)
        }
        "agy" => {
            let dir = user.join(".gemini");
            let kept = below(&dir, &[
                "settings.json", "GEMINI.md", "hooks.json", "commands", "config", "extensions",
                "policies", "skills",
            ]);
            (vec![dir], kept)
        }
        "opencode" => (below(user, &[".local/share/opencode", ".local/state/opencode"]), Vec::new()),
        other_kind => return Err(other(format!("no jail is known for a {other_kind} worker"))),
    })
}

impl Jail {
    /// The jail of a worker: it writes its clone, the build slots and its CLI's own state, and
    /// sees nothing of `$FLEETOS_HOME` but these, the mirror and the socket of its own that fleetosd
    /// adds. The checkers are
    /// of `checker_kind`, `checkers` of them.
    ///
    /// An error is a pair of kinds whose transcripts cannot be told apart: only claude files
    /// them by directory, so a worker of another kind needs checkers of a different one.
    pub fn for_worker(seat: &Seat<'_>, checker_kind: &str, checkers: usize) -> Result<Jail> {
        let mut jail = Jail::common(seat)?;
        jail.write.push(seat.night.slots());
        if checker_kind != seat.kind {
            jail.hide.extend(state_of(checker_kind, seat.user)?.0);
        } else if seat.kind != "claude" {
            return Err(other(format!(
                "a {checker_kind} checker's transcripts cannot be hidden from a {checker_kind} \
                 worker: choose another kind for one of them"
            )));
        }
        // A Mac has one /tmp for all, where claude keeps the output of background commands.
        if cfg!(target_os = "macos") && checker_kind == "claude" {
            let uid = rustix::process::getuid().as_raw();
            for n in 1..=checkers {
                let slug = claude_slug(&seat.night.check(n))?;
                jail.hide.push(format!("/private/tmp/claude-{uid}/{slug}").into());
            }
        }
        Ok(jail)
    }

    /// The jail of a checker, which builds in `build`. It reads the line's clone and the mirror,
    /// and neither the journal nor any other agent's work.
    pub fn for_checker(seat: &Seat<'_>, build: &Path) -> Result<Jail> {
        let mut jail = Jail::common(seat)?;
        jail.write.push(build.to_owned());
        jail.keep.push(seat.night.line());
        Ok(jail)
    }

    /// The jail of a command the engine runs over code that workers wrote: the suite, a probe.
    /// It writes `tree` and `build`, sees nothing else of `home` (`$FLEETOS_HOME`), and has a
    /// temp directory of its own.
    pub fn for_suite(tree: &Path, build: &Path, home: &Path, user: &Path) -> Jail {
        let mut jail = Jail { write: vec![tree.to_owned(), build.to_owned()], ..Jail::default() };
        jail.hide.push(home.to_owned());
        jail.hide.extend(LOGINS.iter().map(|n| user.join(n)).filter(|p| p.exists()));
        jail.temp();
        jail.caches(user);
        jail
    }

    fn common(seat: &Seat<'_>) -> Result<Jail> {
        let user = seat.user;
        let mut jail = Jail { write: vec![seat.dir.to_owned()], ..Jail::default() };
        // The database, the journal, the config, the mesh key and every other night are in here.
        jail.hide.push(seat.home.to_owned());
        jail.keep.extend([
            seat.night.mirror(),
            seat.night.root.join("bin"),
        ]);
        jail.temp();
        if Path::new("/run").is_dir() {
            jail.hide.push("/run".into());
            jail.keep.extend(RUN_SHOWN.iter().map(PathBuf::from));
        }
        jail.hide.extend(LOGINS.iter().map(|n| user.join(n)).filter(|p| p.exists()));

        let (state, kept) = state_of(seat.kind, user)?;
        jail.write.extend(state.iter().cloned());
        jail.keep.extend(kept);
        if let ("claude", Some(dir)) = (seat.kind, state.first()) {
            jail.claude(seat, dir)?;
        }

        jail.caches(user);
        Ok(jail)
    }

    fn temp(&mut self) {
        // Its own: another program's sockets and leavings (tmux, a checker's output) are not.
        for dir in [std::env::temp_dir(), "/tmp".into(), "/var/tmp".into(), "/dev/shm".into()] {
            if dir.is_dir() {
                self.hide.push(dir.clone());
                self.write.push(dir);
            }
        }
    }

    /// What builds share between them: downloaded packages, never build output.
    fn caches(&mut self, user: &Path) {
        let cargo = moved("CARGO_HOME", user, ".cargo");
        if cargo.join("registry").is_dir() {
            // cargo's lock on them. Without it a hundred workers unpack the same crate at once.
            let _ = std::fs::File::options()
                .append(true)
                .create(true)
                .open(cargo.join(".package-cache"));
        }
        let caches = [
            cargo.join("registry"), cargo.join("git"), cargo.join(".package-cache"),
            cargo.join(".package-cache-mutate"), cargo.join(".global-cache"),
            user.join(".cache"), user.join(".npm"), user.join(".bun/install/cache"),
            user.join("go/pkg"), user.join("Library/Caches"),
        ];
        self.write.extend(caches.into_iter().filter(|p| p.exists()));
    }

    fn claude(&mut self, seat: &Seat<'_>, dir: &Path) -> Result<()> {
        // Every other session's transcript is hidden, the checkers' among them.
        self.hide.push(dir.join("projects"));
        self.write.push(dir.join("projects").join(claude_slug(seat.dir)?));
        // On a Mac nothing can be its own, so the backups of files edited are only hidden.
        let mac = cfg!(target_os = "macos");
        for name in CLAUDE_OWN.iter().filter(|n| !mac || **n == "file-history") {
            self.hide.push(dir.join(name));
            if !mac {
                self.write.push(dir.join(name));
            }
        }
        self.keep.extend(CLAUDE_KEPT.iter().map(|n| dir.join(n)));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let own = |list: &[&str]| list.contains(&name.as_str());
            let lock = name.ends_with(".lock") || name.contains(".credentials.json");
            if name == "history.jsonl" {
                self.hide.push(entry.path());
                self.write.push(entry.path());
            } else if !own(&CLAUDE_STATE) && !own(&CLAUDE_OWN) && !lock && name != ".claude.json" {
                self.keep.push(entry.path());
            }
        }
        // Claude replaces this file by a rename in the home directory, which is read-only, and
        // then writes it in place. That goes to a copy of its own: a hundred sessions writing
        // the one real file without its lock would leave it torn.
        let file = if dir == seat.user.join(".claude") {
            seat.user.join(".claude.json")
        } else {
            dir.join(".claude.json")
        };
        if file.is_file() {
            self.keep.push(file.clone());
            self.write.push(file);
        }
        Ok(())
    }
}

/// What one path is to the jailed process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Write,
    Keep,
    Hide,
    /// `hide` and `write`: empty at first, and its own.
    Empty,
    /// `keep` and `write`: a copy of its own.
    Copy,
}

/// The listed paths, resolved, outermost first.
type Plan = Vec<(PathBuf, Place)>;

/// Apply `jail` to this process and become `program`. Returns only when that failed: nothing
/// ever runs without its jail. The process must still have one thread.
pub fn run(jail: &Jail, program: &OsStr, args: &[OsString]) -> NightError {
    match enter(jail, program, args) {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

#[cfg(target_os = "linux")]
fn enter(jail: &Jail, program: &OsStr, args: &[OsString]) -> Result<std::convert::Infallible> {
    let cwd = std::env::current_dir()?;
    let plan = jail.plan()?;
    prepare(&plan)?;
    linux::apply(&plan, &cwd)?;
    Err(become_program(std::process::Command::new(program).args(args), program))
}

#[cfg(target_os = "macos")]
fn enter(jail: &Jail, program: &OsStr, args: &[OsString]) -> Result<std::convert::Infallible> {
    let plan = jail.plan()?;
    prepare(&plan)?;
    let mut cmd = std::process::Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile(&plan)).arg(program).args(args);
    Err(become_program(&mut cmd, program))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn enter(_: &Jail, _: &OsStr, _: &[OsString]) -> Result<std::convert::Infallible> {
    Err(other("no jail on this system, so nothing is started"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn become_program(cmd: &mut std::process::Command, program: &OsStr) -> NightError {
    use std::os::unix::process::CommandExt;
    let e = cmd.exec();
    other(format!("cannot start {}: {e}", program.display()))
}

/// The nearest entry above `path`, itself not counted.
fn above<'a>(plan: impl IntoIterator<Item = (&'a PathBuf, &'a Place)>, path: &Path) -> Option<(&'a Path, Place)> {
    plan.into_iter()
        .filter(|(p, _)| *p != path && path.starts_with(p))
        .max_by_key(|(p, _)| p.components().count())
        .map(|(p, k)| (p.as_path(), *k))
}

/// `path` with its symlinks resolved as far as it exists, and the places of the symlinks met.
fn resolve(path: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(other(format!("jail path {} is not absolute", path.display())));
    }
    let mut at = PathBuf::from("/");
    let mut links = Vec::new();
    let mut rest: Vec<OsString> = path.components().rev().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_owned()),
        _ => None,
    }).collect();
    let mut followed = 0;
    while let Some(name) = rest.pop() {
        if name == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&name);
        let Ok(target) = std::fs::read_link(&next) else {
            at = next;
            continue;
        };
        followed += 1;
        if followed > 40 {
            return Err(other(format!("jail path {}: too many symlinks", path.display())));
        }
        links.push(next);
        if target.is_absolute() {
            at = PathBuf::from("/");
        }
        rest.extend(target.components().rev().filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        }));
    }
    Ok((at, links))
}

impl Jail {
    /// The entries to apply. A symlink inside a `write` path may be the work of an earlier
    /// jailed process, so no entry is reached through one, except a kept one, which is itself
    /// kept from being replaced.
    fn plan(&self) -> Result<Plan> {
        let mut found: BTreeMap<PathBuf, (bool, bool, bool)> = BTreeMap::new();
        let mut links: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
        for (list, n) in [(&self.write, 0), (&self.keep, 1), (&self.hide, 2)] {
            for path in list {
                let (real, through) = resolve(path)?;
                if real == Path::new("/") {
                    return Err(other("the whole disk is no jail path"));
                }
                links.extend(through.into_iter().map(|l| (l, real.clone(), n == 1)));
                let e = found.entry(real).or_default();
                match n {
                    0 => e.0 = true,
                    1 => e.1 = true,
                    _ => e.2 = true,
                }
            }
        }
        let mut plan: BTreeMap<PathBuf, Place> = BTreeMap::new();
        for (path, lists) in found {
            let place = match lists {
                (true, false, false) => Place::Write,
                (false, true, false) => Place::Keep,
                (false, false, true) => Place::Hide,
                (true, false, true) => Place::Empty,
                (true, true, false) => Place::Copy,
                _ => return Err(other(format!("{} is both kept and hidden", path.display()))),
            };
            plan.insert(path, place);
        }
        let writable = |path: &Path| {
            let own = plan.get(path).copied();
            own.or_else(|| above(&plan, path).map(|(_, k)| k)) == Some(Place::Write)
        };
        let mut pinned = Vec::new();
        for (link, to, kept) in links {
            if !writable(&link) {
                continue;
            }
            if !kept {
                return Err(other(format!(
                    "{} is a symlink where a jailed process may write, so it cannot lead to {}",
                    link.display(),
                    to.display()
                )));
            }
            pinned.push(link);
        }
        for link in pinned {
            plan.insert(link, Place::Keep);
        }
        // The directories between a `write` path and what is protected in it: moved away, a new
        // one with files of the process's own could take their place.
        let mut between = Vec::new();
        for (path, place) in &plan {
            if matches!(place, Place::Write | Place::Copy) {
                continue;
            }
            if let Some((top, Place::Write)) = above(&plan, path) {
                between.extend(path.ancestors().skip(1).take_while(|a| *a != top).map(Path::to_owned));
            }
        }
        for dir in between {
            plan.entry(dir).or_insert(Place::Write);
        }
        let mut plan: Plan = plan.into_iter().collect();
        plan.sort_by_key(|(p, _)| p.components().count());
        Ok(plan)
    }
}

/// Make what must be there to be protected: a file that is missing now could else be made later,
/// by the jailed process (`~/.claude/settings.local.json`) or in its sight (a checker's
/// transcripts).
fn prepare(plan: &Plan) -> Result<()> {
    let list = || plan.iter().map(|(p, k)| (p, k));
    for (path, place) in plan {
        if std::fs::symlink_metadata(path).is_ok() {
            continue;
        }
        let around = above(list(), path).map(|(_, k)| k);
        let made = match (place, around) {
            // Not there, and nobody will see it come.
            (Place::Hide, Some(Place::Hide | Place::Empty)) => Ok(()),
            (Place::Write | Place::Hide | Place::Empty, _) => std::fs::create_dir_all(path),
            (Place::Keep, Some(Place::Write)) => placeholder(path),
            (Place::Keep | Place::Copy, _) => Ok(()),
        };
        made.map_err(|e| other(format!("cannot make {}: {e}", path.display())))?;
    }
    Ok(())
}

/// An empty stand-in for a config that is not there: a directory, or by its extension a file.
fn placeholder(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let Some(ext) = path.extension() else {
        return std::fs::create_dir_all(path);
    };
    let text: &[u8] = if ext == "json" { b"{}\n" } else { b"" };
    match std::fs::File::options().write(true).create_new(true).open(path) {
        Ok(mut f) => std::io::Write::write_all(&mut f, text),
        // Another worker of the night just made it.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// The sandbox profile of `plan`: the last rule that matches a file decides.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn profile(plan: &Plan) -> String {
    let quoted = |p: &Path| {
        let p = private(p).display().to_string();
        format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""))
    };
    // launchd, at and Apple events would run a command outside the sandbox.
    let mut out = String::from(
        "(version 1)\n(allow default)\n(deny appleevent-send)\n\
         (deny process-exec (literal \"/bin/launchctl\") (literal \"/usr/bin/at\") \
         (literal \"/usr/bin/crontab\"))\n\
         (deny file-write* (subpath \"/\"))\n(allow file-write* (subpath \"/dev\"))\n",
    );
    for (path, place) in plan {
        let p = quoted(path);
        match place {
            // There is no mounting on a Mac: what would be its own is the real one.
            Place::Write | Place::Empty | Place::Copy => {
                out += &format!("(allow file-read* file-write* network-outbound (subpath {p}))\n");
                out += &format!("(deny file-write-unlink (literal {p}))\n");
            }
            Place::Keep => {
                out += &format!("(allow file-read* network-outbound (subpath {p}))\n");
                out += &format!("(deny file-write* (subpath {p}))\n");
            }
            // Connecting to a socket there is the network's to refuse, not the files'.
            Place::Hide => {
                out += &format!("(deny file-read* file-write* network-outbound (subpath {p}))\n");
            }
        }
    }
    // The way down to what is shown inside a hidden directory: its directories' names only.
    let list = || plan.iter().map(|(p, k)| (p, k));
    for (path, place) in plan {
        if *place != Place::Hide
            && let Some((top, Place::Hide)) = above(list(), path)
        {
            for dir in path.ancestors().skip(1).take_while(|a| a.starts_with(top)) {
                out += &format!("(allow file-read-metadata (literal {}))\n", quoted(dir));
            }
        }
    }
    out
}

/// macOS keeps `/tmp`, `/var` and `/etc` under `/private`, and the sandbox sees only that name.
fn private(path: &Path) -> PathBuf {
    for dir in ["/tmp", "/var", "/etc"] {
        if let Ok(rest) = path.strip_prefix(dir) {
            let at = Path::new("/private").join(&dir[1..]);
            return if rest.as_os_str().is_empty() { at } else { at.join(rest) };
        }
    }
    path.to_owned()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStringExt;

    use rustix::fs::CWD;
    use rustix::mount::{
        MountFlags, MountPropagationFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags, mount,
        mount_change, mount_remount, move_mount, open_tree, unmount,
    };
    use rustix::thread::{CapabilitySet, CapabilitySets, UnshareFlags};

    use super::*;

    /// Most a directory of its own (`/tmp`) may hold, in memory.
    const EMPTY_SIZE: &str = "2g";

    fn failed(what: &str, path: &Path, e: impl std::fmt::Display) -> NightError {
        other(format!("jail: cannot {what} {}: {e}", path.display()))
    }

    pub(super) fn apply(plan: &Plan, cwd: &Path) -> Result<()> {
        let ids = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
        // As root there, which mounting a devpts needs.
        new_namespaces((0, 0), ids).map_err(|e| {
            other(format!(
                "this machine gives no user namespaces ({e}), so there is no jail and nothing is \
                 started; see sysctl kernel.unprivileged_userns_clone, user.max_user_namespaces \
                 and kernel.apparmor_restrict_unprivileged_userns"
            ))
        })?;
        let root = Path::new("/");
        mount_change(root, MountPropagationFlags::PRIVATE | MountPropagationFlags::REC)
            .map_err(|e| failed("set apart the mounts of", root, e))?;

        // Taken before all else turns read-only, so these stay as they are.
        let mut trees = HashMap::new();
        for (path, _) in plan.iter().filter(|(_, k)| *k == Place::Write) {
            trees.insert(path, tree(path)?);
        }
        let own = own_files(plan)?;
        read_only_everywhere()?;
        for (path, _) in plan.iter().filter(|(_, k)| *k == Place::Keep) {
            if std::fs::symlink_metadata(path).is_ok() {
                trees.insert(path, tree(path)?);
            }
        }

        own_devices()?;

        let list = || plan.iter().map(|(p, k)| (p, k));
        let mut close = Vec::new();
        for (path, place) in plan {
            let in_empty = matches!(above(list(), path), Some((_, Place::Hide | Place::Empty)));
            let dir = match (place, own.get(path)) {
                (Place::Hide | Place::Empty, None) => {
                    if in_empty && *place == Place::Hide {
                        continue;
                    }
                    if in_empty {
                        std::fs::create_dir_all(path).map_err(|e| failed("make", path, e))?;
                    }
                    let mode = if *place == Place::Hide { "0755" } else { "1777" };
                    let data = std::ffi::CString::new(format!("mode={mode},size={EMPTY_SIZE}"))
                        .map_err(|e| failed("hide", path, e))?;
                    let flags = MountFlags::NOSUID | MountFlags::NODEV;
                    mount("fleetos-jail", path, "tmpfs", flags, data.as_c_str())
                        .map_err(|e| failed("hide", path, e))?;
                    if *place == Place::Hide {
                        close.push(path);
                    }
                    continue;
                }
                (_, Some(fd)) => fd,
                (_, None) => match trees.get(path) {
                    Some(fd) => fd,
                    // A kept path that is not there, where nothing can make it.
                    None => continue,
                },
            };
            if in_empty {
                let link = std::fs::metadata(format!("/proc/self/fd/{}", raw(dir)));
                let is_dir = link.map(|m| m.is_dir()).map_err(|e| failed("read", path, e))?;
                if let Some(up) = path.parent() {
                    std::fs::create_dir_all(up).map_err(|e| failed("make", up, e))?;
                }
                if is_dir {
                    std::fs::create_dir_all(path).map_err(|e| failed("make", path, e))?;
                } else {
                    std::fs::write(path, "").map_err(|e| failed("make", path, e))?;
                }
            }
            attach(dir, path)?;
            if *place == Place::Hide {
                close.push(path);
            }
        }
        for path in close {
            let flags = MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV;
            mount_remount(path, flags, c"").map_err(|e| failed("close", path, e))?;
        }
        // From the root, or the way up from here would lead round the mounts above it.
        std::env::set_current_dir(root)?;

        // Inside a second pair of namespaces the kernel holds every mount above locked. The user
        // is itself again there.
        new_namespaces(ids, (0, 0)).map_err(|e| failed("lock the mounts of", root, e))?;
        std::env::set_current_dir(cwd).map_err(|e| failed("work in", cwd, e))?;
        drop_privileges().map_err(|e| failed("drop the privileges in", cwd, e))?;
        stay_inside()
    }

    fn raw(fd: &OwnedFd) -> i32 {
        use std::os::fd::AsRawFd;
        fd.as_raw_fd()
    }

    /// A user namespace that knows only this user, whose uid and gid `now` are called `named`
    /// in it, and a mount namespace of its own.
    fn new_namespaces(named: (u32, u32), now: (u32, u32)) -> std::io::Result<()> {
        let flags = UnshareFlags::NEWUSER | UnshareFlags::NEWNS;
        // SAFETY: only FILES can pull a descriptor from under another thread, and it is not
        // asked for. There is no other thread either: the kernel refuses NEWUSER then.
        #[allow(unsafe_code)]
        unsafe {
            rustix::thread::unshare_unsafe(flags)?;
        }
        std::fs::write("/proc/self/setgroups", "deny")?;
        std::fs::write("/proc/self/uid_map", format!("{} {} 1", named.0, now.0))?;
        std::fs::write("/proc/self/gid_map", format!("{} {} 1", named.1, now.1))
    }

    /// No capability now or after an exec, whatever the uid, and none from a setuid program.
    fn drop_privileges() -> std::io::Result<()> {
        for cap in CapabilitySet::all().iter() {
            match rustix::thread::remove_capability_from_bounding_set(cap) {
                // One this kernel does not have.
                Ok(()) | Err(rustix::io::Errno::INVAL) => {}
                Err(e) => return Err(e.into()),
            }
        }
        rustix::thread::clear_ambient_capability_set()?;
        rustix::thread::set_no_new_privs(true)?;
        let none = CapabilitySet::empty();
        rustix::thread::set_capabilities(
            None,
            CapabilitySets { effective: none, permitted: none, inheritable: none },
        )?;
        Ok(())
    }

    /// From Linux 6.12 on: no signal leaves the jail, so a `pkill` in one worker ends neither
    /// fleetosd nor the other workers, and no abstract socket outside is reached (X11, D-Bus).
    /// An older kernel goes without.
    fn stay_inside() -> Result<()> {
        use landlock::{CompatLevel, Compatible, Ruleset, RulesetAttr, Scope};
        Ruleset::default()
            .set_compatibility(CompatLevel::BestEffort)
            .scope(Scope::Signal | Scope::AbstractUnixSocket)
            .and_then(|r| r.create())
            .and_then(|r| r.restrict_self())
            .map(drop)
            .map_err(|e| other(format!("jail: cannot confine signals: {e}")))
    }

    /// A copy of the mount tree at `path`, itself if it is a symlink, to put somewhere later.
    fn tree(path: &Path) -> Result<OwnedFd> {
        let flags = OpenTreeFlags::OPEN_TREE_CLONE
            | OpenTreeFlags::OPEN_TREE_CLOEXEC
            | OpenTreeFlags::AT_RECURSIVE
            | OpenTreeFlags::AT_SYMLINK_NOFOLLOW;
        open_tree(CWD, path, flags).map_err(|e| failed("take", path, e))
    }

    /// Put `tree` at `path`, on the symlink itself if it is one.
    fn attach(tree: &OwnedFd, path: &Path) -> Result<()> {
        move_mount(tree, "", CWD, path, MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH)
            .map_err(|e| failed("mount", path, e))
    }

    /// The files that are its own: a copy of each `Copy`, and an unreadable one for each hidden
    /// file. They are made on a tmpfs mounted over `/dev` for the moment.
    fn own_files(plan: &Plan) -> Result<HashMap<PathBuf, OwnedFd>> {
        use std::os::unix::fs::PermissionsExt;
        let mut files = Vec::new();
        for (path, place) in plan {
            let is_file = std::fs::metadata(path).is_ok_and(|m| !m.is_dir());
            match place {
                Place::Copy if is_file => {
                    let text = std::fs::read(path).map_err(|e| failed("read", path, e))?;
                    files.push((path, text, 0o600));
                }
                Place::Copy if path.is_dir() => {
                    return Err(failed("copy", path, "it is a directory"));
                }
                Place::Hide if is_file => files.push((path, Vec::new(), 0)),
                Place::Empty if is_file => files.push((path, Vec::new(), 0o600)),
                _ => {}
            }
        }
        let mut own = HashMap::new();
        if files.is_empty() {
            return Ok(own);
        }
        let desk = Path::new("/dev");
        let flags = MountFlags::NOSUID | MountFlags::NODEV;
        mount("fleetos-jail", desk, "tmpfs", flags, c"mode=0700")
            .map_err(|e| failed("mount on", desk, e))?;
        for (n, (path, text, mode)) in files.into_iter().enumerate() {
            let at = desk.join(n.to_string());
            std::fs::write(&at, text).map_err(|e| failed("copy", path, e))?;
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode))?;
            own.insert(path.clone(), tree(&at)?);
        }
        unmount(desk, UnmountFlags::DETACH).map_err(|e| failed("unmount", desk, e))?;
        Ok(own)
    }

    /// Turn every mount read-only but `/proc`, which a process needs to write about itself, and
    /// there the settings of the whole machine.
    fn read_only_everywhere() -> Result<()> {
        for path in ["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus", "/proc/fs"] {
            let path = Path::new(path);
            if path.exists() {
                attach(&tree(path)?, path)?;
            }
        }
        let table = std::fs::read("/proc/self/mountinfo")?;
        for (path, flags) in mounts(&table) {
            if path == Path::new("/proc") {
                continue;
            }
            match mount_remount(&path, flags | MountFlags::BIND | MountFlags::RDONLY, c"") {
                Ok(()) => {}
                // Not to be reached by this user, or covered by another mount.
                Err(rustix::io::Errno::ACCESS | rustix::io::Errno::NOENT) => {}
                Err(e) => match rustix::fs::statvfs(&path) {
                    Ok(s) if !s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY) => {
                        return Err(failed("make read-only", &path, e));
                    }
                    _ => {}
                },
            }
        }
        Ok(())
    }

    /// A `/dev` of only what programs need: root could open the disk itself in the real one, and
    /// with it every file.
    fn own_devices() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dev = Path::new("/dev");
        let mut trees = Vec::new();
        for name in ["null", "zero", "full", "random", "urandom", "tty"] {
            let path = dev.join(name);
            if path.exists() {
                trees.push((tree(&path)?, path));
            }
        }
        let flags = MountFlags::NOSUID | MountFlags::NODEV;
        mount("fleetos-jail", dev, "tmpfs", flags, c"mode=0755,size=64k")
            .map_err(|e| failed("mount on", dev, e))?;
        for (tree, path) in trees {
            std::fs::write(&path, "").map_err(|e| failed("make", &path, e))?;
            attach(&tree, &path)?;
        }
        let pts = dev.join("pts");
        std::fs::create_dir(dev.join("shm"))?;
        std::fs::create_dir(&pts)?;
        let flags_pts = MountFlags::NOSUID | MountFlags::NOEXEC;
        mount("devpts", &pts, "devpts", flags_pts, c"newinstance,ptmxmode=0666,mode=620")
            .map_err(|e| failed("mount", &pts, e))?;
        for (name, to) in [
            ("ptmx", "pts/ptmx"), ("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2"),
        ] {
            symlink(to, dev.join(name))?;
        }
        mount_remount(dev, flags | MountFlags::BIND | MountFlags::RDONLY, c"")
            .map_err(|e| failed("close", dev, e))
    }

    /// The mount points of a `mountinfo` with the flags each must keep.
    pub(super) fn mounts(table: &[u8]) -> Vec<(PathBuf, MountFlags)> {
        table
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let mut fields = line.split(|b| *b == b' ').skip(4);
                let path = PathBuf::from(OsString::from_vec(unescaped(fields.next()?)));
                let mut flags = MountFlags::empty();
                for option in fields.next()?.split(|b| *b == b',') {
                    flags |= match option {
                        b"nosuid" => MountFlags::NOSUID,
                        b"nodev" => MountFlags::NODEV,
                        b"noexec" => MountFlags::NOEXEC,
                        b"noatime" => MountFlags::NOATIME,
                        b"nodiratime" => MountFlags::NODIRATIME,
                        b"relatime" => MountFlags::RELATIME,
                        _ => MountFlags::empty(),
                    };
                }
                Some((path, flags))
            })
            .collect()
    }

    /// `\040` and the like, as the kernel writes a space, tab, newline or backslash.
    fn unescaped(field: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(field.len());
        let mut at = 0;
        while at < field.len() {
            let code = field.get(at + 1..at + 4).filter(|_| field[at] == b'\\');
            let byte = code
                .and_then(|c| std::str::from_utf8(c).ok())
                .and_then(|c| u8::from_str_radix(c, 8).ok());
            out.push(byte.unwrap_or(field[at]));
            at += if byte.is_some() { 4 } else { 1 };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jail(write: &[&Path], keep: &[&Path], hide: &[&Path]) -> Jail {
        let own = |l: &[&Path]| l.iter().map(|p| p.to_path_buf()).collect();
        Jail { write: own(write), keep: own(keep), hide: own(hide) }
    }

    #[test]
    fn the_mac_profile_goes_from_the_outside_in() {
        let jail = jail(
            &[Path::new("/u/night/1/work/3"), Path::new("/u/.claude"), Path::new("/tmp")],
            &[Path::new("/u/.claude/a \"b\"/settings.json")],
            &[Path::new("/u/night"), Path::new("/tmp")],
        );
        let text = profile(&jail.plan().expect("plan"));
        let at = |line: &str| text.find(line).unwrap_or_else(|| panic!("{line} is not in\n{text}"));
        let all = at("(deny file-write* (subpath \"/\"))");
        let hidden = at("(deny file-read* file-write* network-outbound (subpath \"/u/night\"))");
        let clone = at("(allow file-read* file-write* network-outbound (subpath \"/u/night/1/work/3\"))");
        let state = at("(allow file-read* file-write* network-outbound (subpath \"/u/.claude\"))");
        let kept = at("(deny file-write* (subpath \"/u/.claude/a \\\"b\\\"/settings.json\"))");
        assert!(all < hidden && hidden < clone && all < state && state < kept, "{text}");
        // Neither a writable place nor a directory above a kept file can be moved away.
        at("(deny file-write-unlink (literal \"/u/.claude\"))");
        at("(deny file-write-unlink (literal \"/u/.claude/a \\\"b\\\"\"))");
        // The sandbox knows /tmp only by its real name.
        at("(allow file-read* file-write* network-outbound (subpath \"/private/tmp\"))");
        assert!(!text.contains("\"/tmp"), "{text}");
        // The way down to the clone can be looked up, not listed.
        at("(allow file-read-metadata (literal \"/u/night/1/work\"))");
        at("(allow file-read-metadata (literal \"/u/night\"))");
    }

    #[test]
    fn a_symlink_a_jailed_process_may_have_made_is_not_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir = dir.path().canonicalize().expect("real");
        let (state, vault) = (dir.join("state"), dir.join("vault"));
        std::fs::create_dir_all(&state).expect("state");
        std::fs::create_dir_all(&vault).expect("vault");
        std::os::unix::fs::symlink(&vault, state.join("mine")).expect("link");
        let e = jail(&[&state, &state.join("mine")], &[], &[&vault]).plan().expect_err("refused");
        assert!(e.to_string().contains("is a symlink"), "{e}");
        // A kept one stays the link it is, and what it leads to is kept too.
        let plan = jail(&[&state], &[&state.join("mine")], &[]).plan().expect("plan");
        assert!(plan.contains(&(state.join("mine"), Place::Keep)), "{plan:?}");
        assert!(plan.contains(&(vault, Place::Keep)), "{plan:?}");
    }

    #[test]
    fn a_worker_is_shown_neither_the_vault_nor_a_checkers_transcripts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = dir.path().canonicalize().expect("real");
        let home = user.join(".fleetos");
        let night = Places::new(&home, "n1");
        let clone = night.work(3);
        std::fs::create_dir_all(user.join(".claude")).expect("dirs");
        std::fs::write(user.join(".claude/a-hook.sh"), "").expect("hook");
        let seat = |kind| Seat { kind, dir: &clone, night: &night, home: &home, user: &user };
        let jail = Jail::for_worker(&seat("claude"), "claude", 8).expect("jail");
        let plan = jail.plan().expect("plan");
        let place = |path: &Path| {
            let own = plan.iter().find(|(p, _)| p == path).map(|(_, k)| *k);
            own.or_else(|| above(plan.iter().map(|(p, k)| (p, k)), path).map(|(_, k)| k))
        };
        assert_eq!(place(&clone.join("src/x.rs")), Some(Place::Write));
        assert_eq!(place(&night.slots()), Some(Place::Write));
        assert_eq!(place(&night.mirror()), Some(Place::Keep));
        for hidden in [night.vault(), night.work(4), home.join("fleetos.db"), home.join("night/n0/vault")] {
            assert_eq!(place(&hidden), Some(Place::Hide), "{}", hidden.display());
        }
        let projects = user.join(".claude/projects");
        let checker = projects.join(claude_slug(&night.check(1)).expect("slug"));
        assert_eq!(place(&checker), Some(Place::Hide));
        assert_eq!(place(&projects.join(claude_slug(&clone).expect("slug"))), Some(Place::Write));
        assert_eq!(place(&user.join(".claude/settings.json")), Some(Place::Keep));
        assert_eq!(place(&user.join(".claude/a-hook.sh")), Some(Place::Keep));
        assert_eq!(place(&user.join(".claude/.credentials.json")), Some(Place::Write));

        let codex = Jail::for_worker(&seat("codex"), "claude", 8).expect("jail");
        assert!(codex.hide.contains(&user.join(".claude")), "{codex:?}");
        assert!(Jail::for_worker(&seat("codex"), "codex", 8).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_points_are_read_with_the_flags_they_must_keep() {
        use rustix::mount::MountFlags;
        let table = b"36 35 98:0 / /a\\040b rw,nosuid,noatime master:1 - ext4 /dev/x rw\n";
        assert_eq!(
            linux::mounts(table),
            [(PathBuf::from("/a b"), MountFlags::NOSUID | MountFlags::NOATIME)]
        );
    }
}
