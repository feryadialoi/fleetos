//! Phase 3 done-check (DESIGN.md section 14): a real Opus supervisor (Claude Code with only the
//! fleetos tools) spawns a fast-tier worker of every kind, dispatches to each, approves one
//! permission request and cancels one task. The daemon's own task and event records are
//! checked afterwards; the supervisor's summary is not trusted.
//!
//!     FLEETOS_MATRIX_CONFIG=path/to/config.toml cargo test -p fleetos --test control -- --ignored --nocapture

mod common;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_adapters::{McpAttach, WakeRequest, build};
use fleetos_daemon::{Client, Paths};
use fleetos_proto::AgentKind;
use serde_json::{Value, json};

#[test]
#[ignore = "starts a real Claude worker and spends tokens"]
fn claude_worker_resumes_after_daemon_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("write config");
    let _guard = common::DaemonGuard::new(&home);
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe)).expect("start daemon");
    let client = Client::new(paths.clone());
    let spawned = rt.block_on(client.call("spawn", json!({"as":"human","kind":"claude","cwd":cwd,"model":"claude-haiku-5-5"}))).expect("spawn worker");
    let name = spawned["name"].as_str().expect("worker name").to_owned();

    // Claude creates its session on the first prompt, so establish context before restarting.
    let first = rt.block_on(client.call("dispatch", json!({"as":"human","worker":name,"prompt":"Remember the word plum. Reply only OK."}))).expect("dispatch fact");
    let first_task = first["task"].clone();
    let mut watched = rt.block_on(client.call("watch", json!({"task":first_task,"since":0,"timeout_s":50}))).expect("watch fact");
    while !matches!(watched["task"]["state"].as_str(), Some("done" | "failed" | "cancelled")) {
        watched = rt.block_on(client.call("watch", json!({"task":first_task,"since":watched["cursor"],"timeout_s":50}))).expect("watch fact completion");
    }
    assert_eq!(watched["task"]["state"], json!("done"), "{watched}");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = rt.block_on(client.call("status", json!({"worker":name}))).expect("worker status");
        if status[0]["session"].as_str().is_some() { break; }
        assert!(Instant::now() < deadline, "worker did not report a session: {status}");
        std::thread::sleep(Duration::from_millis(250));
    }

    common::stop_daemon(&home);
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe)).expect("restart daemon");
    let status = rt.block_on(client.call("status", json!({"worker":name}))).expect("restored worker status");
    assert_eq!(status[0]["name"], json!(name));
    assert!(status[0]["session"].as_str().is_some(), "{status}");
    let dispatched = rt.block_on(client.call("dispatch", json!({"as":"human","worker":name,"prompt":"What word did I ask you to remember? Reply with only that word."}))).expect("dispatch recall");
    let task = dispatched["task"].clone();
    let mut watched = rt.block_on(client.call("watch", json!({"task":task,"since":0,"timeout_s":50}))).expect("watch recall");
    while !matches!(watched["task"]["state"].as_str(), Some("done" | "failed" | "cancelled")) {
        watched = rt.block_on(client.call("watch", json!({"task":task,"since":watched["cursor"],"timeout_s":50}))).expect("watch recall completion");
    }
    assert_eq!(watched["task"]["state"], json!("done"), "{watched}");
    assert!(watched["task"]["result"].as_str().unwrap_or("").to_lowercase().contains("plum"), "{watched}");
    // The mid-test stop was the restart; the guard stops the daemon this test started last.
}

const PROMPT: &str = r#"You are testing FleetOS as a supervisor. Use only the fleetos tools; do not run shell commands yourself.

1. For each kind in this order: claude, codex, agy, opencode, pi: call fleetos_spawn with that kind and tier "fast". Note each worker name.
2. For each worker, call fleetos_dispatch with the prompt "Reply with exactly: <kind>-ok", using that worker's kind. Then call fleetos_watch on each task, passing the returned cursor as `since` on the next call, until you see its turn_ended event. Note the text.
3. Dispatch to the codex worker: "Use your shell tool to run exactly this command: touch supervised-approval ; then reply DONE." Watch it. When an approval_needed event arrives, check that its detail is that touch command, then call fleetos_approve with its request_id and allow true. Keep watching until turn_ended.
4. Dispatch to the claude worker: "Do not use any tools. Write a 3000-word essay about the history of rivers." Call fleetos_watch once with timeout_s 5, then call fleetos_cancel on that task, then watch until turn_ended.
5. Call fleetos_kill for every worker.
6. Finish with one line per step saying what happened."#;

