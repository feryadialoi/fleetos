//! Supervising without watching (DESIGN.md 16.14): a worker that researches too long is
//! steered once and its supervisor told, a task can ask for a JSON result read whole with
//! `fleetos_result`, and a final report that waits on a background job ends after
//! `[workers] background_wait_s` with the job stopped. The worker is a script that speaks
//! Claude's stream-json and logs every line it reads to `lines.log` in its directory.

mod common;

use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use serde_json::{Value, json};

const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  printf '%s\n' "$line" >> lines.log
  case "$line" in
    *\"subtype\":\"interrupt\"*)
      say '{"type":"result","subtype":"error_during_execution","is_error":true,"result":""}' ;;
    *\"subtype\":\"stop_task\"*)
      say '{"type":"control_response","response":{"subtype":"success","request_id":"x"}}'
      say '{"type":"system","subtype":"background_tasks_changed","tasks":[]}' ;;
    *control_request*) ;;
    *"Stop researching"*)
      say '{"type":"result","subtype":"success","is_error":false,"result":"made the change"}' ;;
    *research*)
      for i in 1 2 3 4; do
        say '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"git log -5"}}]}}'
      done ;;
    *bad-json*)
      say '{"type":"result","subtype":"success","is_error":false,"result":"no data here, sorry"}' ;;
    *json*)
      say '{"type":"result","subtype":"success","is_error":false,"result":"Opened one PR.\n```json\n{\"prs\":[\"https://example.test/pr/1\"],\"commits\":[\"abc123\"],\"left_out\":[]}\n```"}' ;;
    *long*)
      text=$(printf 'y%.0s' $(seq 1 5000))
      say "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$text\"}" ;;
    *background*)
      say '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b12345678","task_type":"local_bash","description":"validate.sh"}]}'
      say '{"type":"result","subtype":"success","is_error":false,"result":"reported while validate.sh runs"}' ;;
  esac
done
"#;

fn until(what: &str, done: &mut dyn FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    work: std::path::PathBuf,
    // Dropped in this order: the mcp, then the daemon (DESIGN.md 16.11).
    sup: Mcp,
    _guard: DaemonGuard,
    worker: String,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("w");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    let script = dir.path().join("claude.sh");
    write_script(&script, WORKER);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[workers]\nbackground_wait_s = 1\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("config");
    let guard = DaemonGuard::new(&home);
    let mut sup = Mcp::start(&home, "pi", "p", &work);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": work }))["name"]
        .as_str()
        .expect("name")
        .to_owned();
    Setup {
        _dir: dir,
        work,
        sup,
        _guard: guard,
        worker,
    }
}

fn result_of(sup: &mut Mcp, task: &Value) -> Value {
    sup.tool("fleetos_result", json!({ "task": task }))
}

fn ended(sup: &mut Mcp, task: &Value) -> Value {
    until("the task's end", &mut || {
        let state = result_of(sup, task)["state"].clone();
        state == json!("done") || state == json!("failed") || state == json!("cancelled")
    });
    result_of(sup, task)
}

fn mail_until(sup: &mut Mcp, what: &str, needle: &str) -> String {
    let mut said = String::new();
    until(what, &mut || {
        said.push_str(&sup.tool("fleetos_inbox", json!({})).to_string());
        said.contains(needle)
    });
    said
}

#[test]
fn a_worker_that_researches_too_long_is_steered_once_and_its_supervisor_told() {
    let mut s = setup();
    let task = s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": s.worker, "prompt": "research the history",
            "done_when": "the PR URL is in the report", "max_steps_without_change": 2 }),
    )["task"]
        .clone();
    let got = ended(&mut s.sup, &task);
    assert_eq!(got["state"], json!("done"), "{got}");
    assert_eq!(got["result"], json!("made the change"), "{got}");
    assert_eq!(
        got["done_when"],
        json!("the PR URL is in the report"),
        "{got}"
    );

    let events = s
        .sup
        .tool("fleetos_watch", json!({ "task": task, "timeout_s": 0 }));
    let stalled: Vec<&Value> = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["kind"] == json!("stalled"))
        .collect();
    let at: Vec<(u64, bool)> = stalled
        .iter()
        .map(|e| {
            (
                e["data"]["steps"].as_u64().unwrap_or(0),
                e["data"]["steered"] == json!(true),
            )
        })
        .collect();
    assert_eq!(at, [(2, true), (4, false)], "{events}");
    mail_until(&mut s.sup, "the 2N mail", "4 steps without changing a file");

    let lines = std::fs::read_to_string(s.work.join("lines.log")).expect("log");
    assert!(
        lines.contains("You are done when: the PR URL is in the report"),
        "{lines}"
    );
    // Steered once, never twice.
    assert_eq!(lines.matches("Stop researching").count(), 1, "{lines}");
    s.sup.tool("fleetos_kill", json!({ "worker": s.worker }));
}

#[test]
fn a_json_result_is_stored_and_mailed_whole_and_a_long_text_is_read_with_fleetos_result() {
    let mut s = setup();
    let shape = "{prs:[url], commits:[sha], left_out:[str]}";
    let task = s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": s.worker, "prompt": "give json", "expects": "json", "shape": shape }),
    )["task"]
        .clone();
    let got = ended(&mut s.sup, &task);
    let want =
        json!({ "prs": ["https://example.test/pr/1"], "commits": ["abc123"], "left_out": [] });
    assert_eq!(got["result_json"], want, "{got}");
    assert_eq!(got["state"], json!("done"), "{got}");
    assert!(got.get("prompt").is_none(), "{got}");
    mail_until(&mut s.sup, "the json mail", "abc123");
    let lines = std::fs::read_to_string(s.work.join("lines.log")).expect("log");
    assert!(lines.contains(shape), "{lines}");

    // Missing JSON: still done, and the mail says so.
    let task = s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": s.worker, "prompt": "bad-json please", "expects": "json" }),
    )["task"]
        .clone();
    let got = ended(&mut s.sup, &task);
    assert_eq!(got["state"], json!("done"), "{got}");
    assert!(got.get("result_json").is_none_or(Value::is_null), "{got}");
    mail_until(&mut s.sup, "the missing json mail", "missing or invalid");

    // A text past the mail's cut comes back whole.
    let task = s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": s.worker, "prompt": "long" }),
    )["task"]
        .clone();
    let got = ended(&mut s.sup, &task);
    assert_eq!(got["result"].as_str().map(str::len), Some(5000), "{got}");
    mail_until(
        &mut s.sup,
        "the cut mail",
        &format!("fleetos_result {}", task.as_str().expect("task id")),
    );
    s.sup.tool("fleetos_kill", json!({ "worker": s.worker }));
}

#[test]
fn a_report_waiting_on_a_background_job_ends_after_the_bound_and_stops_the_job() {
    let mut s = setup();
    let task = s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": s.worker, "prompt": "run background validation" }),
    )["task"]
        .clone();
    let got = ended(&mut s.sup, &task);
    assert_eq!(got["state"], json!("done"), "{got}");
    assert_eq!(
        got["result"],
        json!("reported while validate.sh runs"),
        "{got}"
    );
    let lines = std::fs::read_to_string(s.work.join("lines.log")).expect("log");
    assert!(
        lines.contains("stop_task") && lines.contains("b12345678"),
        "{lines}"
    );
    let events = s
        .sup
        .tool("fleetos_watch", json!({ "task": task, "timeout_s": 0 }));
    assert!(
        events.to_string().contains("waited 1s for background jobs"),
        "{events}"
    );
    s.sup.tool("fleetos_kill", json!({ "worker": s.worker }));
}
