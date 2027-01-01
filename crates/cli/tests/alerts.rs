//! Alerts to the phones and computers of the person (specs/alerts.md), over a real daemon and
//! page server and a push service of our own.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::client::Presence;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::push_stub::{Device, PushStub, vapid};
use common::{DaemonGuard, stop_daemon, write_script};

/// Takes a task and asks to run a command; what is answered ends the task.
const ASKS: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in
    *'"type":"user"'*)
      say '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"make deploy --prod"}}}' ;;
    *'"behavior":"allow"'*)
      say '{"type":"result","subtype":"success","is_error":false,"result":"Deployed."}' ;;
  esac
done
"#;

/// How long a lead has to answer first, for these tests.
const LEAD_FIRST_MS: u64 = 1500;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(30));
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

struct Page {
    _web: Stopped,
    // Kept open: the page ends when it cannot print.
    _out: BufReader<ChildStdout>,
    host: String,
    token: String,
}

struct Fleet {
    dir: tempfile::TempDir,
    home: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    stub: PushStub,
    /// Whether the processes may push to this computer: only a test says so.
    local: bool,
}

impl Fleet {
    fn new(config: &str) -> Fleet {
        Self::with(config, true)
    }

    fn with(config: &str, local: bool) -> Fleet {
        let dir = tempfile::Builder::new().prefix("al").tempdir_in("/tmp").expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let claude = dir.path().join("claude.sh");
        write_script(&claude, ASKS);
        std::fs::write(
            home.join("config.toml"),
            format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n{config}", claude.display()),
        )
        .expect("config");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        Fleet { dir, home, rt, client, stub: PushStub::start(), local }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        c.env("FLEETOS_HOME", &self.home)
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            .env("FLEETOS_TEST_LEAD_FIRST_MS", LEAD_FIRST_MS.to_string())
            .env("FLEETOS_TEST_PUSH_TIMEOUT_MS", "1500")
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .env_remove("FLEETOS_TEST_PUSH_ALLOW_LOCAL")
            .stderr(Stdio::null());
        if self.local {
            c.env("FLEETOS_TEST_PUSH_ALLOW_LOCAL", "1");
        }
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

    /// `alerts` as the person.
    fn alerts(&self, params: Value) -> Result<Value, String> {
        let mut p = params;
        p["as"] = json!("human");
        self.call("alerts", p)
    }

    fn page(&self) -> Page {
        let mut web = self.command().args(["console", "--web", "--no-open", "--port", "0"]).stdout(Stdio::piped()).spawn().expect("web");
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

    /// Sign a device up at the push service's `path`; its id.
    fn sign_up(&self, name: &str, path: &str, device: &Device) -> String {
        let got = self
            .alerts(json!({ "op": "add", "name": name, "endpoint": self.stub.endpoint(path), "p256dh": device.p256dh(), "auth": device.auth() }))
            .expect("signed up");
        got["id"].as_str().expect("an id").to_owned()
    }

    /// Say what is on the board as the page server does, so that the first device's start is over.
    /// Whoever says it first, the entries are not new to the first device, and not told twice.
    fn settle(&self, board: &[Value]) {
        let entries: Vec<Value> = board
            .iter()
            .map(|n| json!({ "key": format!("{}|{}", n["type"].as_str().unwrap_or(""), n["id"].as_str().unwrap_or("")), "title": "T", "body": "B", "at": "" }))
            .collect();
        let present: Vec<Value> = entries.iter().map(|e| e["key"].clone()).collect();
        self.alerts(json!({ "op": "notify", "entries": entries, "present": present })).expect("notify");
    }

    /// A worker of `lead`, asking to run a command its lead answers; the request.
    fn ask_of(&self, lead: &str, worker: &str) -> String {
        let task = self.call("dispatch", json!({ "as": lead, "worker": worker, "prompt": "Deploy the shop" })).expect("dispatch")["task"]
            .as_str()
            .expect("a task")
            .to_owned();
        let mut request = None;
        wait_for("the request", || {
            request = self
                .call("approvals", json!({}))
                .ok()
                .and_then(|a| a.as_array()?.iter().find(|a| a["task"] == json!(task)).map(|a| a["request_id"].as_str().unwrap_or("").to_owned()));
            request.is_some()
        });
        request.expect("a request")
    }
}

impl Page {
    fn request(&self, method: &str, path: &str, body: Option<Value>, token: bool) -> (u16, String, String) {
        let mut s = TcpStream::connect(&self.host).expect("connect");
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let auth = if token { format!("x-fleetos-token: {}\r\n", self.token) } else { String::new() };
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{auth}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            self.host,
            body.len()
        )
        .expect("send");
        let mut bytes = Vec::new();
        s.read_to_end(&mut bytes).expect("answer");
        let got = String::from_utf8_lossy(&bytes).into_owned();
        let status = got.split_whitespace().nth(1).and_then(|c| c.parse().ok()).expect("a status");
        let (head, text) = got.split_once("\r\n\r\n").unwrap_or((&got, ""));
        let kind = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-type:").map(|v| v.trim().to_owned())).unwrap_or_default();
        (status, kind, text.to_owned())
    }

    fn board(&self) -> Value {
        let (status, _, body) = self.request("GET", "/api/board", None, true);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).expect("json")
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array().expect("a list").iter().map(|d| d["name"].as_str().unwrap_or("").to_owned()).collect()
}

// spec: alerts.AC-002
// spec: alerts.AC-003
// spec: alerts.R-001
// spec: alerts.R-008
#[test]
fn an_entry_is_alerted_once_to_each_device_without_its_command_also_over_a_restart() {
    let notes = TempNote::new();
    let fleet = Fleet::new(&format!("[notify]\ncommand = [\"{}\"]\n", notes.script.display()));
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let page = fleet.page();

    // A request already waits when the first device signs up: it is not new to it.
    let worker = fleet.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();
    let first = fleet.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": "Check the shop" })).expect("dispatch");
    wait_for("the first request", || fleet.call("approvals", json!({})).is_ok_and(|a| a.as_array().is_some_and(|a| !a.is_empty())));
    let (phone, laptop) = (Device::new(3), Device::new(5));
    fleet.sign_up("Phone", "/phone", &phone);
    fleet.sign_up("Laptop", "/laptop", &laptop);
    fleet.settle(page.board()["needs"].as_array().expect("needs"));
    assert!(first["task"].is_string());

    // A new one: each device gets one alert, in the words of the entry and the work, never the command.
    let second = fleet.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();
    fleet.call("dispatch", json!({ "as": "human", "worker": second, "prompt": "Deploy the shop" })).expect("dispatch");
    let on_phone = fleet.stub.wait("/phone", 1, Duration::from_secs(15));
    let on_laptop = fleet.stub.wait("/laptop", 1, Duration::from_secs(15));
    assert_eq!((on_phone.len(), on_laptop.len()), (1, 1), "one each");
    let said = phone.read(&on_phone[0]);
    assert_eq!(said["title"], json!("Wants your OK"), "{said}");
    assert!(said["body"].as_str().is_some_and(|b| b.contains("shop")), "{said}");
    assert_eq!(said["at"], json!(second), "{said}");
    let text = said.to_string();
    assert!(!text.contains("make deploy") && !text.contains("--prod") && !text.contains("Bash"), "the command is in {text}");
    assert_eq!(laptop.read(&on_laptop[0])["body"], said["body"]);
    // Signed with this server's key, for the origin of the push service.
    let (key, audience) = vapid(&on_phone[0]);
    assert_eq!(key, fleet.alerts(json!({ "op": "key" })).expect("key")["key"].as_str().expect("key"));
    assert_eq!(audience, format!("http://{}", fleet.stub.addr));
    // The command for [notify] works as before.
    wait_for("the notify command", || std::fs::read_to_string(&notes.file).is_ok_and(|t| t.contains("approval_needed")));

    // A restart of the page server is not a new entry: what was sent is kept by fleetosd.
    drop(page);
    let page = fleet.page();
    wait_for("the request on the board again", || page.board()["needs"].as_array().is_some_and(|n| n.len() >= 2));
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!((fleet.stub.hits("/phone").len(), fleet.stub.hits("/laptop").len()), (1, 1), "an entry was sent twice");
    drop(daemon);
}

// spec: alerts.R-001
#[test]
fn the_first_device_does_not_get_what_was_there_when_it_signed_up_but_gets_what_comes_after() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let ask = |prompt: &str| {
        let worker = fleet.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();
        fleet.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": prompt })).expect("dispatch");
        worker
    };
    ask("Check the shop");
    wait_for("the first request", || page.board()["needs"].as_array().is_some_and(|n| !n.is_empty()));
    let phone = Device::new(3);
    fleet.sign_up("Phone", "/phone", &phone);
    // The page server sees it at once; it gets no alert for what was there.
    std::thread::sleep(Duration::from_millis(3000));
    assert!(fleet.stub.hits("/phone").is_empty(), "an entry that was there was sent");
    let second = ask("Deploy the shop");
    let got = fleet.stub.wait("/phone", 1, Duration::from_secs(15));
    assert_eq!(got.len(), 1);
    assert_eq!(phone.read(&got[0])["at"], json!(second));
}

