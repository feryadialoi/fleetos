//! The console page with a sign-in, and computers that join it with `fleetos login`, over real
//! daemons and a stand-in for Google (specs/console-access.md).

mod common;
mod google_stub;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::client::Presence;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::push_stub::{Device, PushStub};
use common::{DaemonGuard, write_script};
use google_stub::{CLIENT_ID, CLIENT_SECRET, Flaw, GoogleStub, Person};

/// Takes one task and asks to run a command; what is answered ends the task.
const ASKS: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in
    *'"type":"user"'*)
      say '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"make deploy"}}}' ;;
    *'"behavior":"allow"'*)
      say '{"type":"result","subtype":"success","is_error":false,"result":"Deployed."}' ;;
  esac
done
"#;

/// A terminal agent that keeps what is typed in the file `typed` beside it.
const TYPED: &str = r#"#!/bin/sh
stty -echo raw
printf '\033]7501;state=idle:app=claude-code\007'
exec cat > "$(dirname "$0")/typed"
"#;

struct Stopped(Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(30));
    }
}

struct Computer {
    home: PathBuf,
    client: Client,
    // Stops it in good order; what is left is killed.
    _guard: DaemonGuard,
    _daemon: Stopped,
}

struct World {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    google: GoogleStub,
    http: reqwest::Client,
    url: String,
}

struct Got {
    status: u16,
    cookies: Vec<String>,
    location: String,
    body: String,
}

