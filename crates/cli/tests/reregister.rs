//! A session stays registered across a daemon restart without a tool call (DESIGN.md section 8:
//! an idle session must stay visible to peers and to its own hooks). Real daemon, real
//! `fleetos mcp`, no mocks.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, stop_daemon};
use serde_json::{Value, json};

fn live(home: &Path, name: &str) -> bool {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("peers")
        .env("FLEETOS_HOME", home)
        .output()
        .expect("fleetos peers");
    let peers: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    peers
        .as_array()
        .is_some_and(|a| a.iter().any(|p| p["name"] == json!(name) && p["live"] == json!(true)))
}

fn daemon_pid(home: &Path) -> String {
    std::fs::read_to_string(home.join("fleetosd.lock"))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[test]
fn a_session_registers_again_after_the_daemon_restarts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);

    let mut a = Mcp::start(&home, "claude", "p", dir.path());
    let name = a.tool("fleetos_whoami", json!({}))["name"].clone();
    assert_eq!(name, json!("claude.p.1"));
    let first = daemon_pid(&home);

    stop_daemon(&home);
    // The session started that daemon, so it must reap it: a zombie keeps the pid taken until
    // the session ends, and a restart that waits for the pid to go would wait as long.
    let end = Instant::now() + Duration::from_secs(10);
    while Command::new("ps").args(["-p", &first]).output().expect("ps").status.success() {
        assert!(Instant::now() < end, "daemon {first} still has a process entry (zombie?)");
        std::thread::sleep(Duration::from_millis(100));
    }
    // No tool call from here on: the session must come back by itself.
    let end = Instant::now() + Duration::from_secs(20);
    while !(daemon_pid(&home) != first && live(&home, "claude.p.1")) {
        assert!(Instant::now() < end, "claude.p.1 not live again after the restart");
        std::thread::sleep(Duration::from_millis(250));
    }

    drop(a);
    // The session that restarted the daemon is gone; stop the daemon it started.
    let end = Instant::now() + Duration::from_secs(5);
    while live(&home, "claude.p.1") && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    // The mid-test stop was the restart; the guard stops the daemon this test started last.
}
