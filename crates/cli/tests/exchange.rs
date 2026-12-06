//! The FleetOS protocol on the message plane (DESIGN.md section 5): ask state, progress,
//! follow-ups, reply status, refs, fan-out, structured answers and deadlines.
//!
//! The daemon and every `fleetos mcp` are real. A woken agent is a script set through
//! `[programs]` that answers in the headless output of its CLI; a script that must hold its
//! turn waits for a gate file the test creates, so every check is on a state the test caused,
//! never on how long something took.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp, write_script};
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

/// A headless `claude -p`: waits for the gate file named after `gate:` in its prompt (if any),
/// then answers with the text after `answer:` (or `done`) in claude's `-p` JSON.
const CLAUDE: &str = r#"#!/bin/sh
prompt="$*"
gate=$(printf '%s' "$prompt" | sed -n 's/.*gate:\([a-z0-9]*\).*/\1/p' | head -1)
case "$prompt" in *fail-now*) echo "no such model" >&2; exit 1 ;; esac
if [ -n "$gate" ]; then
  echo $$ > "$DIR/pid-$gate"
  until [ -e "$DIR/$gate" ]; do sleep 0.05; done
fi
answer=$(printf '%s' "$prompt" | sed -n 's/.*answer:\([^ ]*\).*/\1/p' | head -1)
[ -n "$answer" ] || answer=done
case "$prompt" in *"- commit abc123"*) answer=saw-ref ;; esac
# Told to answer as JSON of that shape: the JSON, escaped for the result string.
case "$prompt" in *"as a JSON value, shaped like {ok: bool}"*) answer='Done.\n```json\n{\"ok\":true}\n```' ;; esac
case "$prompt" in *show-resume*)
  answer="resume=$(printf '%s' "$prompt" | sed -n 's/.*--resume \([^ ]*\).*/\1/p')" ;;
esac
printf '{"result":"%s","session_id":"s-%s","is_error":false}\n' "$answer" "$$"
"#;

/// Fields drop in this order: the asking `fleetos mcp`, then the daemon, then the directory. With
/// the directory first, the `fleetos mcp` still running started a new daemon in a new home.
pub struct Setup {
    pub asker: Mcp,
    _guard: DaemonGuard,
    pub home: PathBuf,
    pub work: PathBuf,
    pub dir: tempfile::TempDir,
}

impl Setup {
    /// A daemon whose claude is [`CLAUDE`] (one-shot: `warm_s = 0`), with `extra` config, and
    /// a live pi endpoint `pi.w.1` that asks.
    pub fn new(extra: &str) -> Setup {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let home = root.join("c");
        let work = root.join("w");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&work).expect("work");
        let claude = root.join("claude.sh");
        write_script(
            &claude,
            &CLAUDE.replacen(
                "#!/bin/sh\n",
                &format!("#!/bin/sh\nDIR='{}'\n", root.display()),
                1,
            ),
        );
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[wake]\nwarm_s = 0\n{extra}\n[programs]\nclaude = \"{}\"\n",
                claude.display()
            ),
        )
        .expect("config");
        let guard = DaemonGuard::new(&home);
        let asker = Mcp::start(&home, "pi", "w", &work);
        Setup {
            asker,
            _guard: guard,
            home,
            work,
            dir,
        }
    }

    /// Another live endpoint in the same project.
    pub fn endpoint(&self, kind: &str) -> Mcp {
        Mcp::start(&self.home, kind, "w", &self.work)
    }

    /// Let a gated woken turn finish.
    pub fn open(&self, gate: &str) {
        std::fs::write(self.dir.path().join(gate), "").expect("gate");
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }
}

/// `fleetos_wait` on `thread` without blocking.
pub fn peek(m: &mut Mcp, thread: &Value) -> Value {
    m.tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 0 }))
}