impl Got {
    /// The value a cookie was set to.
    fn cookie(&self, name: &str) -> Option<&str> {
        let set = self.cookies.iter().find_map(|c| c.strip_prefix(name)?.strip_prefix('='))?;
        set.split(';').next().filter(|v| !v.is_empty())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

impl World {
    fn new() -> World {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let google = rt.block_on(GoogleStub::start("127.0.0.1:0"));
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        World {
            // Short: a holder's socket may have about 100 bytes.
            dir: tempfile::Builder::new().prefix("fl").tempdir_in("/tmp").expect("tempdir"),
            rt,
            google,
            http,
            url: format!("http://localhost:{port}"),
        }
    }

    fn login_config(&self) -> String {
        format!(
            "[login]\nurl = \"{}\"\nport = {}\nissuer = \"{}\"\ngoogle_client_id = \"{CLIENT_ID}\"\n\
             google_client_secret = \"{CLIENT_SECRET}\"\nowners = [\"ada@example.com\"]\n",
            self.url,
            self.url.rsplit(':').next().expect("port"),
            self.google.url
        )
    }

    fn computer(&self, name: &str, script: &str, config: &str) -> Computer {
        let home = self.dir.path().join(name);
        std::fs::create_dir_all(&home).expect("home");
        let claude = home.join("claude.sh");
        write_script(&claude, script);
        let config = format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n{config}",
            claude.display()
        );
        std::fs::write(home.join("config.toml"), config).expect("config");
        let daemon = Self::command(&home).arg("daemon").stdout(Stdio::null()).spawn().expect("daemon");
        let c = Computer {
            client: Client::new(Paths::new(&home)),
            _guard: DaemonGuard::new(&home),
            _daemon: Stopped(daemon),
            home,
        };
        wait_for("the daemon answering", || self.call(&c, "ping", json!(null)).is_ok());
        c
    }

    fn command(home: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetos"));
        c.env("FLEETOS_HOME", home)
            // Only tests say so: the push service of the alert tests is on this computer.
            .env("FLEETOS_TEST_PUSH_ALLOW_LOCAL", "1")
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stderr(Stdio::null());
        c
    }

    fn call(&self, c: &Computer, method: &str, params: Value) -> Result<Value, String> {
        self.rt.block_on(c.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn send(&self, req: reqwest::RequestBuilder) -> Got {
        self.rt.block_on(async {
            let res = req.send().await.expect("answer");
            let all = |n: &str| -> Vec<String> {
                res.headers().get_all(n).iter().map(|v| v.to_str().expect("text").to_owned()).collect()
            };
            Got {
                status: res.status().as_u16(),
                cookies: all("set-cookie"),
                location: all("location").pop().unwrap_or_default(),
                body: res.text().await.expect("body"),
            }
        })
    }

    fn get(&self, path: &str, cookie: &str) -> Got {
        let req = self.http.get(format!("{}{path}", self.url));
        self.send(req.header("cookie", cookie).header("x-fleetos-ui", "page"))
    }

    fn post(&self, path: &str, cookie: &str, body: Value) -> Got {
        let req = self.http.post(format!("{}{path}", self.url)).json(&body);
        self.send(req.header("cookie", cookie).header("x-fleetos-ui", "page"))
    }

    /// Start a sign-in: the browser's cookie and the address at Google.
    fn begin(&self, next: &str) -> (String, String) {
        let got = self.get(&format!("/auth/google/start?next={next}"), "");
        assert_eq!(got.status, 303, "{}", got.body);
        let c = got.cookie("__Host-fleetos-signin").expect("a cookie");
        (format!("__Host-fleetos-signin={c}"), got.location)
    }

    fn back(&self, cookie: &str, code: &str, state: &str) -> Got {
        self.get(&format!("/auth/google/callback?code={code}&state={state}"), cookie)
    }

    /// Sign in as the owner: the cookie of the session.
    fn sign_in(&self) -> String {
        let (cookie, at) = self.begin("/");
        let (code, state) = self.google.agree(&at, &Person::named("Ada"), Flaw::None);
        let got = self.back(&cookie, &code, &state);
        let set = got.cookies.iter().find(|c| c.starts_with("__Host-fleetos=")).expect("a session");
        for part in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/"] {
            assert!(set.contains(part), "{set}");
        }
        format!("__Host-fleetos={}", got.cookie("__Host-fleetos").expect("a session"))
    }

    fn page_up(&self) {
        let host = self.url.trim_start_matches("http://").to_owned();
        wait_for("the page", || TcpStream::connect(&host).is_ok());
    }
}

/// For trying the pages by hand: a Google stand-in at this address until it is stopped.
/// `FLEETOS_TEST_GOOGLE=127.0.0.1:7496 cargo test -p fleetos --test login -- --ignored`
#[test]
#[ignore = "runs until it is stopped"]
fn a_google_to_sign_in_with_by_hand() {
    let at = std::env::var("FLEETOS_TEST_GOOGLE").expect("FLEETOS_TEST_GOOGLE");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _google = rt.block_on(GoogleStub::start(&at));
    rt.block_on(std::future::pending::<()>());
}

// spec: console-access.AC-002
// spec: console-access.AC-005
#[test]
fn a_page_with_a_sign_in_is_not_also_standalone_and_says_what_is_missing() {
    let w = World::new();
    let c = w.computer("server", ASKS, &w.login_config());
    let out = World::command(&c.home)
        .args(["standalone", "--no-open"])
        .stderr(Stdio::piped())
        .output()
        .expect("standalone");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("[login]") && said.contains("fleetos standalone"), "{said}");

    let part = w.computer("part", ASKS, "[login]\ngoogle_client_id = \"x\"\n");
    let out = World::command(&part.home)
        .args(["standalone", "--no-open", "--port", "0"])
        .stderr(Stdio::piped())
        .output()
        .expect("standalone");
    assert!(!out.status.success(), "{out:?}");
}

// spec: console-access.AC-006
// spec: console-access.AC-007
#[test]
fn only_an_owner_with_a_valid_answer_of_google_gets_a_session() {
    let w = World::new();
    let _c = w.computer("server", ASKS, &w.login_config());
    w.page_up();
    let first = w.get("/", "");
    assert!(first.body.contains("Sign in with Google") && !first.body.contains("app.js"), "{}", first.body);
    assert_eq!(w.get("/api/board", "").status, 401);
    assert_eq!(w.get("/api/board", "__Host-fleetos=guess").status, 401);

    let refused = |cookie: &str, code: &str, state: &str, why: &str| {
        let got = w.back(cookie, code, state);
        assert_eq!((got.status, got.cookie("__Host-fleetos")), (403, None), "{why}: {}", got.body);
    };
    let ada = Person::named("Ada");
    for flaw in [Flaw::Nonce, Flaw::Audience, Flaw::Issuer, Flaw::Signature, Flaw::Expired] {
        let (cookie, at) = w.begin("/");
        let (code, state) = w.google.agree(&at, &ada, flaw);
        refused(&cookie, &code, &state, &format!("{flaw:?}"));
    }
    for person in [Person::named("Eve"), Person { verified: false, ..ada.clone() }] {
        let (cookie, at) = w.begin("/");
        let (code, state) = w.google.agree(&at, &person, Flaw::None);
        refused(&cookie, &code, &state, &format!("{person:?}"));
    }
    let (cookie, at) = w.begin("/");
    let (code, state) = w.google.agree(&at, &ada, Flaw::None);
    refused("", &code, &state, "another browser");
    refused(&cookie, &code, "other", "another state");
    refused(&cookie, &code, &state, "a used reference");

    let session = w.sign_in();
    let board = w.get("/api/board", &session);
    assert_eq!((board.status, &board.json()["me"]), (200, &json!("ada@example.com")));
    assert!(w.get("/", &session).body.contains("app.js"));
    // Without the page's own header it may be another website's request.
    let bare = w.http.get(format!("{}/api/board", w.url)).header("cookie", &session);
    assert_eq!(w.send(bare).status, 403);
    // The same address with another Google account is another person.
    let (cookie, at) = w.begin("/");
    let other = Person { subject: "someone-else".into(), ..ada };
    let (code, state) = w.google.agree(&at, &other, Flaw::None);
    refused(&cookie, &code, &state, "another subject");
}

/// A client's websocket message, masked with zeros.
fn typed(text: &str) -> Vec<u8> {
    let mut f = vec![0x82, 0x80 | u8::try_from(text.len() + 1).expect("short"), 0, 0, 0, 0, 0];
    f.extend(text.bytes());
    f
}

/// Start `GET path` as the signed-in browser: the connection, and the status it got.
fn open(w: &World, session: &str, path: &str, more: &str) -> (TcpStream, String) {
    let host = w.url.trim_start_matches("http://");
    let mut s = TcpStream::connect(host).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {session}\r\n{more}\r\n").expect("send");
    let mut first = [0u8; 12];
    s.read_exact(&mut first).expect("answer");
    (s, String::from_utf8_lossy(&first).into_owned())
}

/// The headers that make it a websocket, from a page at `origin`.
fn upgrade(origin: &str) -> String {
    format!(
        "Origin: {origin}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    )
}

// spec: console-access.AC-008
#[test]
fn ending_a_session_closes_its_terminal_and_stream() {
    let w = World::new();
    let c = w.computer("server", TYPED, &format!("[workers]\nterminal = [\"claude\"]\n{}", w.login_config()));
    w.page_up();
    let spawn = json!({ "as": "human", "kind": "claude", "tier": "standard", "name": "typist", "cwd": c.home });
    w.call(&c, "spawn", spawn).expect("spawn");
    let (session, other) = (w.sign_in(), w.sign_in());
    let open = |path: &str, more: &str| open(&w, &session, path, more);
    let at = "/api/attach?worker=claude.typist&rows=24&cols=80";
    assert_eq!(open(at, &upgrade("https://evil.example")).1, "HTTP/1.1 403");
    let (mut term, status) = open(at, &upgrade(&w.url));
    assert_eq!(status, "HTTP/1.1 101");
    let (mut stream, status) = open("/api/stream", "X-FleetOS-UI: page\r\nConnection: close\r\n");
    assert_eq!(status, "HTTP/1.1 200");
    let kept = || std::fs::read_to_string(c.home.join("typed")).unwrap_or_default();
    term.write_all(&typed("one")).expect("type");
    wait_for("the keys", || kept() == "one");

    assert_eq!(w.post("/api/logout", &other, json!({ "all": true })).status, 200);
    let closes = |s: &mut TcpStream| {
        let mut rest = Vec::new();
        match s.read_to_end(&mut rest) {
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
        }
    };
    assert!(closes(&mut term), "the terminal stayed open");
    assert!(closes(&mut stream), "the stream stayed open");
    let _ = term.write_all(&typed("two"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(kept(), "one");
    assert_eq!(w.get("/api/board", &session).status, 401);
}

/// Run `fleetos login` on `laptop` and let it join as the signed-in owner.
fn join(w: &World, laptop: &Computer, session: &str) {
    let mut child = World::command(&laptop.home)
        .args(["login", &w.url, "--no-open"])
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .spawn()
        .expect("fleetos login");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("an address");
    let code = line.trim().rsplit_once("code=").unwrap_or_else(|| panic!("no code in {line:?}")).1.to_owned();
    let path = format!("/join?code={code}");
    assert!(w.get(&path, "").body.contains("Sign in with Google"), "it needs the owner");
    let asked = w.get(&path, session);
    assert!(asked.body.contains(&code) && asked.body.contains("join?"), "{}", asked.body);
    let decide = |origin: &str| {
        let req = w.http.post(format!("{}/join", w.url)).header("cookie", session).header("origin", origin);
        w.send(req.header("content-type", "application/x-www-form-urlencoded").body(format!("code={code}&allow=true")))
    };
    assert_eq!(decide("https://evil.example").status, 403);
    assert_eq!(decide(&w.url).status, 200);
    let ended = child.wait().expect("fleetos login ends");
    let mut said = String::new();
    out.read_to_string(&mut said).expect("what it says");
    assert!(ended.success(), "{said}");
}

// spec: console-access.AC-014
#[test]
fn an_agent_is_told_at_once_that_only_the_person_joins_a_server() {
    let w = World::new();
    let laptop = w.computer("laptop", ASKS, "");
    // This process is now an agent's, and so is the login it starts.
    let me = std::process::id();
    let agent = json!({ "kind": "claude", "project": "site", "pids": [me, me] });
    let _session = w.rt.block_on(Presence::register(&Paths::new(&laptop.home), agent)).expect("register");
    // No server is there: it must not get as far as asking one.
    let out = World::command(&laptop.home)
        .args(["login", &w.url, "--no-open"])
        .stderr(Stdio::piped())
        .output()
        .expect("fleetos login");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(said.contains(&format!("run there: fleetos login {}", w.url)), "{said}");
}

// spec: console-access.AC-004
// spec: console-access.AC-010
// spec: console-access.AC-011
#[test]
fn a_joined_computer_is_seen_and_answered_from_the_page_until_it_is_removed() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", ASKS, "[workers]\nterminal = []\n");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let hosts = w.call(&server, "hosts", json!({})).expect("hosts");
    assert_eq!(hosts["hosts"][0]["control"], json!(false), "a computer that joined controls nothing here");
    let label = hosts["hosts"][0]["label"].as_str().expect("a label").to_owned();

    // Work given on the laptop itself, which waits for an answer.
    let human = |method: &str, more: Value| {
        let mut p = more;
        p["as"] = json!("human");
        w.call(&laptop, method, p)
    };
    human("spawn", json!({ "kind": "claude", "tier": "standard", "name": "site", "cwd": laptop.home })).expect("spawn");
    let given = human("dispatch", json!({ "worker": "claude.site", "prompt": "Ship it" })).expect("dispatch");
    let task = given["task"].as_str().or(given["id"].as_str()).unwrap_or_else(|| panic!("{given}")).to_owned();
    let board = || w.get("/api/board", &session).json();
    let need = |kind: &str| -> Option<Value> {
        board()["needs"].as_array()?.iter().find(|n| n["type"] == json!(kind)).cloned()
    };
    wait_for("the request on the page", || need("approval").is_some());
    let ask = need("approval").expect("a request");
    let agent = format!("claude.site@{label}");
    assert_eq!((&ask["agent"], &ask["text"]), (&json!(agent), &json!("make deploy")), "{ask}");
    let listed = board()["agents"].clone();
    assert_eq!((&listed[0]["id"], &listed[0]["host"]), (&json!(agent), &json!(label)), "{listed}");

    let call = |method: &str, params: Value| {
        w.post("/api/call", &session, json!({ "method": method, "params": params }))
    };
    let got = call("approve", json!({ "request_id": ask["request"], "allow": true }));
    assert_eq!(got.status, 200, "{}", got.body);
    wait_for("the work to review", || need("review").is_some());
    let review = need("review").expect("to review");
    assert_eq!((&review["text"], &review["task"]), (&json!("Deployed."), &json!(format!("{task}@{label}"))));
    let got = w.get(&format!("/api/task?id={task}@{label}"), &session);
    assert_eq!(got.json()["result"], json!("Deployed."), "{}", got.body);
    assert_eq!(call("handle", json!({ "task": review["task"] })).status, 200);
    assert_eq!(need("review"), None);
    // New work there, started from the page.
    let start = json!({ "goal": "Check the site", "cwd": laptop.home, "host": label, "kind": "claude", "tier": "standard" });
    let got = w.post("/api/start", &session, start);
    assert_eq!(got.json()["agent"], json!(format!("claude.check-site@{label}")), "{}", got.body);

    // Standalone cuts the page off; turning it off needs no new login.
    let remote = || {
        let p = json!({ "as": "human", "host": label, "method": "status", "params": {} });
        w.call(&server, "remote", p)
    };
    let standalone = |arg: &[&str]| {
        assert!(World::command(&laptop.home).arg("standalone").args(arg).stdout(Stdio::null()).status().expect("run").success());
    };
    standalone(&["--no-open", "--port", "0"]);
    wait_for("the refusal", || remote().is_err_and(|e| e.contains("standalone")));
    let cut = board();
    assert_eq!((&cut["agents"], &cut["computers"][1]["away"]), (&json!([]), &json!(true)), "{}", cut["computers"]);
    standalone(&["--off"]);
    wait_for("control again", || remote().is_ok());
    let refused = w.call(&server, "remote", json!({ "as": "human", "host": label, "method": "pair", "params": {} }));
    assert!(refused.is_err(), "pairing is decided on the computer itself: {refused:?}");
    let agent = json!({ "as": "claude.x.1", "host": label, "method": "status", "params": {} });
    assert!(w.call(&server, "remote", agent).is_err(), "an agent acted as the owner");

    assert_eq!(call("unpair", json!({ "label": label })).status, 200);
    assert!(remote().is_err());
    // It keeps dialing, with a certificate nobody here knows any more.
    std::thread::sleep(Duration::from_secs(3));
    let hosts = w.call(&server, "hosts", json!({})).expect("hosts");
    assert_eq!(hosts["hosts"], json!([]));
    let there = w.call(&laptop, "hosts", json!({})).expect("hosts");
    assert_eq!(there["hosts"][0]["connected"], json!(false), "{there}");

    // Joined again, it leaves by itself.
    join(&w, &laptop, &session);
    let out = World::command(&laptop.home).arg("logout").output().expect("logout");
    assert!(out.status.success(), "{out:?}");
    for c in [&server, &laptop] {
        assert_eq!(w.call(c, "hosts", json!({})).expect("hosts")["hosts"], json!([]));
    }
}

// spec: alerts.AC-002
#[test]
fn an_approval_on_a_joined_computer_is_alerted_once_to_each_device_of_the_server() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", ASKS, "[workers]\nterminal = []\n");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let label = w.call(&server, "hosts", json!({})).expect("hosts")["hosts"][0]["label"].as_str().expect("a label").to_owned();

    // Two devices sign up on the server's page; what is there is not new to them.
    let stub = PushStub::start();
    let (phone, mac) = (Device::new(3), Device::new(5));
    for (name, path, d) in [("Phone", "/phone", &phone), ("Mac", "/mac", &mac)] {
        let add = json!({ "op": "add", "name": name, "endpoint": stub.endpoint(path), "p256dh": d.p256dh(), "auth": d.auth() });
        let got = w.post("/api/call", &session, json!({ "method": "alerts", "params": add }));
        assert_eq!(got.status, 200, "{}", got.body);
    }
    w.call(&server, "alerts", json!({ "as": "human", "op": "notify", "entries": [], "present": [] })).expect("notify");

    // Work given on the laptop asks to run a command: one alert each, in words, not the command.
    let human = |method: &str, more: Value| {
        let mut p = more;
        p["as"] = json!("human");
        w.call(&laptop, method, p)
    };
    human("spawn", json!({ "kind": "claude", "tier": "standard", "name": "site", "cwd": laptop.home })).expect("spawn");
    human("dispatch", json!({ "worker": "claude.site", "prompt": "Ship it" })).expect("dispatch");
    let (on_phone, on_mac) = (stub.wait("/phone", 1, Duration::from_secs(20)), stub.wait("/mac", 1, Duration::from_secs(20)));
    assert_eq!((on_phone.len(), on_mac.len()), (1, 1));
    let said = phone.read(&on_phone[0]);
    assert_eq!((&said["title"], &said["at"]), (&json!("Wants your OK"), &json!(format!("claude.site@{label}"))), "{said}");
    assert!(!said.to_string().contains("make deploy"), "{said}");
    assert_eq!(mac.read(&on_mac[0])["body"], said["body"]);
    // No second one for the same request.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!((stub.hits("/phone").len(), stub.hits("/mac").len()), (1, 1));
}

// spec: console-access.AC-012
// spec: console-access.AC-013
#[test]
fn the_terminal_of_an_agent_on_a_joined_computer_opens_on_the_page() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", TYPED, "[workers]\nterminal = [\"claude\"]\n");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let label = w.call(&server, "hosts", json!({})).expect("hosts")["hosts"][0]["label"].as_str().expect("a label").to_owned();
    let spawn = json!({ "as": "human", "kind": "claude", "tier": "standard", "name": "typist", "cwd": laptop.home });
    w.call(&laptop, "spawn", spawn).expect("spawn");
    let agent = format!("claude.typist@{label}");
    wait_for("the agent on the page", || {
        let b = w.get("/api/board", &session).json();
        b["agents"].as_array().is_some_and(|l| l.iter().any(|a| a["id"] == json!(agent) && a["terminal"] == json!(true)))
    });

    let kept = || std::fs::read_to_string(laptop.home.join("typed")).unwrap_or_default();
    let at = |worker: &str| format!("/api/attach?worker={worker}&rows=24&cols=80");
    let (mut term, status) = open(&w, &session, &at(&agent), &upgrade(&w.url));
    assert_eq!(status, "HTTP/1.1 101");
    term.write_all(&typed("one")).expect("type");
    wait_for("the keys", || kept() == "one");

    // An agent session on the server is not the owner: this process is one while the
    // `fleetos mcp` it started is connected.
    let mut mcp = Stopped(
        World::command(&server.home)
            .args(["mcp", "--kind", "claude"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("fleetos mcp"),
    );
    let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } });
    writeln!(mcp.0.stdin.as_mut().expect("stdin"), "{hello}").expect("initialize");
    wait_for("the agent session", || {
        w.call(&server, "peers", json!({})).is_ok_and(|p| p.as_array().is_some_and(|l| !l.is_empty()))
    });
    let mut s = std::os::unix::net::UnixStream::connect(Paths::new(&server.home).socket()).expect("fleetosd");
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach",
        "params": { "worker": "claude.typist", "host": label, "rows": 24, "cols": 80 } });
    writeln!(s, "{req}").expect("ask");
    let mut said = String::new();
    BufReader::new(s).read_line(&mut said).expect("an answer");
    assert!(said.contains("error") && said.contains("may not join"), "{said}");

    let run = |arg: &[&str]| {
        World::command(&laptop.home).arg("standalone").args(arg).stdout(Stdio::null()).status().expect("run")
    };
    assert!(run(&["--no-open", "--port", "0"]).success());
    let mut rest = Vec::new();
    let _ = term.read_to_end(&mut rest);
    let rest = String::from_utf8_lossy(&rest).into_owned();
    assert!(rest.contains("connection to that computer was lost"), "{rest}");
    let _ = term.write_all(&typed("two"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(kept(), "one");
}

// spec: triggers.AC-012
// spec: triggers.AC-008
#[test]
fn an_event_of_github_waits_for_a_computer_that_is_away_and_comes_once() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let config = "[workers]\nterminal = []\n";
    let laptop = w.computer("laptop", ASKS, config);
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let repo = w.dir.path().join("shop");
    std::fs::create_dir_all(&repo).expect("repo");
    for args in [&["init", "-q"][..], &["remote", "add", "origin", "/nowhere/github.com/me/shop.git"]] {
        assert!(Command::new("git").arg("-C").arg(&repo).args(args).status().expect("git").success());
    }
    let add = json!({ "as": "human", "op": "add", "name": "mend", "on": { "event": "ci_failed" }, "kind": "claude",
        "cwd": repo, "prompt": "Mend it", "why": "so it is mended" });
    w.call(&laptop, "schedule", add).expect("add");
    let need = || {
        let b = w.get("/api/board", &session).json();
        b["needs"].as_array().into_iter().flatten().find(|n| n["type"] == json!("connect")).cloned()
    };
    wait_for("the page saying that GitHub does not tell it yet", || need().is_some());
    w.call(&server, "hook", json!({ "as": "human", "op": "set", "repo": "me/shop", "secret": "s3cret" })).expect("hook");
    assert_eq!(need(), None);
    drop(laptop);

    let body = json!({ "action": "completed", "repository": { "full_name": "me/shop" }, "workflow_run": {
        "id": 5, "workflow_id": 9, "name": "tests", "head_branch": "main", "head_sha": "abc", "conclusion": "failure",
        "html_url": "https://github.com/me/shop/actions/runs/5", "head_repository": { "full_name": "me/shop" } } })
    .to_string();
    let send = |secret: &str| {
        let req = w.http.post(format!("{}/hook/github", w.url)).header("x-github-event", "workflow_run");
        w.send(req.header("x-hub-signature-256", common::sign(secret, &body)).body(body.clone())).status
    };
    assert_eq!(send("guess"), 403);
    assert_eq!(send("s3cret"), 204);
    let laptop = w.computer("laptop", ASKS, config);
    let runs = || {
        let v = w.call(&laptop, "schedule", json!({ "as": "human", "op": "list", "runs": 9 })).expect("list");
        v[0]["runs"].as_array().map_or(0, Vec::len)
    };
    wait_for("the kept event", || runs() == 1);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(runs(), 1, "it came twice");
}