// spec: alerts.R-001
#[test]
fn an_entry_is_not_alerted_again_after_fleetosd_restarts() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let d = Device::new(2);
    fleet.sign_up("Phone", "/phone", &d);
    fleet.settle(&[]);
    let tell = || {
        fleet
            .alerts(json!({ "op": "notify", "entries": [{ "key": "review|task:t1", "title": "Ready to review", "body": "Fix it", "at": "task:t1" }], "present": ["review|task:t1"] }))
            .expect("notify")
    };
    tell();
    assert_eq!(fleet.stub.wait("/phone", 1, Duration::from_secs(10)).len(), 1);
    stop_daemon(&fleet.home);
    drop(daemon);
    let _again = fleet.daemon();
    tell();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fleet.stub.hits("/phone").len(), 1, "it was sent again");
    // The device is still signed up after the restart.
    assert_eq!(names(&fleet.alerts(json!({ "op": "list" })).expect("list")), ["Phone"]);
}

/// A `[notify]` command that keeps what it is told.
struct TempNote {
    _dir: tempfile::TempDir,
    script: PathBuf,
    file: PathBuf,
}

impl TempNote {
    fn new() -> TempNote {
        let dir = tempfile::Builder::new().prefix("no").tempdir_in("/tmp").expect("tempdir");
        let (script, file) = (dir.path().join("notify.sh"), dir.path().join("told"));
        write_script(&script, &format!("#!/bin/sh\ncat >> {}\n", file.display()));
        TempNote { _dir: dir, script, file }
    }
}