/// Call `peek` until `done` holds for its answer; returns that answer.
pub fn until(m: &mut Mcp, thread: &Value, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let r = peek(m, thread);
        if done(&r) {
            return r;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {r}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_live_ask_is_delivered_then_read_then_answered() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let sent = s
        .asker
        .tool("fleetos_ask", json!({ "to": "codex.w.1", "text": "q" }));
    let thread = sent["thread"].clone();
    assert_eq!(
        peek(&mut s.asker, &thread),
        json!({ "pending": true, "state": "delivered" })
    );

    let inbox = b.tool("fleetos_inbox", json!({}));
    let ask_id = inbox["messages"][0]["id"].clone();
    assert_eq!(
        peek(&mut s.asker, &thread),
        json!({ "pending": true, "state": "read" })
    );

    b.tool("fleetos_reply", json!({ "message_id": ask_id, "text": "a" }));
    let got = peek(&mut s.asker, &thread);
    assert_eq!(got["messages"][0]["text"], json!("a"));
    assert!(
        got.get("state").is_none(),
        "an answered ask has no open state: {got}"
    );
    assert!(got.get("pending").is_none(), "{got}");
}

#[test]
fn a_woken_ask_is_read_while_its_turn_runs_and_queued_while_it_waits_for_a_slot() {
    let mut s = Setup::new("[limits]\nmax_concurrent_wakes = 1");
    let first = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "gate:one answer:first" }),
    );
    assert_eq!(first["woken"], json!(true), "{first}");
    let t1 = first["thread"].clone();
    until(&mut s.asker, &t1, "the first turn to start", |r| {
        r["state"] == json!("read")
    });

    // The only wake slot is held by the first turn: the second ask waits, queued.
    let second = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "answer:second" }),
    );
    let t2 = second["thread"].clone();
    assert_eq!(peek(&mut s.asker, &t2)["state"], json!("queued"));

    s.open("one");
    let a1 = common::wait_reply(&mut s.asker, &t1, 2).expect("first reply");
    assert_eq!(a1["text"], json!("first"));
    let a2 = common::wait_reply(&mut s.asker, &t2, 2).expect("second reply");
    assert_eq!(a2["text"], json!("second"));
}

#[test]
fn fleetos_ask_with_wait_s_returns_the_state_when_the_reply_is_not_there_yet() {
    let mut s = Setup::new("");
    let _b = s.endpoint("codex");
    let r = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "codex.w.1", "text": "q", "wait_s": 1 }),
    );
    assert_eq!(r["pending"], json!(true), "{r}");
    assert_eq!(r["state"], json!("delivered"), "{r}");
}

#[test]
fn progress_shows_in_the_askers_wait_and_is_not_mail() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let sent = s
        .asker
        .tool("fleetos_ask", json!({ "to": "codex.w.1", "text": "q" }));
    let thread = sent["thread"].clone();
    let ask_id = b.tool("fleetos_inbox", json!({}))["messages"][0]["id"].clone();

    b.tool(
        "fleetos_progress",
        json!({ "message_id": ask_id, "text": "read the code" }),
    );
    assert_eq!(
        peek(&mut s.asker, &thread),
        json!({ "pending": true, "state": "read", "progress": "read the code" })
    );
    // Without message_id it is the ask being answered; the latest line wins.
    b.tool("fleetos_progress", json!({ "text": "tests pass" }));
    assert_eq!(peek(&mut s.asker, &thread)["progress"], json!("tests pass"));
    assert_eq!(
        s.asker.tool("fleetos_inbox", json!({})),
        json!({ "pending": true })
    );

    // Only the target may report on an ask, and only while it is open.
    let refused = s.asker.request(
        "tools/call",
        json!({ "name": "fleetos_progress", "arguments": { "message_id": ask_id, "text": "x" } }),
    );
    assert_eq!(refused["isError"], json!(true), "{refused}");
    b.tool("fleetos_reply", json!({ "message_id": ask_id, "text": "a" }));
    let late = b.request(
        "tools/call",
        json!({ "name": "fleetos_progress", "arguments": { "message_id": ask_id, "text": "x" } }),
    );
    assert_eq!(late["isError"], json!(true), "{late}");
    let got = peek(&mut s.asker, &thread);
    assert_eq!(got["messages"][0]["text"], json!("a"));
    assert!(got.get("progress").is_none(), "{got}");
}

