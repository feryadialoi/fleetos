//! The web console's own endpoints against a real daemon (specs/web-console.md) and
//! who may open it (specs/console-access.md).

#[path = "chrome/mod.rs"]
mod browser;
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp, stop_daemon, write_script};

/// Answers every task at once, as `claude -p` with stream-json does.
const CLAUDE: &str = r#"#!/bin/sh
read -r line
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in *'"type":"user"'*)
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"It is done."}';;
  esac
done
"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A process this test started, stopped when it ends.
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

struct Page {
    _web: Stopped,
    // Kept open: the page ends when it cannot print.
    _out: BufReader<ChildStdout>,
    host: String,
    token: String,
}

impl Fleet {
    fn new() -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let claude = dir.path().join("claude.sh");
        write_script(&claude, CLAUDE);
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n",
                claude.display()
            ),
        )
        .expect("config");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        Fleet { dir, home, rt, client }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        c.env("FLEETOS_HOME", &self.home)
            // Not the sessions of whoever runs the tests.
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stderr(Stdio::null());
        c
    }

    fn daemon(&self) -> Stopped {
        let child = self.command().arg("daemon").stdout(Stdio::null()).spawn().expect("daemon");
        wait_for("the daemon answering", || self.call("ping", json!(null)).is_ok());
        Stopped(child)
    }

    fn call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn page(&self) -> Page {
        let mut web = self
            .command()
            .args(["console", "--web", "--no-open", "--port", "0"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("web");
        let mut line = String::new();
        let mut out = BufReader::new(web.stdout.take().expect("stdout"));
        out.read_line(&mut line).expect("its address");
        let (host, token) = line
            .trim()
            .split_once("http://")
            .and_then(|(_, at)| at.split_once("/#t="))
            .unwrap_or_else(|| panic!("no address in {line:?}"));
        Page { host: host.to_owned(), token: token.to_owned(), _web: Stopped(web), _out: out }
    }

    fn cwd(&self) -> &Path {
        self.dir.path()
    }
}

impl Page {
    /// The status and JSON body of one request.
    fn ask(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut s = TcpStream::connect(&self.host).expect("connect");
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let method = if body.is_empty() { "GET" } else { "POST" };
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nx-fleetos-token: {}\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            self.host,
            self.token,
            body.len()
        )
        .expect("send");
        let mut got = String::new();
        s.read_to_string(&mut got).expect("answer");
        let status = got.split_whitespace().nth(1).and_then(|c| c.parse().ok()).expect("a status");
        let (from, to) = (got.find('{').expect("a body"), got.rfind('}').expect("a body"));
        (status, serde_json::from_str(&got[from..=to]).unwrap_or_else(|e| panic!("{e}: {got}")))
    }

    fn board(&self) -> Value {
        let (status, board) = self.ask("/api/board", None);
        assert_eq!(status, 200, "{board}");
        board
    }

    fn need(&self, kind: &str) -> Option<Value> {
        self.board()["needs"].as_array()?.iter().find(|n| n["type"] == json!(kind)).cloned()
    }
}

// spec: web-console.AC-002
// spec: web-console.AC-005
#[test]
fn work_waits_until_the_person_accepts_it_also_over_a_restart() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let page = fleet.page();
    let start = json!({ "goal": "Fix the login test", "cwd": fleet.cwd(), "kind": "claude",
        "tier": "standard" });
    let (status, got) = page.ask("/api/start", Some(start));
    assert_eq!((status, &got["agent"]), (200, &json!("claude.fix-login-test")), "{got}");
    wait_for("the work to review", || page.need("review").is_some());
    let need = page.need("review").expect("to review");
    assert_eq!(need["text"], json!("It is done."), "{need}");
    let task = need["task"].as_str().expect("a task").to_owned();

    let by_agent = fleet.call("handle", json!({ "as": "claude.other.1", "task": task }));
    assert!(by_agent.is_err(), "an agent marked work as handled: {by_agent:?}");

    let restart = |old: Stopped| {
        stop_daemon(&fleet.home);
        drop(old);
        fleet.daemon()
    };
    let daemon = restart(daemon);
    assert!(page.need("review").is_some(), "a restart must not lose what waits");
    let (status, got) =
        page.ask("/api/call", Some(json!({ "method": "handle", "params": { "task": task } })));
    assert_eq!(status, 200, "{got}");
    assert_eq!(page.need("review"), None);
    let _daemon = restart(daemon);
    let board = page.board();
    assert_eq!(board["needs"], json!([]));
    assert_eq!(board["history"][0]["task"], json!(task), "{}", board["history"]);
}