// spec: alerts.AC-001
#[test]
fn a_request_its_lead_answers_within_its_minute_gets_no_alert_and_one_it_does_not_answer_gets_one_when_the_minute_is_over() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let phone = Device::new(7);
    fleet.sign_up("Phone", "/phone", &phone);
    fleet.settle(&[]);

    // An agent session that supervises a worker, so that the request is its to answer first.
    let lead = fleet
        .rt
        .block_on(Presence::register(&Paths::new(&fleet.home), json!({ "kind": "claude", "project": "home" })))
        .expect("a session");
    let worker = fleet.call("spawn", json!({ "as": lead.name, "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();

    let request = fleet.ask_of(&lead.name, &worker);
    wait_for("the request among the needs, held back for its lead", || {
        page.board()["needs"].as_array().is_some_and(|n| n.iter().any(|n| n["type"] == json!("approval") && n["mine"] == json!(false)))
    });
    fleet.call("approve", json!({ "as": lead.name, "request_id": request, "allow": true })).expect("the lead answers");
    // Its minute is over, and nothing was sent.
    std::thread::sleep(Duration::from_millis(LEAD_FIRST_MS + 2500));
    assert!(fleet.stub.hits("/phone").is_empty(), "an alert was sent: {:?}", fleet.stub.hits("/phone"));

    // One the lead does not answer is alerted when its minute is over, with no event to wake it.
    fleet.ask_of(&lead.name, &worker);
    let asked = Instant::now();
    let got = fleet.stub.wait("/phone", 1, Duration::from_secs(15));
    assert_eq!(got.len(), 1, "no alert came");
    assert!(got[0].at.duration_since(asked) >= Duration::from_millis(LEAD_FIRST_MS / 2), "it was sent before its minute was over");
    assert_eq!(phone.read(&got[0])["title"], json!("Wants your OK"));
}

// spec: alerts.R-001
// spec: alerts.R-004
// spec: alerts.R-006
// spec: alerts.AC-005
#[test]
fn a_device_gets_an_entry_once_not_while_its_page_is_in_front_and_is_forgotten_when_gone() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(4));
    let id_a = fleet.sign_up("A", "/a", &a);
    fleet.sign_up("B", "/b", &b);
    let id_c = fleet.sign_up("C", "/gone", &c);
    fleet.settle(&[]);
    let entry = |key: &str| json!({ "key": key, "title": "Wants your OK", "body": "Run the tests. Shop", "at": "claude.shop.w1" });
    let tell = |entries: Vec<Value>, present: &[&str]| {
        fleet.alerts(json!({ "op": "notify", "entries": entries, "present": present })).expect("notify")
    };

    // The same entry again is not new. One of the same key after it was gone is.
    fleet.stub.answer("/gone", 410);
    tell(vec![entry("approval|ask:1")], &["approval|ask:1"]);
    assert_eq!(fleet.stub.wait("/a", 1, Duration::from_secs(10)).len(), 1);
    tell(vec![entry("approval|ask:1")], &["approval|ask:1"]);
    tell(vec![], &[]);
    tell(vec![entry("approval|ask:1")], &["approval|ask:1"]);
    assert_eq!(fleet.stub.wait("/a", 2, Duration::from_secs(10)).len(), 2);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((fleet.stub.hits("/a").len(), fleet.stub.hits("/b").len()), (2, 2));

    // The service said 410 for C: it is not listed any more. A and B are.
    wait_for("the gone device to be forgotten", || names(&fleet.alerts(json!({ "op": "list" })).expect("list")) == ["A", "B"]);
    assert!(fleet.alerts(json!({ "op": "try", "id": id_c })).is_err());
    assert_eq!(fleet.stub.hits("/gone").len(), 1, "it is not tried again when it is gone");

    // A device whose page is in front gets nothing; when it is not, it does.
    fleet.alerts(json!({ "op": "front", "id": id_a, "front": true })).expect("front");
    tell(vec![entry("approval|ask:2")], &["approval|ask:2"]);
    assert_eq!(fleet.stub.wait("/b", 3, Duration::from_secs(10)).len(), 3);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(fleet.stub.hits("/a").len(), 2, "an alert reached a page in front");
    fleet.alerts(json!({ "op": "front", "id": id_a, "front": false })).expect("front");
    tell(vec![entry("approval|ask:3")], &["approval|ask:3"]);
    assert_eq!(fleet.stub.wait("/a", 3, Duration::from_secs(10)).len(), 3);
}

