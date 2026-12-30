//! A restart of fleetosd keeps its environment, and only the restart starts the new daemon
//! (specs/restart-environment.md, DESIGN.md 16.40).
//!
//! `<home>/restart.lock` is held exclusively by the restarting command from before it stops the
//! old daemon until the new one answers. Everything else that finds no daemon waits for a shared
//! lock on it ([`wait_for_restarter`]) before it starts one. The kernel releases the lock when
//! its holder dies, so a restarter that died needs no timeout to be noticed.
//! `<home>/fleetosd.env` records the `PATH` and `TZ` a daemon started with, and nothing else.

use std::fs::File;
use std::io::{BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::paths::Paths;

/// Longest the login shell may take to say its `PATH`.
const LOGIN_SHELL_BOUND: Duration = Duration::from_secs(3);

/// The `PATH` and `TZ` a daemon runs with; `None` is "not set".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub pid: u32,
    pub path: Option<String>,
    pub tz: Option<String>,
}

impl Paths {
    /// The lock a restarting command holds.
    pub fn restart_lock(&self) -> std::path::PathBuf {
        self.home.join("restart.lock")
    }

    /// The `PATH` and `TZ` the running daemon started with.
    pub fn env_record(&self) -> std::path::PathBuf {
        self.home.join("fleetosd.env")
    }
}

/// Write this process's `PATH` and `TZ`, with its pid, for a restart to read. Called by the
/// daemon when it starts. Nothing else of the environment is written: it may hold secrets.
pub fn record(paths: &Paths) -> std::io::Result<()> {
    let text = |key: &str| std::env::var_os(key).map(|v| v.to_string_lossy().into_owned());
    let body = json!({
        "pid": std::process::id(),
        "path": text("PATH"),
        "tz": text("TZ"),
    });
    let tmp = paths.home.join("fleetosd.env.tmp");
    let mut file = File::options()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    // An older file of the same name keeps its mode; make it the owner's.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(body.to_string().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, paths.env_record())
}

/// What the daemon with pid `pid` recorded, or `None` when there is no record, it is not
/// readable, or it belongs to another pid (an older daemon wrote none, and a file may be left).
pub fn recorded(paths: &Paths, pid: u32) -> Option<Recorded> {
    let v: Value = serde_json::from_slice(&std::fs::read(paths.env_record()).ok()?).ok()?;
    let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    let found = Recorded {
        pid: u32::try_from(v.get("pid")?.as_u64()?).ok()?,
        path: text("path"),
        tz: text("tz"),
    };
    (found.pid == pid).then_some(found)
}

/// Why [`begin`] did not give the lock.
#[derive(Debug, thiserror::Error)]
pub enum BeginError {
    #[error("another restart is running")]
    Busy,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// The restarting command's hold on `restart.lock`; letting go of it (drop, or the process
/// ending for any reason) lets the others start a daemon.
#[derive(Debug)]
pub struct Restarting(#[allow(dead_code)] File);

fn lock_file(paths: &Paths) -> std::io::Result<File> {
    paths.ensure_home()?;
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths.restart_lock())
}

/// Take the lock before the old daemon is stopped. Fails at once when another restart holds it.
pub fn begin(paths: &Paths) -> Result<Restarting, BeginError> {
    let file = lock_file(paths)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    match file.try_lock() {
        Ok(()) => Ok(Restarting(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(BeginError::Busy),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Wait while a restart holds the lock: until it lets go (it ended, or died) or `bound` passes.
/// Returns at once when none does. A wait is a blocked `flock` on a thread of its own, woken by
/// the release, not a timer; after the bound the thread is left to end with the release.
pub async fn wait_for_restarter(paths: &Paths, bound: Duration) {
    let Ok(file) = lock_file(paths) else { return };
    if file.try_lock_shared().is_ok() {
        return;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("restart-wait".into())
        .spawn(move || {
            let _ = file.lock_shared();
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = tokio::time::timeout(bound, rx).await;
    }
}

/// `starter` with the entries of `login` it lacks appended. The starter's order is kept, so a
/// shell that chose it (a nix shell, a project's tools first) keeps it.
pub fn merge_path(starter: &str, login: &str) -> String {
    let mut entries: Vec<&str> = starter.split(':').filter(|e| !e.is_empty()).collect();
    for entry in login.split(':').filter(|e| !e.is_empty()) {
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

const MARKER: &str = "FLEETOS_LOGIN_PATH=";

/// The `PATH` after the marker on the last line that has it, ignoring what a profile prints.
fn parse_login_path(out: &str) -> Option<String> {
    out.lines()
        .rev()
        .find_map(|l| l.strip_prefix(MARKER))
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
}

/// The `PATH` of the user's login shell (`$SHELL -l -c`), or `None` when `SHELL` is not an
/// absolute path, the shell fails, prints nothing usable, or takes longer than the bound (it is
/// then killed with its process group). Blocking: run it off the async threads.
pub fn login_shell_path() -> Option<String> {
    login_shell_var("PATH")
}

/// The same for any variable. `name` is the name of one: letters, digits and `_`.
pub fn login_shell_var(name: &str) -> Option<String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    use std::os::unix::process::CommandExt;
    let shell = std::env::var_os("SHELL").filter(|s| Path::new(s).is_absolute())?;
    let mut child = Command::new(shell)
        .args(["-l", "-c", &format!("printf '\\n{MARKER}%s\\n' \"${name}\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let pgid = child.id();
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        for line in std::io::BufReader::new(stdout).lines() {
            match line {
                Ok(l) => {
                    text.push_str(&l);
                    text.push('\n');
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(text);
    });
    let out = rx.recv_timeout(LOGIN_SHELL_BOUND);
    if out.is_err() {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pgid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    parse_login_path(&out.ok()?).filter(|_| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_keeps_the_starters_order_and_appends_what_it_lacks() {
        assert_eq!(merge_path("/usr/bin:/bin", "/opt/t:/usr/bin"), "/usr/bin:/bin:/opt/t");
        assert_eq!(merge_path("", "/a:/b"), "/a:/b");
        assert_eq!(merge_path("/a::/b", ""), "/a:/b");
    }

    #[test]
    fn the_login_path_is_the_last_marked_line() {
        assert_eq!(
            parse_login_path("motd\nFLEETOS_LOGIN_PATH=/x\nFLEETOS_LOGIN_PATH=/a:/b\n"),
            Some("/a:/b".into())
        );
        assert_eq!(parse_login_path("motd only\n"), None);
        assert_eq!(parse_login_path("FLEETOS_LOGIN_PATH=\n"), None);
    }

    #[test]
    fn a_second_restart_fails_at_once() {
        // spec: restart-environment.AC-016
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::new(dir.path().join("h"));
        let _first = begin(&paths).expect("first restart");
        assert!(matches!(begin(&paths), Err(BeginError::Busy)));
        // That the lock is free again once dropped is checked across processes (AC-003): here a
        // process another test forks meanwhile holds a copy of it until it execs.
    }
}
