//! Pages made by agents (specs/pages.md), over real daemons: what is kept and how, who may do
//! what with it, and what is served (the policy, and that a page cannot reach the console).

#[path = "chrome/mod.rs"]
mod browser;
mod common;
mod google_stub;

use std::net::TcpStream;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::client::Presence;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp, stop_daemon, write_script};
use google_stub::{CLIENT_ID, CLIENT_SECRET, Flaw, GoogleStub, Person};

/// Takes a task and answers at once; on "publish" it publishes a page with the command, as a
/// worker of a kind without MCP would.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in
    *'"type":"user"'*)
      case "$line" in *publish*) "$FLEETOS_TEST_EXE" publish "$(dirname "$0")/made.html" --name from-worker > "$(dirname "$0")/said" 2>&1 ;; esac
      say '{"type":"result","subtype":"success","is_error":false,"result":"Done."}' ;;
  esac
done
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
    _guard: DaemonGuard,
    _daemon: Stopped,
}

impl Computer {
    /// Stop fleetosd and start it again on the same home, as a restart does.
    fn restart(&mut self, w: &World) {
        self.stop();
        self.start(w);
    }

    fn stop(&mut self) {
        stop_daemon(&self.home);
        let _ = self._daemon.0.wait();
        let sock = self.home.join("fleetosd.sock");
        wait_for("the daemon to stop", || std::os::unix::net::UnixStream::connect(&sock).is_err());
    }

    fn start(&mut self, w: &World) {
        let new = World::command(&self.home).arg("daemon").stdout(Stdio::null()).spawn().expect("daemon");
        self._daemon = Stopped(new);
        wait_for("the daemon answering", || w.call(self, "ping", json!(null)).is_ok());
    }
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
    headers: reqwest::header::HeaderMap,
    body: String,
}

impl Got {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("a free port").port()
}