// spec: alerts.R-006
#[test]
fn a_failure_other_than_gone_is_tried_twice_more_and_the_device_stays() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let d = Device::new(9);
    fleet.sign_up("Flaky", "/flaky", &d);
    fleet.settle(&[]);
    fleet.stub.answer("/flaky", 500);
    fleet.alerts(json!({ "op": "notify", "entries": [{ "key": "k", "title": "T", "body": "B", "at": "" }], "present": ["k"] })).expect("notify");
    assert_eq!(fleet.stub.wait("/flaky", 3, Duration::from_secs(15)).len(), 3);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(fleet.stub.hits("/flaky").len(), 3, "three tries and no more");
    assert_eq!(names(&fleet.alerts(json!({ "op": "list" })).expect("list")), ["Flaky"]);
}

// spec: alerts.R-003
#[test]
fn a_device_is_listed_tried_and_removed_and_only_the_person_does_it() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let d = Device::new(6);
    // From the page, as its button does.
    let (status, _, body) = page.request(
        "POST",
        "/api/call",
        Some(json!({ "method": "alerts", "params": { "op": "add", "name": "Phone", "endpoint": fleet.stub.endpoint("/p"), "p256dh": d.p256dh(), "auth": d.auth() } })),
        true,
    );
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).expect("json")["id"].as_str().expect("id").to_owned();
    let list = fleet.alerts(json!({ "op": "list" })).expect("list");
    assert_eq!((list[0]["name"].clone(), list[0]["last_at"].clone()), (json!("Phone"), Value::Null));
    assert!(list[0]["added_at"].is_number());

    let (status, _, body) = page.request("POST", "/api/call", Some(json!({ "method": "alerts", "params": { "op": "try", "id": id } })), true);
    assert_eq!(status, 200, "{body}");
    let hit = fleet.stub.wait("/p", 1, Duration::from_secs(10));
    assert_eq!(d.read(&hit[0])["body"], json!("This is a try. Alerts reach Phone."));
    assert!(fleet.alerts(json!({ "op": "list" })).expect("list")[0]["last_at"].is_number());

    // Not an agent, and not the page without its token.
    for agent in ["claude.shop.w1", "claude.home.1"] {
        let got = fleet.call("alerts", json!({ "as": agent, "op": "list" }));
        assert!(got.is_err_and(|e| e.contains("only the human")), "{agent}");
    }
    let (status, _, _) = page.request("POST", "/api/call", Some(json!({ "method": "alerts", "params": { "op": "list" } })), false);
    assert!(status == 401 || status == 403, "{status}");

    let (status, _, _) = page.request("POST", "/api/call", Some(json!({ "method": "alerts", "params": { "op": "remove", "id": id } })), true);
    assert_eq!(status, 200);
    assert_eq!(fleet.alerts(json!({ "op": "list" })).expect("list"), json!([]));
    assert!(fleet.alerts(json!({ "op": "try", "id": id })).is_err_and(|e| e.contains("not signed up")));
}