// spec: web-console.AC-018
// spec: agentos.AC-001
#[test]
fn the_box_chooses_the_agent_and_its_model() {
    let fleet = Fleet::new();
    // Each stand-in notes how it was started; agentos lists its models and gets no further.
    let args = fleet.cwd().join("args");
    let claude = fleet.cwd().join("claude.sh");
    write_script(&claude, &CLAUDE.replace("read -r line\nprintf", &format!("echo \"$@\" >> {}\nread -r line\nprintf", args.display())));
    let agentos = fleet.cwd().join("agentos.sh");
    write_script(&agentos, "#!/bin/sh\n[ \"$1\" = models ] && printf 'default model: zen/glm\\n' && exit\ncat >/dev/null\n");
    let config = fleet.home.join("config.toml");
    let text = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, format!("{text}agentos = \"{}\"\n", agentos.display())).expect("config");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();

    let start = |more: Value| {
        let mut body = json!({ "goal": "Fix the login test", "cwd": fleet.cwd() });
        body.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
        page.ask("/api/start", Some(body))
    };
    let (status, got) = start(json!({ "kind": "claude", "model": "opus", "effort": "max" }));
    assert_eq!(status, 200, "{got}");
    wait_for("claude starting", || args.exists());
    let args = std::fs::read_to_string(&args).expect("args");
    assert!(args.contains("--model opus") && args.contains("--effort max"), "{args}");

    let (status, got) = page.ask("/api/models?kind=agentos&host=", None);
    assert_eq!((status, &got["models"][0]["id"]), (200, &json!("zen/glm")), "{got}");
    let (status, got) = start(json!({ "kind": "agentos", "tier": "standard" }));
    assert_eq!(status, 200, "no model for a tier is no reason to refuse agentos: {got}");
}

// spec: web-console.AC-021
#[test]
fn an_agent_that_is_signed_out_says_so() {
    let fleet = Fleet::new();
    let claude = fleet.cwd().join("claude.sh");
    write_script(&claude, "#!/bin/sh\n[ \"$1\" = auth ] && echo '{\"loggedIn\": false}' && exit 1\ncat >/dev/null\n");
    let agentos = fleet.cwd().join("agentos.sh");
    write_script(&agentos, "#!/bin/sh\necho 'default model: (unset)'\n");
    let config = fleet.home.join("config.toml");
    let text = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, format!("{text}agentos = \"{}\"\n", agentos.display())).expect("config");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    // Not a 502: a proxy in front, such as Cloudflare, replaces that with a page of its own.
    let (status, got) = page.ask("/api/models?kind=claude&host=", None);
    assert_eq!(status, 424, "{got}");
    assert!(got["error"].as_str().is_some_and(|e| e.contains("not logged in")), "{got}");
    let (status, got) = page.ask("/api/models?kind=agentos&host=", None);
    assert_eq!(status, 424, "{got}");
    assert!(got["error"].as_str().is_some_and(|e| e.contains("listed no models")), "{got}");
}

