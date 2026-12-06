//! A task whose turn failed on the API or the network for a moment is tried again in the same
//! session; one out of usage fails at once, saying when the limit resets. The worker is a
//! script that speaks Claude's stream-json with the CLI's real error texts.

mod common;

use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use serde_json::{Value, json};

/// The first prompt of each task fails as a real run did when the network was down; the
/// next succeeds. A prompt with `limit-me` meets the usage limit instead.
const FLAKY: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
n=0
while read -r line; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  case "$line" in
    *limit-me*)
      say '{"type":"result","subtype":"success","is_error":true,"result":"You'"'"'ve hit your 5-hour limit · resets 11pm (Asia/Jakarta) · out of usage credits"}' ;;
    *)
      n=$((n+1))
      if [ "$n" = 1 ]; then
        say '{"type":"result","subtype":"success","is_error":true,"result":"API Error: Can'"'"'t reach the API server — check your internet or DNS (ENOTFOUND)"}'
      else
        say "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"recovered on turn $n\"}"
      fi ;;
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

#[test]
fn a_passing_api_failure_is_tried_again_and_a_usage_limit_says_when_it_resets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("w");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    let script = dir.path().join("claude.sh");
    write_script(&script, FLAKY);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[workers]\nretry_delays_s = [0]\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut sup = Mcp::start(&home, "pi", "p", &work);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": work }))["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let watch = |sup: &mut Mcp, task: &Value| {
        sup.tool("fleetos_watch", json!({ "task": task, "timeout_s": 0 }))
    };

    let task = sup.tool("fleetos_dispatch", json!({ "worker": worker, "prompt": "work" }))["task"].clone();
    until("the retried task's end", &mut || {
        watch(&mut sup, &task)["task"]["state"] == json!("done")
    });
    let got = watch(&mut sup, &task);
    let ended = got["events"]
        .as_array()
        .expect("events")
        .iter()
        .find(|e| e["kind"] == json!("turn_ended"))
        .expect("turn_ended");
    assert_eq!(ended["data"]["text"], json!("recovered on turn 2"), "{got}");
    let kinds: Vec<&str> = got["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"retrying") && kinds.contains(&"retried"), "{kinds:?}");

    // Out of usage: no retry, and the supervisor is told when the limit resets.
    let limited =
        sup.tool("fleetos_dispatch", json!({ "worker": worker, "prompt": "limit-me" }))["task"].clone();
    until("the limited task's end", &mut || {
        watch(&mut sup, &limited)["task"]["state"] == json!("failed")
    });
    let got = watch(&mut sup, &limited);
    let events = got["events"].as_array().expect("events");
    assert!(!events.iter().any(|e| e["kind"] == json!("retrying")), "{got}");
    let ended = events
        .iter()
        .find(|e| e["kind"] == json!("turn_ended"))
        .expect("turn_ended");
    assert_eq!(ended["data"]["usage_limit"]["resets"], json!("11pm (Asia/Jakarta)"), "{ended}");
    let mut said = String::new();
    until("the supervisor's mail", &mut || {
        let inbox = sup.tool("fleetos_inbox", json!({}));
        said.push_str(&inbox.to_string());
        said.contains("usage limit: resets 11pm (Asia/Jakarta)")
    });
    sup.tool("fleetos_kill", json!({ "worker": worker }));
}
