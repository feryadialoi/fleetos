//! Claude terminal workers' turns against a real daemon and a stand-in TUI that runs its hooks
//! the way Claude Code 2.1.346 did: a turn that ends on an API error (SessionStart,
//! UserPromptSubmit, then StopFailure and no Stop; specs/api-error-turn.md), and a turn that
//! stops with a background command running (`Stop` lists it in `background_tasks`; when it ends
//! Claude runs a `<task-notification>` turn of its own; specs/background-turn.md).

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// Says it takes input (OSC 7501), then for each prompt: `API-FAIL` fails on the API,
/// `SLOW-FAIL` fails after a second (time for a steer), `BG-JOB` and `BG-LONG` stop with a
/// background command running for 1.5 s or 6 s, anything else ends normally. Every prompt is
/// appended to the file `prompts` in its working directory.
const TUI: &str = r#"#!/usr/bin/env python3
import json, subprocess, sys, threading, time
running = []
args = sys.argv[1:]
hooks = json.loads(args[args.index("--settings") + 1])["hooks"]
def hook(event, data):
    cmd = hooks[event][0]["hooks"][0]["command"]
    return subprocess.run(cmd, shell=True, input=json.dumps({"hook_event_name": event, **data}), text=True, capture_output=True).stdout
def report(state):
    sys.stdout.write("\x1b]7501;state=" + state + ":app=claude-code\x07"); sys.stdout.flush()
hook("SessionStart", {"session_id": "s1"})
report("idle")
pasted = ""
for raw in sys.stdin:
    # One bracketed paste is one prompt, however many lines it has.
    pasted += raw
    if "\x1b[200~" in pasted and "\x1b[201~" not in pasted:
        continue
    line = pasted.replace("\x1b[200~", "").replace("\x1b[201~", "").replace("\x1b", "").strip()
    pasted = ""
    if not line:
        continue
    open("prompts", "a").write(line + "\n")
    hook("UserPromptSubmit", {"prompt": line})
    report("working")
    if "PERM-PAR" in line:
        # Two calls of one message: `rm` waits on approval while `git diff` runs and ends.
        rm = {"tool_name": "Bash", "tool_input": {"command": "rm build.log"}}
        diff = {"tool_name": "Bash", "tool_input": {"command": "git diff"}}
        answer = {}
        def ask():
            answer["out"] = hook("PermissionRequest", rm)
        asking = threading.Thread(target=ask)
        asking.start()
        time.sleep(0.5)
        hook("PreToolUse", diff)
        hook("PostToolUse", diff)
        open("diff-done", "w").write("")
        asking.join()
        allowed = '"allow"' in answer.get("out", "")
        if allowed:
            hook("PostToolUse", rm)
        hook("Stop", {"last_assistant_message": "rm allowed" if allowed else "rm not answered", "background_tasks": []})
        report("idle")
    elif "PERM-ONE" in line:
        # One call answered in Claude's own dialog: its hook is let go when the call ends.
        rm = {"tool_name": "Bash", "tool_input": {"command": "rm build.log"}}
        answer = {}
        def ask():
            answer["out"] = hook("PermissionRequest", rm)
        asking = threading.Thread(target=ask)
        asking.start()
        time.sleep(0.5)
        hook("PostToolUse", rm)
        asking.join()
        hook("Stop", {"last_assistant_message": "hook let go: " + repr(answer.get("out")), "background_tasks": []})
        report("idle")
    elif "BG-JOB" in line or "BG-LONG" in line:
        job = {"id": "b1", "type": "shell", "status": "running", "description": "e2e suite"}
        running.append(job)
        def done():
            running.remove(job)
            hook("UserPromptSubmit", {"prompt": "<task-notification>b1 completed</task-notification>"})
            hook("Stop", {"last_assistant_message": "suite passed", "background_tasks": []})
        threading.Timer(1.5 if "BG-JOB" in line else 6, done).start()
        hook("Stop", {"last_assistant_message": "started the suite", "background_tasks": list(running)})
    elif "API-FAIL" in line or "SLOW-FAIL" in line:
        if "SLOW-FAIL" in line:
            time.sleep(1.5)
        hook("StopFailure", {"error": "server_error", "last_assistant_message": "API Error: Connection refused"})
        # What Claude Code 2.1.346 reported after an API error: error, not idle.
        report("error")
    else:
        hook("Stop", {"last_assistant_message": "did: " + line[:40], "background_tasks": list(running)})
        report("idle")
"#;

struct Daemon {
    _dir: tempfile::TempDir,
    _guard: DaemonGuard,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
}

impl Daemon {
    fn start() -> Daemon {
        Daemon::start_with("")
    }

    /// With more `[workers]` settings.
    fn start_with(workers: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let tui = dir.path().join("claude");
        common::write_script(&tui, TUI);
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n[workers]\nterminal = [\"claude\"]\n{workers}",
                tui.display()
            ),
        )
        .expect("config");
        let guard = DaemonGuard::new(&home);
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(fleetos_daemon::ensure_running(
            &Paths::new(&home),
            std::path::Path::new(env!("CARGO_BIN_EXE_fleetos")),
        ))
        .expect("start daemon");
        Daemon {
            client: Client::new(Paths::new(&home)),
            rt,
            _guard: guard,
            _dir: dir,
            cwd,
        }
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    fn worker(&self) -> String {
        let v = self.call(
            "spawn",
            json!({ "as": "human", "kind": "claude", "cwd": self.cwd, "pane": false }),
        );
        let name = v["name"].as_str().expect("name").to_owned();
        wait_for("the worker ready", || self.state(&name) == "idle");
        name
    }