// spec: web-console.AC-008
#[test]
fn moving_a_run_changes_only_the_time() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let start = json!({ "goal": "Check the failing tests", "cwd": fleet.cwd(), "kind": "claude",
        "tier": "standard", "when": "Weekdays at 09:00" });
    let (status, got) = page.ask("/api/start", Some(start));
    assert_eq!(status, 200, "{got}");
    let name = got["schedule"].as_str().expect("a schedule").to_owned();
    let call = |params: Value| page.ask("/api/call", Some(json!({ "method": "schedule", "params": params })));
    let (status, got) = call(json!({ "op": "run", "name": name }));
    assert_eq!(status, 200, "{got}");
    let ran = || {
        let a = page.board()["automations"][0].clone();
        (a["runs"][0]["state"] == json!("ready")).then_some(a)
    };
    let started = Instant::now();
    while ran().is_none() {
        assert!(started.elapsed() < Duration::from_secs(20), "the run did not end: {}", page.board()["automations"]);
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = ran().expect("a run");
    assert_eq!((&before["at"], &before["days"]), (&json!(540), &json!("* * 1-5")));

    let cron = format!("15 13 {}", before["days"].as_str().expect("days"));
    let (status, got) = call(json!({ "op": "cron", "name": name, "cron": cron }));
    assert_eq!(status, 200, "{got}");
    let after = page.board()["automations"][0].clone();
    assert_eq!((&after["at"], &after["days"]), (&json!(795), &json!("* * 1-5")));
    assert_eq!((&after["runs"], &after["text"]), (&before["runs"], &before["text"]));

    let (status, got) = call(json!({ "op": "cron", "name": name, "cron": "whenever" }));
    assert_eq!(status, 400, "{got}");
    let by_agent = json!({ "as": "claude.other.1", "op": "cron", "name": name, "cron": "0 1 * * *" });
    assert!(fleet.call("schedule", by_agent).is_err(), "an agent moved the person's schedule");
}

// spec: web-console.AC-026
// spec: web-console.AC-027
// spec: web-console.AC-028
#[test]
fn the_page_sets_what_a_computer_is_called_and_may_do() {
    let fleet = Fleet::new();
    let config = fleet.home.join("config.toml");
    let text = format!("# mine\n{}", std::fs::read_to_string(&config).expect("config"));
    std::fs::write(&config, &text).expect("config");
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let page = fleet.page();
    let set = |params: Value| page.ask("/api/call", Some(json!({ "method": "settings", "params": params })));

    let (status, got) = set(json!({ "op": "set", "agents": 1, "per_lead": 1, "may": "worktree", "close_idle_s": 0 }));
    assert_eq!(status, 200, "{got}");
    assert_eq!(got, json!({ "agents": 1, "per_lead": 1, "may": "worktree", "close_idle_s": 0 }));
    let now = std::fs::read_to_string(&config).expect("config");
    assert!(now.starts_with("# mine\n[wake]\nenabled = false\n") && now.contains("max_workers = 1\n"), "{now}");
    // Without a restart: the second one has no room.
    let start = |goal: &str| {
        page.ask("/api/start", Some(json!({ "goal": goal, "cwd": fleet.cwd(), "kind": "claude", "tier": "standard" })))
    };
    assert_eq!(start("First thing").0, 200);
    assert_eq!(start("Second thing").0, 400);

    for refused in [json!({ "op": "set", "may": "bypass" }), json!({ "op": "set", "agents": 0 }), json!({ "op": "set" })] {
        assert_eq!(set(refused.clone()).0, 400, "{refused}");
    }
    let by_agent = json!({ "as": "claude.other.1", "op": "set", "agents": 9 });
    assert!(fleet.call("settings", by_agent).is_err(), "an agent raised the limit");
    assert_eq!(std::fs::read_to_string(&config).expect("config"), now);
    std::fs::write(&config, "[limits\n").expect("config");
    assert_eq!(set(json!({ "op": "set", "agents": 3 })).0, 400);
    assert_eq!(std::fs::read_to_string(&config).expect("config"), "[limits\n");
    std::fs::write(&config, &now).expect("config");

    let agent = json!({ "kind": "claude", "tier": "deep" });
    assert_eq!(set(json!({ "op": "computer", "label": "", "name": " My Mac ", "agent": agent })).0, 200);
    assert_eq!(set(json!({ "op": "computer", "label": "nowhere", "name": "X" })).0, 400);
    assert_eq!(set(json!({ "op": "computer", "label": "", "agent": { "kind": "nobody" } })).0, 400);
    drop(daemon);
    let _daemon = fleet.daemon();
    let here = page.board()["computers"][0].clone();
    assert_eq!((&here["name"], &here["agent"]), (&json!("My Mac"), &agent));
    assert_eq!(set(json!({ "op": "computer", "label": "", "name": "" })).0, 200);
    assert_eq!(page.board()["computers"][0]["name"], Value::Null);
}