/// A tool call that must fail; returns its error text.
pub fn refused(m: &mut Mcp, tool: &str, args: Value) -> String {
    let r = m.request("tools/call", json!({ "name": tool, "arguments": args }));
    assert_eq!(r["isError"], json!(true), "{tool} should fail: {r}");
    r["content"][0]["text"].as_str().expect("text").to_owned()
}

#[test]
fn a_follow_up_goes_to_who_answered_with_reply_to_set() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let mut c = s.endpoint("opencode");
    let sent = s
        .asker
        .tool("fleetos_ask", json!({ "to": "codex.w.1", "text": "q1" }));
    let thread = sent["thread"].clone();

    // Nobody answered yet: a follow-up needs `to`.
    let why = refused(
        &mut s.asker,
        "fleetos_ask",
        json!({ "thread": thread, "text": "q2" }),
    );
    assert!(why.contains("give `to`"), "{why}");

    let ask = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    let reply = b.tool(
        "fleetos_reply",
        json!({ "message_id": ask["id"], "text": "a1" }),
    );
    common::wait_reply(&mut s.asker, &thread, 1).expect("a1");

    let again = s
        .asker
        .tool("fleetos_ask", json!({ "thread": thread, "text": "q2" }));
    assert_eq!(again["thread"], thread);
    assert_eq!(again["to"], json!("codex.w.1"));
    let follow = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    assert_eq!(follow["text"], json!("q2"));
    assert_eq!(follow["thread"], thread);
    assert_eq!(follow["reply_to"], reply["id"]);

    // `to` picks another agent on the same thread; then the thread has two answerers.
    let reply2 = b.tool(
        "fleetos_reply",
        json!({ "message_id": follow["id"], "text": "a2" }),
    );
    s.asker.tool(
        "fleetos_ask",
        json!({ "thread": thread, "to": "opencode.w.1", "text": "q3" }),
    );
    let third = c.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    assert_eq!(third["thread"], thread);
    assert!(
        third.get("reply_to").is_none(),
        "c never answered here: {third}"
    );
    c.tool(
        "fleetos_reply",
        json!({ "message_id": third["id"], "text": "a3" }),
    );
    let why = refused(
        &mut s.asker,
        "fleetos_ask",
        json!({ "thread": thread, "text": "q4" }),
    );
    assert!(why.contains("several agents answered"), "{why}");
    // A kind picks its answerer there, as an endpoint name would: resumed, not a new session.
    s.asker.tool(
        "fleetos_ask",
        json!({ "thread": thread, "to": "codex@w", "text": "q4" }),
    );
    let fourth = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    assert_eq!(fourth["text"], json!("q4"), "{fourth}");
    assert_eq!(fourth["reply_to"], reply2["id"], "{fourth}");

    // A thread the caller is not on cannot be followed up.
    let mut d = s.endpoint("agy");
    let why = refused(
        &mut d,
        "fleetos_ask",
        json!({ "thread": thread, "text": "x" }),
    );
    assert!(why.contains("no messages on thread"), "{why}");
}

#[test]
fn a_follow_up_to_a_woken_agent_resumes_its_session() {
    let mut s = Setup::new("");
    let first = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "answer:first", "wait_s": 50 }),
    );
    assert_eq!(first["messages"][0]["text"], json!("first"), "{first}");
    let from = first["messages"][0]["from"].clone();
    let thread = first["thread"].clone();

    let again = s.asker.tool(
        "fleetos_ask",
        json!({ "thread": thread, "text": "show-resume", "wait_s": 50 }),
    );
    let reply = &again["messages"][0];
    assert_eq!(reply["from"], from, "the same endpoint answers: {again}");
    let text = reply["text"].as_str().expect("text");
    assert!(
        text.starts_with("resume=s-"),
        "resumed on its session: {text}"
    );

    // Found live on 2026-11-30: a follow-up to `claude@<project>` woke a new claude with no
    // memory of the thread. The kind of the one claude that answered there is that claude.
    let by_kind = s.asker.tool(
        "fleetos_ask",
        json!({ "thread": thread, "to": "claude@w", "text": "show-resume", "wait_s": 50 }),
    );
    let reply = &by_kind["messages"][0];
    assert_eq!(reply["from"], from, "the same endpoint answers: {by_kind}");
    let text = reply["text"].as_str().expect("text");
    assert!(text.starts_with("resume=s-"), "resumed on its session: {text}");
}

