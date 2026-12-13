//! The first five minutes (DESIGN.md section 16.33): `fleetos` alone, the help it prints when
//! there is no terminal, and `spawn --task`, which spawns and gives the task in one step.

mod common;

/// A test build is a build from this checkout, so it says it is local, not a release.
// spec: version.AC-005
#[test]
fn version_of_a_checkout_build_says_local_build() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("--version")
        .output()
        .expect("run fleetos --version");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.starts_with("fleetos ") && said.trim_end().ends_with("(local build)"), "{said}");
}

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use common::DaemonGuard;

fn fleetos(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(args)
        .env("FLEETOS_HOME", home)
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos")
}

#[test]
fn fleetos_alone_without_a_terminal_prints_everyday_commands_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = fleetos(&dir.path().join("h"), &[]);
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8_lossy(&out.stdout);
    let listed: Vec<&str> = help
        .lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(listed[..3], ["console", "spawn", "dispatch"], "{help}");
    assert!(!listed.contains(&"mcp") && !listed.contains(&"daemon"), "{help}");
    assert!(help.contains("For agents and setup, also: daemon, mcp"), "{help}");
    assert!(help.contains("`fleetos` alone opens the console"), "{help}");
    // Hidden from the list, still there.
    assert!(fleetos(&dir.path().join("h"), &["kinds"]).status.success());
}

#[test]
fn spawn_with_a_task_gives_it_the_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    // A claude that starts and never answers: the task stays given, which is all this needs.
    let stay = dir.path().join("stay.sh");
    common::write_script(&stay, "#!/bin/sh\nexec cat\n");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            stay.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    let w = work.to_str().expect("utf8");
    let out = fleetos(&home, &["spawn", "--kind", "claude", "--cwd", w, "--task", "say hi"]);
    assert!(out.status.success(), "{out:?}");
    // No terminal: JSON, as scripts and agents read it.
    let v: Value = serde_json::from_slice(&out.stdout).expect("json");
    let worker = v["name"].as_str().expect("name");
    let task = v["dispatched"]["task"].as_str().expect("a task given");
    assert_eq!(v["dispatched"]["worker"], worker);
    let tasks = fleetos(&home, &["tasks"]);
    let listed: Value = serde_json::from_slice(&tasks.stdout).expect("json");
    assert_eq!(listed[0]["id"], task);
    assert_eq!(listed[0]["prompt"], "say hi");

    let bad = fleetos(&home, &["spawn", "--kind", "claude", "--check", "true"]);
    assert!(!bad.status.success(), "--check needs --task");
}
