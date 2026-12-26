//! `fleetos update`: bring this machine's FleetOS up to date and restart fleetosd safely.
//!
//! Install first by re-running `install.sh` (downloaded, or `<checkout>/install.sh` with
//! `--from`); if that fails, stop and report its exit status, restart nothing. Then restart
//! the daemon only when it is safe: never with no daemon running, never while a worker is
//! busy, awaiting approval or checking unless `--force`, through `systemctl --user restart
//! fleetosd` when a `fleetosd` user unit is active (Linux), else SIGTERM the pid in
//! `<FLEETOS_HOME>/fleetosd.lock`, wait for it to go, and start it again with
//! [`fleetos_daemon::client::start_restarted`] with the `PATH` and `TZ` the old daemon had, so the
//! mesh reconnects at once. The restart holds `restart.lock` meanwhile: nothing else starts the
//! new daemon (specs/restart-environment.md). The restart decision itself is the pure
//! [`restart_action`].

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths, restart};
use serde_json::{Value, json};

/// The installer fetched when no `--from` checkout is given.
pub const INSTALL_URL: &str = "https://raw.githubusercontent.com/feryadialoi/fleetos/main/install.sh";

/// Worker states that mean a task is in flight; restarting fleetosd would lose it.
pub const BUSY_STATES: [&str; 3] = ["busy", "awaiting_approval", "checking"];

/// Longest `fleetos update` waits for the old fleetosd to go after SIGTERM, before starting again.
const WAIT_GONE: Duration = Duration::from_secs(30);

/// One worker's name and state, as the daemon `status` method reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerState {
    pub name: String,
    pub state: String,
}

/// What `fleetos update` should do to fleetosd. Pure output of [`restart_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartAction {
    /// No daemon answers; there is nothing to restart.
    NoDaemon,
    /// Workers are busy, awaiting approval or checking; do not restart without `--force`.
    /// Carries the names of those workers.
    Busy(Vec<String>),
    /// Restart the systemd user unit `fleetosd`.
    Systemd,
    /// Send SIGTERM to fleetosd and start it again, as the only process that may.
    Manual,
}

/// The restart decision, pure. `worker_states` are the daemon's workers (name + state);
/// `daemon_answers` whether `ping` succeeds; `force` is `--force`; `systemd_managed` whether a
/// systemd user unit named `fleetosd` is active.
pub fn restart_action(
    worker_states: &[WorkerState],
    daemon_answers: bool,
    force: bool,
    systemd_managed: bool,
) -> RestartAction {
    if !daemon_answers {
        return RestartAction::NoDaemon;
    }
    if !force {
        let busy: Vec<String> = worker_states
            .iter()
            .filter(|w| BUSY_STATES.contains(&w.state.as_str()))
            .map(|w| w.name.clone())
            .collect();
        if !busy.is_empty() {
            return RestartAction::Busy(busy);
        }
    }
    if systemd_managed {
        RestartAction::Systemd
    } else {
        RestartAction::Manual
    }
}

/// `fleetos update` arguments.
#[derive(Debug, Default, Clone)]
pub struct UpdateOpts {
    /// Build and install from this checkout's `install.sh` instead of downloading it.
    pub from: Option<PathBuf>,
    /// Pass `--no-agents` to `install.sh`.
    pub no_agents: bool,
    /// Restart the daemon even if a worker is busy, awaiting approval or checking.
    pub force: bool,
}

