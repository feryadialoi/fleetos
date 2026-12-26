//! A restart of fleetosd keeps its PATH and TZ, and nothing but the restart starts the new
//! daemon (specs/restart-environment.md). Real daemons in a temp FLEETOS_HOME, real processes
//! that behave like attached panes; the daemon's environment is read from the process itself.

mod common;

use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{DaemonGuard, write_script};

/// The PATH a Rex pane has.
const SHORT_PATH: &str = "/usr/bin:/bin";
/// A PATH that stands for the user's full one.
const FULL_PATH: &str = "/usr/bin:/bin:/opt/old/bin";

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    _guard: DaemonGuard,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let guard = DaemonGuard::new(&home);
    Setup { _dir: dir, root, home, _guard: guard }
}

/// `fleetos <args>` with exactly this environment and no other.
fn fleetos(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home)
        .env("FLEETOS_HOME", home)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

/// What an attached pane does when it finds no daemon: ask for one.
fn pane_command(home: &Path, env: &[(&str, &str)]) -> Command {
    fleetos(home, &["hosts"], env)
}

fn daemon_pid(home: &Path) -> u32 {
    std::fs::read_to_string(home.join("fleetosd.lock"))
        .expect("fleetosd.lock")
        .trim()
        .parse()
        .expect("pid")
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The PATH and TZ a running process really has (`None` when not set).
fn env_of(pid: u32) -> (Option<String>, Option<String>) {
    let text = match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(raw) => String::from_utf8_lossy(&raw).replace('\0', " "),
        Err(_) => {
            let out = Command::new("ps")
                .args(["eww", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
    };
    let find = |key: &str| {
        text.split_whitespace()
            .find_map(|t| t.strip_prefix(&format!("{key}=")))
            .map(str::to_owned)
    };
    (find("PATH"), find("TZ"))
}

fn daemon_env(home: &Path) -> (Option<String>, Option<String>) {
    env_of(daemon_pid(home))
}

fn start_daemon(home: &Path, env: &[(&str, &str)]) {
    let out = pane_command(home, env).output().expect("start daemon");
    assert!(out.status.success(), "start: {}", String::from_utf8_lossy(&out.stderr));
}

fn restart(home: &Path, env: &[(&str, &str)]) -> Output {
    fleetos(home, &["restart", "--force"], env).output().expect("fleetos restart")
}

fn some(s: &str) -> Option<String> {
    Some(s.to_owned())
}

/// Processes that loop on a command that starts a daemon when none answers, with a short PATH
/// and TZ=UTC, as four attached panes do.
struct Panes {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Panes {
    fn start(home: &Path, count: usize) -> Panes {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let (stop, home) = (stop.clone(), home.to_path_buf());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = pane_command(&home, &[("PATH", SHORT_PATH), ("TZ", "UTC")])
                            .output();
                    }
                })
            })
            .collect();
        Panes { stop, threads }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Panes {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_restart_keeps_the_environment_while_panes_compete_for_the_new_daemon() {
    // spec: restart-environment.AC-001
    let s = setup();
    let old = [("PATH", FULL_PATH), ("TZ", "Asia/Jakarta")];
    start_daemon(&s.home, &old);
    assert_eq!(daemon_env(&s.home), (some(FULL_PATH), some("Asia/Jakarta")));
    let panes = Panes::start(&s.home, 4);
    for round in 0..20 {
        let before = daemon_pid(&s.home);
        // The restarter's own environment is the old one, so only a pane that wins the race
        // can give the new daemon another.
        let out = restart(&s.home, &old);
        assert!(
            out.status.success(),
            "round {round}: restart failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_ne!(daemon_pid(&s.home), before, "round {round}: the daemon did not change");
        assert_eq!(
            daemon_env(&s.home),
            (some(FULL_PATH), some("Asia/Jakarta")),
            "round {round}: the new daemon has the wrong environment"
        );
    }
    panes.stop();
}

/// Hold `restart.lock` as a restarter does, until the returned file is dropped.
fn hold_restart_lock(home: &Path) -> File {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("restart.lock"))
        .expect("restart.lock");
    f.lock().expect("lock");
    f
}

fn wait_for(child: &mut Child, within: Duration) -> Option<std::process::ExitStatus> {
    let end = Instant::now() + within;
    loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            return Some(st);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_process_that_needs_a_daemon_waits_while_a_restart_holds_the_lock() {
    // spec: restart-environment.AC-002
    let s = setup();
    let lock = hold_restart_lock(&s.home);
    let mut pane = pane_command(&s.home, &[("PATH", SHORT_PATH)]).spawn().expect("spawn");
    assert!(
        wait_for(&mut pane, Duration::from_millis(2500)).is_none(),
        "the process returned while the restart held the lock"
    );
    assert!(!s.home.join("fleetosd.sock").exists(), "a daemon was started during the restart");
    drop(lock);
    let st = wait_for(&mut pane, Duration::from_secs(15))
        .expect("the process went on after the release");
    assert!(st.success());
    assert!(alive(daemon_pid(&s.home)));
}

#[test]
fn a_restarter_that_died_does_not_keep_the_others_waiting() {
    // spec: restart-environment.AC-003
    let s = setup();
    drop(hold_restart_lock(&s.home));
    let began = Instant::now();
    start_daemon(&s.home, &[("PATH", SHORT_PATH)]);
    assert!(began.elapsed() < Duration::from_secs(10), "took {:?}", began.elapsed());
}

#[test]
fn a_restarter_that_never_lets_go_is_waited_for_only_up_to_the_bound() {
    // spec: restart-environment.AC-004
    let s = setup();
    std::fs::write(
        s.home.join("config.toml"),
        "[wake]\nenabled = false\n[daemon]\nrestart_wait_s = 2\n",
    )
    .expect("config");
    let _lock = hold_restart_lock(&s.home);
    let began = Instant::now();
    start_daemon(&s.home, &[("PATH", SHORT_PATH)]);
    let took = began.elapsed();
    assert!(took >= Duration::from_millis(1900), "started before the bound: {took:?}");
    assert!(took < Duration::from_secs(20), "waited past the bound: {took:?}");
}

#[test]
fn a_restart_gives_the_new_daemon_the_old_path_and_tz() {
    // spec: restart-environment.AC-005
    let s = setup();
    start_daemon(&s.home, &[("PATH", FULL_PATH), ("TZ", "Asia/Jakarta")]);
    let out = restart(&s.home, &[("PATH", SHORT_PATH), ("TZ", "UTC")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(daemon_env(&s.home), (some(FULL_PATH), some("Asia/Jakarta")));
}

#[test]
fn a_daemon_with_no_tz_is_restarted_with_no_tz() {
    // spec: restart-environment.AC-006
    let s = setup();
    start_daemon(&s.home, &[("PATH", FULL_PATH)]);
    assert_eq!(daemon_env(&s.home), (some(FULL_PATH), None));
    let out = restart(&s.home, &[("PATH", SHORT_PATH), ("TZ", "UTC")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(daemon_env(&s.home), (some(FULL_PATH), None));
}

#[test]
fn without_a_record_the_restarting_commands_environment_is_used() {
    // spec: restart-environment.AC-007
    let s = setup();
    start_daemon(&s.home, &[("PATH", FULL_PATH), ("TZ", "Asia/Jakarta")]);
    let _ = std::fs::remove_file(s.home.join("fleetosd.env"));
    let out = restart(&s.home, &[("PATH", SHORT_PATH), ("TZ", "UTC")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(daemon_env(&s.home), (some(SHORT_PATH), some("UTC")));
}

#[test]
fn a_record_of_another_daemon_is_not_used() {
    // spec: restart-environment.AC-008
    let s = setup();
    start_daemon(&s.home, &[("PATH", FULL_PATH), ("TZ", "Asia/Jakarta")]);
    let other = daemon_pid(&s.home) + 1;
    std::fs::write(
        s.home.join("fleetosd.env"),
        format!(r#"{{"pid":{other},"path":"/bogus/bin","tz":"Europe/Oslo"}}"#),
    )
    .expect("write record");
    let out = restart(&s.home, &[("PATH", SHORT_PATH), ("TZ", "UTC")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(daemon_env(&s.home), (some(SHORT_PATH), some("UTC")));
}

/// A login shell stand-in: it sets PATH as a profile would, prints `noise`, then runs the
/// `-c` command it was given, as `sh -l -c` does.
fn login_shell(root: &Path, noise: &str) -> PathBuf {
    let path = root.join("login-shell");
    write_script(
        &path,
        &format!(
            "#!/bin/sh\nPATH=\"/opt/tools/bin:/usr/bin\"\nexport PATH\n{noise}\neval \"$3\"\n"
        ),
    );
    path
}

fn autostart_path(s: &Setup, shell: Option<&str>) -> Option<String> {
    let mut env = vec![("PATH", SHORT_PATH)];
    if let Some(shell) = shell {
        env.push(("SHELL", shell));
    }
    start_daemon(&s.home, &env);
    daemon_env(&s.home).0
}

#[test]
fn an_autostarted_daemon_gains_the_tools_of_the_login_shell() {
    // spec: restart-environment.AC-009
    let s = setup();
    let shell = login_shell(&s.root, "");
    let path = autostart_path(&s, shell.to_str());
    assert_eq!(path, some("/usr/bin:/bin:/opt/tools/bin"));
}

#[test]
fn a_login_shell_that_never_exits_does_not_hold_the_start_back() {
    // spec: restart-environment.AC-010
    let s = setup();
    let shell = s.root.join("hang-shell");
    write_script(&shell, "#!/bin/sh\nexec /bin/sleep 60\n");
    let began = Instant::now();
    let path = autostart_path(&s, shell.to_str());
    assert!(began.elapsed() < Duration::from_secs(15), "took {:?}", began.elapsed());
    assert_eq!(path, some(SHORT_PATH));
}

#[test]
fn a_login_shell_that_fails_or_is_no_path_leaves_the_starters_path() {
    // spec: restart-environment.AC-011
    for (n, body) in [(0, "#!/bin/sh\nexit 1\n"), (1, "#!/bin/sh\nexit 0\n")] {
        let s = setup();
        let shell = s.root.join(format!("shell{n}"));
        write_script(&shell, body);
        assert_eq!(autostart_path(&s, shell.to_str()), some(SHORT_PATH), "shell {n}");
    }
    let s = setup();
    assert_eq!(autostart_path(&s, Some("zsh")), some(SHORT_PATH), "a relative SHELL");
    let s = setup();
    assert_eq!(autostart_path(&s, None), some(SHORT_PATH), "no SHELL");
}

#[test]
fn text_a_login_shell_prints_before_the_path_is_not_used() {
    // spec: restart-environment.AC-012
    let s = setup();
    let shell = login_shell(&s.root, "echo 'Welcome back. PATH=/not/this'; echo '/also/not:/this'");
    let path = autostart_path(&s, shell.to_str());
    assert_eq!(path, some("/usr/bin:/bin:/opt/tools/bin"));
}

#[test]
fn only_path_and_tz_reach_the_disk_and_only_the_owner_can_read_them() {
    // spec: restart-environment.AC-013
    // spec: restart-environment.AC-014
    let s = setup();
    let env = [("PATH", FULL_PATH), ("TZ", "Asia/Jakarta"), ("FLEETOS_SECRET_PROBE", "hunter2")];
    start_daemon(&s.home, &env);
    let out = restart(&s.home, &env);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(s.home.join("fleetosd.env")).expect("record"))
            .expect("json");
    let mut keys: Vec<_> = record.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["path", "pid", "tz"]);
    assert_eq!(record["pid"], daemon_pid(&s.home));
    let mut stack = vec![s.home.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read_dir").flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                assert!(
                    !bytes.windows(7).any(|w| w == b"hunter2"),
                    "{} holds the secret",
                    p.display()
                );
            }
        }
    }
    for name in ["fleetosd.env", "restart.lock"] {
        let mode = std::fs::metadata(s.home.join(name)).expect(name).permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{name}");
    }
}