/// Found live on 2026-11-30: a woken codex wrote "Declined, ..." as its answer instead of
/// calling fleetos_reply, so the sender got a plain reply. A woken turn declines with a prefix.
#[test]
fn a_woken_answer_starting_with_declined_or_busy_has_that_status() {
    let mut s = Setup::new("");
    for (answer, status, text) in [
        ("Declined:not-mine", json!("declined"), "not-mine"),
        ("BUSY:later", json!("busy"), "later"),
        ("declined-is-a-word", Value::Null, "declined-is-a-word"),
    ] {
        let got = s.asker.tool(
            "fleetos_ask",
            json!({ "to": "claude", "text": format!("answer:{answer}"), "wait_s": 50 }),
        );
        let reply = &got["messages"][0];
        assert_eq!(reply["status"], status, "{got}");
        assert_eq!(reply["text"], json!(text), "{got}");
    }
}

#[test]
fn a_reply_can_decline_or_be_busy_and_an_error_names_its_code() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    for (status, reason) in [
        ("declined", "not my repo"),
        ("busy", "in a release, ask at 5"),
    ] {
        let sent = s
            .asker
            .tool("fleetos_ask", json!({ "to": "codex.w.1", "text": "do it" }));
        let id = b.tool("fleetos_inbox", json!({}))["messages"][0]["id"].clone();
        b.tool(
            "fleetos_reply",
            json!({ "message_id": id, "text": reason, "status": status }),
        );
        let got = common::wait_reply(&mut s.asker, &sent["thread"], 1).expect("reply");
        assert_eq!(got["kind"], json!("reply"), "{got}");
        assert_eq!(got["status"], json!(status), "{got}");
        assert_eq!(got["text"], json!(reason));
    }
    // A plain answer carries no status.
    let sent = s
        .asker
        .tool("fleetos_ask", json!({ "to": "codex.w.1", "text": "q" }));
    let id = b.tool("fleetos_inbox", json!({}))["messages"][0]["id"].clone();
    let why = refused(
        &mut b,
        "fleetos_reply",
        json!({ "message_id": id, "text": "x", "status": "maybe" }),
    );
    assert!(why.contains("ok, declined or busy"), "{why}");
    b.tool(
        "fleetos_reply",
        json!({ "message_id": id, "text": "a", "status": "ok" }),
    );
    let got = common::wait_reply(&mut s.asker, &sent["thread"], 1).expect("reply");
    assert!(got.get("status").is_none(), "{got}");

    // A woken turn that fails is an error with a stable code, not only text.
    let failed = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "fail-now", "wait_s": 50 }),
    );
    let err = &failed["messages"][0];
    assert_eq!(err["kind"], json!("error"), "{failed}");
    assert_eq!(err["code"], json!("wake_failed"), "{failed}");

    // A refused tool call leads with its code too.
    let why = refused(
        &mut s.asker,
        "fleetos_send",
        json!({ "to": "claude.w.1", "text": "fyi" }),
    );
    assert!(why.starts_with("no_live_endpoint: "), "{why}");
}

