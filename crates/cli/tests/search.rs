//! Search (specs/search.md) against a real daemon and its page.

mod common;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, write_script};

const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r line
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in *'"type":"user"'*)
    say '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"The flaky part was the zeppelin clock."}]}}'
    say '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Edit","input":{"file_path":"/w/src/gondola.rs","old_string":"a","new_string":"b"}}]}}'
    say '{"type":"user","message":{"role":"user","content":[{"tool_use_id":"c1","type":"tool_result","content":"propeller"}]}}'
    say '{"type":"result","subtype":"success","is_error":false,"result":"Fixed it."}';;
  esac
done
"#;

struct Stopped(Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// spec: search.AC-001
// spec: search.AC-002
// spec: search.AC-004
#[test]
fn a_word_said_once_finds_its_task_for_the_person_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    let claude = dir.path().join("claude.sh");
    write_script(&claude, CLAUDE);
    let config = format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n", claude.display());
    std::fs::write(home.join("config.toml"), config).expect("config");
    let _guard = DaemonGuard::new(&home);
    let start = || {
        let child = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        Stopped(child)
    };
    let _daemon = start();
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&home));
    let call = |method: &str, params: Value| rt.block_on(client.call(method, params)).map_err(|e| e.to_string());
    wait_for("the daemon", || call("ping", json!(null)).is_ok());
    let cwd = dir.path().join("shop");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let w = call("spawn", json!({ "as": "human", "kind": "claude", "name": "shop", "cwd": cwd })).expect("spawn")["name"].clone();
    let task = call("dispatch", json!({ "as": "human", "worker": w, "prompt": "Make the checkout test pass\nIt fails at night" })).expect("dispatch")["task"].clone();
    wait_for("the end", || call("result", json!({ "task": task })).is_ok_and(|t| t["state"] == json!("done")));
    let search = |text: &str| call("search", json!({ "as": "human", "text": text }));
    let got = search("zeppelin").expect("search")["found"].clone();
    assert_eq!(got.as_array().map(Vec::len), Some(1), "{got}");
    let hit = &got[0];
    assert_eq!((&hit["task"], &hit["worker"], &hit["title"]), (&task, &w, &json!("Make the checkout test pass")), "{hit}");
    assert_eq!(hit["project"], json!("shop"), "{hit}");
    assert!(hit["seq"].as_i64().is_some_and(|s| s > 0));
    let line: Vec<(String, bool)> = serde_json::from_value(hit["line"].clone()).expect("a line");
    assert!(line.contains(&("zeppelin".into(), true)), "{line:?}");
    // What was asked, and the name of a changed file; not what a tool gave.
    for word in ["night", "gondola"] {
        assert_eq!(search(word).expect(word)["found"].as_array().map(Vec::len), Some(1), "{word}");
    }
    assert_eq!(search("propeller").expect("search")["found"], json!([]));
    for odd in ["\"vou", "*", "a AND", "-x", "🎉"] {
        assert!(search(odd).expect(odd)["found"].is_array(), "{odd}");
    }
    assert!(search("  ").is_err(), "no text");
    let by_agent = call("search", json!({ "as": w, "text": "zeppelin" }));
    assert!(by_agent.is_err_and(|e| e.contains("human")), "an agent searched");
    // A worker that is gone is found still, and its folder named.
    call("kill", json!({ "as": "human", "worker": w })).expect("kill");
    assert_eq!(search("zeppelin").expect("search")["found"][0]["project"], json!("shop"));
    // Forgotten work is not found.
    wait_for("the worker's end", || {
        call("prune", json!({ "as": "human" })).is_ok_and(|p| p["pruned"] == json!([w]))
    });
    assert_eq!(search("zeppelin").expect("search")["found"], json!([]));
}
