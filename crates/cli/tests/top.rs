//! `fleetos console` (DESIGN.md section 9.8): one frame of the dashboard with `--once`. A real daemon
//! and two shell scripts that speak claude's and pi's protocols, no mocks.

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::Mcp;
use fleetos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

/// Runs a tool, asks to push, which the worktree policy holds, and waits.
const LEAD: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-opus-9-test"}'
say '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}'
say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
# Stays up, its stdout open, until the daemon ends it.
while read -r line; do :; done
"#;

/// Runs `make <its directory>`, then finishes one turn that used 1234 tokens.
const HELPER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
read -r prompt || exit 0
say '{"type":"tool_execution_start","toolCallId":"t1","toolName":"bash","args":{"command":"make '"${PWD##*/}"'"}}'
say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}],"usage":{"input":1000,"output":200,"cacheRead":30,"cacheWrite":4}}}'
say '{"type":"agent_settled","aborted":false}'
# Stays up, its stdout open, until the daemon ends it.
while read -r line; do :; done
"#;

const KEYS: &str = "↑↓ select · enter its work · A attach · a allow · d deny · c cancel · r reload · q quit";

fn top(home: &Path, columns: Option<&str>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
    cmd.env("FLEETOS_HOME", home)
        .env("TZ", "Asia/Kolkata")
        .env_remove("COLUMNS")
        .arg("console");
    if let Some(columns) = columns {
        cmd.env("COLUMNS", columns);
    }
    cmd
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn line_with<'a>(frame: &'a str, wanted: &str) -> &'a str {
    frame
        .lines()
        .find(|l| l.contains(wanted))
        .unwrap_or_else(|| panic!("no line with {wanted:?} in\n{frame}"))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn without_a_terminal_top_points_to_the_event_feed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = top(&dir.path().join("h"), None).output().expect("run");
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "");
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(stderr.contains("fleetos events"), "{stderr}");
}

#[test]
fn once_without_a_daemon_says_so_in_the_header_and_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let out = top(&home, None).arg("--once").output().expect("run");
    assert!(!out.status.success(), "{out:?}");
    let (stdout, _) = text(&out);
    line_with(&stdout, "· no daemon: ");
    line_with(&stdout, KEYS);
    assert!(!home.join("fleetosd.lock").exists(), "top starts no daemon");
}