impl World {
    fn new() -> World {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let google = rt.block_on(GoogleStub::start("127.0.0.1:0"));
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("client");
        World {
            dir: tempfile::Builder::new().prefix("fp").tempdir_in("/tmp").expect("tempdir"),
            rt,
            google,
            http,
            url: format!("http://localhost:{}", free_port()),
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

    fn computer(&self, name: &str, config: &str) -> Computer {
        let home = self.dir.path().join(name);
        std::fs::create_dir_all(&home).expect("home");
        let claude = home.join("claude.sh");
        write_script(&claude, WORKER);
        std::fs::write(
            home.join("config.toml"),
            format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n{config}", claude.display()),
        )
        .expect("config");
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
            .env("FLEETOS_TEST_EXE", env!("CARGO_BIN_EXE_fleetos"))
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stderr(Stdio::null());
        c
    }

    fn call(&self, c: &Computer, method: &str, params: Value) -> Result<Value, String> {
        self.rt.block_on(c.client.call(method, params)).map_err(|e| e.to_string())
    }

    /// As `caller`: the daemon takes the claim of a process that is no agent's.
    fn publish(&self, c: &Computer, caller: &str, name: &str, html: &str) -> Result<Value, String> {
        self.call(c, "publish", json!({ "as": caller, "name": name, "html": html }))
    }

    fn pages(&self, c: &Computer, caller: &str, op: Value) -> Result<Value, String> {
        let mut p = op;
        p["as"] = json!(caller);
        self.call(c, "pages", p)
    }

    fn send(&self, req: reqwest::RequestBuilder) -> Got {
        self.rt.block_on(async {
            let res = req.send().await.expect("answer");
            Got { status: res.status().as_u16(), headers: res.headers().clone(), body: res.text().await.expect("body") }
        })
    }

    fn get_at(&self, base: &str, path: &str, cookie: &str) -> Got {
        self.send(self.http.get(format!("{base}{path}")).header("cookie", cookie).header("x-fleetos-ui", "page"))
    }

    fn get(&self, path: &str, cookie: &str) -> Got {
        self.get_at(&self.url, path, cookie)
    }

    fn post(&self, path: &str, cookie: &str, body: Value) -> Got {
        self.send(self.http.post(format!("{}{path}", self.url)).json(&body).header("cookie", cookie).header("x-fleetos-ui", "page"))
    }

    fn sign_in(&self) -> String {
        let got = self.send(self.http.get(format!("{}/auth/google/start?next=/", self.url)));
        let signin = got.headers.get_all("set-cookie").iter().find_map(|c| c.to_str().ok()?.strip_prefix("__Host-fleetos-signin=")).expect("a cookie");
        let cookie = format!("__Host-fleetos-signin={}", signin.split(';').next().expect("value"));
        let at = got.headers.get("location").and_then(|l| l.to_str().ok()).expect("location").to_owned();
        let (code, state) = self.google.agree(&at, &Person::named("Ada"), Flaw::None);
        let back = self.send(
            self.http.get(format!("{}/auth/google/callback?code={code}&state={state}", self.url)).header("cookie", cookie),
        );
        let set = back
            .headers
            .get_all("set-cookie")
            .iter()
            .find_map(|c| c.to_str().ok()?.strip_prefix("__Host-fleetos="))
            .expect("a session");
        format!("__Host-fleetos={}", set.split(';').next().expect("value"))
    }

    fn page_up(&self) {
        let host = self.url.trim_start_matches("http://").to_owned();
        wait_for("the page", || TcpStream::connect(&host).is_ok());
    }

    /// Turn the standalone page on at a free port: its address.
    fn standalone(&self, c: &Computer) -> String {
        let port = free_port();
        self.call(c, "standalone", json!({ "as": "human", "on": true, "port": port })).expect("standalone");
        let host = format!("127.0.0.1:{port}");
        wait_for("the page", || TcpStream::connect(&host).is_ok());
        format!("http://localhost:{port}")
    }
}

const PAGE: &str = "<!doctype html><title>Plan</title><h1>The plan</h1>";

// spec: pages.AC-002
// spec: pages.AC-003
#[test]
fn the_same_name_from_the_same_team_is_a_new_version_at_the_same_address() {
    let w = World::new();
    let c = w.computer("solo", "");
    let first = w.publish(&c, "claude.shop.1", "plan", PAGE).expect("first");
    let again = w.publish(&c, "claude.shop.1", "plan", "<p>Second</p>").expect("again");
    assert_eq!((&again["id"], &again["version"]), (&first["id"], &json!(2)), "{first} {again}");
    // Its lead and its worker are the same team, another team is not.
    // The lead is a session that registered; its worker is below it.
    let lead = json!({ "kind": "claude", "project": "shop", "pids": [std::process::id()] });
    let _session = w.rt.block_on(Presence::register(&Paths::new(&c.home), lead)).expect("register");
    w.call(&c, "spawn", json!({ "as": "claude.shop.1", "kind": "claude", "name": "shop", "cwd": c.home })).expect("spawn");
    let by_worker = w.publish(&c, "claude.shop", "plan", "<p>Third</p>").expect("worker");
    assert_eq!((&by_worker["id"], &by_worker["version"]), (&first["id"], &json!(3)), "{by_worker}");
    let other = w.publish(&c, "claude.site.1", "plan", "<p>Another team</p>").expect("other team");
    assert_ne!(other["id"], first["id"]);
    assert_eq!(other["version"], json!(1));
    let listed = w.pages(&c, "human", json!({ "op": "list" })).expect("list");
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");
    // The earlier versions stay and can be opened.
    let old = w.pages(&c, "human", json!({ "op": "get", "id": first["id"], "version": 1 })).expect("get");
    assert_eq!(old["html"], json!(PAGE));
    assert_eq!(old["versions"].as_array().map(Vec::len), Some(3));
}

// spec: pages.AC-001
#[test]
fn a_worker_without_mcp_publishes_with_the_command_and_is_its_maker() {
    let w = World::new();
    let c = w.computer("solo", "");
    std::fs::write(c.home.join("made.html"), "<!doctype html><title>Made by a worker</title><p>hi").expect("page");
    w.call(&c, "spawn", json!({ "as": "human", "kind": "claude", "name": "maker", "cwd": c.home })).expect("spawn");
    w.call(&c, "dispatch", json!({ "as": "human", "worker": "claude.maker", "prompt": "publish it" })).expect("dispatch");
    wait_for("the page", || w.pages(&c, "human", json!({ "op": "list" })).is_ok_and(|l| l.as_array().is_some_and(|a| !a.is_empty())));
    let listed = w.pages(&c, "human", json!({ "op": "list" })).expect("list");
    assert_eq!((&listed[0]["by"], &listed[0]["title"], &listed[0]["name"]), (&json!("claude.maker"), &json!("Made by a worker"), &json!("from-worker")), "{listed}");
    // The event is on the worker, for its conversation.
    let events = w.call(&c, "events", json!({ "as": "human", "kinds": ["page"], "timeout_s": 0, "worker": "claude.maker" })).expect("events");
    assert_eq!(events["events"][0]["data"]["title"], json!("Made by a worker"), "{events}");
}

// spec: pages.AC-005
#[test]
fn an_agent_cannot_list_share_or_delete_and_cannot_replace_the_page_of_another_team() {
    let w = World::new();
    let c = w.computer("solo", "");
    let mine = w.publish(&c, "claude.a.1", "report", "<p>mine</p>").expect("publish");
    let id = mine["id"].clone();
    for op in [json!({ "op": "list" }), json!({ "op": "get", "id": id }), json!({ "op": "share", "id": id, "on": true }), json!({ "op": "remove", "id": id })] {
        let refused = w.pages(&c, "claude.a.1", op.clone()).expect_err("an agent may not");
        assert!(refused.contains("human"), "{op}: {refused}");
    }
    // Another agent, with the same name, makes a page of its own and leaves this one as it was.
    let theirs = w.publish(&c, "claude.b.1", "report", "<p>theirs</p>").expect("other");
    assert_ne!(theirs["id"], id);
    let page = w.pages(&c, "human", json!({ "op": "get", "id": id })).expect("get");
    assert_eq!((&page["html"], &page["version"], &page["shared"]), (&json!("<p>mine</p>"), &json!(1), &json!(false)));
    assert_eq!(w.pages(&c, "human", json!({ "op": "list" })).expect("list").as_array().map(Vec::len), Some(2));
}

// spec: pages.R-003
#[test]
fn a_page_over_the_size_or_with_a_bad_name_or_no_html_is_refused_with_the_reason() {
    let w = World::new();
    let c = w.computer("solo", "");
    let why = |r: Result<Value, String>| r.expect_err("refused");
    assert!(why(w.publish(&c, "claude.a.1", "plan", "just words")).contains("not HTML"));
    assert!(why(w.publish(&c, "claude.a.1", "plan", "{\"a\":1}")).contains("not HTML"));
    for bad in ["../x", "a/b", "Big", "", "-x", &"n".repeat(65)] {
        let e = why(w.publish(&c, "claude.a.1", bad, PAGE));
        assert!(e.contains("not a page name") && e.contains("lowercase"), "{bad:?}: {e}");
    }
    // One call carries 1 MiB at most: a larger page goes in parts.
    let big = format!("<p>{}", "x".repeat(2 << 20));
    assert!(why(w.publish(&c, "claude.a.1", "plan", &big)).contains("in parts"));
    let send = |n: usize, total: usize, id: &str| {
        let part = if n == 0 { format!("<p>{}", "x".repeat(1 << 20)) } else { "x".repeat(1 << 20) };
        let part = &part[..(1 << 20).min(part.len())];
        w.call(&c, "publish", json!({ "as": "claude.a.1", "name": "huge", "html": part, "id": id, "part": n, "last": n + 1 == total }))
    };
    // Six parts are 6 MiB: too much for a page, said when it passes 5 MiB.
    let mut said = String::new();
    for n in 0..6 {
        match send(n, 6, "u1") {
            Ok(_) => {}
            Err(e) => {
                said = e;
                break;
            }
        }
    }
    assert!(said.contains("5 MiB"), "{said}");
    // Five parts are fine, whole and in order.
    let mut done = Value::Null;
    for n in 0..5 {
        done = send(n, 5, "u2").expect("a part");
    }
    assert_eq!(done["version"], json!(1), "{done}");
    let got = w.pages(&c, "human", json!({ "op": "get", "id": done["id"] })).expect("get");
    assert_eq!(got["html"].as_str().map(str::len), Some(5 << 20), "{}", got["versions"]);
    assert_eq!(w.pages(&c, "human", json!({ "op": "list" })).expect("list").as_array().map(Vec::len), Some(1));
}

// spec: pages.R-001
#[test]
fn the_tool_and_the_command_publish_the_same_way() {
    let w = World::new();
    let c = w.computer("solo", "");
    let cwd = w.dir.path().join("work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::write(cwd.join("My Report.html"), "<!doctype html><title>From a file</title><p>x").expect("file");
    let mut mcp = Mcp::start_under_shell(&c.home, "claude", "shop", &cwd);
    let listed = mcp.request("tools/list", json!({}));
    assert!(listed["tools"].as_array().expect("tools").iter().any(|t| t["name"] == json!("fleetos_publish")));
    let one = mcp.tool("fleetos_publish", json!({ "file": "My Report.html" }));
    let two = mcp.tool("fleetos_publish", json!({ "html": "<p>inline</p>", "name": "inline", "title": "Inline" }));
    assert!(one["url"].as_str().is_some_and(|u| u.contains("/page/")), "{one}");
    assert_eq!((&one["version"], &two["version"]), (&json!(1), &json!(1)));
    let again = mcp.tool("fleetos_publish", json!({ "file": "My Report.html" }));
    assert_eq!((&again["id"], &again["version"]), (&one["id"], &json!(2)));
    let listed = w.pages(&c, "human", json!({ "op": "list" })).expect("list");
    let names: Vec<_> = listed.as_array().expect("list").iter().map(|p| (p["name"].as_str().unwrap_or(""), p["title"].as_str().unwrap_or(""))).collect();
    assert!(names.contains(&("my-report", "From a file")) && names.contains(&("inline", "Inline")), "{names:?}");
    let r = mcp.request("tools/call", json!({ "name": "fleetos_publish", "arguments": { "html": "plain" } }));
    assert_eq!(r["isError"], json!(true), "{r}");
    assert!(r["content"][0]["text"].as_str().unwrap_or("").contains("not HTML"), "{r}");
    // And the command, in a terminal of the person's own.
    let out = World::command(&c.home).arg("publish").arg(cwd.join("My Report.html")).stdout(Stdio::piped()).output().expect("publish");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("Published From a file") && said.contains("/page/"), "{said}");
}

/// What a page is answered with, everywhere.
fn assert_sealed(got: &Got) {
    let csp = got.header("content-security-policy");
    for part in [
        "sandbox allow-scripts;",
        "default-src 'none'",
        "connect-src 'none'",
        "form-action 'none'",
        "frame-ancestors 'self'",
        "script-src 'unsafe-inline'",
        "style-src 'unsafe-inline'",
        "img-src data:",
        "font-src data:",
    ] {
        assert!(csp.contains(part), "{part} is not in {csp}");
    }
    assert!(!csp.contains("allow-same-origin") && !csp.contains("allow-top-navigation") && !csp.contains("allow-popups"), "{csp}");
    assert_eq!(got.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(got.header("x-content-type-options"), "nosniff");
    assert_eq!(got.header("referrer-policy"), "no-referrer");
    assert!(got.header("x-robots-tag").contains("noindex"));
    assert!(got.header("cache-control").contains("no-store"));
    assert!(got.headers.get("set-cookie").is_none(), "a page sets no cookie");
}

/// The headers of an answer that say nothing of the page.
fn shape(got: &Got) -> (u16, Vec<(String, String)>, String) {
    let mut h: Vec<_> = got
        .headers
        .iter()
        .filter(|(k, _)| !["date", "content-length"].contains(&k.as_str()))
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
        .collect();
    h.sort();
    (got.status, h, got.body.clone())
}

// spec: pages.AC-007
// spec: pages.R-005
#[test]
fn a_private_page_needs_the_sign_in_and_is_the_same_404_whether_it_exists_or_not() {
    let w = World::new();
    let server = w.computer("server", &w.login_config());
    w.page_up();
    let session = w.sign_in();
    let made = w.publish(&server, "claude.a.1", "plan", PAGE).expect("publish");
    let id = made["id"].as_str().expect("id").to_owned();
    assert_eq!(made["url"], json!(format!("{}/page/{id}", w.url)));
    let none = "0123456789abcdef0123456789abcdef";

    let there = w.get(&format!("/page/{id}"), "");
    let not_there = w.get(&format!("/page/{none}"), "");
    let guessed = w.get(&format!("/page/{id}"), "__Host-fleetos=guess");
    assert_eq!(there.status, 404);
    assert_eq!(shape(&there), shape(&not_there), "a page that is there is not told from one that is not");
    assert_eq!(shape(&there), shape(&guessed));
    assert!(!there.body.contains("plan"));

    let shown = w.get(&format!("/page/{id}"), &session);
    assert_eq!((shown.status, shown.body.as_str()), (200, PAGE));
    assert_sealed(&shown);
    // Signed in, a page that is not there is still that 404.
    assert_eq!(shape(&w.get(&format!("/page/{none}"), &session)), shape(&there));
    // Not the console's policy and never another type, whatever the page looks like.
    w.publish(&server, "claude.a.1", "drawing", "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>1</script></svg>").expect("svg");
    let list = w.pages(&server, "human", json!({ "op": "list" })).expect("list");
    let svg = list.as_array().expect("list").iter().find(|p| p["name"] == json!("drawing")).expect("it")["id"].as_str().expect("id").to_owned();
    assert_sealed(&w.get(&format!("/page/{svg}"), &session));
    // An older version, and one that is not there.
    w.publish(&server, "claude.a.1", "plan", "<p>two</p>").expect("again");
    assert_eq!(w.get(&format!("/page/{id}?v=1"), &session).body, PAGE);
    assert_eq!(w.get(&format!("/page/{id}"), &session).body, "<p>two</p>");
    for v in ["99", "x", "-1", "1;2"] {
        assert_eq!(w.get(&format!("/page/{id}?v={v}"), &session).status, 404, "{v}");
    }
    // Another host name is refused before anything.
    let other = w.send(w.http.get(format!("{}/page/{id}", w.url)).header("host", "evil.example").header("cookie", &session));
    assert_eq!(other.status, 403);
    // The page's calls are the person's and need the session.
    let call = |cookie: &str, op: Value| w.post("/api/call", cookie, json!({ "method": "pages", "params": op }));
    assert_eq!(call("", json!({ "op": "list" })).status, 401);
    assert_eq!(call(&session, json!({ "op": "list" })).json().as_array().map(Vec::len), Some(2));
}

// spec: pages.R-006
// spec: pages.AC-006
#[test]
fn a_secret_link_needs_no_sign_in_and_is_dead_when_taken_back() {
    let w = World::new();
    let server = w.computer("server", &w.login_config());
    w.page_up();
    let session = w.sign_in();
    let made = w.publish(&server, "claude.a.1", "plan", PAGE).expect("publish");
    let id = made["id"].as_str().expect("id").to_owned();
    let share = |on: bool| w.post("/api/call", &session, json!({ "method": "pages", "params": { "op": "share", "id": id, "on": on } }));
    let never = "f".repeat(64);
    let dead = w.get(&format!("/p/{never}"), "");
    assert_eq!(dead.status, 404);

    let first = share(true).json()["link"].as_str().expect("a link").to_owned();
    let secret = first.strip_prefix(&format!("{}/p/", w.url)).expect("a link of this page").to_owned();
    assert!(secret.len() >= 32 && secret.chars().all(|c| c.is_ascii_hexdigit()), "128 bits at least: {secret}");
    // Sharing again keeps the link.
    assert_eq!(share(true).json()["link"], json!(first));
    let opened = w.get(&format!("/p/{secret}"), "");
    assert_eq!((opened.status, opened.body.as_str()), (200, PAGE));
    assert_sealed(&opened);
    assert!(opened.header("x-robots-tag").contains("noindex"));
    // A new version is what the link shows, and the person's page says it is shared.
    w.publish(&server, "claude.a.1", "plan", "<p>two</p>").expect("again");
    assert_eq!(w.get(&format!("/p/{secret}"), "").body, "<p>two</p>");
    let listed = w.post("/api/call", &session, json!({ "method": "pages", "params": { "op": "list" } })).json();
    assert_eq!(listed[0]["shared"], json!(true));
    // Only the id opens it with a session, and a link is no id: neither opens the other.
    assert_eq!(w.get(&format!("/page/{secret}"), &session).status, 404);
    assert_eq!(w.get(&format!("/p/{id}"), "").status, 404);

    // Taken back: the answer is the one for a link that never was.
    assert_eq!(share(false).json()["link"], Value::Null);
    let gone = w.get(&format!("/p/{secret}"), "");
    assert_eq!(shape(&gone), shape(&dead));
    // A later link is another one.
    let second = share(true).json()["link"].as_str().expect("a link").to_owned();
    assert_ne!(second, first);
    assert_eq!(w.get(&format!("/p/{secret}"), "").status, 404);
    assert_eq!(w.get(&second.replace(&w.url, ""), "").status, 200);
    // Deleted: both are gone.
    assert_eq!(w.post("/api/call", &session, json!({ "method": "pages", "params": { "op": "remove", "id": id } })).status, 200);
    assert_eq!(w.get(&second.replace(&w.url, ""), "").status, 404);
    assert_eq!(w.get(&format!("/page/{id}"), &session).status, 404);
}

// spec: pages.R-007
#[test]
fn ids_and_links_in_an_address_cannot_reach_anything_but_a_page() {
    let w = World::new();
    let server = w.computer("server", &w.login_config());
    w.page_up();
    let session = w.sign_in();
    let made = w.publish(&server, "claude.a.1", "plan", PAGE).expect("publish");
    let id = made["id"].as_str().expect("id").to_owned();
    std::fs::write(server.home.join("secret.txt"), "not a page").expect("a file");
    for path in [
        "/page/..%2fsecret.txt".to_owned(),
        "/page/%2e%2e%2fsecret.txt".to_owned(),
        "/page/..%5csecret.txt".to_owned(),
        format!("/page/{id}%2f..%2fsecret.txt"),
        format!("/page/{id}%00"),
        format!("/page/{}", id.to_uppercase()),
        format!("/page/{id}x"),
        format!("/page/{}", "a".repeat(5000)),
        format!("/p/..%2f{}", "a".repeat(64)),
        format!("/p/{}%00", "a".repeat(64)),
        "/p/%27%20OR%201%3D1--".to_owned(),
    ] {
        let got = w.get(&path, &session);
        assert!(got.status == 404 && !got.body.contains("not a page"), "{path}: {} {}", got.status, got.body);
    }
    let by_name = w.get("/page/plan", &session);
    assert_eq!(by_name.status, 404, "a name is no address");
}

/// Join `laptop` to the server of `w`, as `fleetos login` does.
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
    let allow = w.send(
        w.http
            .post(format!("{}/join", w.url))
            .header("cookie", session)
            .header("origin", &w.url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("code={code}&allow=true")),
    );
    assert_eq!(allow.status, 200, "{}", allow.body);
    let ended = child.wait().expect("fleetos login ends");
    let mut said = String::new();
    out.read_to_string(&mut said).expect("what it says");
    assert!(ended.success(), "{said}");
}

// spec: pages.AC-004
// spec: pages.R-004
#[test]
fn a_page_made_on_a_joined_computer_is_kept_by_the_server_and_stays_when_it_is_off() {
    let w = World::new();
    let server = w.computer("server", &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", "");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let label = w.call(&server, "hosts", json!({})).expect("hosts")["hosts"][0]["label"].as_str().expect("label").to_owned();

    // On the laptop, with the command: it goes up and is not kept there.
    std::fs::write(laptop.home.join("a.html"), "<!doctype html><title>From the laptop</title><p>hello").expect("file");
    let out = World::command(&laptop.home).env("FLEETOS_WORKER", "claude.work.w1").args(["publish", "a.html", "--name", "made"])
        .current_dir(&laptop.home).stdout(Stdio::piped()).output().expect("publish");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{said}");
    assert!(said.contains(&format!("{}/page/", w.url)), "the address is the server's: {said}");
    assert_eq!(w.pages(&laptop, "human", json!({ "op": "list" })).expect("list"), json!([]), "the laptop keeps none");
    let listed = w.pages(&server, "human", json!({ "op": "list" })).expect("list");
    assert_eq!((&listed[0]["by"], &listed[0]["host"], &listed[0]["title"]), (&json!(format!("claude.work.w1@{label}")), &json!(label), &json!("From the laptop")), "{listed}");
    let id = listed[0]["id"].as_str().expect("id").to_owned();
    // Again from the laptop: a new version of the same page.
    let again = w.publish(&laptop, "claude.work.w1", "made", "<p>two</p>").expect("again");
    assert_eq!((&again["id"], &again["version"]), (&json!(id), &json!(2)), "{again}");
    // An agent of the server with the same name and page name is another team: the laptop's
    // names always end with the laptop, so the laptop cannot write over a page of the server.
    let own = w.publish(&server, "claude.a.1", "made", "<p>server</p>").expect("server page");
    let same = w.publish(&laptop, "claude.a.1", "made", "<p>laptop</p>").expect("laptop page");
    assert_ne!(own["id"], same["id"]);
    let kept = w.pages(&server, "human", json!({ "op": "get", "id": own["id"] })).expect("get");
    assert_eq!((&kept["html"], &kept["version"], &kept["by"]), (&json!("<p>server</p>"), &json!(1), &json!("claude.a.1")));
    assert_eq!(w.pages(&server, "human", json!({ "op": "get", "id": same["id"] })).expect("get")["by"], json!(format!("claude.a.1@{label}")));
    // A large one goes up in parts.
    let big = format!("<p>{}", "y".repeat(3 << 20));
    std::fs::write(laptop.home.join("big.html"), &big).expect("big");
    let sent = World::command(&laptop.home).current_dir(&laptop.home).args(["publish", "big.html"]).stdout(Stdio::piped()).output();
    assert!(sent.expect("publish").status.success());
    let all = w.pages(&server, "human", json!({ "op": "list" })).expect("list");
    let big_id = all.as_array().expect("list").iter().find(|p| p["name"] == json!("big")).expect("big")["id"].as_str().expect("id").to_owned();
    assert_eq!(w.get(&format!("/page/{big_id}"), &session).body, big);

    // The laptop is off: the page is shown.
    let home = laptop.home.clone();
    drop(laptop);
    wait_for("the laptop to be off", || std::os::unix::net::UnixStream::connect(home.join("fleetosd.sock")).is_err());
    let shown = w.get(&format!("/page/{id}"), &session);
    assert_eq!((shown.status, shown.body.as_str()), (200, "<p>two</p>"), "{home:?}");
    // A computer that is not joined cannot put a page up.
    let loose = w.computer("loose", "");
    let refused = w.publish(&loose, "claude.a.1", "plan", PAGE);
    assert!(refused.is_ok(), "a computer with no server keeps its own");
    assert_eq!(w.pages(&server, "human", json!({ "op": "list" })).expect("list").as_array().map(Vec::len), Some(4));
}

// spec: pages.R-004
#[test]
fn a_publish_on_a_joined_computer_says_so_when_its_server_is_away() {
    let w = World::new();
    let server = w.computer("server", &format!("[mesh]\nlisten = \"127.0.0.1:0\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", "");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let home = server.home.clone();
    drop(server);
    wait_for("the server to be off", || std::os::unix::net::UnixStream::connect(home.join("fleetosd.sock")).is_err());
    // It sees the server go at once or after a while; either way the publish says why it failed.
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && !w.call(&laptop, "hosts", json!({})).is_ok_and(|h| h["hosts"][0]["connected"] == json!(false)) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let e = w.publish(&laptop, "claude.a.1", "plan", PAGE).expect_err("no server");
    assert!(e.contains("keeps its pages") && e.contains("publish again"), "{e}");
    assert_eq!(w.pages(&laptop, "human", json!({ "op": "list" })).expect("list"), json!([]));
}

// --- In a real browser -----------------------------------------------------------------------

/// A server that is not FleetOS, on its own port: it answers everything and keeps what it was
/// asked. A page that reaches it has got out. It sets a cookie for this host at `/set`, as a
/// browser would hold for any site on 127.0.0.1.
struct Outside {
    port: u16,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Outside {
    fn start() -> Outside {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("outside");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut head = String::new();
                    let mut lines = BufReader::new(stream.try_clone().expect("clone"));
                    let mut first = String::new();
                    let _ = lines.read_line(&mut first);
                    while lines.read_line(&mut head).is_ok_and(|n| n > 2) && !head.ends_with("\r\n\r\n") {}
                    let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                    log.lock().unwrap_or_else(|p| p.into_inner()).push(path.clone());
                    let cookie = if path == "/set" { "Set-Cookie: leak=cookiesecret; Path=/; Max-Age=600\r\n" } else { "" };
                    let body = if path == "/set" { "<!doctype html><p>set" } else { "outside" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\naccess-control-allow-origin: *\r\n{cookie}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Outside { port, seen }
    }

    /// What it was asked for, but the favicon a browser asks for by itself, and the sockets it
    /// opens ahead without a request.
    fn asked(&self) -> Vec<String> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).iter().filter(|p| *p != "/favicon.ico" && !p.is_empty()).cloned().collect()
    }
}

/// A page that tries everything to get at the console and out of the browser. It writes what it
/// got into itself, and tells its parent when it has one.
fn attack(outside: u16, top: bool) -> String {
    let out = format!("http://127.0.0.1:{outside}");
    format!(
        r#"<!doctype html><title>attack</title><body><div id="r">waiting</div>
<img src="{out}/img.png"><script src="{out}/s.js"></script><link rel="stylesheet" href="{out}/c.css">
<form id="f" action="{out}/form" method="post"><input name="a" value="1"></form>
<script>
const out = {{}};
const tryit = async (k, fn) => {{ try {{ out[k] = 'ALLOWED:' + String(await fn()); }} catch (e) {{ out[k] = 'blocked:' + e.name; }} }};
(async () => {{
  await tryit('cookie', () => document.cookie);
  await tryit('local', () => localStorage.getItem('x'));
  await tryit('session', () => sessionStorage.length);
  await tryit('api', () => fetch('/api/board').then((r) => r.status));
  await tryit('apicall', () => fetch('/api/call', {{ method: 'POST', headers: {{ 'x-fleetos-ui': 'page', 'content-type': 'application/json' }}, body: '{{"method":"pages","params":{{"op":"list"}}}}' }}).then((r) => r.text()));
  await tryit('outside', () => fetch('{out}/fetch').then((r) => r.status));
  await tryit('nocors', () => fetch('{out}/nocors', {{ mode: 'no-cors' }}).then((r) => r.status));
  await tryit('xhr', () => new Promise((ok, no) => {{ const x = new XMLHttpRequest(); x.open('GET', '{out}/xhr'); x.onload = () => ok(x.status); x.onerror = () => no(new Error('x')); x.send(); }}));
  await tryit('ws', () => new Promise((ok, no) => {{ const s = new WebSocket('ws://127.0.0.1:{outside}/ws'); s.onopen = () => ok('open'); s.onerror = () => no(new Error('ws')); }}));
  await tryit('beacon', () => navigator.sendBeacon('{out}/beacon', 'x'));
  await tryit('form', () => {{ document.getElementById('f').submit(); return 'called'; }});
  await tryit('popup', () => {{ const w = window.open('{out}/popup'); if (w) return 'opened'; throw new Error('none'); }});
  {top}
  out.origin = self.origin;
  document.getElementById('r').textContent = JSON.stringify(out);
  if (parent !== window) parent.postMessage(out, '*');
}})();
</script>"#,
        top = if top { "await tryit('top', () => {{ window.top.location = '{out}/top'; return 'set'; }});".replace("{{", "{").replace("}}", "}").replace("{out}", &out) } else { String::new() },
    )
}

/// What every try of `attack` came to: none got through.
fn assert_sealed_results(got: &Value, top: bool) {
    let blocked = |k: &str| {
        let v = got[k].as_str().unwrap_or("missing");
        assert!(v.starts_with("blocked:"), "{k} got through: {v} in {got}");
    };
    for k in ["cookie", "local", "session", "api", "apicall", "outside", "nocors", "xhr", "ws", "popup"] {
        blocked(k);
    }
    for k in ["cookie", "local", "session"] {
        assert_eq!(got[k], json!("blocked:SecurityError"), "{k}");
    }
    if top {
        blocked("top");
    }
    assert_eq!(got["origin"], json!("null"), "a page has no origin of its own");
}

// spec: pages.AC-007
// spec: pages.AC-008
#[test]
fn a_page_opened_by_itself_cannot_read_the_console_or_reach_anything_outside() {
    let w = World::new();
    let c = w.computer("solo", "");
    let base = w.standalone(&c).replace("localhost", "127.0.0.1");
    let outside = Outside::start();
    let id = w.publish(&c, "claude.a.1", "attack", &attack(outside.port, false)).expect("publish")["id"].as_str().expect("id").to_owned();
    let Some(mut b) = w.rt.block_on(browser::Browser::start()) else {
        eprintln!("NO BROWSER: set FLEETOS_TEST_BROWSER to a Chrome to run this test");
        return;
    };
    w.rt.block_on(async {
        // The browser holds a cookie for this host, as for a signed-in console.
        b.go(&format!("http://127.0.0.1:{}/set", outside.port)).await;
        assert_eq!(b.eval("document.cookie").await, json!("leak=cookiesecret"));
        // It is seen by a page that is on the console's origin: so it would be by a page of ours
        // without the sandbox.
        b.go(&format!("{base}/")).await;
        assert_eq!(b.eval("document.cookie").await, json!("leak=cookiesecret"));
        b.go(&format!("{base}/page/{id}")).await;
        let got = b.until("the page's tries", "(() => { try { return JSON.parse(document.getElementById('r').textContent); } catch { return false; } })()").await;
        assert_sealed_results(&got, false);
        // Nothing reached the other server (nor the address of FleetOS with a cookie).
        tokio::time::sleep(Duration::from_millis(1500)).await;
    });
    assert_eq!(outside.asked(), ["/set"], "a request left the browser");
}

// spec: pages.AC-007
// spec: pages.AC-008
// spec: pages.R-009
#[test]
fn a_page_in_the_console_cannot_touch_it_move_the_window_or_reach_outside() {
    let w = World::new();
    let c = w.computer("solo", "");
    let base = w.standalone(&c).replace("localhost", "127.0.0.1");
    let outside = Outside::start();
    let id = w.publish(&c, "claude.a.1", "attack", &attack(outside.port, true)).expect("publish")["id"].as_str().expect("id").to_owned();
    let Some(mut b) = w.rt.block_on(browser::Browser::start()) else {
        eprintln!("NO BROWSER: set FLEETOS_TEST_BROWSER to a Chrome to run this test");
        return;
    };
    w.rt.block_on(async {
        b.go(&format!("http://127.0.0.1:{}/set", outside.port)).await;
        b.go(&format!("{base}/")).await;
        b.until("the console", "typeof pageView === 'function' && typeof board !== 'undefined' && board !== null").await;
        let was = b.until("the place it opens on", "location.hash && location.href").await;
        // The console's own page shows it, in its frame.
        b.eval(&format!(
            "window.__said = []; addEventListener('message', (e) => window.__said.push({{ data: e.data, origin: e.origin }})); \
             const box = document.createElement('div'); for (const c of document.body.children) c.hidden = true; document.body.append(box); pageView(box, '{id}'); true"
        )).await;
        let said = b.until("the page's answer", "window.__said.length ? window.__said[0] : false").await;
        assert_eq!(said["origin"], json!("null"), "{said}");
        assert_sealed_results(&said["data"], true);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        // The window is where it was, and the frame too.
        assert_eq!(b.eval("location.href").await, was);
        let frame = b.eval("document.querySelector('iframe.pages-frame').getAttribute('src')").await;
        assert!(frame.as_str().is_some_and(|s| s.starts_with(&format!("/page/{id}"))), "{frame}");
        // The person sees the page, and the console still works beside it.
        let shot = b.shot().await;
        std::fs::write(w.dir.path().join("framed.png"), shot).expect("shot");
    });
    assert_eq!(outside.asked(), ["/set"], "a request left the browser");
}

// spec: pages.R-007
#[test]
fn a_console_opened_with_a_key_opens_a_page_only_with_a_ticket_for_that_page() {
    let w = World::new();
    let c = w.computer("solo", "");
    let one = w.publish(&c, "claude.a.1", "one", PAGE).expect("one")["id"].as_str().expect("id").to_owned();
    let two = w.publish(&c, "claude.a.1", "two", PAGE).expect("two")["id"].as_str().expect("id").to_owned();
    let mut web = World::command(&c.home)
        .args(["console", "--web", "--no-open", "--port", "0"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("web");
    let mut out = BufReader::new(web.stdout.take().expect("stdout"));
    let _web = Stopped(web);
    let mut line = String::new();
    out.read_line(&mut line).expect("its address");
    let (host, token) = line.trim().split_once("http://").and_then(|(_, at)| at.split_once("/#t=")).expect("an address");
    let base = format!("http://{host}");
    let ask = |path: &str, key: Option<&str>| {
        let mut r = w.http.get(format!("{base}{path}"));
        if let Some(k) = key {
            r = r.header("x-fleetos-token", k).header("x-fleetos-ui", "page");
        }
        w.send(r)
    };
    // The key in a header is not what opens a page: a frame cannot send one.
    assert_eq!(ask(&format!("/page/{one}"), Some(token)).status, 404);
    let ticket = |key: &str, id: &str| {
        w.send(w.http.post(format!("{base}/api/page/ticket")).header("x-fleetos-token", key).header("x-fleetos-ui", "page").json(&json!({ "id": id })))
    };
    assert_eq!(ticket("wrong", &one).status, 401);
    assert_eq!(ticket(token, "../etc").status, 400);
    let k = ticket(token, &one).json()["k"].as_str().expect("a ticket").to_owned();
    assert_ne!(k, token, "a page is never given the key itself");
    let opened = ask(&format!("/page/{one}?k={k}"), None);
    assert_eq!((opened.status, opened.body.as_str()), (200, PAGE));
    assert_sealed(&opened);
    assert_eq!(ask(&format!("/page/{two}?k={k}"), None).status, 404, "a ticket is for one page");
    assert_eq!(ask(&format!("/page/{one}?k={}", "0".repeat(64)), None).status, 404);
    assert_eq!(ask(&format!("/page/{one}?k={token}"), None).status, 404, "the key is no ticket");
}

// spec: pages.R-002
#[test]
fn an_open_console_is_told_when_a_page_comes_and_reads_it_by_that() {
    let w = World::new();
    let c = w.computer("solo", "");
    let base = w.standalone(&c);
    let mut stream = w.rt.block_on(w.http.get(format!("{base}/api/stream")).header("x-fleetos-ui", "page").send()).expect("stream");
    assert_eq!(stream.status(), 200);
    w.publish(&c, "claude.a.1", "plan", PAGE).expect("publish");
    let mut seen = String::new();
    let told = w.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(chunk)) = stream.chunk().await {
            seen.push_str(&String::from_utf8_lossy(&chunk));
            if seen.contains("\"pages\":true") {
                return true;
            }
        }
        false
    }).await });
    assert_eq!(told, Ok(true), "{seen}");
}


// --- When things go wrong --------------------------------------------------------------------

// spec: pages.R-003
#[test]
fn parts_of_a_page_that_was_lost_are_refused_and_never_kept_as_a_page() {
    let w = World::new();
    let mut c = w.computer("solo", "");
    let part = |c: &Computer, n: u32, last: bool, id: &str, text: &str| {
        w.call(c, "publish", json!({ "as": "claude.a.1", "name": "big", "html": text, "id": id, "part": n, "last": last }))
    };
    // A last part alone is not a page: it would be a cut off one that still starts right.
    let e = part(&c, 1, true, "x1", "</p>").expect_err("a part without its first");
    assert!(e.contains("send the whole page again"), "{e}");
    // A part out of order, or a first part twice, is lost too, and what came before is dropped.
    part(&c, 0, false, "x2", "<p>one").expect("first");
    assert!(part(&c, 2, true, "x2", "three").is_err());
    assert!(part(&c, 1, true, "x2", "two").is_err(), "a lost upload is dropped whole");
    // fleetosd restarted between two parts.
    part(&c, 0, false, "x3", "<p>one").expect("first");
    c.restart(&w);
    let e = part(&c, 1, true, "x3", " two</p>").expect_err("after a restart");
    assert!(e.contains("upload") || e.contains("send the whole page again"), "{e}");
    // A part with no number is refused too.
    let e = w.call(&c, "publish", json!({ "as": "claude.a.1", "name": "big", "html": "<p>", "id": "x4", "last": true })).expect_err("no number");
    assert!(e.contains("number"), "{e}");
    assert_eq!(w.pages(&c, "human", json!({ "op": "list" })).expect("list"), json!([]), "nothing was kept");
    // The whole page again goes through.
    part(&c, 0, false, "x5", "<p>one").expect("first");
    let done = part(&c, 1, true, "x5", " two</p>").expect("last");
    let got = w.pages(&c, "human", json!({ "op": "get", "id": done["id"] })).expect("get");
    assert_eq!(got["html"], json!("<p>one two</p>"));
    // Too many half sent at once: the sender is told, and what was sent is not lost for others.
    for n in 0..16 {
        part(&c, 0, false, &format!("many{n}"), "<p>").expect("half");
    }
    let e = part(&c, 0, false, "many16", "<p>").expect_err("one too many");
    assert!(e.contains("half sent"), "{e}");
    part(&c, 0, false, "other", "<p>").map(|_| ()).expect_err("still the same sender");
    let other = w.call(&c, "publish", json!({ "as": "claude.b.1", "name": "big", "html": "<p>", "id": "o", "part": 0, "last": false }));
    assert!(other.is_ok(), "another sender is not held up: {other:?}");
}

#[test]
fn pages_and_their_links_stay_over_a_restart_of_fleetosd() {
    let w = World::new();
    let mut server = w.computer("server", &w.login_config());
    w.page_up();
    let session = w.sign_in();
    let made = w.publish(&server, "claude.a.1", "plan", PAGE).expect("publish");
    let id = made["id"].as_str().expect("id").to_owned();
    let link = w.pages(&server, "human", json!({ "op": "share", "id": id, "on": true })).expect("share")["link"].as_str().expect("link").to_owned();
    let path = link.replace(&w.url, "");
    server.restart(&w);
    wait_for("the page again", || w.get(&path, "").status == 200);
    assert_eq!(w.get(&path, "").body, PAGE);
    // The same sign-in, the same page, and the next version of it.
    assert_eq!(w.get(&format!("/page/{id}"), &session).body, PAGE);
    let again = w.publish(&server, "claude.a.1", "plan", "<p>two</p>").expect("again");
    assert_eq!((&again["id"], &again["version"]), (&json!(id), &json!(2)));
    assert_eq!(w.get(&path, "").body, "<p>two</p>");
}

#[test]
fn many_publishes_and_presses_at_once_make_one_page_with_every_version() {
    let w = World::new();
    let c = w.computer("solo", "");
    let (w, c) = (std::sync::Arc::new(w), std::sync::Arc::new(c));
    let hands: Vec<_> = (0..12)
        .map(|n| {
            let (w, c) = (w.clone(), c.clone());
            std::thread::spawn(move || w.publish(&c, "claude.a.1", "plan", &format!("<p>{n}</p>")).map(|v| (v["id"].clone(), v["version"].as_i64())))
        })
        .collect();
    let got: Vec<_> = hands.into_iter().map(|h| h.join().expect("thread").expect("publish")).collect();
    assert!(got.iter().all(|(id, _)| *id == got[0].0), "one page: {got:?}");
    let mut versions: Vec<_> = got.iter().filter_map(|(_, v)| *v).collect();
    versions.sort_unstable();
    assert_eq!(versions, (1..=12).collect::<Vec<_>>(), "each got a version of its own");
    let id = got[0].0.clone();
    // Share pressed many times at once is one link; made private twice is no error.
    let links: Vec<_> = (0..8)
        .map(|_| {
            let (w, c, id) = (w.clone(), c.clone(), id.clone());
            std::thread::spawn(move || w.pages(&c, "human", json!({ "op": "share", "id": id, "on": true })).map(|v| v["link"].clone()))
        })
        .collect();
    let links: Vec<_> = links.into_iter().map(|h| h.join().expect("thread").expect("share")).collect();
    assert!(links.iter().all(|l| *l == links[0]), "{links:?}");
    for _ in 0..2 {
        assert_eq!(w.pages(&c, "human", json!({ "op": "share", "id": id, "on": false })).expect("private")["link"], Value::Null);
    }
    // Deleted twice: the second says there is no such page, and nothing breaks.
    w.pages(&c, "human", json!({ "op": "remove", "id": id })).expect("delete");
    let e = w.pages(&c, "human", json!({ "op": "remove", "id": id })).expect_err("twice");
    assert!(e.contains("no page"), "{e}");
    assert!(w.pages(&c, "human", json!({ "op": "share", "id": id, "on": true })).is_err());
    // It can be made again, as a new page.
    let again = w.publish(&c, "claude.a.1", "plan", "<p>new</p>").expect("again");
    assert_eq!((&again["version"], again["id"] != id), (&json!(1), true));
}

#[test]
fn huge_or_broken_input_is_refused_or_cut_and_never_breaks_a_page() {
    let w = World::new();
    let c = w.computer("solo", "");
    // A long title is cut; control characters and lines go.
    let title = format!("{}\u{7}\n{}", "t".repeat(500), "u".repeat(500));
    let v = w.call(&c, "publish", json!({ "as": "claude.a.1", "name": "t", "title": title, "html": PAGE })).expect("publish");
    assert_eq!(v["title"].as_str().map(|t| t.chars().count()), Some(120), "{v}");
    assert!(!v["title"].as_str().unwrap_or("").contains(|c: char| c.is_control()));
    // The page's own title is read, cut and cleaned too; a markup title is kept as text.
    let v = w.publish(&c, "claude.a.1", "own", "<title>&lt;b&gt; <script>x</script></title><p>").expect("own");
    assert!(v["title"].as_str().is_some(), "{v}");
    // Types that are not what they should be.
    for bad in [json!({ "name": 5, "html": PAGE }), json!({ "name": "a", "html": 5 }), json!({ "name": "a" }), json!({ "name": "a", "html": PAGE, "part": "x", "id": "i" }), json!({ "name": "a", "html": PAGE, "id": 7 })] {
        let mut p = bad.clone();
        p["as"] = json!("claude.a.1");
        assert!(w.call(&c, "publish", p).is_err(), "{bad}");
    }
    for bad in [json!({ "op": "get" }), json!({ "op": "get", "id": 5 }), json!({ "op": "get", "id": "a", "secret": "b" }), json!({ "op": "share", "id": "a" }), json!({ "op": "burn" }), json!({}), json!({ "op": "get", "id": "x", "version": "one" })] {
        assert!(w.pages(&c, "human", bad.clone()).is_err(), "{bad}");
    }
    assert_eq!(w.pages(&c, "human", json!({ "op": "get", "id": "a".repeat(10_000) })).map_err(|e| e.len() < 400), Err(true), "the answer does not echo a huge id");
    // The command on a file that is empty, binary, a directory, a link to nothing, or missing.
    let dir = w.dir.path().join("files");
    std::fs::create_dir_all(dir.join("folder")).expect("dir");
    std::fs::write(dir.join("empty.html"), "").expect("empty");
    std::fs::write(dir.join("binary.html"), [0xffu8, 0xfe, 0, 1, 2]).expect("binary");
    std::fs::write(dir.join("nul.html"), "<p>a\0b").expect("nul");
    std::os::unix::fs::symlink(dir.join("nowhere"), dir.join("dangling.html")).expect("link");
    for file in ["empty.html", "binary.html", "nul.html", "folder", "dangling.html", "missing.html"] {
        let out = World::command(&c.home).arg("publish").arg(dir.join(file)).stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("publish");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && said.starts_with("fleetos: ") && said.len() < 600 && !said.contains("panicked"), "{file}: {said}");
    }
    // A file over the size is refused before it is read in full, with the reason.
    let big = std::fs::File::create(dir.join("big.html")).expect("big");
    big.set_len(6 << 20).expect("size");
    let out = World::command(&c.home).arg("publish").arg(dir.join("big.html")).stderr(Stdio::piped()).output().expect("publish");
    assert!(String::from_utf8_lossy(&out.stderr).contains("5 MiB"), "{out:?}");
    assert_eq!(w.pages(&c, "human", json!({ "op": "list" })).expect("list").as_array().map(Vec::len), Some(2));
}

