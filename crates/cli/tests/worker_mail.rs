//! Mail to a FleetOS worker reaches it at once (specs/messaging.md): steered into a running
//! task, given as a task when idle, handed over when its task ends, and progress notes from its
//! own workers left in the inbox. A real daemon; the workers are a script that speaks Claude's
//! stream-json and logs every line it reads to `lines.log` in its directory.

mod common;

use std::path::{Path, PathBuf};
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
    *control_request*|*control_response*) ;;
    *"approve-me"*)
      say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hi"}}}'
      read -r answer
      printf '%s\n' "$answer" >> lines.log
      say '{"type":"result","subtype":"success","is_error":false,"result":"approved work done"}' ;;
    *"SELF-REPLY"*)
      sleep 2
      say '{"type":"result","subtype":"success","is_error":false,"result":"late final text"}' ;;
    *"research"*)
      say '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"git log -5"}}]}}' ;;
    *)
      say '{"type":"result","subtype":"success","is_error":false,"result":"got it"}' ;;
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

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("lines.log")).unwrap_or_default()
}

struct Setup {
    _dir: tempfile::TempDir,
    home: PathBuf,
    sup: Mcp,
    _guard: DaemonGuard,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    let script = dir.path().join("claude.sh");
    write_script(&script, WORKER);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("config");
    let guard = DaemonGuard::new(&home);
    let sup_dir = dir.path().join("sup");
    std::fs::create_dir_all(&sup_dir).expect("sup dir");
    let sup = Mcp::start(&home, "pi", "p", &sup_dir);
    Setup {
        _dir: dir,
        home,
        sup,
        _guard: guard,
    }
}

impl Setup {
    /// A claude worker in a directory of its own, with the `fleetos mcp` a real one would have.
    fn worker(&mut self, by: Option<&mut Mcp>, name: &str) -> (String, PathBuf, Mcp) {
        let cwd = self.home.parent().expect("dir").join(name);
        std::fs::create_dir_all(&cwd).expect("work");
        let spawner = by.unwrap_or(&mut self.sup);
        let worker = spawner.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": cwd }))["name"]
            .as_str()
            .expect("name")
            .to_owned();
        let mcp = Mcp::start_in_worker(&self.home, "claude", &cwd, &worker, Some(&worker));
        (worker, cwd, mcp)
    }

    fn peer(&self, project: &str) -> (Mcp, String) {
        let cwd = self.home.parent().expect("dir").join(project);
        std::fs::create_dir_all(&cwd).expect("peer dir");
        let mut peer = Mcp::start(&self.home, "codex", project, &cwd);
        let name = peer.tool("fleetos_whoami", json!({}))["name"]
            .as_str()
            .expect("name")
            .to_owned();
        (peer, name)
    }

    fn state(&mut self, worker: &str) -> Value {
        self.sup.tool("fleetos_status", json!({ "worker": worker }))[0]["state"].clone()
    }
}

// spec: messaging.AC-001
#[test]
fn a_tell_to_a_busy_worker_steers_it_at_once() {
    let mut s = setup();
    let (worker, cwd, mut own) = s.worker(None, "busy");
    s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "research the history" }),
    );
    until("the worker researching", &mut || log(&cwd).contains("research"));
    let (mut peer, peer_name) = s.peer("q");
    peer.tool(
        "fleetos_send",
        json!({ "to": worker, "text": "PING-1 the schema changed" }),
    );
    until("the steer reaching the worker", &mut || {
        log(&cwd).contains("PING-1")
    });
    let seen = log(&cwd);
    assert!(
        seen.contains(&format!("Message from {peer_name}. No answer needed.")),
        "{seen}"
    );
    let unread = own.tool("fleetos_inbox", json!({}));
    assert!(!unread.to_string().contains("PING-1"), "marked read: {unread}");
}

// spec: messaging.AC-002
#[test]
fn an_ask_to_an_idle_worker_becomes_its_task() {
    let mut s = setup();
    let (worker, cwd, _own) = s.worker(None, "idle");
    until("the worker idle", &mut || s.state(&worker) == json!("idle"));
    let (mut peer, peer_name) = s.peer("q");
    peer.tool(
        "fleetos_ask",
        json!({ "to": worker, "text": "PING-2 which port?" }),
    );
    until("the ask reaching the worker", &mut || {
        log(&cwd).contains("PING-2")
    });
    let seen = log(&cwd);
    assert!(
        seen.contains(&format!("Question from {peer_name}. Answer expected: fleetos_reply message_id")),
        "{seen}"
    );
}