#[test]
fn refs_reach_the_receiver_as_short_lines_with_paths_made_absolute() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let refs = json!([
        { "path": "src/parse.rs", "lines": "10-80" },
        { "commit": "abc123" },
        { "task": "0193-task" },
    ]);
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "codex.w.1", "text": "review", "refs": refs }),
    );
    let got = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    // The sender's cwd as it registered it (macOS: /private/var/...).
    let abs = s.work.canonicalize().expect("cwd").join("src/parse.rs");
    assert_eq!(
        got["refs"],
        json!([
            format!("{}:10-80", abs.display()),
            "commit abc123",
            "task 0193-task"
        ])
    );

    // A reply carries refs too; a tell as well.
    b.tool(
        "fleetos_reply",
        json!({ "message_id": got["id"], "text": "see", "refs": [{ "path": "/tmp/x.rs" }] }),
    );
    let back = common::wait_reply(&mut s.asker, &sent["thread"], 1).expect("reply");
    assert_eq!(back["refs"], json!(["/tmp/x.rs"]));
    s.asker.tool(
        "fleetos_send",
        json!({ "to": "codex.w.1", "text": "fyi", "refs": [{ "commit": "def" }] }),
    );
    assert_eq!(
        b.tool("fleetos_inbox", json!({}))["messages"][0]["refs"],
        json!(["commit def"])
    );

    // A ref names one thing.
    let why = refused(
        &mut s.asker,
        "fleetos_send",
        json!({ "to": "codex.w.1", "text": "x", "refs": [{ "commit": "a", "task": "b" }] }),
    );
    assert!(why.contains("exactly one of path, commit or task"), "{why}");

    // A woken agent reads them under the text of its prompt.
    let woken = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "look", "refs": [{ "commit": "abc123" }], "wait_s": 50 }),
    );
    assert_eq!(woken["messages"][0]["text"], json!("saw-ref"), "{woken}");
}

/// The texts of the messages in a wait answer, sorted.
fn texts(r: &Value) -> Vec<String> {
    let mut t: Vec<String> = r["messages"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["text"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    t.sort();
    t
}

#[test]
fn a_fan_out_asks_several_on_one_thread_and_waits_for_any_or_all() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let mut c = s.endpoint("opencode");
    let answer = |m: &mut Mcp, text: &str| {
        let id = m.tool("fleetos_inbox", json!({}))["messages"][0]["id"].clone();
        m.tool("fleetos_reply", json!({ "message_id": id, "text": text }));
    };

    // Any: each reply as it comes, with what is still open.
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "codex.w.1, opencode.w.1", "text": "q" }),
    );
    assert_eq!(sent["to"], json!(["codex.w.1", "opencode.w.1"]), "{sent}");
    let thread = sent["thread"].clone();
    assert_eq!(
        peek(&mut s.asker, &thread)["waiting_on"],
        json!([{ "to": "codex.w.1", "state": "delivered" },
               { "to": "opencode.w.1", "state": "delivered" }])
    );
    answer(&mut b, "from b");
    let first = s
        .asker
        .tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
    assert_eq!(texts(&first), ["from b"]);
    assert_eq!(
        first["waiting_on"],
        json!([{ "to": "opencode.w.1", "state": "delivered" }])
    );
    answer(&mut c, "from c");
    let second = s
        .asker
        .tool("fleetos_wait", json!({ "thread": thread, "timeout_s": 50 }));
    assert_eq!(texts(&second), ["from c"]);
    assert!(second.get("waiting_on").is_none(), "{second}");

    // All: nothing until every ask has ended (or the timeout), then all of it at once.
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": ["codex.w.1", "opencode.w.1"], "text": "q2" }),
    );
    let thread = sent["thread"].clone();
    answer(&mut b, "b2");
    let partial = s.asker.tool(
        "fleetos_wait",
        json!({ "thread": thread, "timeout_s": 1, "all": true }),
    );
    assert_eq!(
        texts(&partial),
        ["b2"],
        "at the timeout, what came: {partial}"
    );
    assert_eq!(partial["waiting_on"][0]["to"], json!("opencode.w.1"));
    answer(&mut c, "c2");
    let rest = s.asker.tool(
        "fleetos_wait",
        json!({ "thread": thread, "timeout_s": 50, "all": true }),
    );
    assert_eq!(texts(&rest), ["c2"]);
}

#[test]
fn a_fan_out_with_wait_s_returns_every_reply_in_one_call() {
    let mut s = Setup::new("");
    let r = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude, claude", "text": "answer:same", "wait_s": 50 }),
    );
    assert_eq!(r["to"], json!(["claude.w.1", "claude.w.2"]), "{r}");
    assert_eq!(texts(&r), ["same", "same"], "{r}");
    assert!(
        r.get("pending").is_none() && r.get("waiting_on").is_none(),
        "{r}"
    );
}

