//! `fleetos hook` against a real daemon and real `fleetos mcp` processes (DESIGN.md section 8).
//!
//! This test process plays the agent: `claude` is its direct child, like the MCP server an
//! agent starts, and every `fleetos hook` it runs is too. `pi` runs under a shell, so it shares
//! only a farther ancestor with those hooks and must never be the endpoint they find.

mod common;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use serde_json::{Value, json};

fn hook_cmd(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fleetos"));
    c.arg("hook")
        .args(args)
        .env("FLEETOS_HOME", home)
        .env_remove("FLEETOS_MANAGED")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn hook(home: &Path, args: &[&str]) -> Output {
    hook_cmd(home, args).output().expect("run fleetos hook")
}

/// Start an idle watch and give it time to arm.
fn arm(home: &Path, args: &[&str]) -> Child {
    let child = hook_cmd(home, args).spawn().expect("spawn fleetos hook");
    std::thread::sleep(Duration::from_millis(1500));
    child
}

/// Wait for a background hook to exit.
fn finish(mut child: Child, secs: u64) -> Output {
    let end = Instant::now() + Duration::from_secs(secs);
    while child.try_wait().expect("try_wait").is_none() {
        assert!(Instant::now() < end, "hook still running after {secs}s");
        std::thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().expect("hook output")
}

fn out(o: &Output) -> (Option<i32>, String, String) {
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn ask(from: &mut Mcp, to: &str, text: &str) -> Value {
    from.tool("fleetos_ask", json!({ "to": to, "text": text }))
}

#[test]
fn hooks_hand_each_session_its_mail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);

    let mut a = Mcp::start(&home, "claude", "p", dir.path());
    let mut b = Mcp::start_under_shell(&home, "pi", "q", dir.path());
    assert_eq!(
        a.tool("fleetos_whoami", json!({}))["name"],
        json!("claude.p.1")
    );
    assert_eq!(b.tool("fleetos_whoami", json!({}))["name"], json!("pi.q.1"));

    // No mail: a hook prints nothing and lets the turn go on.
    assert_eq!(
        out(&hook(&home, &["--kind", "claude", "busy"])),
        (Some(0), String::new(), String::new())
    );

    // busy: the mail comes on stdout for Claude to add to the prompt, and is read once.
    let t = ask(&mut b, "claude.p.1", "name a prime");
    let (code, stdout, _) = out(&hook(&home, &["--kind", "claude", "busy"]));
    assert_eq!(code, Some(0));
    assert!(
        stdout.starts_with("FleetOS mail. A message from another agent"),
        "{stdout}"
    );
    assert!(stdout.contains("Question from pi.q.1. Answer expected"), "{stdout}");
    assert!(stdout.contains("name a prime"), "{stdout}");
    let inbox = a.tool("fleetos_inbox", json!({}));
    assert_eq!(inbox, json!({ "pending": true }), "{inbox}");

    // The ask the hook handed over is answered with fleetos_reply, as the text says.
    let id = stdout
        .split("message_id ")
        .nth(1)
        .and_then(|s| s.lines().next())
        .expect("message id in the text");
    a.tool("fleetos_reply", json!({ "message_id": id, "text": "7" }));
    let back = b.tool(
        "fleetos_wait",
        json!({ "thread": t["thread"], "timeout_s": 10 }),
    );
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");

    // idle: Claude's asyncRewake hook waits, then wakes the session with exit 2 and stderr.
    let watch = arm(&home, &["--kind", "claude", "idle"]);
    ask(&mut b, "claude@p", "still there?");
    let (code, stdout, stderr) = out(&finish(watch, 10));
    assert_eq!(code, Some(2), "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("still there?"), "{stderr}");

    // A newer idle watch supersedes an older one, and busy ends the newest. Neither takes the
    // mail that arrives after.
    let old = arm(&home, &["--kind", "claude", "idle"]);
    let new = arm(&home, &["--kind", "claude", "idle"]);
    assert_eq!(
        out(&finish(old, 5)),
        (Some(0), String::new(), String::new())
    );
    assert_eq!(out(&hook(&home, &["--kind", "claude", "busy"])).0, Some(0));
    assert_eq!(
        out(&finish(new, 5)),
        (Some(0), String::new(), String::new())
    );
    ask(&mut b, "claude.p.1", "after busy");
    let inbox = a.tool("fleetos_inbox", json!({}));
    assert_eq!(inbox["messages"][0]["text"], json!("after busy"), "{inbox}");

    // codex and agy read JSON that keeps the turn going.
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "codex", "stop"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["decision"], json!("block"));
    assert!(
        v["reason"]
            .as_str()
            .is_some_and(|r| r.contains("Question from pi.q.1")),
        "{v}"
    );
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "codex", "busy"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"],
        json!("UserPromptSubmit")
    );
    assert!(
        v["hookSpecificOutput"]["additionalContext"].is_string(),
        "{v}"
    );
    ask(&mut b, "claude.p.1", "x");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "agy", "stop"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["decision"], json!("continue"));

    // --json, for the pi and opencode extensions: the daemon's answer plus the text.
    ask(&mut b, "claude.p.1", "for json");
    let (_, stdout, _) = out(&hook(&home, &["--kind", "pi", "busy", "--json"]));
    let v: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(v["endpoint"], json!("claude.p.1"));
    assert_eq!(v["messages"][0]["body"]["text"], json!("for json"), "{v}");
    assert!(v["text"].as_str().is_some_and(|t| t.contains("for json")));

    // Inside a woken turn or worker (FLEETOS_MANAGED) the hook stays out of the way.
    ask(&mut b, "claude.p.1", "managed");
    let o = hook_cmd(&home, &["--kind", "claude", "busy"])
        .env("FLEETOS_MANAGED", "1")
        .output()
        .expect("hook");
    assert_eq!(out(&o), (Some(0), String::new(), String::new()));
    let inbox = a.tool("fleetos_inbox", json!({}));
    assert_eq!(inbox["messages"][0]["text"], json!("managed"), "{inbox}");

    // The session goes away: its watch ends.
    let watch = arm(&home, &["--kind", "claude", "idle"]);
    drop(a);
    assert_eq!(
        out(&finish(watch, 5)),
        (Some(0), String::new(), String::new())
    );

    drop(b);
}