// spec: messaging.AC-003
#[test]
fn mail_that_came_while_waiting_on_an_approval_comes_when_the_task_ends() {
    let mut s = setup();
    let (worker, cwd, _own) = s.worker(None, "waiting");
    s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "approve-me please" }),
    );
    until("the approval request", &mut || {
        s.state(&worker) == json!("awaiting_approval")
    });
    let (mut peer, _) = s.peer("q");
    peer.tool("fleetos_send", json!({ "to": worker, "text": "PING-3 later" }));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!log(&cwd).contains("PING-3"), "not while it waits on an approval");

    let mut request = String::new();
    until("the request in the supervisor's mail", &mut || {
        let got = s.sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 2 }));
        if let Some(id) = got.to_string().split("request_id").nth(1) {
            request = id
                .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
        }
        !request.is_empty()
    });
    s.sup.tool(
        "fleetos_approve",
        json!({ "request_id": request, "allow": true }),
    );
    until("the waiting mail after the task", &mut || {
        log(&cwd).contains("PING-3")
    });
}

// spec: messaging.AC-006
#[test]
fn a_progress_note_from_its_own_worker_does_not_steer_a_lead() {
    let mut s = setup();
    let (lead, lead_cwd, mut lead_mcp) = s.worker(None, "lead");
    let (_sub, _sub_cwd, mut sub_mcp) = s.worker(Some(&mut lead_mcp), "sub");
    s.sup.tool(
        "fleetos_dispatch",
        json!({ "worker": lead, "prompt": "research the history" }),
    );
    until("the lead researching", &mut || log(&lead_cwd).contains("research"));
    sub_mcp.tool("fleetos_send", json!({ "to": lead, "text": "PROGRESS-1 halfway" }));
    // A peer's message after it does steer, so the progress note had its chance first.
    let (mut peer, _) = s.peer("q");
    peer.tool("fleetos_send", json!({ "to": lead, "text": "PING-4 hello" }));
    until("the peer's message", &mut || log(&lead_cwd).contains("PING-4"));
    assert!(!log(&lead_cwd).contains("PROGRESS-1"), "{}", log(&lead_cwd));
}

impl Setup {
    /// A claude worker whose agent never starts a `fleetos mcp`, as a pi worker runs.
    fn worker_without_endpoint(&mut self, name: &str) -> (String, PathBuf) {
        let cwd = self.home.parent().expect("dir").join(name);
        std::fs::create_dir_all(&cwd).expect("work");
        let worker = self.sup.tool("fleetos_spawn", json!({ "kind": "claude", "cwd": cwd }))["name"]
            .as_str()
            .expect("name")
            .to_owned();
        (worker, cwd)
    }
}

/// Replies on `thread` for the asker, waiting up to `rounds` times 2 s for more.
fn replies(peer: &mut Mcp, thread: &Value, rounds: u32) -> Vec<Value> {
    let mut got = Vec::new();
    for _ in 0..rounds {
        let w = peer.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 2 }));
        if let Some(msgs) = w["messages"].as_array() {
            got.extend(msgs.iter().filter(|m| m["kind"] == json!("reply")).cloned());
        }
    }
    got
}

// spec: messaging.AC-011
// spec: messaging.AC-012
#[test]
fn a_worker_without_an_endpoint_gets_mail_and_its_final_text_answers_an_ask() {
    let mut s = setup();
    let (worker, cwd) = s.worker_without_endpoint("noep");
    until("the worker idle", &mut || s.state(&worker) == json!("idle"));
    let (mut peer, _) = s.peer("q");
    peer.tool("fleetos_send", json!({ "to": worker, "text": "PING-5 by name" }));
    until("the tell reaching it", &mut || log(&cwd).contains("PING-5"));
    until("the worker idle again", &mut || s.state(&worker) == json!("idle"));

    let asked = peer.tool("fleetos_ask", json!({ "to": worker, "text": "PING-6 status?" }));
    let got = replies(&mut peer, &asked["thread"], 5);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["text"], json!("got it"), "{got:?}");
}

// spec: messaging.AC-013
#[test]
fn an_ask_the_worker_answered_itself_gets_no_second_reply() {
    let mut s = setup();
    let (worker, cwd, mut own) = s.worker(None, "self");
    until("the worker idle", &mut || s.state(&worker) == json!("idle"));
    let (mut peer, _) = s.peer("q");
    let asked = peer.tool("fleetos_ask", json!({ "to": worker, "text": "SELF-REPLY please" }));
    until("the ask reaching it", &mut || log(&cwd).contains("SELF-REPLY"));
    let id = log(&cwd)
        .split("fleetos_reply message_id ")
        .nth(1)
        .and_then(|s| s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).next())
        .expect("message id")
        .to_owned();
    own.tool("fleetos_reply", json!({ "message_id": id, "text": "my own answer" }));
    until("the task ending", &mut || s.state(&worker) == json!("idle"));
    let got = replies(&mut peer, &asked["thread"], 3);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["text"], json!("my own answer"), "{got:?}");
}
