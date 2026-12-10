//! Idle exit for auto-started daemons (DESIGN.md section 9.8).
//! Real `fleetos daemon` processes, real unix sockets, real shell scripts, no mocks.

mod common;

use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn daemon_holds_lock(home: &Path) -> bool {
    let lock_path = home.join("fleetosd.lock");
    let Ok(file) = File::options().write(true).open(&lock_path) else {
        return false;
    };
    file.try_lock().is_err()
}

fn spawn_daemon(home: &Path, idle_exit: Option<u64>) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
    cmd.arg("daemon");
    if let Some(secs) = idle_exit {
        cmd.arg("--idle-exit").arg(secs.to_string());
    }
    let child = cmd
        .env("FLEETOS_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fleetos daemon");
    ChildGuard(child)
}

async fn wait_ready(client: &Client) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.call("ping", Value::Null).await.is_err() {
        assert!(Instant::now() < deadline, "daemon did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn wait_child_exit(guard: &mut ChildGuard, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = guard.0.try_wait().expect("try_wait") {
            return status;
        }
        assert!(Instant::now() < deadline, "daemon did not exit in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod script");
}

#[tokio::test]
async fn idle_daemon_stays_up_with_connection_and_exits_after_close() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n").expect("config");

    let paths = Paths::new(&home);
    let client = Client::new(paths.clone());
    let mut daemon = spawn_daemon(&home, Some(2));
    wait_ready(&client).await;

    // Open a persistent connection: daemon must stay up past the 2 s idle period.
    let presence = Presence::register(&paths, json!({ "kind": "claude", "project": "idle" }))
        .await
        .expect("register");
    tokio::time::sleep(Duration::from_millis(2600)).await;
    assert!(
        daemon.0.try_wait().expect("try_wait").is_none(),
        "daemon exited while a connection was open"
    );
    client.call("ping", Value::Null).await.expect("ping");

    // Close the connection. A new connection before 2 s must reset the timer.
    drop(presence);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    client
        .call("ping", Value::Null)
        .await
        .expect("ping resets idle timer");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        daemon.0.try_wait().expect("try_wait").is_none(),
        "new connection did not reset idle timer"
    );

    // With no further connections, the daemon exits cleanly as on SIGTERM.
    let status = wait_child_exit(&mut daemon, Duration::from_secs(5));
    assert!(status.success(), "expected clean exit, got {status}");
    assert!(!paths.socket().exists(), "socket should be removed on exit");
}

#[tokio::test]
async fn daemon_without_flag_stays_up() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    // Even with a short idle_exit_s in config.toml, a direct `fleetos daemon` never exits on idle.
    std::fs::write(
        home.join("config.toml"),
        "[daemon]\nidle_exit_s = 1\n[wake]\nenabled = false\n",
    )
    .expect("config");

    let paths = Paths::new(&home);
    let client = Client::new(paths.clone());
    let mut daemon = spawn_daemon(&home, None);
    wait_ready(&client).await;

    tokio::time::sleep(Duration::from_millis(2600)).await;
    assert!(
        daemon.0.try_wait().expect("try_wait").is_none(),
        "daemon without --idle-exit exited by itself"
    );
    client
        .call("ping", Value::Null)
        .await
        .expect("daemon still answering");

    // Cleanly stop the daemon we started.
    let pid = daemon.0.id().to_string();
    let killed = Command::new("kill").arg(&pid).status().expect("kill");
    assert!(killed.success(), "kill {pid}");
    let status = wait_child_exit(&mut daemon, Duration::from_secs(5));
    assert!(status.success(), "expected clean SIGTERM exit, got {status}");
}