// spec: alerts.R-007
#[test]
fn only_https_addresses_outside_this_network_are_signed_up() {
    // No test option: this is a daemon as it runs for the person.
    let fleet = Fleet::with("", false);
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let d = Device::new(8);
    let add = |endpoint: &str| {
        fleet.alerts(json!({ "op": "add", "name": "X", "endpoint": endpoint, "p256dh": d.p256dh(), "auth": d.auth() }))
    };
    for bad in [
        "http://push.example.com/x",
        "https://localhost/x",
        "https://127.0.0.1/x",
        "https://10.1.2.3/x",
        "https://192.168.0.9:8443/x",
        "https://169.254.169.254/latest",
        "https://[::1]/x",
        "https://user:pw@push.example.com/x",
        "file:///etc/passwd",
        "not an address",
    ] {
        assert!(add(bad).is_err(), "{bad} was signed up");
    }
    assert_eq!(fleet.alerts(json!({ "op": "list" })).expect("list"), json!([]));
    // Keys that are not a device's are refused too.
    let keys = fleet.alerts(json!({ "op": "add", "name": "X", "endpoint": "https://8.8.8.8/x", "p256dh": "AAAA", "auth": d.auth() }));
    assert!(keys.is_err_and(|e| e.contains("key")));
}

// spec: alerts.R-005
#[test]
fn the_key_is_made_once_and_only_its_owner_reads_its_file() {
    use std::os::unix::fs::PermissionsExt;
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let key = fleet.alerts(json!({ "op": "key" })).expect("key")["key"].as_str().expect("key").to_owned();
    assert_eq!(key.len(), 87, "65 bytes in base64url");
    let file = fleet.home.join("alerts-key");
    assert_eq!(std::fs::metadata(&file).expect("the key file").permissions().mode() & 0o777, 0o600);
    // The same key after a restart.
    stop_daemon(&fleet.home);
    let _again = fleet.daemon();
    assert_eq!(fleet.alerts(json!({ "op": "key" })).expect("key")["key"], json!(key));
}

