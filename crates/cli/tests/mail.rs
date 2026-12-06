//! Supervisor mail (DESIGN.md section 9.6): the daemon puts a `tell` in the supervisor's inbox
//! when a task ends, a worker asks for approval or a worker exits. The supervisor is a real
//! `fleetos mcp` process.
//!
//!     cargo test -p fleetos --test mail -- --ignored --nocapture

mod common;

use common::{DaemonGuard, Mcp, wait_reply};
use serde_json::{Value, json};

fn supervisor(dir: &std::path::Path, config: &str) -> (std::path::PathBuf, Mcp) {
    let home = dir.join("c");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::write(home.join("config.toml"), config).expect("config");
    let sup = Mcp::start(&home, "claude", "demo", dir);
    (home, sup)
}

/// The next mail on `thread`, checked to be a tell from `worker`; returns its text.
fn mail(sup: &mut Mcp, thread: &Value, worker: &str) -> String {
    let m = wait_reply(sup, thread, 6).expect("supervisor mail");
    eprintln!("mail: {m}");
    assert_eq!(m["kind"], json!("tell"), "{m}");
    assert_eq!(m["from"], json!(worker), "{m}");
    assert_eq!(m["thread"], *thread, "{m}");
    m["text"].as_str().expect("text").to_owned()
}

#[test]
fn a_worker_exit_is_mailed_to_its_supervisor() {
    let dir = tempfile::tempdir().expect("tempdir");
    // `false` ignores its arguments and exits 1 at once: a worker that dies on start.
    let (home, mut sup) = supervisor(
        dir.path(),
        "[wake]\nenabled = false\n[programs]\nclaude = \"/usr/bin/false\"\n",
    );
    let _guard = DaemonGuard::new(&home);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();

    let got = sup.tool("fleetos_wait", json!({ "timeout_s": 20 }));
    let m = &got["messages"][0];
    assert_eq!(m["kind"], json!("tell"), "{got}");
    assert_eq!(m["from"], json!(worker), "{got}");
    let text = m["text"].as_str().expect("text");
    assert!(
        text.starts_with(&format!("worker {worker}: exited\nexit code 1")),
        "{text}"
    );
}

#[test]
#[ignore = "runs a real claude CLI on the fast tier and spends tokens"]
fn task_mail_arrives_on_the_task_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (home, mut sup) = supervisor(dir.path(), "[wake]\nenabled = false\n");
    let _guard = DaemonGuard::new(&home);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude", "tier": "fast" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    let dispatch = |sup: &mut Mcp, prompt: &str| {
        sup.tool(
            "fleetos_dispatch",
            json!({ "worker": worker, "prompt": prompt }),
        )["task"]
            .clone()
    };
    let first_line = |task: &Value, state: &str| {
        format!("task {} on {worker}: {state}\n", task.as_str().expect("id"))
    };

    // A task that ends, with a second one cancelled while still queued behind it.
    let done = dispatch(
        &mut sup,
        "Do not use any tools. Reply with exactly: mail-ok",
    );
    let queued = dispatch(&mut sup, "Reply with exactly: never");
    sup.tool("fleetos_cancel", json!({ "task": queued }));
    let text = mail(&mut sup, &queued, &worker);
    assert!(
        text.starts_with(&first_line(&queued, "cancelled")),
        "{text}"
    );
    let text = mail(&mut sup, &done, &worker);
    assert!(text.starts_with(&first_line(&done, "done")), "{text}");
    assert!(text.contains("mail-ok"), "{text}");

    // An approval request, answered with the request_id from the mail.
    let gated = dispatch(
        &mut sup,
        "Use your Bash tool to run exactly this command: touch mail-approval ; then reply DONE.",
    );
    let text = mail(&mut sup, &gated, &worker);
    assert!(
        text.starts_with(&first_line(&gated, "needs approval")),
        "{text}"
    );
    assert!(
        text.contains("touch mail-approval") && text.contains("fleetos_approve"),
        "{text}"
    );
    let request_id = text
        .lines()
        .find_map(|l| l.strip_prefix("request_id: "))
        .expect("request_id line");
    sup.tool(
        "fleetos_approve",
        json!({ "request_id": request_id, "allow": true }),
    );
    let text = mail(&mut sup, &gated, &worker);
    assert!(text.starts_with(&first_line(&gated, "done")), "{text}");
    assert!(dir.path().join("mail-approval").exists());

    // A worker killed mid-task: the task fails on its thread and the exit is mailed too.
    let orphan = dispatch(
        &mut sup,
        "Do not use any tools. Write a 3000-word essay about the history of rivers.",
    );
    sup.tool("fleetos_kill", json!({ "worker": worker }));
    let text = mail(&mut sup, &orphan, &worker);
    assert!(text.starts_with(&first_line(&orphan, "failed")), "{text}");
    let got = sup.tool("fleetos_wait", json!({ "timeout_s": 20 }));
    let text = got["messages"][0]["text"].as_str().expect("exit mail");
    assert!(
        text.starts_with(&format!("worker {worker}: exited\n")),
        "{text}"
    );
}

