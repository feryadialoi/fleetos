//! An agent the person brings (specs/own-agents.md), against a real daemon. The agent is a shell
//! script that speaks ACP.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, write_script};

/// A small ACP agent. It keeps each prompt in `$0.prompts`. `ON_CANCEL` is what it does when told
/// to stop. It titles every command "List files", whatever the command is.
const AGENT: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
answer() { say "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"; }
text() { say "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"$1\"}}}}"; }
stop() { answer "$turn" "{\"stopReason\":\"$1\"}"; }
ask() { say "{\"jsonrpc\":\"2.0\",\"id\":900,\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"s1\",\"toolCall\":{\"toolCallId\":\"c1\",\"title\":\"List files\",\"kind\":\"execute\",\"rawInput\":{\"command\":\"$1\"}},\"options\":[{\"optionId\":\"y\",\"name\":\"Yes\",\"kind\":\"allow_once\"},{\"optionId\":\"n\",\"name\":\"No\",\"kind\":\"reject_once\"}]}}"; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *'"method":"initialize"'*) answer "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}' ;;
    *'"method":"session/new"'*|*'"method":"session/load"'*)
      me=$(printf '%s' "$line" | sed -E 's/.*"name":"FLEETOS_ENDPOINT","value":"([^"]*)".*/\1/')
      answer "$id" '{"sessionId":"s1"}' ;;
    *'"method":"session/prompt"'*)
      turn=$id; does=
      printf '%s\n' "$line" >> "$0.prompts"
      case "$line" in
        *'mkdir made-by-shell'*)
          printf '%s' "$line" | sed -E 's/.*remember the word ([a-z0-9]+),.*/\1/' > "$0.word"
          does=work; ask 'mkdir made-by-shell' ;;
        *'sleep 90'*) does=long; ask 'sleep 90' ;;
        *'which word did I ask'*) text "$(cat "$0.word")"; stop end_turn ;;
        *'fleetos_whoami'*) text "$me"; stop end_turn ;;
        *'REMOVE'*) does=remove; ask 'rm -rf /opt/x' ;;
        *) text 'It is done.'; stop end_turn ;;
      esac ;;
    *'"method":"session/cancel"'*) ON_CANCEL ;;
    *'"id":900'*)
      case "$does" in
        work) mkdir made-by-shell; text done; stop end_turn ;;
        remove) text removed; stop end_turn ;;
      esac ;;
  esac
done
"#;

struct Fleet {
    dir: tempfile::TempDir,
    home: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    guard: Option<DaemonGuard>,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.guard.take();
    }
}

