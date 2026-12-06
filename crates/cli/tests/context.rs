//! A worker's context, as its model calls report it: fleetos status carries it, a dispatch to a
//! worker past [workers] context_warn_tokens warns, and fresh: true starts the task in a new
//! session, a new worker in the same directory. The worker is a script that speaks Claude's
//! stream-json and reports a 200k-token context.

mod common;

use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use serde_json::{Value, json};

const HEAVY: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  say '{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the repo first."}],"usage":{"input_tokens":2,"cache_read_input_tokens":190000,"cache_creation_input_tokens":10000,"output_tokens":5}}}'
  say '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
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
fn a_heavy_worker_warns_and_fresh_starts_a_new_session_in_its_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("w");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    let script = dir.path().join("claude.sh");
    write_script(&script, HEAVY);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\npi = \"{}\"\n",
            script.display(),
            script.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut sup = Mcp::start(&home, "pi", "p", &work);
    let spawned = sup.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": work }));
    // The default tier is standard, and says nothing; deep says what it costs.
    assert!(spawned.get("note").is_none(), "{spawned}");
    let old = spawned["name"].as_str().expect("name").to_owned();
    let deep = sup.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": work, "tier": "deep" }));
    let note = deep["note"].as_str().expect("a note on deep");
    assert!(note.contains("5x standard") && note.contains("design"), "{deep}");
    sup.tool("fleetos_kill", json!({ "worker": deep["name"] }));
    // A kind whose tier names no model in config is refused unless the spawn allows the CLI's
    // default, and then it says so.
    let unmapped = sup.tool(
        "fleetos_spawn",
        json!({ "kind": "pi", "cwd": work, "tier": "standard", "allow_default_model": true }),
    );
    let note = unmapped["note"].as_str().expect("a note on an unmapped tier");
    assert!(note.contains("tier standard has no model for pi in [tiers.pi]"), "{unmapped}");
    sup.tool("fleetos_kill", json!({ "worker": unmapped["name"] }));
    let state = |sup: &mut Mcp, task: &Value| {
        let got = sup.tool("fleetos_watch", json!({ "task": task, "timeout_s": 0 }));
        got["task"]["state"].as_str().unwrap_or("").to_owned()
    };

    let first = sup.tool("fleetos_dispatch", json!({ "worker": old, "prompt": "read" }));
    assert!(first.get("warning").is_none(), "{first}");
    until("the first task", &mut || state(&mut sup, &first["task"]) == "done");
    let status = sup.tool("fleetos_status", json!({ "worker": old }));
    let row = status.as_array().and_then(|l| l.first()).cloned().unwrap_or(status.clone());
    assert_eq!(row["context_tokens"], json!(200_002), "{status}");

    // Past the default 150k: the dispatch says so, and how to start afresh.
    let second = sup.tool("fleetos_dispatch", json!({ "worker": old, "prompt": "more" }));
    let warning = second["warning"].as_str().expect("a warning");
    assert!(warning.contains("200k tokens") && warning.contains("fresh: true"), "{second}");
    until("the second task", &mut || state(&mut sup, &second["task"]) == "done");

    // fresh: a new worker of its kind in its directory takes the task; the old one stops.
    let third = sup.tool(
        "fleetos_dispatch",
        json!({ "worker": old, "prompt": "small fix", "fresh": true }),
    );
    let new = third["worker"].as_str().expect("worker").to_owned();
    assert_ne!(new, old, "{third}");
    assert_eq!(third["replaced"], json!(old), "{third}");
    assert!(third.get("warning").is_none(), "a new session carries nothing: {third}");
    until("the fresh task", &mut || state(&mut sup, &third["task"]) == "done");
    let all = sup.tool("fleetos_status", json!({}));
    let list = all.as_array().expect("workers");
    let cwd_of = |name: &str| {
        list.iter()
            .find(|w| w["name"] == json!(name))
            .map(|w| w["cwd"].clone())
    };
    assert_eq!(cwd_of(&new), Some(json!(work.display().to_string())), "{all}");
    let gone = list
        .iter()
        .find(|w| w["name"] == json!(old))
        .is_none_or(|w| w["state"] == json!("exited"));
    assert!(gone, "{all}");
    sup.tool("fleetos_kill", json!({ "worker": new }));
}