/// A final text over the mail cap is cut in the mail, with a pointer; the task keeps all of it.
/// The worker is a script that speaks Claude's stream-json: it answers the `initialize`
/// request, ends every turn with 6000 characters, and stays up until its stdin closes.
#[test]
fn a_long_final_text_is_cut_in_the_mail_and_whole_in_the_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let worker_cli = dir.path().join("long.sh");
    common::write_script(
        &worker_cli,
        r#"#!/bin/sh
long=$(head -c 6000 /dev/zero | tr '\0' 'x')
while IFS= read -r line; do
  case "$line" in
    *fleetos-init*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init","response":{}}}' ;;
    *'"type":"user"'*) echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$long\"}" ;;
  esac
done
"#,
    );
    let (home, mut sup) = supervisor(
        dir.path(),
        &format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            worker_cli.display()
        ),
    );
    let _guard = DaemonGuard::new(&home);
    let worker = sup.tool("fleetos_spawn", json!({ "kind": "claude" }))["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    let task = sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "write a lot" }),
    )["task"]
        .clone();
    let id = task.as_str().expect("task id");

    let text = mail(&mut sup, &task, &worker);
    assert_eq!(text.chars().count(), 2000, "{text}");
    assert!(
        text.starts_with(&format!("task {id} on {worker}: done\nxxx")),
        "{text}"
    );
    // The body only: the worker's name comes from a random temp dir and may hold an x.
    let body = text.split_once('\n').map_or("", |(_, b)| b);
    let kept = body.matches('x').count();
    assert!(
        text.ends_with(&format!(
            "x\n(cut, {} more characters: fleetos_result {id})",
            6000 - kept
        )),
        "{text}"
    );

    // The pointer holds: fleetos_result has the whole final text.
    let got = sup.tool("fleetos_result", json!({ "task": task }));
    assert_eq!(got["result"], json!("x".repeat(6000)));
    assert_eq!(got["state"], json!("done"), "{got}");
    sup.tool("fleetos_kill", json!({ "worker": worker }));
}

/// `fleetos_wait` with `any` returns one message at a time, oldest first, whatever its thread,
/// and says how many more wait; thread or all with it is an error.
#[test]
fn wait_any_returns_the_oldest_message_on_any_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (home, mut sup) = supervisor(dir.path(), "[wake]\nenabled = false\n");
    let _guard = DaemonGuard::new(&home);
    let mut worker = Mcp::start(&home, "pi", "w", dir.path());
    sup.tool("fleetos_whoami", json!({}));
    let to = "claude.demo.1";

    // Nothing yet: times out pending.
    let none = sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 0 }));
    assert_eq!(none["pending"], json!(true), "{none}");
    assert!(none.get("more").is_none(), "{none}");

    for text in ["first", "second", "third"] {
        worker.tool("fleetos_send", json!({ "to": to, "text": text }));
    }

    let one = sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 5 }));
    assert_eq!(
        one["messages"].as_array().expect("messages").len(),
        1,
        "{one}"
    );
    assert_eq!(one["messages"][0]["text"], json!("first"), "{one}");
    assert!(one["messages"][0]["thread"].is_string(), "{one}");
    assert_eq!(one["more"], json!(2), "{one}");

    let two = sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 5 }));
    assert_eq!(two["messages"][0]["text"], json!("second"), "{two}");
    assert_ne!(
        two["messages"][0]["thread"], one["messages"][0]["thread"],
        "{two}"
    );
    assert_eq!(two["more"], json!(1), "{two}");

    let three = sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 5 }));
    assert_ne!(
        three["messages"][0]["thread"], two["messages"][0]["thread"],
        "{three}"
    );
    assert!(three.get("more").is_none(), "{three}");

    // A wait on a thread takes only that thread's mail, with no `more`; mail on other threads
    // stays unread for the inbox.
    worker.tool("fleetos_send", json!({ "to": to, "text": "d" }));
    worker.tool("fleetos_send", json!({ "to": to, "text": "e" }));
    let d = sup.tool("fleetos_wait", json!({ "any": true, "timeout_s": 5 }));
    let thread = d["messages"][0]["thread"].clone();
    assert_eq!(d["more"], json!(1), "{d}");
    let got = sup.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 0 }));
    assert_eq!(got["pending"], json!(true), "{got}");
    assert!(got.get("more").is_none(), "{got}");
    let inbox = sup.tool("fleetos_inbox", json!({}));
    assert_eq!(inbox["messages"][0]["text"], json!("e"), "{inbox}");

    // any with thread or all is invalid.
    for args in [
        json!({ "any": true, "thread": thread }),
        json!({ "any": true, "all": true }),
    ] {
        let r = sup.request(
            "tools/call",
            json!({ "name": "fleetos_wait", "arguments": args }),
        );
        assert_eq!(r["isError"], json!(true), "{r}");
        assert!(r.to_string().contains("any cannot be combined"), "{r}");
    }
}