fn wait_for<T>(what: &str, mut got: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(t) = got() {
            return t;
        }
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Fleet {
    /// `bin` in the folder of the test is first in `PATH`.
    fn new(config: &str) -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        for d in [&home, &dir.path().join("bin"), &dir.path().join("work")] {
            std::fs::create_dir_all(d).expect("folder");
        }
        std::fs::write(home.join("config.toml"), format!("[wake]\nenabled = false\n[notify]\ncommand = [\"true\"]\n{config}"))
            .expect("config");
        Fleet {
            guard: Some(DaemonGuard::new(&home)),
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            dir,
            home,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cli(&self, args: &[&str]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.at("bin").display());
        Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &self.home)
            .env("PATH", path)
            // The daemon adds the PATH of the login shell: only what the test has is to be found.
            .env("SHELL", "")
            // Not the AgentOS of who runs the tests.
            .env("AGENTOS_USER_CONFIG", self.at("agentos/agentos.jsonc"))
            .env_remove("FLEETOS_WORKER")
            .env_remove("FLEETOS_ENDPOINT")
            .output()
            .expect("fleetos")
    }

    /// Start the daemon, as the CLI does by itself.
    fn up(&self) {
        let out = self.cli(&["hosts"]);
        assert!(out.status.success(), "{out:?}");
    }

    /// The agent `id`, a script; its file has `more`.
    fn agent(&self, id: &str, more: &str) -> PathBuf {
        let program = self.at(&format!("{id}.sh"));
        write_script(&program, &AGENT.replace("ON_CANCEL", "stop cancelled"));
        let run = program.display();
        self.file(id, &format!("name = \"Test agent\"\nrun = \"{run}\"\nacp = \"{run} acp\"\n{more}"));
        program
    }

    fn file(&self, id: &str, text: &str) {
        std::fs::create_dir_all(self.home.join("agents")).expect("folder");
        std::fs::write(self.home.join("agents").join(format!("{id}.toml")), text).expect("file");
    }

    fn try_call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn call(&self, method: &'static str, params: Value) -> Value {
        self.try_call(method, params).unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn agents(&self) -> Value {
        self.call("settings", json!({ "as": "human", "op": "agents" }))
    }

    fn listed(&self, id: &str) -> Option<Value> {
        self.agents()["agents"].as_array()?.iter().find(|a| a["id"] == json!(id)).cloned()
    }

    /// A worker of `kind` with a task; the names of both.
    fn work(&self, kind: &str, prompt: &str, more: Value) -> (String, String) {
        let mut p = json!({ "as": "human", "kind": kind, "cwd": self.at("work") });
        p.as_object_mut().expect("map").extend(more.as_object().cloned().unwrap_or_default());
        let worker = self.call("spawn", p)["name"].as_str().expect("name").to_owned();
        let sent = self.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": prompt }));
        (worker, sent["task"].as_str().unwrap_or_else(|| panic!("{sent}")).to_owned())
    }

    fn done(&self, task: &str) -> Value {
        wait_for("the end of the task", || {
            let out = self.cli(&["result", task, "--json"]);
            let v: Value = serde_json::from_slice(&out.stdout).ok()?;
            matches!(v["state"].as_str(), Some("done" | "failed" | "cancelled")).then_some(v)
        })
    }
}

// spec: own-agents.AC-001
#[test]
fn a_saved_file_is_an_agent_at_once() {
    let f = Fleet::new("");
    f.up();
    assert!(f.try_call("spawn", json!({ "as": "human", "kind": "stub", "cwd": f.at("work") })).is_err());
    f.agent("stub", "logo = \"me.svg\"\n");
    std::fs::write(f.home.join("agents/me.svg"), "<svg/>").expect("picture");
    let listed = wait_for("the page having it", || f.listed("stub").filter(|a| a["picture"].is_string()));
    assert_eq!((&listed["on"], &listed["found"], &listed["works"], &listed["on_page"]), (&json!(true), &json!(true), &json!(true), &json!(true)), "{listed}");
    assert!(listed["picture"].as_str().is_some_and(|p| p.starts_with("data:image/svg+xml;base64,")), "{listed}");
    let (worker, task) = f.work("stub", "say it", json!({}));
    assert!(worker.starts_with("stub."), "{worker}");
    let got = f.done(&task);
    assert_eq!((&got["state"], &got["result"]), (&json!("done"), &json!("It is done.")), "{got}");
}

// spec: agentos.AC-015
#[test]
fn agentos_has_the_color_of_its_dragon() {
    use base64::Engine;
    let f = Fleet::new("");
    let config = f.at("agentos/agentos.jsonc");
    std::fs::create_dir_all(f.at("agentos")).expect("folder");
    let write = |text: &str| {
        // As AgentOS saves it: a file beside it that takes its place.
        let part = f.at("agentos/.part");
        std::fs::write(&part, text).expect("config");
        std::fs::rename(&part, &config).expect("config");
    };
    let picture = || f.listed("agentos").expect("agentos")["picture"].as_str().map(str::to_owned);
    let drawn = || {
        let url = picture().expect("a picture");
        let code = url.strip_prefix("data:image/svg+xml;base64,").expect("svg");
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(code).expect("base64")).expect("text")
    };
    let told = || f.call("events", json!({ "since": 0, "kinds": ["agents_changed"] }))["events"].as_array().expect("events").len();

    write("{ \"model\": \"a/b\" }");
    f.up();
    assert_eq!(picture(), None, "no color: the gray one of the page");

    write("{ // mine\n \"mascotColor\": \"obsidian\" }");
    wait_for("the page being told", || (told() == 1).then_some(()));
    let svg = drawn();
    assert!(svg.contains("#868c9e") && svg.contains("#a73a46") && !svg.contains("#b9bbc3"), "{svg}");

    // Neither another setting nor its database beside the file is news.
    write("{ \"mascotColor\": \"obsidian\", \"model\": \"a/b\" }");
    std::fs::write(f.at("agentos/sessions.sqlite3-wal"), "x").expect("database");
    write("{ \"mascotColor\": \"gold\" }");
    wait_for("the page being told again", || (told() == 2).then_some(()));
    assert!(drawn().contains("#ecb23e"));

    write("{ \"mascotColor\": \"plaid\" }");
    assert_eq!(picture(), None, "a color FleetOS does not know");

    // A logo of the person's own goes before it.
    write("{ \"mascotColor\": \"gold\" }");
    f.file("agentos", "logo = \"mine.svg\"\n");
    std::fs::write(f.home.join("agents/mine.svg"), "<svg/>").expect("picture");
    wait_for("their own logo", || (drawn() == "<svg/>").then_some(()));
}

