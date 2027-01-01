//! The conversation with an agent against a real daemon (specs/conversation.md): its model is
//! changed, it is stopped and goes on, a session is continued, and who reads what a call gave.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, write_script};

/// Notes how it was started, and does not start with the model "missing". A prompt with "wait" runs
/// until it is interrupted, one with "read" makes a call.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
model=none; session=; args="$*"
while [ $# -gt 0 ]; do
  case "$1" in --model) model=$2;; --resume) session=$2;; esac
  shift
done
echo "$args" >> "$STARTS"
[ "$model" = missing ] && { echo "there is no model named missing" >&2; exit 1; }
[ -n "$session" ] || session=s-$$
mkdir -p "$CLAUDE_CONFIG_DIR/projects/p"; : > "$CLAUDE_CONFIG_DIR/projects/p/$session.jsonl"
read -r line
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in
  *interrupt*) say '{"type":"result","subtype":"error_during_execution","is_error":true,"result":""}';;
  *'"type":"user"'*)
    say "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$session\",\"model\":\"$model\"}"
    case "$line" in *wait*) continue;; *read*)
      say '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Read","input":{"file_path":"/w/secret.txt"}}]}}'
      say '{"type":"user","message":{"role":"user","content":[{"tool_use_id":"c1","type":"tool_result","content":"the secret words"}]}}';;
    esac
    say "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$model in $session\"}";;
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

struct Fleet {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    client: Client,
    _daemon: Stopped,
    _guard: DaemonGuard,
}

impl Fleet {
    fn new() -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let claude = dir.path().join("claude.sh");
        write_script(&claude, CLAUDE);
        let config = format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n", claude.display());
        std::fs::write(home.join("config.toml"), config).expect("config");
        let guard = DaemonGuard::new(&home);
        let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", &home)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude"))
            .env("STARTS", dir.path().join("starts"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        let fleet = Fleet { dir, rt, client, _daemon: Stopped(daemon), _guard: guard };
        wait_for("the daemon answering", || fleet.call("ping", json!(null)).is_ok());
        fleet
    }

    fn call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn cwd(&self) -> PathBuf {
        self.dir.path().to_owned()
    }

    fn spawn(&self) -> String {
        let w = self.call("spawn", json!({ "as": "human", "kind": "claude", "name": "shop", "cwd": self.cwd(), "model": "one" }));
        w.expect("spawn")["name"].as_str().expect("a name").to_owned()
    }

    fn begin(&self, worker: &str, prompt: &str) -> Value {
        self.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": prompt })).expect("dispatch")["task"].clone()
    }

    fn state(&self, task: &Value) -> Value {
        self.call("result", json!({ "task": task })).expect("task")
    }

    /// Its report, once it is over.
    fn told(&self, worker: &str, prompt: &str) -> String {
        let task = self.begin(worker, prompt);
        wait_for("the end of the task", || matches!(self.state(&task)["state"].as_str(), Some("done" | "failed" | "cancelled")));
        self.state(&task)["result"].as_str().unwrap_or("").to_owned()
    }

    fn kinds(&self, worker: &str) -> Vec<Value> {
        self.call("talk", json!({ "as": "human", "worker": worker })).expect("talk")["events"].as_array().cloned().unwrap_or_default()
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// spec: conversation.AC-004
#[test]
fn another_model_counts_from_the_next_turn_in_the_same_session() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let first = fleet.told(&w, "Hello");
    let session = first.strip_prefix("one in ").expect("the first model").to_owned();
    let by_agent = fleet.call("model", json!({ "as": "claude.other.1", "worker": w, "model": "two" }));
    assert!(by_agent.is_err(), "an agent changed the model: {by_agent:?}");
    fleet.call("model", json!({ "as": "human", "worker": w, "model": "two" })).expect("change it");
    assert_eq!(fleet.told(&w, "And now?"), format!("two in {session}"));

    // While it works: after this turn, and what waits for it is not lost.
    let long = fleet.begin(&w, "wait");
    wait_for("its work", || fleet.state(&long)["state"] == json!("running"));
    let got = fleet.call("model", json!({ "as": "human", "worker": w, "model": "three" })).expect("change it");
    assert_eq!(got["now"], json!(false));
    let next = fleet.begin(&w, "The next one");
    fleet.call("cancel", json!({ "as": "human", "task": long })).expect("stop");
    wait_for("the next task", || fleet.state(&next)["state"] == json!("done"));
    assert_eq!(fleet.state(&next)["result"], json!(format!("three in {session}")));
}

#[test]
fn a_model_that_does_not_start_leaves_the_agent_as_it_was() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let first = fleet.told(&w, "Hello");
    fleet.call("model", json!({ "as": "human", "worker": w, "model": "missing" })).expect("change it");
    assert_eq!(fleet.told(&w, "Still there?"), first);
    let why = fleet.kinds(&w).into_iter().find(|e| e["kind"] == json!("went_back")).expect("the reason");
    assert!(why["data"]["text"].as_str().is_some_and(|t| t.contains("there is no model named missing")), "{why}");
}