// spec: web-console.AC-029
#[test]
fn an_idle_agent_is_closed_but_not_before_its_work_was_looked_at() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let start = json!({ "goal": "Fix login", "cwd": fleet.cwd(), "kind": "claude", "tier": "standard" });
    let (status, got) = page.ask("/api/start", Some(start));
    assert_eq!(status, 200, "{got}");
    let mine = got["agent"].as_str().expect("an agent").to_owned();
    wait_for("the person's work", || page.need("review").is_some());
    let spawn = |by: &str, name: &str| {
        fleet.call("spawn", json!({ "as": by, "kind": "claude", "name": name, "cwd": fleet.cwd() })).expect("spawn")
    };
    spawn("human", "lead");
    spawn("claude.lead", "helper");
    fleet.call("dispatch", json!({ "as": "claude.lead", "worker": "claude.helper", "prompt": "Help" })).expect("dispatch");
    let up = |name: &str| {
        let board = page.board();
        board["agents"].as_array().into_iter().flatten().any(|a| a["id"] == json!(name))
    };
    wait_for("the helper's report", || {
        page.board()["agents"].as_array().into_iter().flatten().any(|a| a["back"] == json!("It is done.") && a["id"] == json!("claude.helper"))
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(up("claude.helper"), "closed though nobody asked for it");

    let set = json!({ "method": "settings", "params": { "op": "set", "close_idle_s": 1 } });
    assert_eq!(page.ask("/api/call", Some(set)).0, 200);
    wait_for("closing the helper, then its lead", || !up("claude.helper") && !up("claude.lead"));
    assert!(up(&mine), "closed before its work was looked at");
    let task = page.need("review").expect("still to review")["task"].clone();
    assert_eq!(page.ask("/api/call", Some(json!({ "method": "handle", "params": { "task": task } }))).0, 200);
    wait_for("closing it once accepted", || !up(&mine));
}

/// Asks before it runs a command, and reports what it was answered.
const ASKS: &str = r#"#!/bin/sh
read -r line
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"git push"}}]}}'
  printf '%s\n' '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"c1","input":{"command":"git push"}}}'
  read -r answer
  case "$answer" in *'"deny"'*"Commit it only"*) say=told;; *) say=allowed;; esac
  printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$say\"}"
done
"#;

/// The console of `page` in a real browser, or none when this computer has no Chrome.
async fn open(page: &Page) -> Option<browser::Browser> {
    let Some(mut b) = browser::Browser::start().await else {
        assert!(std::env::var_os("CI").is_none(), "no Chrome in CI");
        eprintln!("SKIPPED: no Chrome on this computer");
        return None;
    };
    b.go(&format!("http://{}/#t={}", page.host, page.token)).await;
    b.until("the console", "typeof board !== 'undefined' && board !== null").await;
    Some(b)
}