// spec: held-sessions.AC-008
#[test]
fn a_session_held_on_a_joined_computer_is_joined_from_the_page() {
    let w = World::new();
    let _server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", TYPED, "");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let tool = laptop.home.join("tool");
    write_script(&tool, "#!/bin/bash\necho hello from the tool\nread x\necho got $x\nread y\n");
    let size = portable_pty::PtySize { rows: 30, cols: 100, pixel_width: 0, pixel_height: 0 };
    let pair = portable_pty::native_pty_system().openpty(size).expect("pty");
    let mut cmd = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_fleetos"));
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin");
    cmd.env("TERM", "xterm-256color");
    cmd.env("FLEETOS_HOME", &laptop.home);
    cmd.cwd(&laptop.home);
    cmd.args(["hold", tool.to_str().expect("path")]);
    let mut window = pair.slave.spawn_command(cmd).expect("window");
    drop(pair.slave);
    let mut out = pair.master.try_clone_reader().expect("reader");
    std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));

    let mut id = String::new();
    wait_for("the session on the page", || {
        let b = w.get("/api/board", &session).json();
        let found = b["agents"].as_array().and_then(|l| l.iter().find(|a| a["held"].is_string()).cloned());
        id = found.as_ref().map(|a| a["id"].as_str().expect("id").to_owned()).unwrap_or_default();
        found.is_some_and(|a| a["terminal"] == json!(true) && a["program"] == json!(true))
    });
    let (mut term, status) = open(&w, &session, &format!("/api/attach?worker={id}&rows=24&cols=80"), &upgrade(&w.url));
    assert_eq!(status, "HTTP/1.1 101");
    let mut seen = Vec::new();
    let mut until = |text: &str, term: &mut TcpStream| {
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&seen).contains(text) {
            let n = term.read(&mut buf).unwrap_or_else(|e| panic!("{e}, no {text:?}"));
            assert!(n > 0, "closed without {text:?}");
            seen.extend_from_slice(&buf[..n]);
        }
    };
    until("hello from the tool", &mut term);
    term.write_all(&typed("yes\r")).expect("type");
    until("got yes", &mut term);
    let name = id.trim_start_matches("held:").rsplit_once('@').expect("a computer").0.to_owned();
    assert!(World::command(&laptop.home).args(["held", "end", &name]).stdout(Stdio::null()).status().expect("end").success());
    let _ = window.wait();
    wait_for("its card going", || {
        let b = w.get("/api/board", &session).json();
        b["agents"].as_array().is_some_and(|l| l.iter().all(|a| a["held"].is_null()))
    });
}

