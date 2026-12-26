//! What fleetosd does for a night (specs/night-shift.md): it keeps the night's engine running,
//! and holds the night's workers to their work.
//!
//! A night worker runs in a jail, counts toward its own night's bound and not `[limits]`, and has
//! no say over FleetOS: its jail hides fleetosd's socket and shows it one of its own, for its hooks
//! and MCP server, where nothing but their signs of life is answered. A process that leaves its
//! worker's process tree still has no other socket; should it reach fleetosd's all the same, it is
//! known by its user namespace.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use fleetos_night::Role;
use fleetos_night::jail::Jail;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::control::HUMAN;
use super::identity::Caller;
use super::*;

/// How often the nights are looked at.
const TEND_EVERY: Duration = Duration::from_secs(3);
/// Longest wait before an engine that keeps ending is started again.
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// An engine that ran this long had started well.
const STEADY: Duration = Duration::from_secs(60);

/// A worker's place in a night.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Night {
    pub id: String,
    pub item: u32,
    pub role: Role,
    /// Most agents the night may have at once, its workers and checkers together.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// What a spawn for a night gives a worker beyond the usual. All of it stays with the worker, so
/// a restart of fleetosd or a fresh session starts it in the same jail.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Shift {
    pub night: Option<Night>,
    pub jail: Option<Jail>,
    pub env: Vec<(String, String)>,
}

impl Shift {
    pub(super) fn is_plain(&self) -> bool {
        *self == Shift::default()
    }

    /// The shift of a stored row. An unreadable one is an error: it must not start unjailed.
    pub(super) fn of(row: &fleetos_store::Worker) -> Result<Shift, RpcError> {
        fn read<T: for<'de> Deserialize<'de>>(v: &Option<Value>) -> Result<Option<T>, RpcError> {
            v.clone()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| RpcError::internal(format!("stored jail or night: {e}")))
        }
        Ok(Shift {
            night: read(&row.night)?,
            jail: read(&row.jail)?,
            env: row.env.clone(),
        })
    }

    /// Its night and its jail as a worker's row keeps them.
    pub(super) fn stored(&self) -> Result<(Option<Value>, Option<Value>), RpcError> {
        let json = |e: serde_json::Error| RpcError::internal(e.to_string());
        Ok((
            self.night.as_ref().map(serde_json::to_value).transpose().map_err(json)?,
            self.jail.as_ref().map(serde_json::to_value).transpose().map_err(json)?,
        ))
    }

    /// Whether `caller` may ask for this shift, with `supervisor` above the worker.
    pub(super) fn check(&self, caller: &str, supervisor: &str, worktree: bool) -> Result<(), RpcError> {
        if self.is_plain() {
            return Ok(());
        }
        if caller != HUMAN || supervisor != HUMAN {
            return Err(RpcError::app(
                "night_human_only",
                format!(
                    "night_human_only: only the human's own processes spawn with night, jail or \
                     env; this caller is {caller}"
                ),
            ));
        }
        if self.night.is_some() != self.jail.is_some() {
            return Err(RpcError::invalid_params(
                "a night worker needs a jail, and only a night worker has one",
            ));
        }
        if worktree {
            return Err(RpcError::invalid_params(
                "a jailed worker works in the cwd it is given, not in a worktree",
            ));
        }
        if let Some((name, _)) = self.env.iter().find(|(k, _)| {
            k.is_empty() || k.contains(['=', '\0']) || k.starts_with("FLEETOS_")
        }) {
            return Err(RpcError::invalid_params(format!("env may not set {name:?}")));
        }
        Ok(())
    }
}

fn refused(who: &str, method: &str) -> RpcError {
    RpcError::app(
        "night_worker",
        format!(
            "night_worker: {who} works for a night, alone on its item, and may not call {method}: \
             do the item in your own directory and end your turn with your report"
        ),
    )
}

/// The engine of one night, as far as this daemon started it.
struct Engine {
    child: Option<Child>,
    started: Instant,
    ended: u32,
    next: Instant,
}

/// The engines by night id.
#[derive(Default)]
pub(super) struct Engines(HashMap<String, Engine>);

/// The nights under `home` that are to run: those with a file `running`.
fn running(home: &Path) -> Vec<String> {
    let nights = std::fs::read_dir(home.join("night")).into_iter().flatten().flatten();
    nights
        .filter(|n| n.path().join("running").exists())
        .filter_map(|n| n.file_name().into_string().ok())
        .collect()
}