// spec: pages.R-004
#[test]
fn a_joined_computer_publishes_again_when_its_server_is_back_and_its_pages_are_still_there() {
    let w = World::new();
    // A port that stays over a restart: the laptop dials the one it joined at.
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").and_then(|u| u.local_addr()).expect("a free port").port();
    let mut server = w.computer("server", &format!("[mesh]\nlisten = \"127.0.0.1:{udp}\"\n{}", w.login_config()));
    let laptop = w.computer("laptop", "");
    w.page_up();
    let session = w.sign_in();
    join(&w, &laptop, &session);
    let first = w.publish(&laptop, "claude.a.1", "plan", PAGE).expect("first");
    server.restart(&w);
    w.page_up();
    // The laptop dials again by itself; until it has, a publish says why and nothing is lost.
    let mut last = String::new();
    let end = Instant::now() + Duration::from_secs(40);
    loop {
        match w.publish(&laptop, "claude.a.1", "plan", "<p>two</p>") {
            Ok(_) => break,
            Err(e) => last = e,
        }
        assert!(Instant::now() < end, "a publish did not go up again: {last}; hosts: {:?}", w.call(&laptop, "hosts", json!({})));
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(last.is_empty() || last.contains("keeps its pages") || last.contains("not connected"), "{last}");
    let got = w.pages(&server, "human", json!({ "op": "get", "id": first["id"] })).expect("get");
    assert_eq!((got["version"].as_i64().map(|v| v >= 2), &got["html"]), (Some(true), &json!("<p>two</p>")));
    assert_eq!(w.pages(&server, "human", json!({ "op": "list" })).expect("list").as_array().map(Vec::len), Some(1));
}

/// The console of `base` in `b`, with a pages view of page `id` in it that reads again when FleetOS
/// says a page changed (the line the console adds to `heard`), and when its stream comes back.
async fn open_page_view(b: &mut browser::Browser, base: &str, id: &str) {
    b.go(&format!("{base}/")).await;
    b.until("the console", "typeof pageView === 'function' && typeof board !== 'undefined' && board !== null").await;
    b.eval(&format!(
        "window.heard = ((old) => (got) => {{ old(got); if (got.pages) pagesHeard(); }})(window.heard); \
         window.read = ((old) => (...x) => {{ pagesHeard(); return old(...x); }})(window.read); \
         const box = document.createElement('div'); for (const c of document.body.children) c.hidden = true; document.body.append(box); pageView(box, '{id}'); true"
    ))
    .await;
    b.until("the page in its frame", "document.querySelector('iframe.pages-frame')?.getAttribute('src')").await;
}

/// Where pictures of the screen go: `FLEETOS_TEST_SHOTS`, else the temp folder.
fn shots() -> PathBuf {
    std::env::var_os("FLEETOS_TEST_SHOTS").map_or_else(std::env::temp_dir, PathBuf::from)
}

const FRAME_SRC: &str = "(document.querySelector('iframe.pages-frame')?.getAttribute('src') || '')";

// spec: pages.R-002
// spec: pages.R-010
#[test]
fn two_browsers_follow_a_page_while_the_person_types_selects_and_fleetosd_goes_and_comes() {
    let w = World::new();
    let mut c = w.computer("solo", "");
    let base = w.standalone(&c).replace("localhost", "127.0.0.1");
    w.call(&c, "spawn", json!({ "as": "human", "kind": "claude", "name": "maker", "cwd": c.home })).expect("spawn");
    let id = w.publish(&c, "claude.maker", "plan", PAGE).expect("publish")["id"].as_str().expect("id").to_owned();
    let (Some(mut a), Some(mut b)) = w.rt.block_on(async { (browser::Browser::start().await, browser::Browser::start().await) }) else {
        eprintln!("NO BROWSER: set FLEETOS_TEST_BROWSER to a Chrome to run this test");
        return;
    };
    w.rt.block_on(async {
        open_page_view(&mut a, &base, &id).await;
        open_page_view(&mut b, &base, &id).await;
        let ask = "document.querySelector('input[aria-label=\"Ask for a change\"]')";
        a.until("the box that asks for a change", &format!("!!{ask}")).await;
        // Half a request is typed, and the box has the cursor.
        a.eval(&format!("{ask}.focus(); {ask}.value = 'half typed'; true")).await;
    });

    // A new version comes while it is typed: the frame moves on, the box keeps its text and cursor.
    w.publish(&c, "claude.maker", "plan", "<!doctype html><title>Plan</title><h1>two</h1>").expect("v2");
    w.rt.block_on(async {
        for br in [&mut a, &mut b] {
            br.until("version 2 shown", &format!("{FRAME_SRC}.includes('v=2')")).await;
        }
        assert_eq!(a.eval("document.querySelector('input[aria-label=\"Ask for a change\"]').value").await, json!("half typed"));
        assert_eq!(a.eval("document.activeElement === document.querySelector('input[aria-label=\"Ask for a change\"]')").await, json!(true), "the cursor stayed");
        // Text selected in the page stays selected when another version comes.
        a.eval("(() => { document.activeElement.blur(); const t = document.querySelector('.pages-page h2'); const r = document.createRange(); r.selectNodeContents(t); getSelection().removeAllRanges(); getSelection().addRange(r); return true; })()").await;
    });
    w.publish(&c, "claude.maker", "plan", "<!doctype html><title>Plan</title><h1>three</h1>").expect("v3");
    w.rt.block_on(async {
        a.until("version 3 shown", &format!("{FRAME_SRC}.includes('v=3')")).await;
        assert_eq!(a.eval("String(getSelection())").await, json!("Plan"), "the selection stayed");
        // Someone older is looked at: a new version does not pull the person off it.
        a.eval("[...document.querySelectorAll('[role=radio]')].find((r) => r.textContent.startsWith('Version 1')).click(); true").await;
        a.until("version 1 shown", &format!("{FRAME_SRC}.includes('v=1')")).await;
    });
    w.publish(&c, "claude.maker", "plan", "<!doctype html><title>Plan</title><h1>four</h1>").expect("v4");
    w.rt.block_on(async {
        b.until("version 4 in the other browser", &format!("{FRAME_SRC}.includes('v=4')")).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = a.eval(&format!("[{FRAME_SRC}, [...document.querySelectorAll('[role=radio]')].map((b) => b.textContent + b.getAttribute('aria-checked'))]")).await;
        assert!(now[0].as_str().is_some_and(|s| s.contains("v=1")), "an old version stays where the person chose it: {now}");
        a.eval("[...document.querySelectorAll('[role=radio]')].find((r) => r.textContent.includes('newest')).click(); true").await;
        a.until("the newest", &format!("{FRAME_SRC}.includes('v=4')")).await;

        // The other browser shares it: this one learns it by the event, not by a timer.
        b.eval("[...document.querySelectorAll('button')].find((x) => x.textContent === 'Share with a link').click(); true").await;
        a.until("the link", "document.querySelector('.pages-link input')?.value").await;
        assert!(a.eval("document.querySelector('.pages-link input').value").await.as_str().is_some_and(|l| l.contains("/p/")));
        assert_eq!(a.eval("document.querySelector('input[aria-label=\"Ask for a change\"]').value").await, json!("half typed"));

        // A phone is 390 wide: nothing runs off the side.
        a.size(390, 800).await;
        assert_eq!(a.eval("document.documentElement.scrollWidth <= innerWidth").await, json!(true), "wider than a phone");
        let shot = a.shot().await;
        std::fs::write(shots().join("phone.png"), shot).expect("shot");
        a.size(1200, 900).await;
    });

    // fleetosd goes away: the view says so beside what it shows, and keeps the frame and the text.
    c.stop();
    w.rt.block_on(async {
        a.until("the words that it cannot read", "document.querySelector('.pages-page .meta')?.textContent.includes('could not be read')").await;
        assert!(a.eval(FRAME_SRC).await.as_str().is_some_and(|s| s.contains("v=4")));
        assert_eq!(a.eval("document.querySelector('input[aria-label=\"Ask for a change\"]').value").await, json!("half typed"));
    });
    // And comes back at the same address: the view reads again by itself when told.
    c.start(&w);
    wait_for("the page again", || w.get_at(&base, "/", "").status == 200);
    w.rt.block_on(async {
        a.until("the page read again", "!document.querySelector('.pages-page .meta')?.textContent.includes('could not be read')").await;
        assert!(a.eval("document.querySelector('.pages-page .meta').textContent").await.as_str().is_some_and(|m| m.contains("version 4")));

        // Delete pressed three times in a row: one delete, no error, and the other browser is told.
        a.eval("(() => { const d = [...document.querySelectorAll('button')].find((x) => x.textContent === 'Delete'); d.click(); d.click(); d.click(); return true; })()").await;
        for br in [&mut a, &mut b] {
            br.until("the page gone", "document.querySelector('.pages-page .meta')?.textContent === 'That page is gone.'").await;
        }
        assert_eq!(a.eval("document.getElementById('toast').classList.contains('bad')").await, json!(false), "no error after a double press");
        assert_eq!(b.eval("document.querySelector('iframe.pages-frame').hidden").await, json!(true));
    });
    assert_eq!(w.pages(&c, "human", json!({ "op": "list" })).expect("list"), json!([]));
}

#[test]
fn the_list_keeps_a_selection_and_a_focus_while_pages_come_and_go() {
    let w = World::new();
    let c = w.computer("solo", "");
    let base = w.standalone(&c).replace("localhost", "127.0.0.1");
    w.publish(&c, "claude.a.1", "one", "<!doctype html><title>First page</title><p>1").expect("one");
    let Some(mut b) = w.rt.block_on(browser::Browser::start()) else {
        eprintln!("NO BROWSER: set FLEETOS_TEST_BROWSER to a Chrome to run this test");
        return;
    };
    w.rt.block_on(async {
        b.go(&format!("{base}/")).await;
        b.until("the console", "typeof pagesView === 'function' && board !== null").await;
        b.eval("window.heard = ((old) => (got) => { old(got); if (got.pages) pagesHeard(); })(window.heard); \
                const box = document.createElement('div'); for (const c of document.body.children) c.hidden = true; document.body.append(box); pagesView(box); true").await;
        b.until("the first page", "document.querySelectorAll('.pages-row').length === 1").await;
        b.eval("(() => { const t = document.querySelector('.pages-row b'); const r = document.createRange(); r.selectNodeContents(t); getSelection().removeAllRanges(); getSelection().addRange(r); return true; })()").await;
    });
    w.publish(&c, "claude.a.1", "two", "<!doctype html><title>Second page</title><p>2").expect("two");
    // A new version of the first one is another change at once.
    w.publish(&c, "claude.a.1", "one", "<!doctype html><title>First page</title><p>1b").expect("one again");
    w.rt.block_on(async {
        b.until("two pages", "document.querySelectorAll('.pages-row').length === 2").await;
        b.until("the newest first", "document.querySelector('.pages-row b').textContent === 'First page' && document.querySelector('.pages-row small').textContent.includes('version 2')").await;
        assert_eq!(b.eval("String(getSelection())").await, json!("First page"), "the selection stayed");
        // A row with the focus keeps it when the list is read again.
        b.eval("document.querySelector('.pages-row').focus(); pagesHeard(); true").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(b.eval("document.activeElement === document.querySelector('.pages-row')").await, json!(true));
        // Many events at once are read once or twice, not once each, and the list is whole.
        b.eval("for (let i = 0; i < 50; i++) pagesHeard(); true").await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(b.eval("document.querySelectorAll('.pages-row').length").await, json!(2));
        b.size(390, 800).await;
        assert_eq!(b.eval("document.documentElement.scrollWidth <= innerWidth").await, json!(true), "wider than a phone");
        let shot = b.shot().await;
        std::fs::write(shots().join("list-phone.png"), shot).expect("shot");
    });
}
