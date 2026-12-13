//! Two real `fleetos mcp` processes talk MCP over stdio; the first one starts the real daemon.

mod common;

use common::{DaemonGuard, Mcp};
use serde_json::json;

#[test]
fn two_mcp_servers_ask_and_reply() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    // Live delivery only: never wake a real agent from this test.
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "demo", dir.path());
    let mut b = Mcp::start(&home, "codex", "demo", dir.path());

    let tools = a.request("tools/list", json!({}));
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for t in [
        "fleetos_whoami",
        "fleetos_peers",
        "fleetos_send",
        "fleetos_ask",
        "fleetos_wait",
        "fleetos_inbox",
        "fleetos_reply",
    ] {
        assert!(names.contains(&t), "missing {t}");
    }

    assert_eq!(
        a.tool("fleetos_whoami", json!({}))["name"],
        json!("claude.demo.1")
    );
    assert_eq!(
        b.tool("fleetos_whoami", json!({}))["name"],
        json!("codex.demo.1")
    );
    // A list comes back as a list: the result is JSON text, sent once.
    let peers = a.tool("fleetos_peers", json!({}));
    assert_eq!(peers.as_array().map(Vec::len), Some(2), "{peers}");

    let sent = a.tool(
        "fleetos_ask",
        json!({ "to": "codex@demo", "text": "name a prime", "tier": "fast" }),
    );
    let thread = sent["thread"].clone();

    let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 10 }));
    let ask = &inbox["messages"][0];
    assert_eq!(ask["text"], json!("name a prime"));
    assert_eq!(ask["from"], json!("claude.demo.1"));

    b.tool(
        "fleetos_reply",
        json!({ "message_id": ask["id"], "text": "7" }),
    );
    let back = a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 10 }));
    assert_eq!(back["messages"][0]["text"], json!("7"));
    assert_eq!(back["messages"][0]["from"], json!("codex.demo.1"));

    drop(a);
    drop(b);
    // The first MCP server started the daemon, which outlives it; the guard stops it.
}

/// `fleetos_ask` with `wait_s` is ask and wait in one call: it returns the reply, or
/// `pending` with the thread when nothing came in time.
#[test]
fn ask_with_wait_s_returns_the_reply_in_the_same_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "demo", dir.path());
    let mut b = Mcp::start(&home, "codex", "demo", dir.path());
    b.tool("fleetos_whoami", json!({}));

    // B answers while A's one call is still open; each side blocks until the other has acted.
    let back = std::thread::scope(|s| {
        let asking = s.spawn(|| {
            a.tool(
                "fleetos_ask",
                json!({ "to": "codex@demo", "text": "name a prime", "wait_s": 50 }),
            )
        });
        let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 50 }));
        let ask = &inbox["messages"][0];
        assert_eq!(ask["text"], json!("name a prime"), "{inbox}");
        b.tool("fleetos_reply", json!({ "message_id": ask["id"], "text": "7" }));
        asking.join().expect("asking thread")
    });
    assert_eq!(back["messages"][0]["text"], json!("7"), "{back}");
    assert_eq!(back["messages"][0]["kind"], json!("reply"), "{back}");
    assert_eq!(back["messages"][0]["thread"], back["thread"], "{back}");
    assert_ne!(back["pending"], json!(true), "{back}");

    // Nobody answers within wait_s: pending, with the thread to wait on later.
    let sent = a.tool(
        "fleetos_ask",
        json!({ "to": "codex@demo", "text": "and another", "wait_s": 1 }),
    );
    assert_eq!(sent["pending"], json!(true), "{sent}");
    let thread = sent["thread"].clone();
    assert!(thread.is_string(), "{sent}");
    let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 50 }));
    b.tool(
        "fleetos_reply",
        json!({ "message_id": inbox["messages"][0]["id"], "text": "11" }),
    );
    let later = a.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
    assert_eq!(later["messages"][0]["text"], json!("11"), "{later}");
}

/// `fleetos_run` (DESIGN.md 16.34): a script asks another agent as its caller and waits for
/// the reply; the caller hears the script's end as mail on thread = the run id.
#[test]
fn a_script_asks_as_its_caller_and_its_end_comes_as_mail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), "[wake]\nenabled = false\n").expect("config");
    let _guard = DaemonGuard::new(&home);
    let mut a = Mcp::start(&home, "claude", "demo", dir.path());
    let mut b = Mcp::start(&home, "codex", "demo", dir.path());
    a.tool("fleetos_whoami", json!({}));
    b.tool("fleetos_whoami", json!({}));

    let code = "const r = await fleetos.ask({ to: 'codex@demo', text: 'name a prime', wait_s: 20 });\n\
                console.log('asked');\n\
                return { said: r.messages.map(m => m.body.text), from: r.messages[0].from };";
    let started = a.tool("fleetos_run", json!({ "code": code }));
    let run = started["run"].as_str().expect("run id").to_owned();
    assert_eq!(started["state"], json!("running"), "{started}");

    let inbox = b.tool("fleetos_wait", json!({ "timeout_s": 10 }));
    let ask = &inbox["messages"][0];
    assert_eq!(ask["from"], json!("claude.demo.1"), "the script asks as its caller");
    b.tool("fleetos_reply", json!({ "message_id": ask["id"], "text": "7" }));

    let end = a.tool("fleetos_wait", json!({ "thread": run, "timeout_s": 20 }));
    let text = end["messages"][0]["text"].as_str().expect("end mail");
    assert!(text.starts_with(&format!("script {run} done: ")), "{text}");
    assert!(text.contains(r#""said":["7"]"#), "{text}");
}
