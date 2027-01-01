//! Options of the agent's own program (specs/agent-args.md): a real daemon, and shell scripts
//! in the CLIs' place that write down what they were started with.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp, stop_daemon, write_script};

/// Writes its arguments to `argv.<worker>`, refuses `--bogus`, and answers as headless claude.
const CLAUDE: &str = r#"#!/bin/sh
here=$(dirname "$0")
{ echo --start--; for a in "$@"; do printf '[%s]\n' "$a"; done; } >> "$here/argv.$FLEETOS_WORKER"
for a in "$@"; do
  [ "$a" = --bogus ] && { echo "error: unexpected argument '--bogus' found" >&2; exit 2; }
done
while read -r line; do
  case "$line" in
    *fleetos-init*) echo '{"type":"control_response","response":{"request_id":"fleetos-init","subtype":"success"}}';;
  esac
done
"#;

/// The same as AgentOS: its chat takes `--mascot`, its `acp` does not.
const AGENTOS: &str = r#"#!/bin/sh
here=$(dirname "$0")
{ echo --start--; for a in "$@"; do printf '[%s]\n' "$a"; done; } >> "$here/argv.$FLEETOS_WORKER"
mode=$1
for a in "$@"; do
  bad=
  [ "$a" = --bogus ] && bad=1
  [ "$a" = --mascot ] && [ "$mode" = acp ] && bad=1
  [ -n "$bad" ] && { echo "error: unexpected argument '$a' found" >&2; exit 2; }
done
if [ "$mode" = chat ]; then
  printf '\033]7501;state=idle:app=agentos\033\\'
  exec cat >/dev/null
fi
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1}}";;
    *'"session/new"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"s1\"}}";;
  esac
done
"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Stopped(Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fleet {
    dir: tempfile::TempDir,
    home: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
}

impl Fleet {
    /// `extra` goes under `[workers]` and may open tables of its own after that.
    fn new(extra: &str) -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let claude = dir.path().join("claude.sh");
        let agentos = dir.path().join("agentos.sh");
        write_script(&claude, CLAUDE);
        write_script(&agentos, AGENTOS);
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\
                 [programs]\nclaude = \"{}\"\nagentos = \"{}\"\n[workers]\nterminal = []\n{extra}",
                claude.display(),
                agentos.display()
            ),
        )
        .expect("config");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        Fleet { dir, home, rt, client }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        c.env("FLEETOS_HOME", &self.home).env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"));
        // These act as the person, wherever the tests run.
        for name in ["FLEETOS_ENDPOINT", "FLEETOS_WORKER", "FLEETOS_MANAGED", "REX_BLOCK", "REX_SESSION", "TMUX"] {
            c.env_remove(name);
        }
        c
    }

    fn daemon(&self) -> (DaemonGuard, Stopped) {
        let child = self
            .command()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        let guard = DaemonGuard::new(&self.home);
        wait_for("the daemon answering", || self.call("ping", json!(null)).is_ok());
        (guard, Stopped(child))
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn spawn(&self, kind: &str, extra: Value) -> Result<Value, String> {
        let mut p = json!({ "as": "human", "kind": kind, "cwd": self.dir.path() });
        for (k, v) in extra.as_object().expect("object") {
            p[k] = v.clone();
        }
        self.call("spawn", p)
    }

    /// `fleetos spawn <args>` in the temp folder.
    fn cli(&self, args: &[&str]) -> Output {
        self.command()
            .arg("spawn")
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .expect("fleetos spawn")
    }

    /// What each start of `worker` got, once there were `starts` of them.
    fn starts(&self, worker: &str, starts: usize) -> Vec<Vec<String>> {
        let at = self.dir.path().join(format!("argv.{worker}"));
        let read = || -> Vec<Vec<String>> {
            let text = std::fs::read_to_string(&at).unwrap_or_default();
            text.split("--start--\n")
                .skip(1)
                .map(|s| {
                    s.lines()
                        .map(|l| l.trim_start_matches('[').trim_end_matches(']').to_owned())
                        .collect()
                })
                .collect()
        };
        wait_for(&format!("start {starts} of {worker}"), || read().len() >= starts);
        read()
    }

    fn workers(&self) -> Vec<Value> {
        self.call("status", json!({})).expect("status").as_array().expect("list").clone()
    }

    fn worker(&self, name: &str) -> Value {
        self.workers().into_iter().find(|w| w["name"] == json!(name)).unwrap_or_default()
    }

    fn idle(&self, name: &str) {
        wait_for(&format!("{name} idle"), || self.worker(name)["state"] == json!("idle"));
    }
}