// spec: message-files.AC-003
#[test]
fn a_file_for_an_agent_on_a_joined_computer_is_kept_there() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", ASKS, "[workers]\nterminal = []\n");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let label = w.call(&server, "hosts", json!({})).expect("hosts")["hosts"][0]["label"].as_str().expect("a label").to_owned();
    let spawn = json!({ "as": "human", "kind": "claude", "tier": "standard", "name": "site", "cwd": laptop.home });
    w.call(&laptop, "spawn", spawn).expect("spawn");
    let bytes = vec![3u8; 1_200_000];
    let req = w.http.post(format!("{}/api/file?agent=claude.site@{label}&name=trace.log", w.url));
    let got = w.send(req.header("cookie", &session).header("x-fleetos-ui", "page").body(bytes.clone()));
    assert_eq!(got.status, 200, "{}", got.body);
    let id = got.json()["id"].as_str().expect("an id").to_owned();
    wait_for("the agent on the board", || {
        w.get("/api/board", &session).json()["agents"].as_array().is_some_and(|a| !a.is_empty())
    });
    let told = w.post("/api/tell", &session, json!({ "agent": format!("claude.site@{label}"), "text": "Read this", "files": [id] }));
    assert_eq!(told.status, 200, "{}", told.body);
    let there = laptop.home.join("files").join(&id).join("trace.log");
    assert_eq!(std::fs::read(&there).expect("kept on that computer"), bytes);
    assert!(!server.home.join("files").exists(), "nothing of it stayed on the server");
    let tasks = w.call(&laptop, "tasks", json!({})).expect("tasks");
    assert!(tasks[0]["prompt"].as_str().is_some_and(|p| p.contains(&there.display().to_string())), "{tasks}");
}

