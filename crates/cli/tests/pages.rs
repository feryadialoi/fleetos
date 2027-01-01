//! Pages made by agents (specs/pages.md), over real daemons: what is kept and how, who may do
//! what with it, and what is served (the policy, and that a page cannot reach the console).

mod common;
mod google_stub;

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::client::Presence;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp, write_script};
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
        w.call(&c, "publish", json!({ "as": "claude.a.1", "name": "huge", "html": part, "id": id, "last": n + 1 == total }))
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