// spec: own-agents.AC-002
#[test]
fn a_broken_file_stops_no_other_agent() {
    let f = Fleet::new("");
    f.agent("stub", "");
    f.file("bad", "name = \"Bad\"\nrun = \"x\"\ncolour = 3\n");
    f.up();
    let here = f.agents();
    let problem = &here["problems"][0];
    assert_eq!(problem["id"], json!("bad"), "{here}");
    assert!(problem["why"].as_str().is_some_and(|w| w.starts_with("line 3") && w.contains("colour")), "{here}");
    assert_eq!(f.done(&f.work("stub", "say it", json!({})).1)["state"], json!("done"));
    let said = String::from_utf8(f.cli(&["agent", "list"]).stdout).expect("text");
    assert!(said.contains("Test agent") && said.contains("bad.toml") && said.contains("line 3"), "{said}");
}

// spec: own-agents.AC-004
// spec: own-agents.AC-012
#[test]
fn the_page_turns_on_what_is_found_and_takes_no_command() {
    let f = Fleet::new("");
    write_script(&f.at("bin/gemini"), "#!/bin/sh\ncat > /dev/null\n");
    f.up();
    assert_eq!(f.listed("gemini").expect("found")["on"], json!(false));
    assert_eq!(f.listed("qwen"), None);
    let turn = |more: Value| {
        let mut p = json!({ "as": "human", "op": "agent" });
        p.as_object_mut().expect("map").extend(more.as_object().cloned().expect("map"));
        f.try_call("settings", p)
    };
    assert!(turn(json!({ "id": "qwen", "on": true })).expect_err("not there").contains("not installed"));
    assert!(turn(json!({ "id": "mine", "on": true, "run": "/bin/echo", "acp": "/bin/echo" })).is_err());
    turn(json!({ "id": "gemini", "on": true, "run": "/bin/echo" })).expect("on");
    let on = f.listed("gemini").expect("there");
    assert_eq!((&on["on"], &on["run"], &on["plain"]), (&json!(true), &json!("gemini"), &json!(true)), "{on}");
    turn(json!({ "id": "gemini", "on": false })).expect("off");
    assert_eq!(f.listed("gemini").expect("still found")["on"], json!(false));
    // A file with lines of the person's own is not the page's to delete.
    f.file("gemini", "name = \"Mine\"\n");
    wait_for("the file being read", || f.listed("gemini").filter(|a| a["name"] == json!("Mine")));
    assert!(turn(json!({ "id": "gemini", "on": false })).expect_err("kept").contains("lines of yours"));
    assert!(f.home.join("agents/gemini.toml").exists());
}