// spec: conversation.AC-003
#[test]
fn a_stopped_agent_goes_on_in_its_session() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let first = fleet.told(&w, "Hello");
    let long = fleet.begin(&w, "wait");
    wait_for("its work", || fleet.state(&long)["state"] == json!("running"));
    fleet.call("cancel", json!({ "as": "human", "task": long })).expect("stop");
    wait_for("its stop", || fleet.state(&long)["state"] == json!("cancelled"));
    assert_eq!(fleet.told(&w, "Go on"), first);
}

// spec: conversation.AC-005
#[test]
fn a_session_goes_on_here_once_it_is_closed_in_its_terminal() {
    let fleet = Fleet::new();
    let cwd = fleet.cwd();
    let id = "0198c0de-1111-7abc-8def-000000000001";
    let resume = |session: &str| {
        fleet.call("resume", json!({ "as": "human", "kind": "claude", "cwd": cwd, "session": session, "model": "one" }))
    };
    assert!(resume(id).is_err_and(|e| e.contains("no conversation")), "nothing to go on with");
    let projects = fleet.dir.path().join("claude/projects/p");
    std::fs::create_dir_all(&projects).expect("projects");
    std::fs::write(projects.join(format!("{id}.jsonl")), "").expect("transcript");

    // Claude Code says which session a process has open. This process stands in for one.
    let says = fleet.dir.path().join("claude/sessions");
    std::fs::create_dir_all(&says).expect("sessions");
    let says = says.join(format!("{}.json", std::process::id()));
    std::fs::write(&says, json!({ "sessionId": id }).to_string()).expect("its file");
    let got = resume(id);
    assert!(got.as_ref().is_err_and(|e| e.contains("still open in its terminal")), "{got:?}");
    // A file that stayed behind: no process has this number.
    std::fs::rename(&says, says.with_file_name("99999999.json")).expect("rename");
    let w = resume(id).expect("go on")["name"].as_str().expect("a name").to_owned();
    assert_eq!(fleet.told(&w, "Hello again"), format!("one in {id}"));
    assert!(resume(id).is_err_and(|e| e.contains("goes on here already")), "opened twice");
}

// spec: conversation.AC-005
#[test]
fn a_session_is_offered_once_its_terminal_closed() {
    let fleet = Fleet::new();
    let id = "0198c0de-1111-7abc-8def-000000000002";
    let offered = || fleet.call("sessions", json!({ "as": "human" })).expect("sessions").as_array().cloned().unwrap_or_default();
    // A shell stands in for the agent: what this process asks is the person's.
    let mut agent = Stopped(
        Command::new("sh")
            .args(["-c", "\"$0\" mcp --kind codex; exit", env!("CARGO_BIN_EXE_fleetos")])
            .current_dir(fleet.cwd())
            .env("FLEETOS_HOME", fleet.dir.path().join("h"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("the agent"),
    );
    let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } });
    writeln!(agent.0.stdin.as_mut().expect("stdin"), "{hello}").expect("initialize");
    // Codex keeps no file that says what it has open: only its hooks tell it.
    let turn = json!({ "pids": [agent.0.id()], "event": "active", "session": id, "title": "Fix the cart", "model": "gpt" });
    wait_for("its hook", || fleet.call("nudge", turn.clone()).is_ok());
    assert!(offered().is_empty(), "offered while it is open: {:?}", offered());
    drop(agent.0.stdin.take());
    wait_for("the offer", || offered().len() == 1);
    let got = &offered()[0];
    assert_eq!((&got["session"], &got["title"], &got["kind"]), (&json!(id), &json!("Fix the cart"), &json!("codex")));
    assert_eq!(got["cwd"], json!(fleet.cwd().canonicalize().expect("its folder")));
    assert!(fleet.call("sessions", json!({ "as": "codex.shop.1" })).is_err(), "an agent read them");
}

// spec: conversation.AC-008
#[test]
fn only_the_person_reads_what_a_call_gave() {
    let fleet = Fleet::new();
    let w = fleet.spawn();
    let task = fleet.begin(&w, "read it");
    wait_for("the end", || fleet.state(&task)["state"] == json!("done"));
    let end = fleet.kinds(&w).into_iter().find(|e| e["kind"] == json!("tool_end")).expect("the end of the call");
    assert_eq!((&end["data"]["text"], &end["data"]["ok"]), (&json!("the secret words"), &json!(true)));
    let by_agent = fleet.call("talk", json!({ "as": w, "worker": w }));
    assert!(by_agent.is_err(), "{by_agent:?}");
    let seen = fleet.call("watch", json!({ "task": task, "since": 0, "timeout_s": 0 })).expect("watch").to_string();
    assert!(seen.contains("tool_end") && !seen.contains("secret words"), "{seen}");
}