#[test]
fn once_draws_the_workers_and_what_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);

    let script = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.display().to_string()
    };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\npi = \"{}\"\n",
            script("lead.sh", LEAD),
            script("helper.sh", HELPER),
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());
    let call = |method: &str, params: Value| {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };

    let spawn = |caller: &str, kind: &str| {
        call("spawn", json!({ "as": caller, "kind": kind, "cwd": cwd }))["name"]
            .as_str()
            .expect("worker name")
            .to_owned()
    };
    let lead = spawn("human", "claude");
    // A worker supervises another once its name is a live endpoint, which its own `fleetos mcp`
    // makes it. The script has none, so the test registers the name the same way.
    let presence = rt
        .block_on(Presence::register(
            &paths,
            json!({ "kind": "claude", "project": "proj", "name": lead }),
        ))
        .expect("register the lead");
    assert_eq!(presence.name, lead);
    let helper = spawn(&lead, "pi");

    let dispatch = |worker: &str, prompt: &str, policy: Option<&str>| {
        call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt, "policy": policy }),
        )["task"]
            .as_str()
            .expect("task id")
            .to_owned()
    };
    let task = dispatch(&lead, "Ship the release\nwith care", Some("worktree"));
    dispatch(&helper, "Write the notes", None);
    wait_for("the lead asking to push", || {
        call("approvals", json!({}))
            .as_array()
            .is_some_and(|a| !a.is_empty())
    });
    let asked = call("approvals", json!({}))[0]["full"].clone();
    assert!(
        asked
            .as_str()
            .is_some_and(|f| f.contains("git push origin main")),
        "the whole request comes with the approval: {asked}"
    );
    wait_for("the helper finishing", || {
        call("tasks", json!({}))
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["worker"] == json!(helper) && t["state"] == "done")
    });

    let out = top(&home, None).arg("--once").output().expect("run");
    assert!(out.status.success(), "{out:?}");
    let (frame, _) = text(&out);
    println!("{frame}");
    assert!(!frame.contains('\x1b'), "no color: {frame}");
    assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
    line_with(&frame, "FleetOS · ");
    line_with(&frame, " · 2 workers · 1 needs you");
    line_with(&frame, "▾ human");
    let above = line_with(&frame, &format!("  └─   {lead}"));
    assert!(above.contains("⏸ needs you"), "{above}");
    assert!(above.contains(" claude opus-9-test "), "{above}");
    assert!(
        above.contains("wants: Bash git push origin main"),
        "{above}"
    );
    // The helper is nested under the lead.
    let below = line_with(&frame, &format!("     └─   {helper}"));
    assert!(
        below.contains("✓ done") && below.contains(" pi haiku-5-5 "),
        "{below}"
    );
    assert!(frame.find(above) < frame.find(below), "{frame}");
    assert!(!frame.contains("with care"), "{frame}");
    let _ = task;
    assert_eq!(frame.lines().last(), Some(KEYS), "{frame}");

    let narrow = top(&home, Some("80")).arg("--once").output().expect("run");
    assert!(narrow.status.success(), "{narrow:?}");
    let (narrow, _) = text(&narrow);
    assert!(narrow.lines().all(|l| l.chars().count() <= 80), "{narrow}");
    line_with(&narrow, &lead);
    line_with(&narrow, &helper);
    line_with(&narrow, "⏸ needs you");

    // A second supervisor, an agent session in another project, with a worker of its own.
    let site = dir.path().join("site");
    std::fs::create_dir_all(&site).expect("create site");
    let boss = rt
        .block_on(Presence::register(
            &paths,
            json!({ "kind": "claude", "project": "site" }),
        ))
        .expect("register the second supervisor");
    let spawned = call(
        "spawn",
        json!({ "as": boss.name, "kind": "pi", "cwd": site }),
    );
    let other = spawned["name"].as_str().expect("worker name").to_owned();
    let params = json!({ "as": "human", "worker": other, "prompt": "Build the site", "check": "echo site is fine" });
    let built = call("dispatch", params)["task"]
        .as_str()
        .expect("task id")
        .to_owned();
    wait_for("the site being built", || {
        call("tasks", json!({}))
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"] == json!(built) && t["state"] == "done")
    });
    let focus = |name: &str| {
        let out = top(&home, None)
            .args(["--once", "--focus", name])
            .output()
            .expect("run");
        assert!(out.status.success(), "{name}: {out:?}");
        let (frame, _) = text(&out);
        assert!(!frame.contains('\x1b'), "no color: {frame}");
        assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
        frame
    };

    // Only the second supervisor and its worker, by its name, its worker or its project.
    for name in [boss.name.as_str(), other.as_str(), "site"] {
        let frame = focus(name);
        println!("{frame}");
        line_with(&frame, &format!("▾ {}", boss.name));
        let row = line_with(&frame, &format!("└─   {other}"));
        assert!(row.contains("✓ done"), "{row}");
        assert!(row.contains("check passed · echo site is fine"), "{row}");
        for hidden in [&lead, &helper, "git push"] {
            assert!(!frame.contains(hidden), "{hidden} in {name}:\n{frame}");
        }
    }

    // The first one: the lead, which waits, and the worker it spawned.
    let frame = focus(&lead);
    println!("{frame}");
    line_with(&frame, "▾ human");
    line_with(&frame, " · 2 workers · 1 needs you");
    assert!(
        frame.find(lead.as_str()) < frame.find(helper.as_str()),
        "{frame}"
    );
    for hidden in [other.as_str(), &boss.name] {
        assert!(!frame.contains(hidden), "{hidden} in\n{frame}");
    }

    let unknown = top(&home, None)
        .args(["--once", "--focus", "nobody"])
        .output()
        .expect("run");
    assert!(!unknown.status.success(), "{unknown:?}");
    let (stdout, stderr) = text(&unknown);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("no supervisor, worker or project named nobody"),
        "{stderr}"
    );
    call("kill", json!({ "as": "human", "worker": other }));
    drop(boss);

    // What the CLI reported is what the daemon names.
    let reported = |worker: &str| call("status", json!({ "worker": worker }))[0]["model"].clone();
    assert_eq!(reported(&lead), json!("claude-opus-9-test"));
    assert_eq!(reported(&helper), json!("opencode-go/claude-haiku-5-5"));
    // A restarted daemon starts both again; neither script has named a model this time.
    common::stop_daemon(&home);
    wait_for("the daemon stopping", || {
        rt.block_on(client.call("ping", json!(null))).is_err()
    });
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("restart daemon");
    assert_eq!(reported(&lead), json!("claude-opus-9-test"));
    assert_eq!(reported(&helper), json!("opencode-go/claude-haiku-5-5"));

    for name in [&helper, &lead] {
        call("kill", json!({ "as": "human", "worker": name }));
    }
    drop(presence);
}