// spec: web-console.AC-039
// spec: web-console.AC-041
// spec: web-console.AC-042
// spec: web-console.AC-043
#[test]
fn places_in_a_real_browser_keep_their_address_their_scroll_and_their_order() {
    let fleet = Fleet::new();
    write_script(&fleet.dir.path().join("claude.sh"), ASKS);
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    // Enough of them that the list scrolls in a low window.
    let names: Vec<String> = ["ada", "bob", "cleo", "dora", "emil"].map(|n| format!("claude.{n}")).to_vec();
    for n in &names {
        let name = n.trim_start_matches("claude.");
        fleet.call("spawn", json!({ "as": "human", "kind": "claude", "name": name, "cwd": fleet.cwd(), "permissions": "ask" })).expect("spawn");
        fleet.call("dispatch", json!({ "as": "human", "worker": n, "prompt": "Ship it" })).expect("dispatch");
    }
    wait_for("five questions", || page.board()["needs"].as_array().is_some_and(|n| n.len() == 5));
    fleet.rt.block_on(async {
        let Some(mut b) = open(&page).await else { return };
        b.size(1200, 420).await;

        // An agent is opened from the scrolled list, and Back shows the list where it was.
        b.eval("document.getElementById('side').scrollTop = 120; true").await;
        let scrolled = b.until("a list that scrolls", "document.getElementById('side').scrollTop").await;
        b.eval("go({ view: 'hosts' }); true").await;
        b.until("the computers", "location.hash.startsWith('#/hosts')").await;
        b.eval("history.back(); true").await;
        b.until("the list again", "view === 'work'").await;
        b.until("its scroll", &format!("document.getElementById('side').scrollTop === {scrolled}")).await;

        // The request stands in its card, and the conversation says it only once it is answered.
        b.eval("select('claude.cleo'); true").await;
        b.until("the request", "document.querySelector('#pane .need code')?.textContent.includes('git push')").await;
        let calls = "[...document.querySelectorAll('#pane .talk .call')].filter((c) => c.offsetParent).length";
        b.until("the conversation", "document.querySelector('#pane .talk-say')").await;
        assert_eq!(b.eval(calls).await, json!(0), "the request is shown twice");

        // The address of its changes, opened again, shows its changes.
        b.eval("[...document.querySelectorAll('.talk-tabs .ds-tab')].find((t) => t.textContent === 'Changes').click(); true").await;
        b.until("the address", "location.hash === '#/work/claude.cleo/changes'").await;
        b.eval("window.before = true; location.reload(); true").await;
        b.until("the page again", "!window.before && typeof board !== 'undefined' && board !== null").await;
        b.until("the changes", "document.querySelector('.talk-tabs [aria-selected=true], .talk-tabs [aria-checked=true]')?.textContent === 'Changes'").await;

        // In the graph the nodes stand in the same order after one is answered.
        b.size(1200, 900).await;
        b.eval("go({ view: 'work' }); document.querySelector('[data-look=graph]').click(); true").await;
        let order = "[...document.querySelectorAll('.g-node:not(.you):not(.folded)')].map((n) => [n.getBoundingClientRect().top, n.querySelector('header').textContent]).sort((a, b) => a[0] - b[0]).map((x) => x[1])";
        b.until("five nodes", &format!("{order}.length === 5")).await;
        let was = b.eval(order).await;
        fleet_answer(&page, "claude.bob");
        b.until("the answer", "board.needs.filter((n) => n.type === 'approval').length === 4").await;
        assert_eq!(b.eval(order).await, was, "a node moved when it was answered");

        b.eval("document.querySelector('[data-look=list]').click(); select('claude.bob'); true").await;
        b.until("the call with its answer", &format!("{calls} === 1 && document.querySelector('#pane .talk .call').textContent.includes('You allowed it')")).await;
    });
}

/// Allow what `agent` asks for.
fn fleet_answer(page: &Page, agent: &str) {
    let board = page.board();
    let need = board["needs"].as_array().and_then(|l| l.iter().find(|n| n["agent"] == json!(agent))).expect("its request").clone();
    let (status, got) = page.ask("/api/call", Some(json!({ "method": "approve", "params": { "request_id": need["request"], "allow": true } })));
    assert_eq!(status, 200, "{got}");
}

// spec: web-console.AC-045
#[test]
fn an_agent_that_signed_in_is_ready_without_a_reload() {
    let fleet = Fleet::new();
    let mark = fleet.cwd().join("signed-in");
    write_script(
        &fleet.cwd().join("claude.sh"),
        &format!("#!/bin/sh\n[ \"$1\" = auth ] && [ -e \"{}\" ] && echo '{{\"loggedIn\": true}}' && exit 0\n[ \"$1\" = auth ] && echo '{{\"loggedIn\": false}}' && exit 1\ncat >/dev/null\n", mark.display()),
    );
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    fleet.rt.block_on(async {
        let Some(mut b) = open(&page).await else { return };
        b.eval("window.same = true; go({ view: 'hosts', id: board.computers[0].id }); true").await;
        let press = "[...document.querySelectorAll('#pane button')].find((x) => x.textContent === 'Check again')";
        b.until("the words that it is signed out", &format!("document.querySelector('#pane').textContent.includes('Claude is signed out') && !!{press}")).await;
        std::fs::write(&mark, "").expect("mark");
        b.eval(&format!("{press}.click(); true")).await;
        b.until("Claude ready", "!document.querySelector('#pane').textContent.includes('is signed out') && [...document.querySelectorAll('.kit > div')].some((r) => r.textContent.includes('Claude') && r.textContent.includes('Ready'))").await;
        assert_eq!(b.eval("window.same").await, json!(true), "the page was loaded again");
    });
}

