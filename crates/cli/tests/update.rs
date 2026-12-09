//! `fleetos update`: runs `install.sh` and restarts `fleetosd` safely.
//! Real daemon, real shell scripts, temp FLEETOS_HOME, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::json;

use common::DaemonGuard;

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn read_pid(home: &Path) -> u32 {
    std::fs::read_to_string(home.join("fleetosd.lock"))
        .expect("read fleetosd.lock")
        .trim()
        .parse()
        .expect("parse daemon pid")
}

fn run_update(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("update")
        .args(args)
        .env("FLEETOS_HOME", home)
        .output()
        .expect("run fleetos update")
}

/// A claude-protocol worker script that finishes initialization and never ends a turn.
const STUCK_WORKER: &str = r#"#!/bin/sh
read -r init || exit 0
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r _line; do
    :
done
"#;

#[test]
fn update_runs_install_script_and_restarts_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let checkout = dir.path().join("checkout");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&checkout).expect("create checkout");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("write config");
    let _guard = DaemonGuard::new(&home);

    let marker = dir.path().join("installed.txt");
    write_script(
        &checkout.join("install.sh"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\necho \"installed ok\"\n",
            marker.display()
        ),
    );

    // First, with no daemon running: install runs and reports nothing to restart.
    let no_daemon = run_update(
        &home,
        &["--from", checkout.to_str().expect("utf8"), "--no-agents"],
    );
    assert!(
        no_daemon.status.success(),
        "no-daemon update failed: {}",
        String::from_utf8_lossy(&no_daemon.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&marker)
            .expect("read marker")
            .trim(),
        "--no-agents"
    );
    let stdout = String::from_utf8_lossy(&no_daemon.stdout);
    assert!(
        stdout.contains("no daemon running"),
        "expected no daemon message, got: {stdout}"
    );
    std::fs::remove_file(&marker).expect("remove marker");

    // Start a real daemon and run update again.
    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let pid_before = read_pid(&home);

    let out = run_update(&home, &["--from", checkout.to_str().expect("utf8")]);
    assert!(
        out.status.success(),
        "update failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.is_file(), "install.sh marker should exist");

    let pid_after = read_pid(&home);
    assert_ne!(
        pid_before, pid_after,
        "daemon should have restarted under a new pid"
    );
    let client = Client::new(paths);
    rt.block_on(client.call("ping", json!(null)))
        .expect("restarted daemon should answer ping");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("pid {pid_before} -> {pid_after}")),
        "expected pid transition in stdout: {stdout}"
    );
}

#[test]
fn update_blocks_restart_while_worker_busy_unless_forced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    let checkout = dir.path().join("checkout");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    std::fs::create_dir_all(&checkout).expect("create checkout");
    let _guard = DaemonGuard::new(&home);

    let worker_script = dir.path().join("worker.sh");
    write_script(&worker_script, STUCK_WORKER);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\n",
            worker_script.display()
        ),
    )
    .expect("write config");

    let marker = dir.path().join("installed.txt");
    write_script(
        &checkout.join("install.sh"),
        &format!("#!/bin/sh\necho ran >> \"{}\"\n", marker.display()),
    );

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths);
    let pid_before = read_pid(&home);

    let spawned = rt
        .block_on(client.call(
            "spawn",
            json!({ "as": "human", "kind": "claude", "cwd": cwd }),
        ))
        .expect("spawn worker");
    let worker_name = spawned["name"].as_str().expect("worker name").to_owned();

    rt.block_on(client.call(
        "dispatch",
        json!({ "as": "human", "worker": worker_name, "prompt": "stay busy" }),
    ))
    .expect("dispatch task");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = rt
            .block_on(client.call("status", json!({ "worker": worker_name })))
            .expect("status");
        if status[0]["state"] == json!("busy") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not enter busy state: {status}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Without --force: install.sh runs, daemon stays at the same pid, and output explains why.
    let out = run_update(&home, &["--from", checkout.to_str().expect("utf8")]);
    assert!(
        out.status.success(),
        "update without --force failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        read_pid(&home),
        pid_before,
        "daemon pid should not change while a worker is busy"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&worker_name),
        "stdout should name the busy worker {worker_name}: {stdout}"
    );
    assert!(
        stdout.contains("--force"),
        "stdout should explain --force: {stdout}"
    );

    // With --force: daemon restarts under a new pid and resumes the worker.
    let forced = run_update(
        &home,
        &["--from", checkout.to_str().expect("utf8"), "--force"],
    );
    assert!(
        forced.status.success(),
        "update --force failed: stdout={} stderr={}",
        String::from_utf8_lossy(&forced.stdout),
        String::from_utf8_lossy(&forced.stderr)
    );
    let pid_after = read_pid(&home);
    assert_ne!(
        pid_before, pid_after,
        "daemon should restart under a new pid with --force"
    );
    let forced_out = String::from_utf8_lossy(&forced.stdout);
    assert!(
        forced_out.contains(&format!("pid {pid_before} -> {pid_after}")),
        "expected pid transition in stdout: {forced_out}"
    );
    assert!(
        forced_out.contains("1 worker resumed"),
        "expected resumed worker count in stdout: {forced_out}"
    );

    // Clean up the resumed worker before DaemonGuard stops the daemon.
    rt.block_on(client.call("kill", json!({ "as": "human", "worker": worker_name })))
        .expect("kill worker");
}