#[test]
fn hook_model_shows_in_peers_and_top_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);

    let helper_path = dir.path().join("helper.sh");
    std::fs::write(&helper_path, HELPER).expect("write helper");
    std::fs::set_permissions(&helper_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod helper");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n[programs]\npi = \"{}\"\n",
            helper_path.display()
        ),
    )
    .expect("write config");

    // Start a real `fleetos mcp --kind claude` child so hooks launched by this test process share
    // its parent PID, just like a real Claude Code session.
    let mut supervisor = Mcp::start(&home, "claude", "home", &cwd);
    assert_eq!(
        supervisor.tool("fleetos_whoami", json!({}))["name"],
        json!("claude.home.1")
    );
    let spawned = supervisor.tool(
        "fleetos_spawn",
        json!({ "kind": "pi", "cwd": cwd.display().to_string() }),
    );
    let worker = spawned["worker"]
        .as_str()
        .or_else(|| spawned["name"].as_str())
        .expect("worker name")
        .to_owned();

    let peers_model = || -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("peers")
            .env("FLEETOS_HOME", &home)
            .output()
            .expect("fleetos peers");
        assert!(out.status.success(), "{out:?}");
        let list: Value = serde_json::from_slice(&out.stdout).expect("peers json");
        list.as_array()
            .expect("peers array")
            .iter()
            .find(|p| p["name"] == json!("claude.home.1"))
            .expect("claude.home.1 in peers")["model"]
            .clone()
    };

    // Before any hook reports a model, peers has none and `fleetos console --once` shows none.
    assert_eq!(peers_model(), Value::Null);
    let before = top(&home, None).arg("--once").output().expect("top before");
    assert!(before.status.success(), "{before:?}");
    let (before_frame, _) = text(&before);
    let sup_row = line_with(&before_frame, "▾ claude.home.1");
    assert!(!sup_row.contains(" · "), "{before_frame}");

    let run_hook = |args: &[&str], stdin_bytes: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("hook")
            .args(args)
            .env("FLEETOS_HOME", &home)
            .env_remove("FLEETOS_MANAGED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin_bytes)
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait hook");
        assert!(out.status.success(), "{out:?}");
    };

    // Real captured Claude transcript shape in a temp file.
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            r#"{"type":"session-owner","sessionId":"s1"}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5","stop_reason":"end_turn"}}"#,
            "\n",
            r#"{"type":"cost-state","sessionId":"s1"}"#,
            "\n",
        ),
    )
    .expect("write transcript");
    let hook_stdin = json!({
        "session_id": "s1",
        "transcript_path": transcript,
        "hook_event_name": "UserPromptSubmit",
    })
    .to_string();
    run_hook(&["--kind", "claude", "busy"], hook_stdin.as_bytes());
    assert_eq!(peers_model(), json!("claude-opus-5-5"));

    // A hook that cannot read a model sends none and leaves the stored model alone.
    run_hook(&["--kind", "claude", "busy"], b"");
    assert_eq!(peers_model(), json!("claude-opus-5-5"));

    let after = top(&home, None).arg("--once").output().expect("top after");
    assert!(after.status.success(), "{after:?}");
    let (frame, _) = text(&after);
    println!("{frame}");
    line_with(&frame, "▾ claude.home.1 · claude-opus-5-5");
    line_with(&frame, &format!("└─   {worker}"));

    let focused = top(&home, None)
        .args(["--once", "--focus", "claude.home.1"])
        .output()
        .expect("top focus");
    assert!(focused.status.success(), "{focused:?}");
    let (focus_frame, _) = text(&focused);
    line_with(&focus_frame, "▾ claude.home.1 · claude-opus-5-5");

    // Mid-session model switch updates on the next hook turn.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open transcript");
    writeln!(
        f,
        r#"{{"type":"assistant","message":{{"id":"msg_2","type":"message","role":"assistant","model":"claude-sonnet-5-5","stop_reason":"end_turn"}}}}"#
    )
    .expect("append switch");
    drop(f);
    run_hook(&["--kind", "claude", "busy"], hook_stdin.as_bytes());
    assert_eq!(peers_model(), json!("claude-sonnet-5-5"));
    let switched = top(&home, None).arg("--once").output().expect("top switch");
    assert!(switched.status.success(), "{switched:?}");
    let (switched_frame, _) = text(&switched);
    line_with(&switched_frame, "▾ claude.home.1 · claude-sonnet-5-5");

    // Explicit --model flag (as used by Pi and OpenCode extensions) also updates the endpoint.
    run_hook(
        &[
            "--kind",
            "pi",
            "busy",
            "--json",
            "--model",
            "opencode-go/claude-haiku-5-5",
        ],
        b"",
    );
    assert_eq!(peers_model(), json!("opencode-go/claude-haiku-5-5"));

    supervisor.tool("fleetos_kill", json!({ "worker": worker }));
    drop(supervisor);
}

/// Asks between agents that are no workers are counted in the header.
#[test]
fn asks_between_live_agents_are_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(
        home.join("config.toml"),
        "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n",
    )
    .expect("config");
    let _guard = common::DaemonGuard::new(&home);
    let mut asker = Mcp::start(&home, "pi", "p", dir.path());
    let mut answerer = Mcp::start(&home, "claude", "p", dir.path());
    asker.tool("fleetos_whoami", json!({}));
    answerer.tool("fleetos_whoami", json!({}));
    asker.tool(
        "fleetos_ask",
        json!({ "to": "claude.p.1", "text": "Review the parser\nsecond line" }),
    );
    let out = top(&home, Some("100")).arg("--once").output().expect("top");
    assert!(out.status.success(), "{out:?}");
    let (frame, _) = text(&out);
    line_with(&frame, " · 0 workers · 1 asks open");
}
