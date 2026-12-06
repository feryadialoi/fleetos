//! Telemetry (DESIGN.md section 16.4): what a real daemon measures, as `fleetos stats`, the
//! `fleetos_stats` tool and the `fleetos top` stats view report it. Real `fleetos mcp` endpoints and
//! shell scripts in place of the agent CLIs, no mocks. Only counts and the order of the
//! percentiles are checked, never how long anything took.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp};

/// A woken codex turn: it prints as `codex exec --json` does and ends.
const WOKEN: &str = r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"t1"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"woken answer"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":5}}'
"#;

/// A pi worker that serves any number of turns, each using 1234 tokens.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
while read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}],"usage":{"input":1000,"output":200,"cacheRead":30,"cacheWrite":4}}}'
      say '{"type":"agent_settled","aborted":false}' ;;
  esac
done
"#;

/// A claude worker that asks to run a command the worktree policy allows, and once that is
/// answered one it holds, and then waits.
const ASKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5"}'
say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"touch note"}}}'
read -r answer || exit 0
say '{"type":"control_request","request_id":"a2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
while read -r line; do :; done
"#;

/// A home whose codex is [`WOKEN`], whose agy cannot start, whose pi is [`WORKER`] and whose
/// claude is [`ASKER`], with room for two live workers.
struct Home {
    _dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    // Dropped before `_dir`, which holds the lock file it reads.
    guard: Option<DaemonGuard>,
}

impl Drop for Home {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Home {
    fn new() -> Home {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write script");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&path, mode).expect("chmod");
            path.display().to_string()
        };
        let config = format!(
            "[tiers]\nallow_default_model = true\n[limits]\nmax_workers = 2\n\n[programs]\ncodex = \"{}\"\nagy = \"/usr/bin/false\"\n\
             pi = \"{}\"\nclaude = \"{}\"\n",
            script("woken.sh", WOKEN),
            script("worker.sh", WORKER),
            script("asker.sh", ASKER),
        );
        std::fs::write(home.join("config.toml"), config).expect("write config");
        let guard = Some(DaemonGuard::new(&home));
        Home {
            _dir: dir,
            home,
            cwd,
            guard,
        }
    }

