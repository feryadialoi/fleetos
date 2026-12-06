//! Delivery of supervisor mail (DESIGN.md sections 8 and 9.6): the Stop hook and the other
//! nudges return only mail that still needs a decision. A real daemon, a real `fleetos mcp` as
//! the supervisor, and a shell script that speaks claude's protocol as the worker.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use serde_json::{Value, json};

/// Asks to push, which a supervisor must answer, and waits for ever without ending its turn.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5"}'
say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
while read -r line; do :; done
"#;

struct Setup {
    _dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    // Dropped before `_dir`, which holds the lock file it reads.
    guard: Option<DaemonGuard>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Setup {
    fn new() -> Setup {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let script = dir.path().join("worker.sh");
        std::fs::write(&script, WORKER).expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
                script.display()
            ),
        )
        .expect("config");
        let guard = Some(DaemonGuard::new(&home));
        Setup {
            _dir: dir,
            home,
            cwd,
            guard,
        }
    }

    fn hook(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("hook")
            .args(args)
            .env("FLEETOS_HOME", &self.home)
            .env_remove("FLEETOS_MANAGED")
            .stdin(Stdio::null())
            .output()
            .expect("run fleetos hook")
    }

    /// `fleetos hook --json` as the daemon answered it.
    fn nudge(&self, kind: &str, event: &str) -> Value {
        let o = self.hook(&["--kind", kind, event, "--json"]);
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {o:?}"))
    }

    /// The open approval requests, as `fleetos approvals --json` lists them.
    fn open_approvals(&self) -> Vec<Value> {
        let o = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(["approvals", "--json"])
            .env("FLEETOS_HOME", &self.home)
            .env_remove("FLEETOS_WORKER")
            .output()
            .expect("run fleetos approvals");
        serde_json::from_slice(&o.stdout).unwrap_or_default()
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A supervisor with one worker that has an approval open and its mail unread.
fn with_open_approval(s: &Setup) -> (Mcp, String, String) {
    let mut sup = Mcp::start(&s.home, "claude", "demo", &s.cwd);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "push" }),
    );
    wait_for("the approval", || !s.open_approvals().is_empty());
    let id = s.open_approvals()[0]["request_id"]
        .as_str()
        .expect("request_id")
        .to_owned();
    (sup, worker, id)
}

#[test]
fn a_stop_hook_does_not_return_an_approval_already_answered() {
    let s = Setup::new();
    let (mut sup, _worker, id) = with_open_approval(&s);
    // Let the approval mail reach the inbox before it is answered.
    std::thread::sleep(Duration::from_millis(500));
    sup.tool("fleetos_approve", json!({ "request_id": id, "allow": true }));

    let got = s.nudge("codex", "stop");
    assert_eq!(got["messages"], json!([]), "{got}");
    assert_eq!(got["text"], json!(""), "{got}");
    // The stale mail was dropped, not left for the inbox.
    assert_eq!(
        sup.tool("fleetos_inbox", json!({})),
        json!({ "pending": true })
    );
}

#[test]
fn a_stop_hook_returns_an_approval_still_open() {
    let s = Setup::new();
    let (mut sup, worker, id) = with_open_approval(&s);
    std::thread::sleep(Duration::from_millis(500));

    let got = s.nudge("codex", "stop");
    let text = got["text"].as_str().expect("text");
    assert_eq!(got["messages"].as_array().map(Vec::len), Some(1), "{got}");
    assert!(
        text.contains(&format!("request_id: {id}")) && text.contains(&worker),
        "{text}"
    );
    assert_eq!(got["messages"][0]["data"]["mail"], json!("approval_needed"));
    sup.tool("fleetos_approve", json!({ "request_id": id, "allow": false }));
}

#[test]
fn progress_from_a_worker_is_collapsed_and_never_ends_a_stop_alone() {
    let s = Setup::new();
    let mut sup = Mcp::start(&s.home, "claude", "demo", &s.cwd);
    let me = sup.tool("fleetos_whoami", json!({}))["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    // The worker tells its supervisor five times from its own `fleetos mcp`, which then ends,
    // so the hooks below find only the supervisor.
    let tell5 = |prefix: &str| {
        let mut own = Mcp::start_in_worker(&s.home, "claude", &s.cwd, &worker, None);
        for n in 0..5 {
            own.tool(
                "fleetos_send",
                json!({ "to": me, "text": format!("{prefix} {n}") }),
            );
        }
        drop(own);
        std::thread::sleep(Duration::from_millis(500));
    };
    tell5("step");

    // Only progress: Stop returns nothing and the turn is not kept going.
    let got = s.nudge("codex", "stop");
    assert_eq!(got["messages"], json!([]), "{got}");
    assert_eq!(
        got["collapsed"],
        json!([{ "from": worker, "count": 5 }]),
        "{got}"
    );
    let o = s.hook(&["--kind", "codex", "stop"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "");

    // Left unread: fleetos_inbox still has all five.
    let inbox = sup.tool("fleetos_inbox", json!({}));
    assert_eq!(
        inbox["messages"].as_array().map(Vec::len),
        Some(5),
        "{inbox}"
    );

    // With actionable mail, one line says how much progress there was.
    tell5("again");
    let mut peer = Mcp::start_under_shell(&s.home, "pi", "other", &s.cwd);
    peer.tool("fleetos_ask", json!({ "to": me, "text": "a decision" }));
    let got = s.nudge("codex", "busy");
    let text = got["text"].as_str().expect("text");
    assert_eq!(got["messages"].as_array().map(Vec::len), Some(1), "{got}");
    assert!(
        text.contains(&format!(
            "5 progress updates from {worker} (read with fleetos_inbox)"
        )),
        "{text}"
    );
}