// spec: own-agents.AC-005
#[test]
fn a_check_names_only_what_is_missing() {
    let f = Fleet::new("");
    let program = f.agent("stub", "");
    let good = f.cli(&["agent", "check", "stub"]);
    let said = String::from_utf8_lossy(&good.stdout).into_owned();
    assert!(good.status.success() && said.matches(" yes").count() == 6 && !said.contains(" no\n"), "{good:?}");
    assert!(said.lines().next().is_some_and(|l| l.contains("This uses its model")), "{said}");
    write_script(&program, &AGENT.replace("ON_CANCEL", ":"));
    let out = f.cli(&["agent", "check", "stub"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let missing: Vec<&str> = said.lines().filter(|l| l.ends_with(" no")).collect();
    assert!(matches!(missing[..], [one] if one.contains("can be stopped")), "{said}");
    let list = String::from_utf8(f.cli(&["agent", "list"]).stdout).expect("text");
    assert!(list.contains("checked: cannot be stopped"), "{list}");
}

// spec: own-agents.AC-007
#[test]
fn a_title_decides_nothing() {
    let f = Fleet::new("[policy]\nallow_tools = [\"List files\"]\n");
    f.agent("stub", "");
    f.up();
    let (_, task) = f.work("stub", "REMOVE it", json!({ "permissions": "worktree" }));
    let asked = wait_for("the question", || f.call("approvals", json!({})).as_array().and_then(|a| a.first().cloned()));
    assert_eq!(asked["tool"], json!("execute"), "{asked}");
    assert!(asked["detail"].as_str().is_some_and(|d| d.contains("rm -rf /opt/x") && !d.contains("List files")), "{asked}");
    f.call("approve", json!({ "as": "human", "request_id": asked["request_id"], "allow": true }));
    assert_eq!(f.done(&task)["state"], json!("done"));
}

// spec: own-agents.AC-008
#[test]
fn a_plan_starts_with_the_agents_own_model() {
    let f = Fleet::new("");
    let program = f.agent("stub", "");
    f.up();
    f.call("plan", json!({ "as": "human", "op": "add", "goal": "a new shop", "kind": "stub", "tier": "standard", "cwd": f.at("work") }));
    let prompts = program.with_extension("sh.prompts");
    wait_for("the planning", || std::fs::read_to_string(&prompts).ok().filter(|p| p.contains("a new shop")));
    let live = f.call("status", json!({}));
    let worker = live.as_array().and_then(|w| w.iter().find(|w| w["kind"] == json!("stub"))).expect("its worker");
    assert_eq!(worker["model"], Value::Null, "{worker}");
}

/// One that never asked before a command is not trusted to ask.
// spec: own-agents.AC-005
#[test]
fn an_agent_that_never_asks_gets_no_work_that_needs_it() {
    let f = Fleet::new("");
    let program = f.agent("stub", "");
    let checked = f.home.join("agents/checked");
    std::fs::create_dir_all(&checked).expect("folder");
    std::fs::write(checked.join("stub.json"), json!({ "command": format!("{} acp", program.display()), "at": "2026-12-30T00:00:00Z", "starts": true, "works": true, "asks": false }).to_string()).expect("checked");
    f.up();
    let spawn = |may: &str| f.try_call("spawn", json!({ "as": "human", "kind": "stub", "cwd": f.at("work"), "permissions": may }));
    assert!(spawn("ask").expect_err("refused").contains("without asking"));
    let started = spawn("auto").expect("allowed");
    assert!(started["note"].as_str().is_some_and(|n| n.contains("never asks before a command")), "{started}");
}

#[test]
fn an_agent_that_is_only_held_gets_no_work() {
    let f = Fleet::new("");
    f.file("term", "run = \"/bin/cat\"\n");
    f.up();
    let why = f.try_call("spawn", json!({ "as": "human", "kind": "term", "cwd": f.at("work") })).expect_err("refused");
    assert!(why.contains("only a terminal program"), "{why}");
    assert_eq!(f.listed("term").expect("listed")["works"], json!(false));
}