#[test]
fn update_exits_nonzero_and_keeps_daemon_when_install_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let checkout = dir.path().join("checkout");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&checkout).expect("create checkout");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("write config");
    let _guard = DaemonGuard::new(&home);

    write_script(
        &checkout.join("install.sh"),
        "#!/bin/sh\necho 'install broke' >&2\nexit 3\n",
    );

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let pid_before = read_pid(&home);

    let out = run_update(&home, &["--from", checkout.to_str().expect("utf8")]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected exit code 3, got {:?}; stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exit status 3"),
        "stderr should report exit status 3: {stderr}"
    );
    assert_eq!(
        read_pid(&home),
        pid_before,
        "daemon pid should not change when install.sh fails"
    );
    let client = Client::new(paths);
    rt.block_on(client.call("ping", json!(null)))
        .expect("daemon should still answer ping");
}

/// A claude-protocol worker whose first turn ends only once `@RELEASE@` exists.
const HELD_WORKER: &str = r#"#!/bin/sh
read -r init || exit 0
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
while [ ! -f "@RELEASE@" ]; do sleep 0.1; done
printf '%s\n' '{"type":"result","is_error":false,"result":"done"}'
while read -r _line; do
    :
done
"#;

/// `fleetos restart` refuses while a worker is busy, and with `--when-idle` restarts at the
/// moment its task ends (DESIGN.md section 16.27).
#[test]
fn restart_waits_for_a_busy_worker_with_when_idle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = DaemonGuard::new(&home);
    let release = dir.path().join("release");
    let worker_script = dir.path().join("worker.sh");
    write_script(
        &worker_script,
        &HELD_WORKER.replace("@RELEASE@", &release.display().to_string()),
    );
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\n",
            worker_script.display()
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths);
    let pid_before = read_pid(&home);
    let spawned = rt
        .block_on(client.call(
            "spawn",
            json!({ "as": "human", "kind": "claude", "cwd": cwd }),
        ))
        .expect("spawn worker");
    let worker = spawned["name"].as_str().expect("worker name").to_owned();
    rt.block_on(client.call(
        "dispatch",
        json!({ "as": "human", "worker": worker, "prompt": "hold on" }),
    ))
    .expect("dispatch task");
    let deadline = Instant::now() + Duration::from_secs(10);
    while rt
        .block_on(client.call("status", json!({ "worker": worker })))
        .expect("status")[0]["state"]
        != json!("busy")
    {
        assert!(Instant::now() < deadline, "worker did not get busy");
        std::thread::sleep(Duration::from_millis(50));
    }

    let restart = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("restart")
            .args(args)
            .env("FLEETOS_HOME", &home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run fleetos restart")
    };
    let refused = restart(&[]).wait_with_output().expect("restart output");
    assert!(!refused.status.success(), "a busy worker must refuse a restart");
    let text = String::from_utf8_lossy(&refused.stdout);
    assert!(text.contains(&worker) && text.contains("--when-idle"), "{text}");
    assert_eq!(read_pid(&home), pid_before);

    let mut waiting = restart(&["--when-idle"]);
    std::thread::sleep(Duration::from_millis(800));
    assert!(waiting.try_wait().expect("try_wait").is_none(), "it restarted while busy");
    assert_eq!(read_pid(&home), pid_before);

    std::fs::write(&release, "").expect("release the worker");
    let out = waiting.wait_with_output().expect("restart output");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text} {}", String::from_utf8_lossy(&out.stderr));
    let pid_after = read_pid(&home);
    assert_ne!(pid_before, pid_after);
    assert!(text.contains("waiting until no worker is busy"), "{text}");
    assert!(
        text.contains(&format!("fleetos restarted; daemon restarted (pid {pid_before} -> {pid_after})")),
        "{text}"
    );
    rt.block_on(client.call("kill", json!({ "as": "human", "worker": worker })))
        .expect("kill worker");
}

/// `fleetos config check` names a parse error and a hold rule that holds everything, and
/// passes a good file (DESIGN.md section 16.27).
#[test]
fn config_check_reports_what_fleetosd_would() {
    let dir = tempfile::tempdir().expect("tempdir");
    let check = |body: &str| {
        let file = dir.path().join("config.toml");
        std::fs::write(&file, body).expect("write config");
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(["config", "check"])
            .arg(&file)
            .env("FLEETOS_HOME", dir.path())
            .output()
            .expect("run fleetos config check")
    };
    let good = check("[policy]\nhold = [\"cmd:git push*\"]\n");
    assert!(good.status.success(), "{}", String::from_utf8_lossy(&good.stderr));
    assert!(String::from_utf8_lossy(&good.stdout).starts_with("ok: "));

    let glob = check("[policy]\nhold = [\"*rm -rf*\"]\n");
    assert!(!glob.status.success());
    let text = String::from_utf8_lossy(&glob.stderr);
    assert!(text.contains("warning:") && text.contains("cmd:"), "{text}");

    let broken = check("[limits]\nmax_workers_per_supervisor = \"many\"\n");
    assert!(!broken.status.success());
    let text = String::from_utf8_lossy(&broken.stderr);
    assert!(text.contains("max_workers_per_supervisor"), "{text}");
}