/// A nudge cuts a long message and points at `fleetos_inbox`, which then returns it whole, once.
#[test]
fn a_nudge_cuts_a_long_message_and_the_inbox_has_it_whole() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "p", dir.path());
    let mut b = Mcp::start_under_shell(&home, "pi", "q", dir.path());
    a.tool("fleetos_whoami", json!({}));

    let long = "#".repeat(5000);
    b.tool("fleetos_send", json!({ "to": "claude.p.1", "text": long }));
    b.tool("fleetos_send", json!({ "to": "claude.p.1", "text": "short one" }));
    let (code, stdout, _) = out(&hook(&home, &["--kind", "claude", "busy"]));
    assert_eq!(code, Some(0));
    assert_eq!(stdout.matches("Message from pi.q.1.").count(), 2, "{stdout}");
    let kept = stdout.matches('#').count();
    assert!(kept > 1900 && kept < 2000, "{kept}");
    let note = format!("#\n(cut, {} more characters: fleetos_inbox)\n", 5000 - kept);
    assert!(stdout.contains(&note), "{stdout}");
    assert!(stdout.contains("No answer needed.\nshort one\n"), "{stdout}");

    // The pointer holds: the cut message is in the inbox whole, the short one is not repeated.
    let inbox = a.tool("fleetos_inbox", json!({}));
    let msgs = inbox["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 1, "{inbox}");
    assert_eq!(msgs[0]["text"], json!(long));
    assert_eq!(a.tool("fleetos_inbox", json!({})), json!({ "pending": true }));
    // And a later nudge has nothing to say about it.
    assert_eq!(
        out(&hook(&home, &["--kind", "claude", "busy"])),
        (Some(0), String::new(), String::new())
    );
}

