//! Worker lifecycle (DESIGN.md section 9.7): process-group kill and crashed workers staying down.
//! Real daemon, real shell scripts, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::json;

use common::DaemonGuard;

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
}

fn pid_alive(pid: u32) -> bool {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .output()
        .expect("run ps");
    out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn stop_and_wait(home: &Path, rt: &tokio::runtime::Runtime, client: &Client) {
    common::stop_daemon(home);
    let deadline = Instant::now() + Duration::from_secs(10);
    while rt.block_on(client.call("ping", json!(null))).is_ok() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn kill_reaches_worker_process_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = DaemonGuard::new(&home);

    let pidfile = dir.path().join("sleep.pid");
    let script = dir.path().join("worker.sh");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nsleep 300 </dev/null >/dev/null 2>&1 &\necho $! > \"{}\"\nwait\n",
            pidfile.display()
        ),
    );
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n[programs]\npi = \"{}\"\n",
            script.display()
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());

    let spawned = rt
        .block_on(client.call("spawn", json!({ "as": "human", "kind": "pi", "cwd": cwd })))
        .expect("spawn worker");
    let name = spawned["name"].as_str().expect("worker name").to_owned();

    let deadline = Instant::now() + Duration::from_secs(10);
    let sleep_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "sleep pid file was not written");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        pid_alive(sleep_pid),
        "sleep child {sleep_pid} should be running before kill"
    );

    rt.block_on(client.call("kill", json!({ "as": "human", "worker": name })))
        .expect("kill worker");

    let gone_deadline = Instant::now() + Duration::from_secs(15);
    while pid_alive(sleep_pid) {
        assert!(
            Instant::now() < gone_deadline,
            "sleep child {sleep_pid} survived fleetos_kill"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn crashed_worker_is_not_restored_after_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = DaemonGuard::new(&home);

    let starts = dir.path().join("starts.log");
    let script = dir.path().join("crash.sh");
    write_script(
        &script,
        &format!("#!/bin/sh\necho start >> \"{}\"\nexit 1\n", starts.display()),
    );
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n[programs]\npi = \"{}\"\n",
            script.display()
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());

    let spawned = rt
        .block_on(client.call("spawn", json!({ "as": "human", "kind": "pi", "cwd": cwd })))
        .expect("spawn crashing worker");
    let name = spawned["name"].as_str().expect("worker name").to_owned();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = rt
            .block_on(client.call("status", json!({ "worker": name })))
            .expect("status");
        if status[0]["state"] == json!("exited") {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not exit: {status}");
        std::thread::sleep(Duration::from_millis(50));
    }

    stop_and_wait(&home, &rt, &client);
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("restart daemon");

    let status = rt
        .block_on(client.call("status", json!({})))
        .expect("status after restart");
    assert_eq!(status, json!([]), "crashed worker should not be restored");

    let log = std::fs::read_to_string(&starts).expect("read starts log");
    assert_eq!(
        log.lines().count(),
        1,
        "crashed worker script should not have been started again: {log}"
    );

    // Re-spawning under the same name clears the exited flag so a later restart restores it.
    write_script(
        &script,
        &format!(
            "#!/bin/sh\necho start >> \"{}\"\nexec sleep 300\n",
            starts.display()
        ),
    );
    let respawned = rt
        .block_on(client.call("spawn", json!({ "as": "human", "kind": "pi", "cwd": cwd })))
        .expect("respawn worker");
    assert_eq!(respawned["name"], json!(name));

    stop_and_wait(&home, &rt, &client);
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("restart daemon after respawn");
    let restored = rt
        .block_on(client.call("status", json!({ "worker": name })))
        .expect("restored status");
    assert_eq!(restored.as_array().map(Vec::len), Some(1), "{restored}");
    assert_eq!(restored[0]["name"], json!(name));

    rt.block_on(client.call("kill", json!({ "as": "human", "worker": name })))
        .expect("kill restored worker");
    let kill_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = rt
            .block_on(client.call("status", json!({ "worker": name })))
            .expect("status after kill");
        if status[0]["state"] == json!("exited") {
            break;
        }
        assert!(
            Instant::now() < kill_deadline,
            "restored worker did not exit after kill: {status}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The earlier stops were the restarts; the guard stops the daemon this test started last.
}