impl Engines {
    /// Start the engine of each running night that has none, as `<program> night serve <id>`. An
    /// engine holds the lock on `night/<id>/lock` while it is up, whoever started it.
    fn tend(&mut self, home: &Path, program: &Path, now: Instant) {
        let nights = running(home);
        self.0.retain(|id, e| {
            let up = e.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
            if !up && e.child.take().is_some() {
                let steady = now.duration_since(e.started) >= STEADY;
                e.ended = if steady { 1 } else { e.ended + 1 };
                let wait = Duration::from_secs(1 << e.ended.min(6)).min(BACKOFF_MAX);
                e.next = now + wait;
            }
            up || nights.contains(id)
        });
        for id in nights {
            let e = self.0.entry(id.clone()).or_insert(Engine {
                child: None,
                started: now,
                ended: 0,
                next: now,
            });
            // Its own engine is not asked for the lock: the asking holds it for a moment.
            if e.child.is_some() || now < e.next {
                continue;
            }
            let dir = home.join("night").join(&id);
            match serve(home, &dir, &id, program) {
                Ok(None) => {}
                Ok(Some(child)) => {
                    eprintln!("fleetosd: started the engine of night {id}, pid {}", child.id());
                    e.started = now;
                    e.child = Some(child);
                }
                Err(err) => {
                    eprintln!("fleetosd: cannot start the engine of night {id}: {err}");
                    e.next = now + BACKOFF_MAX;
                }
            }
        }
    }
}

/// Start an engine unless one holds the lock. It outlives this daemon.
fn serve(home: &Path, dir: &Path, id: &str, program: &Path) -> std::io::Result<Option<Child>> {
    use std::os::unix::process::CommandExt;
    let lock = File::options().create(true).truncate(false).write(true).open(dir.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    drop(lock);
    let log = File::options().create(true).append(true).open(dir.join("engine.log"))?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(["night", "serve", id])
        .current_dir(dir)
        .env("FLEETOS_HOME", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0);
    // It is the person's, even under a daemon started from a worker's or an agent's shell.
    for var in ["FLEETOS_WORKER", "FLEETOS_MANAGED", "FLEETOS_ENDPOINT", "FLEETOS_HOPS", "FLEETOS_SOCKET"] {
        cmd.env_remove(var);
    }
    cmd.spawn().map(Some)
}

impl Daemon {
    /// Look after the nights from now on.
    pub(super) fn start_nights(self: &Arc<Self>) {
        let d = self.clone();
        tokio::spawn(async move {
            let home = std::path::absolute(&d.home).unwrap_or_else(|_| d.home.clone());
            let mut engines = Engines::default();
            let mut any = false;
            loop {
                engines.tend(&home, &d.exe, Instant::now());
                let was = std::mem::replace(&mut any, d.has_running_night());
                if was && !any {
                    d.activity_ended();
                }
                tokio::time::sleep(TEND_EVERY).await;
            }
        });
    }

    /// Whether a night is to run, which needs the daemon up.
    pub(super) fn has_running_night(&self) -> bool {
        !running(&self.home).is_empty()
    }

    /// Whether `name` is, or was, a night's worker.
    pub(super) fn is_night(&self, name: &str) -> bool {
        self.workers().get(name).is_some_and(|w| w.shift.night.is_some())
    }

    /// Refuse what would tie a jailed worker to one outside.
    pub(super) fn not_jailed(&self, name: &str, what: &str) -> Result<(), RpcError> {
        if self.workers().get(name).is_none_or(|w| w.shift.is_plain()) {
            return Ok(());
        }
        Err(RpcError::app(
            "night_worker",
            format!("night_worker: {name} works in a jail of its own: it cannot {what}"),
        ))
    }

    /// Whether a jailed process may be about: only then is each connection's process looked up.
    pub(super) fn has_jails(&self) -> bool {
        self.home.join("night").is_dir() || self.workers().values().any(|w| w.shift.jail.is_some())
    }

    /// The night worker whose jail a connection comes from, the inner `None` when it cannot be
    /// said which: by its own socket, or by what its process is.
    pub(super) fn jailed_caller(
        &self,
        door: Option<&str>,
        caller: Option<&Caller>,
    ) -> Option<Option<String>> {
        match (door, caller) {
            (Some(name), _) => Some(Some(name.to_owned())),
            (None, Some(Caller::Jailed)) => Some(None),
            (None, Some(Caller::Worker(w))) if self.is_night(w) => Some(Some(w.clone())),
            _ => None,
        }
    }

    /// Answer a request from the jail of `name`: only what its own MCP server and hooks need to
    /// live, and nothing about any task or worker, itself included. `None` passes it on.
    pub(super) fn answer_night(&self, name: Option<&str>, req: &Request) -> Result<Option<Value>, RpcError> {
        let me = name.unwrap_or("this process");
        match req.method.as_str() {
            "ping" => Ok(Some(json!("pong"))),
            // Not stored, so no message finds it and no bare kind resolves to it.
            "register" => {
                let workers = self.workers();
                let own = name.and_then(|n| workers.get(n)).ok_or_else(|| refused(me, "register"))?;
                to_value(own.info.dormant_endpoint(OffsetDateTime::now_utc())).map(Some)
            }
            // It has no mail. The pids it sends could be another agent's.
            "nudge" => Ok(Some(json!({ "endpoint": name, "messages": [] }))),
            "terminal_hook"
                if name.is_some() && req.params.get("worker").and_then(Value::as_str) == name =>
            {
                Ok(None)
            }
            method => Err(refused(me, method)),
        }
    }

    /// Open the socket of its own that the night worker `name` has: whoever comes in by it is that
    /// worker, whatever became of its process tree, and the daemon's own socket is hidden from it.
    pub(super) fn open_door(self: &Arc<Self>, name: &str) -> std::io::Result<Door> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = Paths::new(&self.home).door(NEXT.fetch_add(1, Ordering::Relaxed));
        std::fs::create_dir_all(path.parent().unwrap_or(&self.home))?;
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = tokio::net::UnixListener::bind(&path)?;
        let (d, name) = (self.clone(), name.to_owned());
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    // Out of file descriptors, say: not for ever.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                let (d, name) = (d.clone(), name.clone());
                tokio::spawn(async move { d.connection(stream, Some(name)).await });
            }
        });
        Ok(Door { path, task })
    }
}