#[test]
fn hook_without_a_daemon_is_silent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let started = Instant::now();
    let o = hook(dir.path(), &["--kind", "codex", "stop"]);
    assert_eq!(out(&o), (Some(0), String::new(), String::new()));
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// An agy cannot wake itself while idle, so an ask to it types a nudge into its Rex pane: once
/// per idle period, and never while a turn runs (agy's PreInvocation hook sends `active`).
#[test]
fn an_ask_to_an_idle_agy_nudges_its_pane_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);

    // A stand-in rex that records each call, one line per call.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let calls = dir.path().join("rex-calls");
    write_script(
        &bin.join("rex"),
        &format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho \"server=$REX_SERVER\" >> '{}'\n",
            calls.display(),
            calls.display()
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    // The first fleetos mcp starts fleetosd, which inherits this PATH.
    let mut a = Mcp::start_with_env(
        &home,
        "agy",
        "p",
        dir.path(),
        &[
            ("PATH", &path),
            ("REX_BLOCK", "block:7"),
            ("REX_SERVER", "unix:///x.sock"),
        ],
    );
    let mut b = Mcp::start_under_shell(&home, "claude", "q", dir.path());
    assert_eq!(a.tool("fleetos_whoami", json!({}))["name"], json!("agy.p.1"));
    b.tool("fleetos_whoami", json!({}));

    let read = || std::fs::read_to_string(&calls).unwrap_or_default();
    let wait_lines = |n: usize| {
        let end = Instant::now() + Duration::from_secs(5);
        while read().lines().count() < n {
            assert!(Instant::now() < end, "expected {n} nudges, got: {}", read());
            std::thread::sleep(Duration::from_millis(50));
        }
        // Room for a wrong extra one to show up.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(read().lines().count(), n, "{}", read());
    };

    // Idle since it registered: the first ask types the line and Enter into block:7.
    ask(&mut b, "agy.p.1", "one");
    wait_lines(1);
    let first = read();
    assert!(
        first.starts_with("send|-b|block:7|You have a FleetOS message. Call fleetos_inbox"),
        "{first}"
    );
    assert!(first.contains("fleetos_reply.\r|"), "{first}");
    assert!(first.contains("server=unix:///x.sock"), "{first}");

    // Still the same idle period: no second nudge.
    ask(&mut b, "agy.p.1", "two");
    wait_lines(1);

    // A turn runs: active prints {} for agy and marks it busy, so an ask types nothing.
    let (code, stdout, _) = out(&hook(&home, &["--kind", "agy", "active"]));
    assert_eq!((code, stdout.trim()), (Some(0), "{}"));
    ask(&mut b, "agy.p.1", "three");
    wait_lines(1);

    // A stop that hands over mail keeps the turn going; one with none ends it.
    let (_, stdout, _) = out(&hook(&home, &["--kind", "agy", "stop"]));
    assert!(stdout.contains("\"continue\""), "{stdout}");
    ask(&mut b, "agy.p.1", "four");
    wait_lines(1);
    out(&hook(&home, &["--kind", "agy", "stop"]));
    let (_, stdout, _) = out(&hook(&home, &["--kind", "agy", "stop"]));
    assert_eq!(stdout, "");

    // Idle again: the next ask nudges once more.
    ask(&mut b, "agy.p.1", "five");
    wait_lines(2);

    // A Claude session wakes itself and is never typed into, pane or not.
    let mut c = Mcp::start_with_env(
        &home,
        "claude",
        "r",
        dir.path(),
        &[("REX_BLOCK", "block:9")],
    );
    c.tool("fleetos_whoami", json!({}));
    ask(&mut b, "claude.r.1", "hi");
    wait_lines(2);

    drop((a, b, c));
}
