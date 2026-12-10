//! Allow for this task (DESIGN.md section 16.33): one answer allows a tool for the rest of the
//! task, so its later calls do not ask again, and the next task asks again. A real daemon and a
//! shell script that speaks claude's protocol, no mocks.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// A claude worker whose every turn asks to use WebFetch three times, one after another, and
/// ends once all three are answered. Each answer is kept in ANSWERS.
const ASKS_THRICE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
n=0
while read -r prompt; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  for i in 1 2 3; do
    n=$((n+1))
    say "{\"type\":\"control_request\",\"request_id\":\"r$n\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"WebFetch\",\"input\":{\"url\":\"https://example.com/$i\"}}}"
    read -r answer
    printf '%s\n' "$answer" >> ANSWERS
  done
  say '{"type":"result","subtype":"success","is_error":false,"result":"fetched"}'
done
"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn answers(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn allowed_for_the_task_its_later_calls_of_that_tool_do_not_ask() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let kept = dir.path().join("answers");
    let script = dir.path().join("claude.sh");
    common::write_script(
        &script,
        &ASKS_THRICE.replace("ANSWERS", &kept.display().to_string()),
    );
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&Paths::new(&home), exe))
        .expect("start daemon");
    let client = Client::new(Paths::new(&home));
    let call = |method: &str, params: Value| -> Value {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };
    let open = || -> Vec<Value> {
        call("approvals", json!({ "as": "human" }))
            .as_array()
            .cloned()
            .unwrap_or_default()
    };

    let worker = call(
        "spawn",
        json!({ "as": "human", "kind": "claude", "cwd": cwd, "permissions": "ask" }),
    )["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    let task = |prompt: &str| -> String {
        call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt }),
        )["task"]
            .as_str()
            .expect("a task")
            .to_owned()
    };
    let state = |id: &str| call("result", json!({ "task": id }))["state"].clone();

    let first = task("fetch the pages");
    wait_for("the first request", || open().len() == 1);
    let request = open()[0]["request_id"].as_str().expect("id").to_owned();
    call(
        "approve",
        json!({ "as": "human", "request_id": request, "allow": true, "for_task": true }),
    );
    wait_for("the task ending", || state(&first) == "done");
    let got = answers(&kept);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got.iter().all(|a| a.contains("\"allow\"")), "all three allowed: {got:?}");
    assert!(open().is_empty(), "nothing asked after the first");

    // The next task asks again: the allow was for that task only.
    let second = task("fetch them again");
    wait_for("the next task asking", || open().len() == 1);
    let request = open()[0]["request_id"].as_str().expect("id").to_owned();
    call(
        "approve",
        json!({ "as": "human", "request_id": request, "allow": false }),
    );
    wait_for("the second ask of the next task", || {
        open().first().is_some_and(|a| a["request_id"].as_str() != Some(request.as_str()))
    });
    assert_eq!(state(&second), "awaiting_approval");
}
