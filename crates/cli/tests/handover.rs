//! Handover (DESIGN.md section 9.7): a real claude worker is stopped mid-task with a wrap-up,
//! and a second one gets the task with the handoff note. The supervisor is a real `fleetos mcp`
//! process.
//!
//!     cargo test -p fleetos --test handover -- --ignored --nocapture

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

const PROMPT: &str = "In the current directory, write the files part1.txt to part8.txt, one at a \
time, in order. Each holds one line: its own file name. After writing each file, run the shell \
command `sleep 8` on its own, before you start the next one. Do all of it yourself.";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

/// Allow what the workers ask for inside the throwaway repository.
fn approve_open(rt: &tokio::runtime::Runtime, client: &Client, sup: &mut Mcp) {
    let open = rt
        .block_on(client.call("approvals", json!({})))
        .expect("approvals");
    for a in open.as_array().into_iter().flatten() {
        let detail = a["detail"].as_str().unwrap_or("");
        let allow = ["push", "sudo", "rm -r", "ssh", ".fleetos"]
            .iter()
            .all(|no| !detail.contains(no));
        eprintln!("approval {} {detail} -> {allow}", a["tool"]);
        sup.tool(
            "fleetos_approve",
            json!({ "request_id": a["request_id"], "allow": allow }),
        );
    }
}

fn task(rt: &tokio::runtime::Runtime, client: &Client, id: &Value) -> Value {
    rt.block_on(client.call("tasks", json!({ "limit": 20 })))
        .expect("tasks")
        .as_array()
        .and_then(|a| a.iter().find(|t| t["id"] == *id))
        .cloned()
        .expect("task")
}

#[test]
#[ignore = "runs two real claude CLIs on the fast tier and spends tokens"]
fn a_running_task_is_handed_to_another_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git(&repo, &["init", "-q"]);
    for (key, value) in [
        ("user.name", "fleetos test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);

    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut sup = Mcp::start(&home, "claude", "demo", &repo);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&home));
    let spawn = |sup: &mut Mcp| {
        sup.tool("fleetos_spawn", json!({ "kind": "claude", "tier": "fast" }))["name"]
            .as_str()
            .expect("worker name")
            .to_owned()
    };
    let first = spawn(&mut sup);
    let second = spawn(&mut sup);
    let old = sup.tool(
        "fleetos_dispatch",
        json!({ "worker": first, "prompt": PROMPT }),
    )["task"]
        .clone();

    // Hand over once the work has started.
    let deadline = Instant::now() + Duration::from_secs(240);
    while !repo.join("part2.txt").exists() {
        assert!(Instant::now() < deadline, "the first worker wrote nothing");
        assert_eq!(task(&rt, &client, &old)["result"], Value::Null);
        approve_open(&rt, &client, &mut sup);
        std::thread::sleep(Duration::from_secs(1));
    }
    let asked = Instant::now();
    let r = sup.tool(
        "fleetos_handover",
        json!({ "task": old, "to": second, "kill_old": true }),
    );
    assert_eq!(r["worker"], json!(second), "{r}");
    assert_eq!(r["handed_from"], old, "{r}");
    let next = r["task"].clone();

    let finished = |t: &Value| matches!(t["state"].as_str(), Some("done" | "cancelled" | "failed"));
    let deadline = Instant::now() + Duration::from_secs(180);
    while !finished(&task(&rt, &client, &old)) {
        assert!(Instant::now() < deadline, "the old task did not end");
        approve_open(&rt, &client, &mut sup);
        std::thread::sleep(Duration::from_secs(1));
    }
    eprintln!("old task ended after {}s", asked.elapsed().as_secs());
    let ended = task(&rt, &client, &old);
    assert_eq!(ended["state"], json!("cancelled"), "{ended}");
    let note = ended["handoff"].as_str().expect("handoff");
    eprintln!("handoff:\n{note}");
    assert!(note.contains("part"), "{note}");

    let deadline = Instant::now() + Duration::from_secs(420);
    while !finished(&task(&rt, &client, &next)) {
        assert!(Instant::now() < deadline, "the new task did not end");
        approve_open(&rt, &client, &mut sup);
        std::thread::sleep(Duration::from_secs(1));
    }
    let done = task(&rt, &client, &next);
    assert_eq!(done["handed_from"], old, "{done}");
    let prompt = done["prompt"].as_str().expect("prompt");
    eprintln!("new prompt:\n{prompt}");
    assert!(prompt.starts_with(PROMPT), "{prompt}");
    assert!(
        prompt.contains(&format!("## Handover from {first}")),
        "{prompt}"
    );
    assert!(prompt.contains(note), "{prompt}");
    let head = prompt
        .lines()
        .find_map(|l| l.strip_prefix("HEAD commit there: "))
        .expect("HEAD line");
    assert_eq!(git(&repo, &["cat-file", "-t", head]), "commit");
    eprintln!("git log:\n{}", git(&repo, &["log", "--oneline"]));
    eprintln!("new task: {} {}", done["state"], done["result"]);
    assert_eq!(done["state"], json!("done"), "{done}");
    assert!(repo.join("part8.txt").exists());

    let status = rt
        .block_on(client.call("status", json!({ "worker": first })))
        .expect("status");
    assert_eq!(status[0]["state"], json!("exited"), "{status}");

    sup.tool("fleetos_kill", json!({ "worker": second }));
    std::thread::sleep(Duration::from_secs(2));
}