// spec: alerts.R-003
#[test]
fn the_page_can_be_installed_and_has_its_service_worker_that_caches_nothing() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let page = fleet.page();
    let (status, kind, body) = page.request("GET", "/sw.js", None, false);
    assert_eq!((status, kind.as_str()), (200, "text/javascript; charset=utf-8"));
    assert!(body.contains("showNotification") && body.contains("notificationclick") && body.contains("openWindow"));
    assert!(!body.contains("caches.") && !body.contains("'fetch'"), "the worker must not cache or serve requests");
    let (status, kind, body) = page.request("GET", "/manifest.webmanifest", None, false);
    assert_eq!((status, kind.as_str()), (200, "application/manifest+json"));
    let manifest: Value = serde_json::from_str(&body).expect("json");
    assert_eq!((manifest["display"].clone(), manifest["start_url"].clone()), (json!("standalone"), json!("/")));
    let icons = manifest["icons"].as_array().expect("icons");
    let has = |size: &str, purpose: &str| icons.iter().any(|i| i["sizes"] == json!(size) && i["purpose"] == json!(purpose) && i["type"] == json!("image/png"));
    assert!(has("192x192", "any") && has("512x512", "any") && has("512x512", "maskable"), "{icons:?}");
    for icon in icons {
        let (status, kind, _) = page.request("GET", icon["src"].as_str().expect("src"), None, false);
        assert_eq!((status, kind.as_str()), (200, "image/png"), "{icon}");
    }
    let (_, _, index) = page.request("GET", "/", None, true);
    assert!(index.contains("rel=\"manifest\"") && index.contains("/alerts.js"));
}

/// An address nobody listens at: a push service that is down.
fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    format!("http://{}/down", l.local_addr().expect("addr"))
}

fn one(key: &str) -> Value {
    json!({ "key": key, "title": "Wants your OK", "body": "Run the tests. Shop", "at": "claude.shop.w1" })
}

// spec: alerts.R-006
#[test]
fn a_push_service_that_is_down_or_slow_holds_back_no_other_device_and_no_call() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let (up, down, slow) = (Device::new(1), Device::new(2), Device::new(3));
    fleet.sign_up("Up", "/up", &up);
    let added = fleet.alerts(json!({ "op": "add", "name": "Down", "endpoint": closed_port(), "p256dh": down.p256dh(), "auth": down.auth() })).expect("add");
    let down_id = added["id"].as_str().expect("id").to_owned();
    let slow_id = fleet.sign_up("Slow", "/slow", &slow);
    fleet.settle(&[]);
    fleet.stub.slow("/slow", 4000);

    // The notify call itself does not wait for any service.
    let began = Instant::now();
    fleet.alerts(json!({ "op": "notify", "entries": [one("k1")], "present": ["k1"] })).expect("notify");
    assert!(began.elapsed() < Duration::from_secs(2), "notify waited for a push service: {:?}", began.elapsed());
    let got = fleet.stub.wait("/up", 1, Duration::from_secs(3));
    assert_eq!(got.len(), 1, "the device that works waited for the others");
    assert!(got[0].at.duration_since(began) < Duration::from_secs(3));

    // A try the person waits for says what failed, on time, and is not repeated.
    let began = Instant::now();
    let err = fleet.alerts(json!({ "op": "try", "id": down_id })).expect_err("down");
    assert!(began.elapsed() < Duration::from_secs(5) && err.contains("did not arrive"), "{err} after {:?}", began.elapsed());
    let began = Instant::now();
    let err = fleet.alerts(json!({ "op": "try", "id": slow_id })).expect_err("slow");
    assert!(began.elapsed() < Duration::from_secs(5), "{err} after {:?}", began.elapsed());
    assert!(!fleet.stub.hits("/slow").is_empty());

    // Neither is forgotten: the next entry reaches the one that works, and both are still listed.
    fleet.alerts(json!({ "op": "notify", "entries": [one("k2")], "present": ["k1", "k2"] })).expect("notify");
    assert_eq!(fleet.stub.wait("/up", 2, Duration::from_secs(5)).len(), 2);
    assert_eq!(names(&fleet.alerts(json!({ "op": "list" })).expect("list")), ["Up", "Down", "Slow"]);
}