    /// Run `fleetos` as the human, whatever shell the tests run in.
    fn fleetos(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &self.home)
            .env("COLUMNS", "80")
            .env_remove("FLEETOS_WORKER")
            .output()
            .expect("run fleetos")
    }

    fn stats_json(&self) -> Value {
        let out = self.fleetos(&["stats", "--since", "1h", "--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).expect("stats as JSON")
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Both percentiles are there, and in order.
fn ordered(part: &Value, what: &str) {
    let (p50, p95) = (part["p50_ms"].as_i64(), part["p95_ms"].as_i64());
    let (Some(p50), Some(p95)) = (p50, p95) else {
        panic!("{what} has no percentiles: {part}");
    };
    assert!(0 <= p50 && p50 <= p95, "{what}: p50 {p50} and p95 {p95}");
}

fn has_line(text: &str, line: &str) {
    assert!(
        text.lines().any(|l| l.contains(line)),
        "no {line:?} in\n{text}"
    );
}

#[test]
fn asks_between_two_endpoints_are_counted_by_live_session_and_woken() {
    let h = Home::new();
    let mut a = Mcp::start(&h.home, "claude", "demo", &h.cwd);
    let mut b = Mcp::start(&h.home, "opencode", "demo", &h.cwd);

    // Three asks a live session answers, one a woken codex answers, one whose wake fails.
    for n in 0..3 {
        let question = format!("question {n}");
        let sent = a.tool(
            "fleetos_ask",
            json!({ "to": "opencode@demo", "text": question }),
        );
        let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 30 }));
        let ask = &inbox["messages"][0];
        assert_eq!(ask["text"], json!(question));
        b.tool(
            "fleetos_reply",
            json!({ "message_id": ask["id"], "text": "answer" }),
        );
        let back = a.tool(
            "fleetos_wait",
            json!({ "thread": sent["thread"], "timeout_s": 30 }),
        );
        assert_eq!(back["messages"][0]["text"], json!("answer"));
    }
    for (to, kind, text) in [
        ("codex@demo", "reply", "woken answer"),
        ("agy@demo", "error", "wake failed"),
    ] {
        let sent = a.tool("fleetos_ask", json!({ "to": to, "text": "are you there" }));
        assert_eq!(sent["woken"], json!(true), "{sent}");
        let back = common::wait_reply(&mut a, &sent["thread"], 2).expect("an answer");
        assert_eq!(back["kind"], json!(kind), "{back}");
        let said = back["text"].as_str().unwrap_or("");
        assert!(said.contains(text), "{back}");
    }
    // A tell is a message, and no ask.
    a.tool(
        "fleetos_send",
        json!({ "to": "opencode@demo", "text": "fyi" }),
    );

    let stats = b.tool("fleetos_stats", json!({ "since": "1h" }));
    let asks = &stats["asks"];
    let counts = |part: &Value| {
        ["count", "answered", "errors"].map(|key| part[key].as_u64().expect("a count"))
    };
    assert_eq!(counts(asks), [5, 4, 1], "{asks}");
    assert_eq!(counts(&asks["live"]), [3, 3, 0], "{asks}");
    assert_eq!(counts(&asks["woken"]), [2, 1, 1], "{asks}");
    assert_eq!(counts(&asks["remote"]), [0, 0, 0], "{asks}");
    ordered(asks, "asks");
    ordered(&asks["live"], "live asks");
    ordered(&asks["woken"], "woken asks");

    let wakes = &stats["wakes"];
    assert_eq!(wakes["count"], json!(2), "{wakes}");
    assert_eq!(wakes["failures"], json!(1), "{wakes}");
    ordered(wakes, "wakes");
    let codex = &wakes["by_kind"]["codex"];
    assert_eq!(
        (&codex["count"], &codex["failures"]),
        (&json!(1), &json!(0))
    );
    ordered(codex, "codex wakes");
    let agy = &wakes["by_kind"]["agy"];
    assert_eq!((&agy["count"], &agy["failures"]), (&json!(1), &json!(1)));
    // codex prints as it works, so its start to first output is measured; the agy that
    // printed nothing has none.
    assert!(wakes["cold_start_p50_ms"].as_i64().is_some(), "{wakes}");
    assert_eq!(stats["tasks"]["count"], json!(0));
    assert_eq!(stats["window_s"], json!(3600));
    // The woken codex reported its tokens: they are in all, by model and woken, and under no
    // supervisor. The agy that printed nothing reported none.
    let tokens = &stats["tokens"];
    // The tool's compact answer leaves out null fields: codex reports no cost.
    let woken = json!({ "tasks": 0, "wakes": 1, "input": 70, "output": 5, "cached": 30 });
    assert_eq!(tokens["woken"], woken, "{tokens}");
    let mut by_model = woken.clone();
    by_model["kind"] = json!("codex");
    by_model["model"] = json!("");
    assert_eq!(tokens["by_model"], json!([by_model]), "{tokens}");
    assert_eq!(tokens["by_supervisor"], json!([]), "{tokens}");
    assert_eq!((&tokens["wakes"], &tokens["input"]), (&json!(1), &json!(70)));

    // The tool answers one compact line; the CLI the same numbers, as JSON or to read.
    let call = json!({ "name": "fleetos_stats", "arguments": {} });
    let raw = a.request("tools/call", call);
    let line = raw["content"][0]["text"].as_str().expect("text");
    assert!(!line.contains('\n') && line.starts_with('{'), "{line}");
    // Sent once, as that text: no structuredContent (DESIGN.md section 16.8).
    assert!(raw.get("structuredContent").is_none(), "{raw}");
    let whole: Value = serde_json::from_str(line).expect("json");
    assert_eq!(whole["since"], json!("24h"));
    let from_cli = h.stats_json();
    for part in ["count", "answered", "errors", "live", "woken"] {
        let same = |v: &Value| v["asks"][part].clone();
        let (cli, tool) = (same(&from_cli), same(&stats));
        // The window moved on between the two calls, the asks in it did not.
        assert_eq!(cli, tool, "{part}");
    }
    let out = h.fleetos(&["stats", "--since", "1h"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("{text}");
    has_line(&text, "fleetos stats · last 1h · ");
    has_line(
        &text,
        "  all        5 asked ·     4 answered ·    1 errors · p50 ",
    );
    has_line(
        &text,
        "  live       3 asked ·     3 answered ·    0 errors · p50 ",
    );
    has_line(
        &text,
        "  woken      2 asked ·     1 answered ·    1 errors · p50 ",
    );
    has_line(&text, "  all           2 wakes ·    1 failed · p50 ");
    has_line(&text, "  codex         1 wakes ·    0 failed · p50 ");
    has_line(&text, "  cold start p50 ");
    has_line(&text, "  codex default                    70 in ·      5 out ·     30 cached ·      -");
    has_line(&text, "  woken turns                      70 in ·      5 out ·     30 cached ·      -");
    let bad = h.fleetos(&["stats", "--since", "soon"]);
    assert!(!bad.status.success(), "{bad:?}");
    let why = String::from_utf8_lossy(&bad.stderr).into_owned();
    assert!(
        why.contains("since must be a number and s, m, h or d"),
        "{why}"
    );

    // Each live ask has all its times, in the order they happened.
    let store = fleetos_store::Store::open(&Paths::new(&h.home).db()).expect("open the store");
    let epoch = time::OffsetDateTime::UNIX_EPOCH;
    let measured = store.metrics_since(epoch).expect("metrics");
    let is = |m: &fleetos_store::Metric, kind: &str| m.kind == "message" && m.data["kind"] == kind;
    let live: Vec<_> = measured
        .iter()
        .filter(|m| is(m, "ask") && m.data["woken"].is_null())
        .collect();
    assert_eq!(live.len(), 3);
    for ask in live {
        let time = |key: &str| ask.data[key].as_i64().expect("a time");
        let times = [ask.at, time("delivered"), time("read"), time("replied")];
        assert!(times.is_sorted(), "{ask:?}");
    }
    let tells = measured.iter().filter(|m| is(m, "tell")).count();
    assert_eq!(tells, 1);
    let replies = measured.iter().filter(|m| is(m, "reply")).count();
    assert_eq!(replies, 4);
}

/// A daemon client over a home, with the calls the script workers need.
struct Control<'a> {
    h: &'a Home,
    rt: tokio::runtime::Runtime,
    client: Client,
}

impl Control<'_> {
    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// The reason of a call that must be refused.
    fn refused(&self, method: &str, params: Value) -> String {
        match self.rt.block_on(self.client.call(method, params)) {
            Err(ClientError::Rpc(e)) => e.reason().unwrap_or("").to_owned(),
            other => panic!("{method} was not refused: {other:?}"),
        }
    }

    fn spawn(&self, caller: &str, kind: &str) -> String {
        let params = json!({ "as": caller, "kind": kind, "cwd": self.h.cwd });
        text(&self.call("spawn", params)["name"])
    }

    fn task(&self, id: &str) -> Value {
        self.call("tasks", json!({ "limit": 200 }))
            .as_array()
            .and_then(|tasks| tasks.iter().find(|t| t["id"] == json!(id)))
            .cloned()
            .expect("task")
    }

    fn until_task(&self, id: &str, state: &str) {
        wait_for(&format!("task {id} to be {state}"), || {
            self.task(id)["state"] == json!(state)
        });
    }

    /// The open request of `task` that is not `after`, once there is one.
    fn request(&self, task: &str, after: Option<&str>) -> String {
        let find = || {
            let open = self.call("approvals", json!({}));
            let found = open
                .as_array()?
                .iter()
                .find(|a| a["task"] == json!(task) && a["request_id"].as_str() != after)?;
            Some(text(&found["request_id"]))
        };
        wait_for(&format!("a request of {task}"), || find().is_some());
        find().expect("the request")
    }

    fn kill(&self, worker: &str) {
        self.call("kill", json!({ "as": "human", "worker": worker }));
        wait_for(&format!("{worker} to exit"), || {
            self.call("status", json!({ "worker": worker }))[0]["state"] == json!("exited")
        });
    }
}