fn run_supervisor(home: &Path, cwd: &Path, cfg: &toml::Table) -> (String, String) {
    let env = vec![("FLEETOS_HOME".to_owned(), home.display().to_string())];
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    let inv = build(&WakeRequest {
        kind: AgentKind::Claude,
        prompt: PROMPT,
        resume: None,
        new_session: None,
        model: Some("claude-opus-5-5"),
        effort: Some("high"),
        mcp: Some(McpAttach { exe, env: &env }),
    });
    let program = cfg
        .get("programs")
        .and_then(|p| p.get("claude"))
        .and_then(|p| p.as_str())
        .unwrap_or("claude")
        .to_owned();
    let mut child = Command::new(program)
        .args(&inv.args)
        .envs(env.iter().cloned())
        .current_dir(cwd)
        .env("PWD", cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn supervisor");
    let mut so = child.stdout.take().expect("stdout");
    let mut se = child.stderr.take().expect("stderr");
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = so.read_to_string(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(1500);
    while child.try_wait().expect("wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = child.wait();
    (out.join().unwrap_or_default(), err.join().unwrap_or_default())
}

#[test]
#[ignore = "runs real agent CLIs, including Opus, and spends tokens"]
fn opus_supervises_a_worker_of_every_kind() {
    let cfg_path = std::env::var("FLEETOS_MATRIX_CONFIG").expect("set FLEETOS_MATRIX_CONFIG");
    let cfg_text = std::fs::read_to_string(&cfg_path).expect("read config");
    let cfg: toml::Table = toml::from_str(&cfg_text).expect("parse config");
    let dir = tempfile::Builder::new()
        .prefix("cs")
        .tempdir_in(std::env::var("FLEETOS_MATRIX_DIR").unwrap_or_else(|_| "/tmp".into()))
        .expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), &cfg_text).expect("config");
    let _guard = common::DaemonGuard::new(&home);
    let cwd = dir.path().join("sup");
    std::fs::create_dir_all(&cwd).expect("cwd");

    let started = Instant::now();
    let (stdout, stderr) = run_supervisor(&home, &cwd, &cfg);
    eprintln!("supervisor finished in {}s", started.elapsed().as_secs());
    let summary = serde_json::from_str::<Value>(stdout.trim())
        .ok()
        .and_then(|v| v["result"].as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("stdout: {stdout} stderr: {stderr}"));
    eprintln!("supervisor says:\n{summary}\n");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let client = Client::new(Paths::new(&home));
    let tasks: Vec<Value> = rt
        .block_on(client.call("tasks", json!({ "limit": 100 })))
        .expect("tasks")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let events = |task: &Value| -> Vec<Value> {
        rt.block_on(client.call("watch", json!({ "task": task["id"], "since": 0, "timeout_s": 0 })))
            .ok()
            .and_then(|r| r["events"].as_array().cloned())
            .unwrap_or_default()
    };
    for t in &tasks {
        eprintln!(
            "task {} on {}: {} -> {:?}",
            t["id"].as_str().unwrap_or(""),
            t["worker"].as_str().unwrap_or(""),
            t["state"].as_str().unwrap_or(""),
            t["result"].as_str().unwrap_or("").chars().take(80).collect::<String>()
        );
    }

    let mut failures = Vec::new();
    let supervisor = tasks.first().and_then(|t| t["supervisor"].as_str()).unwrap_or("").to_owned();
    if !supervisor.starts_with("claude.sup.") {
        failures.push(format!("supervisor endpoint {supervisor:?}"));
    }
    for kind in AgentKind::ALL {
        let ok = tasks.iter().any(|t| {
            t["worker"].as_str().is_some_and(|w| w.starts_with(&format!("{kind}.sup.w")))
                && t["state"] == "done"
                && t["result"].as_str().is_some_and(|r| r.contains(&format!("{kind}-ok")))
        });
        if !ok {
            failures.push(format!("no done task with {kind}-ok from a {kind} worker"));
        }
    }
    let approved = tasks.iter().any(|t| {
        t["worker"].as_str().is_some_and(|w| w.starts_with("codex.sup.w"))
            && t["state"] == "done"
            && {
                let ev = events(t);
                ev.iter().any(|e| e["kind"] == "approval_needed")
                    && ev.iter().any(|e| {
                        e["kind"] == "approval_answered" && e["data"]["allow"] == json!(true) && e["data"]["by"] == json!(supervisor)
                    })
            }
    });
    if !approved || !cwd.join("supervised-approval").exists() {
        failures.push(format!(
            "codex approval: approved={approved}, file exists={}",
            cwd.join("supervised-approval").exists()
        ));
    }
    let cancelled = tasks.iter().any(|t| {
        t["worker"].as_str().is_some_and(|w| w.starts_with("claude.sup.w"))
            && t["state"] == "cancelled"
            && events(t).iter().any(|e| e["kind"] == "cancel_requested")
    });
    if !cancelled {
        failures.push("no cancelled claude task".into());
    }
    let status = rt.block_on(client.call("status", json!({}))).expect("status");
    let alive: Vec<_> = status
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["state"] != "exited")
        .map(|w| w["name"].clone())
        .collect();
    eprintln!("workers not exited at the end: {alive:?}");

    if !failures.is_empty() {
        eprintln!("kept {} for inspection", dir.keep().display());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