/// Run `fleetos update`.
pub async fn run(paths: Paths, opts: UpdateOpts) -> ExitCode {
    // Capture the executable path before `install.sh` may replace it on disk (on Linux,
    // `/proc/self/exe` gains a ` (deleted)` suffix once the old binary is unlinked).
    let exe = std::env::current_exe();

    // 1. Install. On any failure, stop; restart nothing.
    let tmp_script;
    let script = match &opts.from {
        Some(checkout) => {
            let script = checkout.join("install.sh");
            if !script.is_file() {
                eprintln!("fleetos update: no install.sh in {}", checkout.display());
                return ExitCode::FAILURE;
            }
            script
        }
        None => {
            if !command_exists("curl") {
                eprintln!(
                    "fleetos update: curl is required to download {INSTALL_URL}; \
                     install curl, or use `fleetos update --from <checkout>`"
                );
                return ExitCode::FAILURE;
            }
            match download_install_script() {
                Ok(p) => {
                    tmp_script = p;
                    tmp_script.clone()
                }
                Err(e) => {
                    eprintln!("fleetos update: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    let install = run_install(&script, opts.no_agents);
    if opts.from.is_none() {
        let _ = std::fs::remove_file(&script);
    }
    match install {
        Ok(()) => {}
        Err(e) => {
            // Report the installer's exit status; do not restart anything.
            match e.code {
                Some(code) => {
                    eprintln!(
                        "fleetos update: install.sh failed (exit status {code}); not restarting"
                    )
                }
                None => eprintln!("fleetos update: install.sh failed ({e}); not restarting"),
            }
            return match e.code {
                Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
                None => ExitCode::FAILURE,
            };
        }
    }

    // 2. Restart, only when safe.
    let client = Client::new(paths.clone());
    let (daemon_answers, workers) = match client.call("ping", Value::Null).await {
        Err(_) => (false, Vec::new()),
        Ok(_) => match worker_states(&client).await {
            Ok(w) => (true, w),
            Err(e) if opts.force => {
                eprintln!(
                    "fleetos update: warning: could not read worker status ({e}); continuing with --force"
                );
                (true, Vec::new())
            }
            Err(e) => {
                eprintln!("fleetos update: could not read worker status ({e}); not restarting");
                return ExitCode::FAILURE;
            }
        },
    };
    let systemd_managed = systemd_managed();

    match restart_action(&workers, daemon_answers, opts.force, systemd_managed) {
        RestartAction::NoDaemon => {
            println!("fleetos updated; no daemon running; nothing to restart");
            ExitCode::SUCCESS
        }
        RestartAction::Busy(busy) => {
            println!("fleetos update: not restarting the daemon; busy workers:");
            print_busy(&busy, &workers);
            println!(
                "fleetos update: `fleetos update --force` restarts anyway; a running task then fails, while idle workers resume after the restart"
            );
            let noun = if busy.len() == 1 { "worker" } else { "workers" };
            println!(
                "fleetos updated; daemon not restarted ({} {noun} busy)",
                busy.len()
            );
            ExitCode::SUCCESS
        }
        RestartAction::Systemd => restart_systemd(&paths, &client, UPDATE).await,
        RestartAction::Manual => {
            let exe = match exe {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("fleetos update: cannot find this binary to restart fleetosd: {e}");
                    return ExitCode::FAILURE;
                }
            };
            restart_manual(&paths, &client, &exe, UPDATE).await
        }
    }
}

/// Run `fleetos restart`: restart fleetosd so it reads all of config.toml again. Like
/// `fleetos update`, never while a worker is busy, awaiting approval or checking: without
/// `when_idle` it refuses, with it it waits for the first moment none is, woken by the
/// daemon's events rather than a timer. `force` restarts at once.
pub async fn restart(paths: Paths, when_idle: bool, force: bool) -> ExitCode {
    let exe = std::env::current_exe();
    let client = Client::new(paths.clone());
    if client.call("ping", Value::Null).await.is_err() {
        println!("fleetos restart: no daemon running; `fleetos mcp` starts it with the config as it is");
        return ExitCode::SUCCESS;
    }
    let mut cursor = None;
    let mut shown: Vec<String> = Vec::new();
    let action = loop {
        // The cursor comes first, so an event between it and the status wakes the wait below.
        if when_idle && cursor.is_none() {
            match client.call("events", json!({ "kinds": [] })).await {
                Ok(v) => cursor = v["cursor"].as_i64(),
                Err(e) => {
                    eprintln!("fleetos restart: cannot read events: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        let workers = match worker_states(&client).await {
            Ok(w) => w,
            Err(e) if force => {
                eprintln!("fleetos restart: warning: could not read worker status ({e}); continuing with --force");
                Vec::new()
            }
            Err(e) => {
                eprintln!("fleetos restart: could not read worker status ({e}); not restarting");
                return ExitCode::FAILURE;
            }
        };
        let busy = match restart_action(&workers, true, force, systemd_managed()) {
            RestartAction::Busy(busy) => busy,
            action => break action,
        };
        if !when_idle {
            println!("fleetos restart: not restarting the daemon; busy workers:");
            print_busy(&busy, &workers);
            println!(
                "fleetos restart: --when-idle waits until none is busy; --force restarts now, and a running task then fails"
            );
            return ExitCode::FAILURE;
        }
        if busy != shown {
            println!("fleetos restart: waiting until no worker is busy:");
            print_busy(&busy, &workers);
            shown = busy;
        }
        match client
            .call("events", json!({ "since": cursor, "kinds": [], "timeout_s": 60 }))
            .await
        {
            Ok(v) => cursor = v["cursor"].as_i64().or(cursor),
            Err(e) => {
                eprintln!("fleetos restart: cannot read events: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    match action {
        RestartAction::NoDaemon | RestartAction::Busy(_) => ExitCode::SUCCESS,
        RestartAction::Systemd => restart_systemd(&paths, &client, RESTART).await,
        RestartAction::Manual => match exe {
            Ok(exe) => restart_manual(&paths, &client, &exe, RESTART).await,
            Err(e) => {
                eprintln!("fleetos restart: cannot find this binary to restart fleetosd: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn print_busy(busy: &[String], workers: &[WorkerState]) {
    for name in busy {
        let state = workers
            .iter()
            .find(|w| &w.name == name)
            .map(|w| w.state.as_str())
            .unwrap_or("busy");
        println!("  {name} ({state})");
    }
}

/// Reinstall error: the installer's exit status, if it ran and exited non-zero.
struct InstallError {
    code: Option<i32>,
    msg: String,
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

/// Run `sh <script> [--no-agents]`, streaming output; map a non-zero exit to [`InstallError`].
fn run_install(script: &Path, no_agents: bool) -> Result<(), InstallError> {
    let mut cmd = Command::new("sh");
    cmd.arg(script);
    if no_agents {
        cmd.arg("--no-agents");
    }
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(InstallError {
            code: status.code(),
            msg: match status.code() {
                Some(code) => format!("exit status {code}"),
                None => "killed by a signal".to_string(),
            },
        }),
        Err(e) => Err(InstallError {
            code: None,
            msg: format!("cannot run sh {}: {e}", script.display()),
        }),
    }
}

/// `curl -fsSL <INSTALL_URL>` into a temp file. The caller removes it.
fn download_install_script() -> Result<PathBuf, String> {
    let tmp = std::env::temp_dir().join(format!("fleetos-install-{}.sh", std::process::id()));
    let status = Command::new("curl")
        .args(["-fsSL", INSTALL_URL, "-o"])
        .arg(&tmp)
        .status()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "curl could not download {INSTALL_URL} (exit status {})",
            status.code().unwrap_or(1)
        ));
    }
    Ok(tmp)
}

/// Whether a command exists on PATH.
fn command_exists(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a systemd user unit named `fleetosd` is active. Only on Linux.
fn systemd_managed() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    Command::new("systemctl")
        .args(["--user", "is-active", "fleetosd"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Which command restarts fleetosd: names it in messages.
#[derive(Clone, Copy)]
struct Doing {
    /// `fleetos update` or `fleetos restart`, the prefix of an error.
    command: &'static str,
    /// The closing line's first words.
    done: &'static str,
}

const UPDATE: Doing = Doing {
    command: "fleetos update",
    done: "fleetos updated",
};

const RESTART: Doing = Doing {
    command: "fleetos restart",
    done: "fleetos restarted",
};

/// Restart through `systemctl --user restart fleetosd`, then report the pid change.
async fn restart_systemd(paths: &Paths, client: &Client, doing: Doing) -> ExitCode {
    let pid_before = read_pid(&paths.lock());
    let status = Command::new("systemctl")
        .args(["--user", "restart", "fleetosd"])
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            eprintln!(
                "{}: systemctl --user restart fleetosd failed (exit status {})",
                doing.command,
                s.code().unwrap_or(1)
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("{}: cannot run systemctl: {e}", doing.command);
            return ExitCode::FAILURE;
        }
    }
    if !wait_answering(client).await {
        eprintln!(
            "{}: fleetosd did not answer ping after systemctl restart",
            doing.command
        );
        return ExitCode::FAILURE;
    }
    closing_restarted(paths, client, pid_before, doing).await
}

/// Take `restart.lock`, SIGTERM the daemon, wait for it to go, start it again with the
/// environment it had (`start_restarted`).
async fn restart_manual(paths: &Paths, client: &Client, exe: &Path, doing: Doing) -> ExitCode {
    let pid_before = match read_pid(&paths.lock()) {
        Some(pid) => pid,
        None => {
            eprintln!(
                "{}: no pid in {}; cannot restart",
                doing.command,
                paths.lock().display()
            );
            return ExitCode::FAILURE;
        }
    };

    // From before the old daemon stops until the new one answers, only this command starts a
    // daemon: everything else that finds none waits for the lock (specs/restart-environment.md).
    let held = match restart::begin(paths) {
        Ok(held) => held,
        Err(e) => {
            eprintln!("{}: {e}", doing.command);
            return ExitCode::FAILURE;
        }
    };
    // Read before the old daemon goes: what it started with is what the new one gets.
    let previous = restart::recorded(paths, pid_before);

    if let Err(e) = send_sigterm(pid_before) {
        eprintln!("{}: cannot signal fleetosd pid {pid_before}: {e}", doing.command);
        return ExitCode::FAILURE;
    }
    if let Err(e) = wait_gone(paths, client, pid_before).await {
        eprintln!("{}: {e}", doing.command);
        return ExitCode::FAILURE;
    }

    // Start it again, so the mesh reconnects at once.
    let started =
        fleetos_daemon::client::start_restarted(paths, exe, previous.as_ref(), &held).await;
    if let Err(e) = started {
        eprintln!("{}: cannot restart fleetosd: {e}", doing.command);
        return ExitCode::FAILURE;
    }
    drop(held);
    closing_restarted(paths, client, Some(pid_before), doing).await
}

/// One closing line: `fleetos updated; daemon restarted (pid X -> Y); N workers resumed`.
async fn closing_restarted(
    paths: &Paths,
    client: &Client,
    pid_before: Option<u32>,
    doing: Doing,
) -> ExitCode {
    let pid_after = read_pid(&paths.lock());
    let resumed = resumed_workers(client).await;
    let before = pid_before
        .map(|p| p.to_string())
        .unwrap_or_else(|| "?".to_string());
    let after = pid_after
        .map(|p| p.to_string())
        .unwrap_or_else(|| "?".to_string());
    let noun = if resumed == 1 { "worker" } else { "workers" };
    println!(
        "{}; daemon restarted (pid {before} -> {after}); {resumed} {noun} resumed",
        doing.done
    );
    ExitCode::SUCCESS
}

/// Workers fleetosd has after a restart, excluding exited ones.
async fn resumed_workers(client: &Client) -> usize {
    worker_states(client)
        .await
        .unwrap_or_default()
        .iter()
        .filter(|w| w.state != "exited")
        .count()
}

/// The daemon's workers (name + state).
async fn worker_states(client: &Client) -> Result<Vec<WorkerState>, ClientError> {
    let status = client.call("status", json!({})).await?;
    Ok(status
        .as_array()
        .map(|list| {
            list.iter()
                .map(|w| WorkerState {
                    name: w["name"].as_str().unwrap_or("").to_string(),
                    state: w["state"].as_str().unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Wait until `ping` answers again.
async fn wait_answering(client: &Client) -> bool {
    let start = Instant::now();
    loop {
        if client.call("ping", Value::Null).await.is_ok() {
            return true;
        }
        if start.elapsed() >= WAIT_GONE {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until fleetosd pid `old` is gone, up to [`WAIT_GONE`]. A pid left as a zombie counts as
/// gone, and so does the socket answering ping from a new pid.
async fn wait_gone(paths: &Paths, client: &Client, old: u32) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if !process_alive(old) {
            return Ok(());
        }
        // The old pid may linger as a zombie of an older `fleetos mcp`; a new daemon answering
        // ping from a different pid means it has already been restarted.
        if client.call("ping", Value::Null).await.is_ok()
            && read_pid(&paths.lock()).is_some_and(|pid| pid != old)
        {
            return Ok(());
        }
        if start.elapsed() >= WAIT_GONE {
            return Err(format!(
                "fleetosd pid {old} did not exit within {}s",
                WAIT_GONE.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Send SIGTERM to `pid`.
fn send_sigterm(pid: u32) -> std::io::Result<()> {
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "kill -TERM {pid} exited with {status}"
        )))
    }
}

/// Whether `pid` names a live, non-zombie process.
fn process_alive(pid: u32) -> bool {
    let pid_s = pid.to_string();
    let kill_ok = Command::new("kill")
        .args(["-0", &pid_s])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !kill_ok {
        return false;
    }
    // `kill -0` succeeds on a zombie; check its state.
    match Command::new("ps")
        .args(["-o", "stat=", "-p", &pid_s])
        .output()
    {
        Ok(out) if out.status.success() => {
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !(stat.is_empty() || stat.starts_with('Z'))
        }
        _ => true,
    }
}

/// The pid fleetosd wrote into `<FLEETOS_HOME>/fleetosd.lock`.
fn read_pid(lock: &Path) -> Option<u32> {
    std::fs::read_to_string(lock).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(name: &str, state: &str) -> WorkerState {
        WorkerState {
            name: name.to_string(),
            state: state.to_string(),
        }
    }

    #[test]
    fn no_daemon_means_nothing_to_restart() {
        assert_eq!(
            restart_action(&[], false, false, false),
            RestartAction::NoDaemon
        );
        // No daemon wins over everything else.
        assert_eq!(
            restart_action(&[w("a", "busy")], false, true, true),
            RestartAction::NoDaemon
        );
    }

    #[test]
    fn idle_workers_do_not_block() {
        let workers = [w("a", "idle"), w("b", "starting"), w("c", "exited")];
        assert_eq!(
            restart_action(&workers, true, false, false),
            RestartAction::Manual
        );
    }

    #[test]
    fn busy_awaiting_approval_and_checking_block_without_force() {
        for state in BUSY_STATES {
            let workers = [w("a", "idle"), w("stuck", state)];
            assert_eq!(
                restart_action(&workers, true, false, false),
                RestartAction::Busy(vec!["stuck".to_string()]),
                "state {state}"
            );
        }
    }

    #[test]
    fn busy_workers_are_named() {
        let workers = [
            w("a", "busy"),
            w("b", "awaiting_approval"),
            w("c", "checking"),
            w("d", "idle"),
        ];
        assert_eq!(
            restart_action(&workers, true, false, false),
            RestartAction::Busy(vec!["a".to_string(), "b".to_string(), "c".to_string()])
        );
    }

    #[test]
    fn force_restarts_even_when_busy() {
        let workers = [
            w("a", "busy"),
            w("b", "awaiting_approval"),
            w("c", "checking"),
        ];
        assert_eq!(
            restart_action(&workers, true, true, false),
            RestartAction::Manual
        );
        assert_eq!(
            restart_action(&workers, true, true, true),
            RestartAction::Systemd
        );
    }

    #[test]
    fn systemd_when_active_else_manual() {
        // spec: restart-environment.AC-015
        assert_eq!(
            restart_action(&[], true, false, true),
            RestartAction::Systemd
        );
        assert_eq!(
            restart_action(&[], true, false, false),
            RestartAction::Manual
        );
    }
}