    fn state(&self, worker: &str) -> String {
        let all = self.call("status", json!({ "as": "human" }));
        all.as_array()
            .and_then(|a| a.iter().find(|w| w["name"] == worker))
            .and_then(|w| w["state"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn dispatch(&self, worker: &str, prompt: &str) -> String {
        let v = self.call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt }),
        );
        v["task"].as_str().expect("task").to_owned()
    }

    /// The task's result once it has ended.
    fn ended(&self, task: &str) -> Value {
        let mut got = Value::Null;
        wait_for("the task ending", || {
            got = self.call("result", json!({ "as": "human", "task": task }));
            !matches!(got["state"].as_str(), Some("running" | "queued" | "awaiting_approval") | None)
        });
        got
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// spec: api-error-turn.AC-001
// spec: api-error-turn.AC-002
#[test]
fn a_turn_that_ends_on_an_api_error_fails_the_task_and_the_worker_goes_on() {
    let d = Daemon::start();
    let w = d.worker();
    let failed = d.ended(&d.dispatch(&w, "API-FAIL please"));
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(failed.to_string().contains("API Error: Connection refused"), "{failed}");
    wait_for("the worker idle", || d.state(&w) == "idle");

    let next = d.ended(&d.dispatch(&w, "try again"));
    assert_eq!(next["state"], "done", "{next}");
    assert!(next.to_string().contains("did: try again"), "{next}");
}

// spec: api-error-turn.AC-003
#[test]
fn a_steer_waiting_when_the_turn_fails_goes_on_with_the_task() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.dispatch(&w, "SLOW-FAIL please");
    wait_for("the worker busy", || d.state(&w) == "busy");
    d.call(
        "steer",
        json!({ "as": "human", "task": task, "text": "go on instead" }),
    );
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert!(ended.to_string().contains("did: go on instead"), "{ended}");
}

impl Daemon {
    /// The prompts the stand-in TUI has taken.
    fn prompts(&self) -> String {
        std::fs::read_to_string(self.cwd.join("prompts")).unwrap_or_default()
    }

    /// Give `prompt` and wait until its turn has stopped with the background command running.
    fn waiting(&self, worker: &str, prompt: &str) -> String {
        let task = self.dispatch(worker, prompt);
        wait_for("the turn stopping", || self.prompts().contains(prompt));
        std::thread::sleep(Duration::from_millis(700));
        task
    }
}

// spec: background-turn.AC-001
#[test]
fn a_turn_that_stops_with_a_background_command_running_ends_when_it_has() {
    let d = Daemon::start();
    let w = d.worker();
    let ended = d.ended(&d.dispatch(&w, "BG-JOB run the suite"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "suite passed", "{ended}");
}

// spec: background-turn.AC-002
#[test]
fn the_background_wait_is_bounded() {
    let d = Daemon::start_with("background_wait_s = 1\n");
    let w = d.worker();
    let at = Instant::now();
    let ended = d.ended(&d.dispatch(&w, "BG-LONG run the suite"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "started the suite", "{ended}");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
}

// spec: background-turn.AC-003
#[test]
fn a_steer_while_waiting_on_a_background_command_is_typed_at_once() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.waiting(&w, "BG-LONG run the suite");
    d.call(
        "steer",
        json!({ "as": "human", "task": task, "text": "also check the logs" }),
    );
    wait_for("the steer typed", || d.prompts().contains("also check the logs"));
    let now = d.call("result", json!({ "as": "human", "task": task }));
    assert_eq!(now["state"], "running", "{now}");
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "suite passed", "{ended}");
}

// spec: background-turn.AC-004
#[test]
fn a_cancel_while_waiting_on_a_background_command_ends_the_task() {
    let d = Daemon::start();
    let w = d.worker();
    let at = Instant::now();
    let task = d.waiting(&w, "BG-LONG run the suite");
    d.call("cancel", json!({ "as": "human", "task": task }));
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
}

impl Daemon {
    /// The open approval requests of the human.
    fn open_requests(&self) -> Vec<String> {
        let open = self.call("approvals", json!({ "as": "human" }));
        let list = open.get("approvals").unwrap_or(&open);
        list.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| r["request_id"].as_str().or(r["request"].as_str()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

// spec: parallel-approval.AC-001
#[test]
fn an_approval_stays_open_while_a_parallel_call_ends() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.dispatch(&w, "PERM-PAR clean up");
    wait_for("the parallel call ending", || d.cwd.join("diff-done").exists());
    std::thread::sleep(Duration::from_millis(300));
    let open = d.open_requests();
    assert_eq!(open.len(), 1, "{open:?}");
    d.call(
        "approve",
        json!({ "as": "human", "request_id": open[0], "allow": true }),
    );
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "rm allowed", "{ended}");
}

// spec: parallel-approval.AC-002
#[test]
fn an_approval_answered_in_the_terminal_is_let_go_when_its_call_ends() {
    let d = Daemon::start();
    let w = d.worker();
    let ended = d.ended(&d.dispatch(&w, "PERM-ONE clean up"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "hook let go: ''", "{ended}");
    assert!(d.open_requests().is_empty());
}
