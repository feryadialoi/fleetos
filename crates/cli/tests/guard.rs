//! The daemon drop guard (DESIGN.md section 9.8): a test that panics after starting a daemon
//! must not leave it running. This test runs a panicking scope with the guard and then checks
//! the daemon's pid is gone.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::DaemonGuard;

fn fleetos(home: &std::path::Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(args)
        .env("FLEETOS_HOME", home)
        .output()
        .expect("run fleetos");
    assert!(
        out.status.success(),
        "fleetos {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn pid_alive(pid: &str) -> bool {
    // `kill -0` reports whether the pid can still be signalled, like `ps` would.
    Command::new("kill")
        .args(["-0", pid])
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn a_panicking_scope_leaves_no_daemon_behind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    // Live delivery only: never wake a real agent from this test.
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");

    fleetos(&home, &["hosts"]); // starts the daemon
    let pid = std::fs::read_to_string(home.join("fleetosd.lock"))
        .expect("lock file holds the pid")
        .trim()
        .to_owned();
    assert!(pid_alive(&pid), "daemon pid {pid} should be running");

    // A test's inner panic runs the guard's Drop while unwinding, like it would in a real test.
    let result = std::panic::catch_unwind(|| {
        let _guard = DaemonGuard::new(&home);
        panic!("the test fails here, after the daemon started");
    });
    assert!(result.is_err(), "the inner scope should have panicked");

    let end = Instant::now() + Duration::from_secs(10);
    while pid_alive(&pid) {
        assert!(
            Instant::now() < end,
            "daemon pid {pid} survived the panicking scope"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Held for real on 2026-11-30: 47 daemons of finished test runs were still running, their
/// temp homes long deleted. A daemon whose home is gone stops by itself (DESIGN.md 16.11).
#[test]
fn a_daemon_stops_when_its_home_is_deleted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");

    fleetos(&home, &["hosts"]); // starts the daemon
    let pid = std::fs::read_to_string(home.join("fleetosd.lock"))
        .expect("lock file holds the pid")
        .trim()
        .to_owned();
    assert!(pid_alive(&pid), "daemon pid {pid} should be running");

    // No guard and no kill: only the home goes, as when a test's TempDir drops.
    drop(dir);
    let end = Instant::now() + Duration::from_secs(10);
    while pid_alive(&pid) {
        assert!(Instant::now() < end, "daemon pid {pid} outlived its home");
        std::thread::sleep(Duration::from_millis(100));
    }
}
