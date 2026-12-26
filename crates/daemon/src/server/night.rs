//! What fleetosd does for a night (specs/night-shift.md): it keeps the night's engine running,
//! and holds the night's workers to their work.
//!
//! A night worker runs in a jail, counts toward its own night's bound and not `[limits]`, and has
//! no say over FleetOS: the socket is in its reach, for its hooks and MCP server, but it may only
//! say there that it is up. Whoever is in a jail and no longer under its worker's process is
//! refused the same, or a process that left its group would be taken for the person.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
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

/// What a process in a night worker's jail may ask of fleetosd: what its own MCP server and hooks
/// need to live.
const ALLOWED: [&str; 4] = ["ping", "register", "nudge", "terminal_hook"];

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
        if self.night.is_some() && self.jail.is_none() {
            return Err(RpcError::invalid_params("a night worker needs a jail"));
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
    for var in ["FLEETOS_WORKER", "FLEETOS_MANAGED", "FLEETOS_ENDPOINT", "FLEETOS_HOPS"] {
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

    /// Hold a request of `who` to what a jailed process may ask.
    pub(super) fn check_night(&self, who: &Caller, req: &mut Request) -> Result<(), RpcError> {
        let name = match who {
            Caller::Jailed => return if req.method == "ping" {
                Ok(())
            } else {
                Err(refused("this process", &req.method))
            },
            Caller::Worker(w) if self.is_night(w) => w,
            _ => return Ok(()),
        };
        let own_hook = || req.params.get("worker").and_then(Value::as_str) == Some(name);
        if !ALLOWED.contains(&req.method.as_str()) || req.method == "terminal_hook" && !own_hook() {
            return Err(refused(name, &req.method));
        }
        if req.method == "register" && req.params.is_object() {
            // Whatever its server calls itself: `register` keeps this name off the peers.
            req.params["name"] = json!(name);
        }
        Ok(())
    }

    /// The endpoint a night worker's MCP server is told it has. It is not stored, so no message
    /// finds it and no bare kind resolves to it.
    pub(super) fn night_endpoint(&self, name: &str) -> Option<fleetos_store::Endpoint> {
        let workers = self.workers();
        let w = workers.get(name).filter(|w| w.shift.night.is_some())?;
        let now = OffsetDateTime::now_utc();
        Some(w.info.dormant_endpoint(now))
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
}