// spec: conversation.AC-002
#[test]
fn words_to_an_agent_that_asks_are_a_no_with_what_to_do_instead() {
    let fleet = Fleet::new();
    write_script(&fleet.dir.path().join("claude.sh"), ASKS);
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let w = fleet
        .call("spawn", json!({ "as": "human", "kind": "claude", "name": "shop", "cwd": fleet.cwd(), "permissions": "ask" }))
        .expect("spawn")["name"]
        .clone();
    let task = fleet.call("dispatch", json!({ "as": "human", "worker": w, "prompt": "Ship it" })).expect("dispatch")["task"].clone();
    wait_for("its question", || page.need("approval").is_some());
    let (status, got) = page.ask("/api/tell", Some(json!({ "agent": w, "text": "Commit it only" })));
    assert_eq!(status, 200, "{got}");
    let end = || fleet.call("result", json!({ "task": task })).expect("task");
    wait_for("its end", || end()["state"] == json!("done"));
    assert_eq!(end()["result"], json!("told"));

    let (status, talk) = page.ask("/api/talk?agent=claude.shop", None);
    assert_eq!(status, 200, "{talk}");
    let items = talk["items"].as_array().expect("items");
    assert_eq!(items[0]["told"]["text"], json!("Ship it"), "{talk}");
    assert_eq!(items[1]["call"]["how"], json!("You did not allow it"), "{talk}");
    assert_eq!(items[2]["told"]["text"], json!("Commit it only"), "{talk}");
    assert_eq!(items[3]["end"]["state"], json!("done"), "{talk}");
}

#[test]
fn the_page_needs_its_key() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    for path in ["/api/board", "/api/events","/api/changes?id=x"] {
        let mut s = TcpStream::connect(&page.host).expect("connect");
        write!(s, "GET {path} HTTP/1.1\r\nHost: {}\r\nconnection: close\r\n\r\n", page.host).expect("send");
        let mut got = String::new();
        s.read_to_string(&mut got).expect("answer");
        assert!(got.starts_with("HTTP/1.1 401"), "{path}: {got}");
    }
}

/// The first line of the answer to a raw request with these header lines.
fn status(host: &str, path: &str, headers: &[&str]) -> u16 {
    let mut s = TcpStream::connect(host).expect("connect");
    let headers: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
    write!(s, "GET {path} HTTP/1.1\r\n{headers}\r\n").expect("send");
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).expect("answer");
    line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or_else(|| panic!("{line:?}"))
}

/// `fleetos standalone`, and the `localhost:<port>` it names.
fn standalone(fleet: &Fleet) -> String {
    let out = fleet
        .command()
        .args(["standalone", "--no-open", "--port", "0"])
        .output()
        .expect("fleetos standalone");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    said.split_once("http://")
        .and_then(|(_, at)| at.split_whitespace().next())
        .unwrap_or_else(|| panic!("no address in {said:?}"))
        .to_owned()
}