fn ends_with(args: &[String], tail: &[&str]) -> bool {
    args.len() >= tail.len() && args[args.len() - tail.len()..].iter().eq(tail.iter())
}

fn name_of(v: &Value) -> String {
    v["name"].as_str().expect("a name").to_owned()
}

// spec: agent-args.AC-001
#[test]
fn the_options_of_a_spawn_reach_the_program_after_fleetos_own() {
    let f = Fleet::new("");
    let _d = f.daemon();
    let given = ["--nickname", "Long Wei", "", "é 龍 \"q\" 'q' $HOME *", "--", "--add-dir"];
    for (kind, how) in [("claude", "--headless"), ("agentos", "--interactive"), ("agentos", "--headless")] {
        let mut args = vec!["--kind", kind, how, "--no-pane", "--json", "--"];
        args.extend(given);
        let out = f.cli(&args);
        assert!(out.status.success(), "{kind} {how}: {}", String::from_utf8_lossy(&out.stderr));
        let spawned: Value = serde_json::from_slice(&out.stdout).expect("json");
        let name = name_of(&spawned);
        let got = f.starts(&name, 1).remove(0);
        assert!(ends_with(&got, &given), "{kind} {how}: {got:?}");
        // FleetOS's own come first.
        assert!(got.len() > given.len(), "{got:?}");
        assert_eq!(f.worker(&name)["args"], json!(given), "{kind} {how}");
    }
    // None given: nothing added, and status says nothing of them.
    let plain = name_of(&f.spawn("claude", json!({ "args": [] })).expect("spawn"));
    assert_eq!(f.worker(&plain)["args"], Value::Null);
}

// spec: agent-args.AC-002
#[test]
fn a_terminal_worker_gets_terminal_args_too() {
    let f = Fleet::new("[workers.args]\nagentos = [\"--nickname\", \"Long\"]\n[workers.terminal_args]\nagentos = [\"--mascot\", \"red\"]\n");
    let _d = f.daemon();
    let shown = name_of(&f.spawn("agentos", json!({ "interactive": true, "args": ["--nickname", "Wei"] })).expect("terminal"));
    let got = f.starts(&shown, 1).remove(0);
    assert_eq!(got[0], "chat");
    // The given ones come last, so that they win where a program takes the last.
    assert!(ends_with(&got, &["--nickname", "Long", "--mascot", "red", "--nickname", "Wei"]), "{got:?}");
    let headless = name_of(&f.spawn("agentos", json!({ "interactive": false })).expect("headless"));
    let got = f.starts(&headless, 1).remove(0);
    assert_eq!(got, ["acp", "--nickname", "Long"]);
}

// spec: agent-args.AC-007
#[test]
fn options_of_the_real_program_start_it_with_its_screen() {
    let f = Fleet::new("");
    let _d = f.daemon();
    let started = |more: Value| f.starts(&name_of(&f.spawn("agentos", more).expect("spawn")), 1).remove(0);
    let got = started(json!({ "args": ["--mascot", "red"] }));
    assert_eq!(got[0], "chat", "{got:?}");
    assert!(ends_with(&got, &["--mascot", "red"]), "{got:?}");
    assert_eq!(started(json!({ "interactive": false, "args": ["--nickname", "Wei"] }))[0], "acp");
    assert_eq!(started(json!({}))[0], "acp", "without options config.toml decides");
}

// spec: agent-args.AC-003
#[test]
fn every_later_start_of_a_worker_has_its_options() {
    let f = Fleet::new("[workers.args]\nclaude = [\"--add-dir\", \"/notes\"]\n");
    let first = f.daemon();
    let tail = ["--add-dir", "/notes", "--nickname", "Long Wei"];
    let mine = json!({ "args": ["--nickname", "Long Wei"] });
    let claude = name_of(&f.spawn("claude", mine.clone()).expect("spawn"));
    let shown = name_of(&f.spawn("agentos", json!({ "interactive": true, "args": ["--mascot", "red"] })).expect("spawn"));
    f.idle(&claude);
    f.starts(&shown, 1);

    stop_daemon(&f.home);
    drop(first);
    let _second = f.daemon();
    assert!(ends_with(&f.starts(&claude, 2)[1], &tail));
    assert!(ends_with(&f.starts(&shown, 2)[1], &["--mascot", "red"]));

    f.idle(&claude);
    f.call("model", json!({ "as": "human", "worker": claude, "model": "opus" })).expect("model");
    let after = f.starts(&claude, 3).remove(2);
    assert!(ends_with(&after, &tail) && after.contains(&"opus".to_owned()), "{after:?}");

    // A fresh session takes its place.
    f.idle(&claude);
    let task = f
        .call("dispatch", json!({ "as": "human", "worker": claude, "prompt": "go", "fresh": true }))
        .expect("dispatch fresh");
    let successor = task["worker"].as_str().expect("worker");
    assert_ne!(successor, claude);
    assert!(ends_with(&f.starts(successor, 1)[0], &tail));
    assert_eq!(f.worker(successor)["args"], json!(tail));
}

