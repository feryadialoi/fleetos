//! Human approvals reach the human (DESIGN.md section 9.6): the `[notify]` command gets each
//! event as JSON on stdin, and `fleetos approvals` lists the open requests. The command is a real
//! shell script that keeps what it is given.
//!
//!     cargo test -p fleetos --test notify -- --ignored --nocapture

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, wait_reply};
use serde_json::{Value, json};

/// A home whose `[notify]` command writes each event to its own file in the returned directory.
fn home_with_notify(dir: &Path, config: &str) -> (PathBuf, PathBuf) {
    let home = dir.join("c");
    let events = dir.join("events");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&events).expect("events");
    let script = dir.join("notify.sh");
    // The rename makes the file appear only once it is complete.
    std::fs::write(
        &script,
        "cat > \"$1/.$$\" && mv \"$1/.$$\" \"$1/$$.json\"\n",
    )
    .expect("script");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[notify]\ncommand = [\"/bin/sh\", \"{}\", \"{}\"]\n{config}",
            script.display(),
            events.display(),
        ),
    )
    .expect("config");
    (home, events)
}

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

/// Wait for the notified event of this kind and task.
fn notified(events: &Path, kind: &str, task: &Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let found = std::fs::read_dir(events)
            .expect("events dir")
            .map(|f| f.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .map(|p| {
                let text = std::fs::read_to_string(p).expect("event file");
                serde_json::from_str::<Value>(&text).expect("event json")
            })
            .find(|e| e["kind"] == kind && e["task"] == *task);
        if let Some(e) = found {
            eprintln!("notified: {e}");
            return e;
        }
        assert!(Instant::now() < deadline, "no {kind} notification");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn no_workers_means_no_open_approvals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (home, _) = home_with_notify(dir.path(), "");
    let _guard = DaemonGuard::new(&home);
    fleetos(&home, &["hosts"]); // starts the daemon
    assert_eq!(fleetos_json(&home, &["approvals", "--json"]), json!([]));
    assert_eq!(fleetos(&home, &["approvals"]), "no open approvals\n");
}

#[test]
fn a_cli_workers_exit_is_notified() {
    let dir = tempfile::tempdir().expect("tempdir");
    // `false` ignores its arguments and exits 1 at once: a worker that dies on start.
    let (home, events) = home_with_notify(dir.path(), "[programs]\nclaude = \"/usr/bin/false\"\n");
    let _guard = DaemonGuard::new(&home);
    fleetos(&home, &["hosts"]); // starts the daemon
    let worker = fleetos_json(&home, &["spawn", "--kind", "claude"])["name"].clone();
    let name = worker.as_str().expect("worker name");
    assert_eq!(
        notified(&events, "exited", &Value::Null),
        json!({
            "worker": worker,
            "task": null,
            "kind": "exited",
            "text": format!("worker {name}: exited\nexit code 1: "),
        })
    );
}

#[test]
#[ignore = "runs a real claude CLI on the fast tier and spends tokens"]
fn a_human_approval_is_listed_notified_and_answered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (home, events) = home_with_notify(dir.path(), "");
    let _guard = DaemonGuard::new(&home);
    // An agent supervisor hands the approvals to the human.
    let mut sup = Mcp::start(&home, "claude", "demo", dir.path());
    let worker =
        sup.tool("fleetos_spawn", json!({ "kind": "claude", "tier": "fast" }))["name"].clone();
    let task = sup.tool(
        "fleetos_dispatch",
        json!({
            "worker": worker,
            "approvals": "human",
            "prompt": "Use your Bash tool to run exactly this command: touch human-approval ; then reply DONE.",
        }),
    )["task"]
        .clone();

    let asked = notified(&events, "approval_needed", &task);
    assert_eq!(asked["worker"], worker);
    assert!(asked.get("outcome").is_none(), "{asked}");
    let request_id = asked["request_id"].as_str().expect("request_id");
    let text = asked["text"].as_str().expect("text");
    assert!(text.contains("touch human-approval"), "{text}");
    assert!(text.contains("fleetos approve"), "{text}");
    // The agent supervisor still hears of it, with the same text.
    let mail = wait_reply(&mut sup, &task, 2).expect("supervisor mail");
    assert_eq!(mail["text"], asked["text"]);

    let open = fleetos_json(&home, &["approvals", "--json"]);
    assert_eq!(open.as_array().map(Vec::len), Some(1), "{open}");
    assert_eq!(open[0]["request_id"], json!(request_id));
    assert_eq!(open[0]["worker"], worker);
    assert_eq!(open[0]["task"], task);
    assert_eq!(open[0]["tool"], json!("Bash"));
    assert_eq!(open[0]["approvals"], json!("human"));
    assert!(
        open[0]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("touch human-approval")),
        "{open}"
    );
    let table = fleetos(&home, &["approvals"]);
    eprintln!("{table}");
    assert!(table.starts_with("REQUEST_ID"), "{table}");
    assert!(table.contains(request_id), "{table}");

    fleetos(&home, &["approve", request_id, "--allow"]);
    let ended = notified(&events, "turn_ended", &task);
    assert_eq!(ended["outcome"], json!("done"), "{ended}");
    assert!(ended.get("request_id").is_none(), "{ended}");
    assert!(dir.path().join("human-approval").exists());
    assert_eq!(fleetos_json(&home, &["approvals", "--json"]), json!([]));
    sup.tool("fleetos_kill", json!({ "worker": worker }));
}