fn text(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

#[test]
fn script_workers_tasks_approvals_tokens_and_refusals_are_counted() {
    let h = Home::new();
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    let paths = Paths::new(&h.home);
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let c = Control {
        h: &h,
        client: Client::new(paths.clone()),
        rt,
    };
    // An agent session, a supervisor that is no worker.
    let session =
        c.rt.block_on(Presence::register(
            &paths,
            json!({ "kind": "claude", "project": "home" }),
        ))
        .expect("register a session");
    let me = session.name.clone();

    // Tasks of a pi worker under the human: done with a check that passes, failed by a check
    // that fails, and done with no check.
    let pi = c.spawn("human", "pi");
    for (check, state) in [
        (Some("true"), "done"),
        (Some("false"), "failed"),
        (None, "done"),
    ] {
        let params = json!({ "as": "human", "worker": pi, "prompt": "work", "check": check });
        let task = text(&c.call("dispatch", params)["task"]);
        c.until_task(&task, state);
    }

    // Under the session, with the worktree policy: the first request is answered by the
    // policy, the second is held and the session denies it.
    let first = c.spawn(&me, "claude");
    // The machine is full with two live workers.
    let params = json!({ "as": "human", "kind": "pi", "cwd": h.cwd });
    assert_eq!(c.refused("spawn", params), "machine_limit");
    let params = json!({ "as": me, "worker": first, "prompt": "push", "policy": "worktree" });
    let denied_task = text(&c.call("dispatch", params)["task"]);
    let held = c.request(&denied_task, None);
    c.call(
        "approve",
        json!({ "as": me, "request_id": held, "allow": false, "note": "no" }),
    );
    // Its turn never ends: the kill fails the task.
    c.kill(&first);
    c.until_task(&denied_task, "failed");

    // Under the human, with no policy: the human allows the first request and leaves the
    // second one open.
    let second = c.spawn("human", "claude");
    let params = json!({ "as": "human", "worker": second, "prompt": "push", "approvals": "human" });
    let open_task = text(&c.call("dispatch", params)["task"]);
    let asked = c.request(&open_task, None);
    c.call(
        "approve",
        json!({ "as": "human", "request_id": asked, "allow": true }),
    );
    c.request(&open_task, Some(&asked));

    // A message over the hop limit is refused.
    let params = json!({ "as": me, "to": "opencode@home", "kind": "tell", "text": "x", "hops": 7 });
    assert_eq!(c.refused("send", params), "hop_limit");

    let stats = c.call("stats", json!({ "since": "1h" }));
    let tasks = &stats["tasks"];
    assert_eq!(tasks["count"], json!(5), "{tasks}");
    assert_eq!(
        tasks["by_outcome"],
        json!({ "done": 2, "failed": 2, "cancelled": 0, "open": 1 })
    );
    ordered(tasks, "tasks");
    assert!(tasks["queue_p50_ms"].as_i64().is_some(), "{tasks}");
    assert_eq!(
        (
            &tasks["checks"],
            &tasks["checks_passed"],
            &tasks["check_pass_rate"]
        ),
        (&json!(2), &json!(1), &json!(0.5))
    );
    assert!(tasks["check_p50_ms"].as_i64().is_some(), "{tasks}");

    let approvals = &stats["approvals"];
    let counted = [
        "automatic",
        "asked",
        "allowed",
        "denied",
        "open",
        "by_supervisor",
        "by_human",
    ]
    .map(|key| approvals[key].as_u64().expect("a count"));
    assert_eq!(counted, [1, 3, 1, 1, 1, 1, 1], "{approvals}");
    assert!(approvals["p50_ms"].as_i64().is_some(), "{approvals}");

    // Three turns of the pi worker, each 1000 in, 200 out and 34 cached, under the human.
    let tokens = &stats["tokens"];
    let used = |row: &Value| ["tasks", "input", "output", "cached"].map(|key| row[key].clone());
    assert_eq!(
        used(tokens),
        [3, 3000, 600, 102].map(Value::from),
        "{tokens}"
    );
    assert_eq!(tokens["cost_usd"], json!(null));
    let by_model = tokens["by_model"].as_array().expect("by model");
    assert_eq!(by_model.len(), 1, "{tokens}");
    assert_eq!(by_model[0]["kind"], json!("pi"));
    assert!(
        text(&by_model[0]["model"]).contains("claude-haiku-5-5"),
        "{tokens}"
    );
    assert_eq!(used(&by_model[0]), used(tokens));
    let by_supervisor = tokens["by_supervisor"].as_array().expect("by supervisor");
    assert_eq!(by_supervisor.len(), 1, "{tokens}");
    assert_eq!(by_supervisor[0]["supervisor"], json!("human"));

    assert_eq!(
        stats["refusals"],
        json!({
            "hop_limit": 1, "depth_limit": 0, "supervisor_limit": 0, "machine_limit": 1,
            "budget_exceeded": 0,
        })
    );
    assert_eq!(stats["asks"]["count"], json!(0));

    // The stats view of `fleetos top`, one frame at 80 columns.
    let out = h.fleetos(&["top", "--once", "--view", "stats"]);
    assert!(out.status.success(), "{out:?}");
    let frame = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("{frame}");
    assert!(frame.lines().all(|l| l.chars().count() <= 80), "{frame}");
    for title in [
        "╭─ asks · time from ask to reply ─",
        "╭─ wakes · time of the woken turn ─",
        "╭─ tasks · run time ─",
        "╭─ approvals ─",
        "╭─ tokens · by kind and model, and under each top supervisor ─",
        "╭─ refusals by limit ─",
    ] {
        has_line(&frame, title);
    }
    has_line(&frame, " last 1h ─╮");
    has_line(
        &frame,
        "│ 5 tasks · 2 done · 2 failed · 0 cancelled · 1 open",
    );
    has_line(&frame, "│ checks 2 · 1 passed (50%) · p50 ");
    has_line(
        &frame,
        "│ 1 automatic · 3 asked · 1 allowed · 1 denied · 1 open",
    );
    has_line(
        &frame,
        "│ answered by supervisor 1 · by human 1 · time to answer p50 ",
    );
    has_line(
        &frame,
        "│ all                            3.0k in ·    600 out ·    102 cached ·      -",
    );
    has_line(
        &frame,
        "│ under human                    3.0k in ·    600 out ·    102 cached ·      -",
    );
    has_line(
        &frame,
        "│ hop 1 · depth 0 · supervisor 0 · machine 1 · budget 0",
    );
    // The request left open still waits on its card.
    has_line(&frame, "wants to run");
    // The other views are as before, and `--view` picks them too.
    let tree = h.fleetos(&["top", "--once", "--view", "tree"]);
    let tree = String::from_utf8_lossy(&tree.stdout).into_owned();
    has_line(&tree, "tree · who supervises whom");
    assert!(!tree.contains("refusals by limit"), "{tree}");
    drop(session);
}