// spec: agent-args.AC-004
#[test]
fn what_fleetos_sets_is_refused_before_anything_starts() {
    let f = Fleet::new("");
    let _d = f.daemon();
    for (given, named) in [
        ("--dangerously-skip-permissions", "permissions"),
        ("--model=x", "model"),
        ("--settings", "FleetOS sets"),
        ("-mx", "model"),
    ] {
        let out = f.cli(&["--kind", "claude", "--", given]);
        assert!(!out.status.success(), "{given}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(named), "{given}: {said}");
    }
    let many = vec!["x"; 41];
    assert!(f.spawn("claude", json!({ "args": many })).expect_err("41").contains("at most 40"));
    assert!(f.spawn("claude", json!({ "args": ["a\u{0}b"] })).expect_err("NUL").contains("NUL"));
    assert!(f.spawn("claude", json!({ "args": ["x".repeat(4097)] })).expect_err("long").contains("4096"));
    assert!(f.spawn("claude", json!({ "args": "--x" })).is_err(), "no list");
    assert!(f.workers().is_empty(), "{:?}", f.workers());
    assert!(!std::fs::read_dir(f.dir.path()).expect("dir").flatten().any(|e| e.file_name().to_string_lossy().starts_with("argv.")));
}

// spec: agent-args.AC-004
#[test]
fn config_toml_is_checked_by_config_check_and_at_a_spawn() {
    let f = Fleet::new("[workers.args]\nclaude = [\"--model\", \"x\"]\n");
    let check = |text: Option<&str>| {
        if let Some(text) = text {
            std::fs::write(f.home.join("config.toml"), text).expect("config");
        }
        let out = f.command().args(["config", "check"]).output().expect("config check");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (ok, said) = check(None);
    assert!(!ok && said.contains("[workers.args] claude") && said.contains("model"), "{said}");
    {
        let _d = f.daemon();
        let refused = f.spawn("claude", json!({})).expect_err("refused");
        assert!(refused.contains("config.toml") && refused.contains("model"), "{refused}");
    }
    for bad in [
        "[workers.args]\nclaude = \"--verbose\"\n",
        "[workers.args]\nclaude = [1]\n",
        "[workers.terminal_args]\nnobody = [\"-x\"]\n",
    ] {
        let (ok, said) = check(Some(bad));
        assert!(!ok && said.contains("config check"), "{bad}: {said}");
    }
    let (ok, said) = check(Some("[workers.args]\nclaude = []\n[workers.terminal_args]\nagentos = [\"--mascot\", \"red\"]\n"));
    assert!(ok, "{said}");
}

// spec: agent-args.AC-005
#[test]
fn an_option_the_program_does_not_know_fails_the_spawn_with_its_words() {
    let f = Fleet::new("");
    let _d = f.daemon();
    for (kind, how, option) in [
        ("claude", "--headless", "--bogus"),
        ("agentos", "--headless", "--mascot"),
        ("agentos", "--interactive", "--bogus"),
    ] {
        let began = Instant::now();
        let out = f.cli(&["--kind", kind, how, "--no-pane", "--task", "do it", "--", option]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{kind} {how}");
        assert!(said.contains(&format!("unexpected argument '{option}'")), "{kind} {how}: {said}");
        assert!(began.elapsed() < Duration::from_secs(15), "{kind} {how}");
        assert!(f.workers().is_empty(), "{kind} {how}: {:?}", f.workers());
    }
    // The agent that spawns is told the same, and the name is free again.
    let mut mcp = Mcp::start(&f.home, "claude", "p", f.dir.path());
    let call = json!({ "kind": "claude", "name": "again", "args": ["--bogus"] });
    let answer = mcp.request("tools/call", json!({ "name": "fleetos_spawn", "arguments": call }));
    assert_eq!(answer["isError"], json!(true), "{answer}");
    assert!(answer["content"][0]["text"].as_str().is_some_and(|t| t.contains("unexpected argument '--bogus'")), "{answer}");
    let worker = mcp.tool("fleetos_spawn", json!({ "kind": "claude", "name": "again", "args": ["--verbose2"] }));
    assert_eq!(worker["name"], json!("claude.again"));
    assert_eq!(mcp.tool("fleetos_status", json!({}))[0]["args"], json!(["--verbose2"]));
}

// spec: agent-args.AC-005
#[test]
fn a_failed_start_leaves_no_copy_of_the_repository() {
    let f = Fleet::new("");
    let repo = f.dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "start"]);
    let _d = f.daemon();
    let said = f.spawn("claude", json!({ "cwd": repo, "worktree": true, "args": ["--bogus"] })).expect_err("fails");
    assert!(said.contains("unexpected argument"), "{said}");
    assert_eq!(git(&["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&["branch", "--list", "fleetos/*"]), "");
}

/// A fleetosd from before options: it answers `ping`, knows `spawn`, and no other method.
fn older_daemon(home: &Path) -> std::sync::mpsc::Receiver<String> {
    let listener = UnixListener::bind(home.join("fleetosd.sock")).expect("bind");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut write = stream.try_clone().expect("clone");
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let req: Value = serde_json::from_str(&line).expect("json");
                let method = req["method"].as_str().unwrap_or("").to_owned();
                let answer = match method.as_str() {
                    "ping" => json!({ "jsonrpc": "2.0", "id": req["id"], "result": "pong" }),
                    _ => json!({ "jsonrpc": "2.0", "id": req["id"],
                                 "error": { "code": -32601, "message": format!("unknown method {method}") } }),
                };
                let _ = tx.send(method);
                let _ = writeln!(write, "{answer}");
            }
        }
    });
    rx
}

// spec: agent-args.AC-006
#[test]
fn an_older_fleetosd_is_never_asked_to_start_without_the_options() {
    let f = Fleet::new("");
    let asked = older_daemon(&f.home);
    let out = f.cli(&["--kind", "claude", "--", "--nickname", "Long"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("older than this FleetOS") && said.contains("fleetos restart"), "{said}");
    let methods: Vec<String> = asked.try_iter().collect();
    assert!(!methods.contains(&"spawn".to_owned()), "{methods:?}");
}

// spec: agent-args.AC-001
#[test]
fn the_page_starts_work_with_options() {
    let f = Fleet::new("");
    let _d = f.daemon();
    let mut web = f
        .command()
        .args(["console", "--web", "--no-open", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("web");
    let mut line = String::new();
    let mut out = BufReader::new(web.stdout.take().expect("stdout"));
    out.read_line(&mut line).expect("its address");
    let _web = Stopped(web);
    let (host, token) = line.trim().split_once("http://").and_then(|(_, at)| at.split_once("/#t=")).expect("address");
    let ask = |request: String| {
        let mut s = TcpStream::connect(host).expect("connect");
        s.write_all(request.as_bytes()).expect("send");
        let mut got = String::new();
        s.read_to_string(&mut got).expect("answer");
        got
    };
    let start = |body: Value| {
        let body = body.to_string();
        ask(format!(
            "POST /api/start HTTP/1.1\r\nHost: {host}\r\nx-fleetos-token: {token}\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ))
    };
    let script = ask(format!("GET /args.js HTTP/1.1\r\nHost: {host}\r\nconnection: close\r\n\r\n"));
    assert!(script.starts_with("HTTP/1.1 200") && script.contains("function splitArgs"), "{script}");

    let work = |args: Value| json!({ "goal": "look around", "cwd": f.dir.path(), "kind": "claude", "args": args });
    let mut later = work(json!(["--x"]));
    later["when"] = json!("every day at 9");
    let got = start(later);
    assert!(got.starts_with("HTTP/1.1 400") && got.contains("work that starts now"), "{got}");
    let got = start(work(json!(["--bogus"])));
    assert!(got.starts_with("HTTP/1.1 400") && got.contains("unexpected argument"), "{got}");
    let got = start(work(json!(["--nickname", "Long Wei"])));
    assert!(got.starts_with("HTTP/1.1 200"), "{got}");
    let worker = name_of(&f.workers()[0]);
    // The failed start had the same name, and gave it back.
    assert!(ends_with(&f.starts(&worker, 2)[1], &["--nickname", "Long Wei"]));
}