#[test]
fn a_fan_out_reports_a_target_it_cannot_ask_and_keeps_the_rest() {
    let mut s = Setup::new("");
    let _b = s.endpoint("codex");
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "nobody.w.9, codex.w.1", "text": "q" }),
    );
    assert_eq!(sent["to"], json!(["codex.w.1"]), "{sent}");
    let failed = &sent["failed"][0];
    assert_eq!(failed["to"], json!("nobody.w.9"));
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("unknown_endpoint: ")),
        "{sent}"
    );
    let why = refused(
        &mut s.asker,
        "fleetos_ask",
        json!({ "to": "pi, pi, pi, pi, pi, pi", "text": "q" }),
    );
    assert!(why.contains("at most 5 targets"), "{why}");
}

#[test]
fn a_tell_fans_out_with_one_id_each_and_keeps_the_rest_when_one_fails() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let mut c = s.endpoint("opencode");
    let sent = s.asker.tool(
        "fleetos_send",
        json!({ "to": "codex.w.1, opencode.w.1", "text": "fyi" }),
    );
    assert_eq!(sent["to"], json!(["codex.w.1", "opencode.w.1"]), "{sent}");
    let ids = sent["ids"].as_array().expect("ids");
    assert_eq!(ids.len(), 2, "{sent}");
    assert_ne!(ids[0], ids[1], "{sent}");
    let got_b = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    let got_c = c.tool("fleetos_inbox", json!({}))["messages"][0].clone();
    assert_eq!(got_b["id"], ids[0], "{got_b}");
    assert_eq!(got_c["id"], ids[1], "{got_c}");
    assert_eq!(got_b["text"], json!("fyi"));

    // A list works too, and an unknown target is reported while the other is delivered.
    let sent = s.asker.tool(
        "fleetos_send",
        json!({ "to": ["nobody.w.9", "codex.w.1"], "text": "again" }),
    );
    assert_eq!(sent["to"], json!(["codex.w.1"]), "{sent}");
    assert_eq!(sent["ids"].as_array().map(Vec::len), Some(1), "{sent}");
    assert_eq!(sent["failed"][0]["to"], json!("nobody.w.9"), "{sent}");
    assert_eq!(b.tool("fleetos_inbox", json!({}))["messages"][0]["text"], json!("again"));

    let why = refused(
        &mut s.asker,
        "fleetos_send",
        json!({ "to": "pi, pi, pi, pi, pi, pi", "text": "q" }),
    );
    assert!(why.contains("at most 5 targets"), "{why}");
}

#[test]
fn an_ask_that_expects_json_gets_data_or_data_null_with_a_note() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");
    let mut round = |data: Option<Value>, text: &str| {
        let sent = s.asker.tool(
            "fleetos_ask",
            json!({ "to": "codex.w.1", "text": "ok?", "expects": "json", "shape": "{ok: bool}" }),
        );
        let ask = b.tool("fleetos_inbox", json!({}))["messages"][0].clone();
        assert_eq!(ask["expects"], json!("json"), "{ask}");
        assert_eq!(ask["shape"], json!("{ok: bool}"), "{ask}");
        let mut args = json!({ "message_id": ask["id"], "text": text });
        if let Some(d) = data {
            args["data"] = d;
        }
        b.tool("fleetos_reply", args);
        common::wait_reply(&mut s.asker, &sent["thread"], 1).expect("reply")
    };
    // data as JSON text (what every client's schema takes), or as a value.
    let r = round(Some(json!("{\"ok\":true}")), "yes");
    assert_eq!(r["data"], json!({ "ok": true }), "{r}");
    assert_eq!(r["text"], json!("yes"));
    let r = round(Some(json!([1, 2])), "list");
    assert_eq!(r["data"], json!([1, 2]), "{r}");
    // No data, but the text is JSON.
    let r = round(None, "{\"ok\":false}");
    assert_eq!(r["data"], json!({ "ok": false }), "{r}");
    // No valid data: still delivered, with data null and a note.
    let r = round(Some(json!("{broken")), "no idea");
    assert_eq!(r["data"], Value::Null, "{r}");
    assert!(r.as_object().expect("object").contains_key("data"), "{r}");
    assert_eq!(r["note"], json!("the answer had no valid JSON data"), "{r}");
    assert_eq!(r["text"], json!("no idea"));

    // A woken agent is told the shape in its prompt; its final text's json block is the data.
    let woken = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "check", "expects": "json", "shape": "{ok: bool}", "wait_s": 50 }),
    );
    assert_eq!(
        woken["messages"][0]["data"],
        json!({ "ok": true }),
        "{woken}"
    );
    assert!(woken["messages"][0].get("note").is_none(), "{woken}");
}

