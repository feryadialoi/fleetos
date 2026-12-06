//! `watch` is polled, so it does not repeat a task's prompt: the task comes without it, and the
//! `dispatched` event carries it only from cursor 0. `fleetos watch` and `fleetos tasks` still show
//! it to the human.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use common::DaemonGuard;
use serde_json::{Value, json};

fn fleetos(home: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(args)
        .env("FLEETOS_HOME", home)
        // These act as the human, even when the tests run in a worker's shell.
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos");
    assert!(
        out.status.success(),
        "fleetos {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8")
}

fn fleetos_json(home: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&fleetos(home, args)).expect("json")
}

#[test]
fn watch_sends_the_prompt_only_from_cursor_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    // A CLI that never answers: the worker stays starting, so its task stays queued.
    let silent = dir.path().join("silent.sh");
    std::fs::write(&silent, "#!/bin/sh\nexec sleep 60\n").expect("script");
    std::fs::set_permissions(&silent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            silent.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    fleetos(&home, &["hosts"]); // starts the daemon
    let worker = fleetos_json(&home, &["spawn", "--kind", "claude"])["name"].clone();
    let worker = worker.as_str().expect("worker name");
    // Not ASCII, so a count of bytes would differ from a count of characters.
    let prompt = "naïve-prompt-marker";
    let task = fleetos_json(&home, &["dispatch", worker, prompt])["task"].clone();
    let id = task.as_str().expect("task id");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = fleetos_daemon::Client::new(fleetos_daemon::Paths::new(&home));
    let watch = |since: i64| -> Value {
        rt.block_on(client.call(
            "watch",
            json!({ "task": task, "since": since, "timeout_s": 0 }),
        ))
        .expect("watch")
    };
    let dispatched = |r: &Value| -> Value {
        r["events"]
            .as_array()
            .and_then(|a| a.iter().find(|e| e["kind"] == "dispatched"))
            .expect("dispatched event")["data"]
            .clone()
    };

    let first = watch(0);
    assert_eq!(
        dispatched(&first),
        json!({ "by": "human", "prompt": prompt })
    );
    // repo and branch come from the git checkout the worker is in, and may be absent.
    let mut fields: Vec<&String> = first["task"]
        .as_object()
        .expect("task")
        .keys()
        .filter(|k| !["repo", "branch", "pr", "role"].contains(&k.as_str()))
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "approvals",
            "check",
            "created_at",
            "id",
            "result",
            "state",
            "supervisor",
            "updated_at",
            "usage",
            "worker"
        ]
    );

    // Seq 1 is the worker's `spawned`, so the task's `dispatched` is still after it.
    let later = watch(1);
    assert_eq!(
        dispatched(&later),
        json!({ "by": "human", "prompt_chars": prompt.chars().count() })
    );
    assert!(!later.to_string().contains(prompt), "{later}");

    fleetos(&home, &["cancel", id]);
    let rest = watch(first["cursor"].as_i64().expect("cursor"));
    assert_eq!(rest["task"]["state"], json!("cancelled"), "{rest}");
    assert!(!rest.to_string().contains(prompt), "{rest}");

    let shown = fleetos(&home, &["watch", id]);
    assert_eq!(shown.matches(prompt).count(), 1, "{shown}");
    assert!(shown.ends_with("task cancelled\n"), "{shown}");
    assert_eq!(fleetos_json(&home, &["tasks"])[0]["prompt"], json!(prompt));

    fleetos(&home, &["kill", worker]);
}