#[tokio::test]
async fn auto_started_daemon_uses_config_idle_exit_s() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(
        home.join("config.toml"),
        "[daemon]\nidle_exit_s = 2\n[wake]\nenabled = false\n",
    )
    .expect("config");

    let _guard = common::DaemonGuard::new(&home);
    let paths = Paths::new(&home);
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    fleetos_daemon::ensure_running(&paths, exe)
        .await
        .expect("ensure_running");
    let client = Client::new(paths.clone());

    let presence = Presence::register(&paths, json!({ "kind": "pi", "project": "auto" }))
        .await
        .expect("register");
    tokio::time::sleep(Duration::from_millis(2600)).await;
    client
        .call("ping", Value::Null)
        .await
        .expect("still up while registered");

    drop(presence);

    // Wait for the auto-started daemon to exit cleanly on its own.
    let deadline = Instant::now() + Duration::from_secs(6);
    while daemon_holds_lock(&home) || paths.socket().exists() {
        assert!(
            Instant::now() < deadline,
            "auto-started daemon did not exit when idle"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(client.call("ping", Value::Null).await.is_err());
}

#[tokio::test]
async fn idle_daemon_stays_up_for_live_worker_and_running_wake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&cwd).expect("cwd");

    let script = dir.path().join("sleep3.sh");
    write_script(&script, "#!/bin/sh\nsleep 3\n");
    std::fs::write(
        home.join("config.toml"),
        format!(
            // warm_s = 0: the script is a headless CLI only, and this is about a one-shot wake.
            "[tiers]\nallow_default_model = true\n[wake]\nwarm_s = 0\n[programs]\npi = \"{s}\"\nclaude = \"{s}\"\n",
            s = script.display()
        ),
    )
    .expect("config");

    // 1. Live worker keeps the daemon up with zero client connections.
    let paths = Paths::new(&home);
    let client = Client::new(paths.clone());
    let mut daemon = spawn_daemon(&home, Some(2));
    wait_ready(&client).await;

    client
        .call(
            "spawn",
            json!({ "as": "human", "kind": "pi", "cwd": cwd }),
        )
        .await
        .expect("spawn worker");
    // Client::call closed its connection. Wait past the 2 s idle period while worker sleeps 3 s.
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert!(
        daemon.0.try_wait().expect("try_wait").is_none(),
        "daemon exited while a live worker was running"
    );

    // Once the worker exits, the daemon becomes idle and exits cleanly.
    let status = wait_child_exit(&mut daemon, Duration::from_secs(6));
    assert!(status.success(), "expected clean exit, got {status}");

    // 2. Running wake keeps the daemon up after the caller disconnects.
    let mut daemon = spawn_daemon(&home, Some(2));
    wait_ready(&client).await;
    let presence = Presence::register(
        &paths,
        json!({ "kind": "codex", "project": "w", "cwd": cwd }),
    )
    .await
    .expect("register");
    let sent = client
        .call(
            "send",
            json!({ "as": presence.name, "to": "claude", "kind": "ask", "text": "hi" }),
        )
        .await
        .expect("send ask");
    assert_eq!(sent["woken"], json!(true));
    drop(presence);

    // Wait past the 2 s idle period while the wake script sleeps 3 s.
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert!(
        daemon.0.try_wait().expect("try_wait").is_none(),
        "daemon exited while a wake was running"
    );

    // Once the wake ends, the daemon becomes idle and exits cleanly.
    let status = wait_child_exit(&mut daemon, Duration::from_secs(6));
    assert!(status.success(), "expected clean exit, got {status}");
}

/// A schedule that is on needs the daemon up at its due times: an auto-started daemon does not
/// idle-exit while one is on, and does once it is off (DESIGN.md section 16.30).
#[tokio::test]
async fn auto_started_daemon_stays_up_while_a_schedule_is_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(
        home.join("config.toml"),
        "[daemon]\nidle_exit_s = 1\n[wake]\nenabled = false\n",
    )
    .expect("config");
    let _guard = common::DaemonGuard::new(&home);
    let paths = Paths::new(&home);
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    fleetos_daemon::ensure_running(&paths, exe)
        .await
        .expect("ensure_running");
    let client = Client::new(paths.clone());
    client
        .call(
            "schedule",
            json!({ "as": "human", "op": "add", "name": "nightly", "cron": "0 3 * * *",
                    "run": "true", "cwd": dir.path(), "why": "keep it up" }),
        )
        .await
        .expect("add a schedule");

    tokio::time::sleep(Duration::from_millis(2600)).await;
    assert!(daemon_holds_lock(&home), "the daemon idle-exited with a schedule on");

    client
        .call("schedule", json!({ "as": "human", "op": "off", "name": "nightly" }))
        .await
        .expect("turn it off");
    let deadline = Instant::now() + Duration::from_secs(6);
    while daemon_holds_lock(&home) || paths.socket().exists() {
        assert!(
            Instant::now() < deadline,
            "the daemon did not idle-exit once no schedule was on"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