/// A night worker's own socket, open until this is dropped.
#[derive(Debug)]
pub(super) struct Door {
    pub path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether process `pid` is in another user namespace than this one, as every jailed one is.
#[cfg(target_os = "linux")]
pub(super) fn in_a_jail(pid: u32) -> bool {
    let of = |who: &str| std::fs::read_link(format!("/proc/{who}/ns/user")).ok();
    match (of("self"), of(&pid.to_string())) {
        (Some(own), Some(its)) => own != its,
        _ => true,
    }
}

/// macOS shows nothing of a process's sandbox to others.
#[cfg(not(target_os = "linux"))]
pub(super) fn in_a_jail(_: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A night `n1` in `home`, and an engine that writes its pid to `pids` and then runs `body`.
    fn night(home: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(home.join("night/n1")).expect("night");
        std::fs::write(home.join("night/n1/running"), "").expect("running");
        let program = home.join("engine.sh");
        let text = format!("#!/bin/sh\necho \"$* $FLEETOS_HOME ${{FLEETOS_WORKER-none}}\" >> started\n{body}\n");
        std::fs::write(&program, text).expect("engine");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        program
    }

    fn started(home: &Path) -> usize {
        let text = std::fs::read_to_string(home.join("night/n1/started")).unwrap_or_default();
        text.lines().count()
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_engine_that_ends_is_started_again_after_a_growing_pause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let program = night(home, "exit 1");
        let mut engines = Engines::default();
        let mut now = Instant::now();
        let ended = |engines: &mut Engines| {
            wait_for("the engine ending", || {
                let child = engines.0.get_mut("n1").and_then(|e| e.child.as_mut());
                child.is_none_or(|c| !matches!(c.try_wait(), Ok(None)))
            });
        };
        engines.tend(home, &program, now);
        ended(&mut engines);
        assert_eq!(started(home), 1);
        let line = std::fs::read_to_string(home.join("night/n1/started")).expect("started");
        assert_eq!(line, format!("night serve n1 {} none\n", home.display()));
        // Seen to have ended: 2 s of pause, then 4.
        for (n, pause) in [(2, 2), (3, 4)] {
            engines.tend(home, &program, now);
            assert_eq!(started(home), n - 1, "not before the pause");
            now += Duration::from_secs(pause);
            engines.tend(home, &program, now);
            ended(&mut engines);
            assert_eq!(started(home), n);
        }
        // Over: nothing starts again.
        std::fs::remove_file(home.join("night/n1/running")).expect("over");
        engines.tend(home, &program, now);
        engines.tend(home, &program, now + Duration::from_secs(600));
        assert_eq!(started(home), 3);
        assert!(engines.0.is_empty());
    }

    #[test]
    fn a_night_whose_engine_is_up_gets_no_second_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        let program = night(home, "exit 0");
        let lock = File::create(home.join("night/n1/lock")).expect("lock");
        lock.try_lock().expect("held as an engine does");
        let mut engines = Engines::default();
        let now = Instant::now();
        engines.tend(home, &program, now);
        assert!(engines.0["n1"].child.is_none());
        drop(lock);
        engines.tend(home, &program, now);
        assert!(engines.0["n1"].child.is_some());
        wait_for("the engine", || started(home) == 1);
    }

    // spec: night-shift.AC-007
    #[test]
    fn only_the_human_spawns_for_a_night_and_never_without_a_jail() {
        let night = Night { id: "n1".into(), item: 1, role: Role::Worker, limit: None };
        let jailed = Shift { night: Some(night.clone()), jail: Some(Jail::default()), env: Vec::new() };
        jailed.check(HUMAN, HUMAN, false).expect("the human's");
        let env = |name: &str| Shift { env: vec![(name.into(), "x".into())], ..Shift::default() };
        for shift in [&jailed, &env("A")] {
            for (caller, supervisor) in [("claude.p.w1", "claude.p.w1"), (HUMAN, "claude.p.w1")] {
                let e = shift.check(caller, supervisor, false).expect_err("refused");
                assert_eq!(e.reason(), Some("night_human_only"));
            }
        }
        jailed.check(HUMAN, HUMAN, true).expect_err("a worktree");
        let bare = Shift { night: Some(night), ..Shift::default() };
        bare.check(HUMAN, HUMAN, false).expect_err("no jail");
        env("FLEETOS_HOME").check(HUMAN, HUMAN, false).expect_err("FleetOS's own");
    }
}