// spec: console-access.AC-001
#[test]
fn the_standalone_page_keeps_its_address_over_a_restart_and_closes_when_turned_off() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let host = standalone(&fleet);
    assert!(host.starts_with("localhost:"), "{host}");
    let ui = [format!("Host: {host}"), "X-FleetOS-UI: page".to_owned()];
    let ui: Vec<&str> = ui.iter().map(String::as_str).collect();
    assert_eq!((status(&host, "/", &ui), status(&host, "/api/board", &ui)), (200, 200));

    stop_daemon(&fleet.home);
    drop(daemon);
    let _daemon = fleet.daemon();
    wait_for("the page at the same address", || TcpStream::connect(&host).is_ok());
    assert_eq!(status(&host, "/api/board", &ui), 200);

    // An open stream ends with the page.
    let mut stream = TcpStream::connect(&host).expect("connect");
    write!(stream, "GET /api/stream HTTP/1.1\r\nHost: {host}\r\nX-FleetOS-UI: page\r\n\r\n").expect("send");
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    let mut first = [0u8; 12];
    stream.read_exact(&mut first).expect("the stream");
    assert_eq!(&first, b"HTTP/1.1 200");
    let off = fleet.command().args(["standalone", "--off"]).status().expect("off");
    assert!(off.success());
    let mut rest = Vec::new();
    match stream.read_to_end(&mut rest) {
        Ok(_) => {}
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "the stream stayed open"),
    }
    assert!(TcpStream::connect(&host).is_err(), "the page is still open");
}

// spec: console-access.AC-003
#[test]
fn another_website_cannot_use_the_standalone_page() {
    let fleet = Fleet::new();
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let host = standalone(&fleet);
    let own = format!("Host: {host}");
    let ui = "X-FleetOS-UI: page";
    assert_eq!(status(&host, "/", &["Host: evil.example"]), 403);
    assert_eq!(status(&host, "/api/board", &["Host: evil.example", ui]), 403);
    assert_eq!(status(&host, "/api/board", &[&own]), 403);
    assert_eq!(status(&host, "/api/stream", &[&own]), 403);
    let socket = |origin: &str| {
        let origin = format!("Origin: {origin}");
        status(&host, "/api/attach?worker=claude.x&rows=24&cols=80", &[
            &own, &origin, "Connection: Upgrade", "Upgrade: websocket", "Sec-WebSocket-Version: 13",
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
        ])
    };
    assert_eq!(socket("https://evil.example"), 403);
    assert_eq!(socket(&format!("http://{host}")), 101);
}

// spec: web-console.AC-034
#[test]
fn a_session_has_the_title_and_turn_its_agent_gives() {
    let f = Fleet::new();
    let sessions = f.dir.path().join("claude/sessions");
    std::fs::create_dir_all(&sessions).expect("sessions");
    // This process plays Claude Code: the session's `fleetos mcp` is its child. So a page started
    // here would be an agent's and get no board; board.rs tests what it makes of this.
    let file = sessions.join(format!("{}.json", std::process::id()));
    let write = |v: Value| std::fs::write(&file, v.to_string()).expect("write");
    write(json!({ "name": "home-3f", "nameSource": "derived", "status": "idle", "statusUpdatedAt": 1 }));
    let _daemon = f.daemon();
    let _mcp = Mcp::start(&f.home, "claude", "home", f.cwd());
    let session = || f.call("peers", json!({})).expect("peers")[0].clone();
    wait_for("the session", || session()["working"] == json!(false));
    assert_eq!((&session()["title"], &session()["since"]), (&json!(null), &json!(null)));
    let told = json!({ "name": "Alibaba migration", "nameSource": "auto", "status": "busy",
        "statusUpdatedAt": 1_798_600_000_000_i64, "promptedAt": 1_798_600_000_000_i64 });
    write(told.clone());
    wait_for("its title and turn", || session()["working"] == json!(true));
    assert_eq!((&session()["title"], &session()["since"]), (&json!("Alibaba migration"), &json!("2026-12-30T03:06:40Z")));
    let mut ended = told;
    ended["status"] = json!("idle");
    ended["statusUpdatedAt"] = json!(1_798_600_060_000_i64);
    write(ended);
    wait_for("the end of its turn", || session()["working"] == json!(false));
    assert_eq!(session()["since"], json!("2026-12-30T03:07:40Z"));
    let got = f.call("events", json!({ "kinds": ["session_changed"], "timeout_s": 0 })).expect("events");
    assert!(got["events"].as_array().is_some_and(|l| l.len() >= 3), "{got}");
}