// spec: alerts.R-002
#[test]
fn many_new_entries_at_once_are_one_alert_and_a_few_are_each_their_own() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let d = Device::new(6);
    fleet.sign_up("Phone", "/phone", &d);
    fleet.settle(&[]);
    let keys: Vec<String> = (0..12).map(|i| format!("approval|ask:{i}")).collect();
    let entries: Vec<Value> = keys.iter().map(|k| one(k)).collect();
    fleet.alerts(json!({ "op": "notify", "entries": entries, "present": keys })).expect("notify");
    let got = fleet.stub.wait("/phone", 1, Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fleet.stub.hits("/phone").len(), 1, "twelve alerts flooded the phone");
    assert_eq!(d.read(&got[0])["body"], json!("12 things need you"));
    // They are sent: the same twelve are not new the next time.
    let entries: Vec<Value> = keys.iter().map(|k| one(k)).collect();
    fleet.alerts(json!({ "op": "notify", "entries": entries, "present": keys })).expect("notify");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fleet.stub.hits("/phone").len(), 1);
    // Three are three.
    let more: Vec<String> = (20..23).map(|i| format!("approval|ask:{i}")).collect();
    let mut present = keys.clone();
    present.extend(more.clone());
    fleet.alerts(json!({ "op": "notify", "entries": more.iter().map(|k| one(k)).collect::<Vec<_>>(), "present": present })).expect("notify");
    assert_eq!(fleet.stub.wait("/phone", 4, Duration::from_secs(10)).len(), 4);
}

// spec: alerts.R-001
#[test]
fn the_page_server_recovers_when_fleetosd_was_away_and_when_it_restarts_during_a_hold() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let daemon = fleet.daemon();
    let d = Device::new(7);
    fleet.sign_up("Phone", "/phone", &d);
    fleet.settle(&[]);
    let page = fleet.page();
    // fleetosd goes away and comes back: the page server, which stayed, alerts the next request.
    stop_daemon(&fleet.home);
    drop(daemon);
    std::thread::sleep(Duration::from_millis(1500));
    let _again = fleet.daemon();
    let worker = fleet.call("spawn", json!({ "as": "human", "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();
    fleet.ask_of("human", &worker);
    let got = fleet.stub.wait("/phone", 1, Duration::from_secs(20));
    assert_eq!(got.len(), 1, "the page server did not recover");
    let _ = page;
}

// spec: alerts.R-001
#[test]
fn a_page_server_that_restarts_while_a_request_is_held_still_alerts_it_once() {
    let fleet = Fleet::new("");
    let _guard = DaemonGuard::new(&fleet.home);
    let _daemon = fleet.daemon();
    let d = Device::new(8);
    fleet.sign_up("Phone", "/phone", &d);
    fleet.settle(&[]);
    let page = fleet.page();
    let lead = fleet
        .rt
        .block_on(Presence::register(&Paths::new(&fleet.home), json!({ "kind": "claude", "project": "home" })))
        .expect("a session");
    let worker = fleet.call("spawn", json!({ "as": lead.name, "kind": "claude", "cwd": fleet.cwd() })).expect("spawn")["name"].as_str().expect("name").to_owned();
    fleet.ask_of(&lead.name, &worker);
    wait_for("the request on the board", || page.board()["needs"].as_array().is_some_and(|n| !n.is_empty()));
    drop(page);
    let page = fleet.page();
    wait_for("the request on the board again", || page.board()["needs"].as_array().is_some_and(|n| !n.is_empty()));
    assert!(fleet.stub.hits("/phone").is_empty(), "alerted inside the minute");
    let got = fleet.stub.wait("/phone", 1, Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!((got.len(), fleet.stub.hits("/phone").len()), (1, 1));
}