// spec: search.AC-003
#[test]
fn a_search_has_what_a_connected_computer_found_and_names_one_that_is_away() {
    let w = World::new();
    let server = w.computer("server", ASKS, &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", ASKS, "[workers]\nterminal = []\n");
    let desktop = w.computer("desktop", ASKS, "[workers]\nterminal = []\n");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let hosts = || w.call(&server, "hosts", json!({})).expect("hosts")["hosts"].clone();
    let first = hosts()[0]["label"].as_str().expect("a label").to_owned();
    join(&w, &desktop, &session);
    let second = hosts().as_array().into_iter().flatten().filter_map(|h| h["label"].as_str()).find(|l| *l != first).expect("another").to_owned();
    for c in [&laptop, &desktop] {
        let spawn = json!({ "as": "human", "kind": "claude", "tier": "standard", "name": "site", "cwd": c.home });
        w.call(c, "spawn", spawn).expect("spawn");
        w.call(c, "dispatch", json!({ "as": "human", "worker": "claude.site", "prompt": "Paint the lighthouse" })).expect("dispatch");
    }
    let search = || w.get("/api/search?q=lightho", &session).json();
    wait_for("both computers", || search()["found"].as_array().is_some_and(|f| f.len() == 2));
    common::stop_daemon(&desktop.home);
    wait_for("the computer that is away being named", || search()["missing"] == json!([second]));
    let got = search();
    assert_eq!(got["found"].as_array().map(Vec::len), Some(1), "{got}");
    assert_eq!((&got["found"][0]["host"], &got["found"][0]["title"]), (&json!(first), &json!("Paint the lighthouse")), "{got}");
    assert_eq!(w.get("/api/search?q=", &session).status, 400);
}