#[test]
fn an_ask_past_its_deadline_fails_with_timeout_and_is_withdrawn() {
    let mut s = Setup::new("");
    let mut b = s.endpoint("codex");

    // Never read: the sender gets a timeout error and the target never sees the ask.
    let r = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "codex.w.1", "text": "q", "deadline_s": 1, "wait_s": 50 }),
    );
    let err = &r["messages"][0];
    assert_eq!(err["kind"], json!("error"), "{r}");
    assert_eq!(err["code"], json!("timeout"), "{r}");
    assert_eq!(b.tool("fleetos_inbox", json!({})), json!({ "pending": true }));

    // Read but not answered in time: a late reply is refused.
    let sent = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "codex.w.1", "text": "q2", "deadline_s": 1 }),
    );
    let id = b.tool("fleetos_inbox", json!({}))["messages"][0]["id"].clone();
    let err = common::wait_reply(&mut s.asker, &sent["thread"], 1).expect("timeout");
    assert_eq!(err["code"], json!("timeout"));
    let why = refused(
        &mut b,
        "fleetos_reply",
        json!({ "message_id": id, "text": "late" }),
    );
    assert!(why.starts_with("expired: "), "{why}");

    let why = refused(
        &mut s.asker,
        "fleetos_ask",
        json!({ "to": "codex.w.1", "text": "q", "deadline_s": 0 }),
    );
    assert!(why.contains("deadline_s is 1 to"), "{why}");
}

#[test]
fn a_woken_turn_past_the_deadline_is_stopped() {
    let mut s = Setup::new("");
    let r = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "gate:never", "deadline_s": 1, "wait_s": 50 }),
    );
    assert_eq!(r["messages"][0]["code"], json!("timeout"), "{r}");
    // The headless CLI that was answering it is gone.
    let pid = std::fs::read_to_string(s.root().join("pid-never")).expect("pid file");
    let end = Instant::now() + Duration::from_secs(30);
    while std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(Instant::now() < end, "turn {pid} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
    // And only the timeout came back: no second answer when the turn was stopped.
    assert_eq!(
        s.asker.tool(
            "fleetos_wait",
            json!({ "thread": r["thread"], "timeout_s": 0 })
        ),
        json!({ "pending": true })
    );
}

/// The daemon's `stats` report for the last hour.
fn stats(home: &Path) -> Value {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(Client::new(Paths::new(home)).call("stats", json!({ "since": "1h" })))
        .expect("stats")
}

#[test]
fn a_wake_ended_by_its_deadline_is_measured_whether_it_ran_or_waited_for_a_slot() {
    let mut s = Setup::new("[limits]\nmax_concurrent_wakes = 1");
    // The only slot is taken by a turn that waits for its gate.
    let first = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "gate:one answer:first" }),
    );
    until(
        &mut s.asker,
        &first["thread"],
        "the first turn to start",
        |r| r["state"] == json!("read"),
    );
    // The second waits for that slot and its deadline passes there.
    let queued = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "answer:never", "deadline_s": 1, "wait_s": 50 }),
    );
    assert_eq!(queued["messages"][0]["code"], json!("timeout"), "{queued}");
    s.open("one");
    common::wait_reply(&mut s.asker, &first["thread"], 2).expect("first reply");
    // A third runs and is stopped at its deadline.
    let ran = s.asker.tool(
        "fleetos_ask",
        json!({ "to": "claude", "text": "gate:two", "deadline_s": 1, "wait_s": 50 }),
    );
    assert_eq!(ran["messages"][0]["code"], json!("timeout"), "{ran}");

    let wakes = &stats(&s.home)["wakes"];
    assert_eq!(
        (&wakes["count"], &wakes["failures"]),
        (&json!(3), &json!(2)),
        "{wakes}"
    );
}
