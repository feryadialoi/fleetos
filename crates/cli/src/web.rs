//! `fleetos console --web`: the console in a browser. This process serves the page on
//! 127.0.0.1 and passes each call to fleetosd as `human`, as the terminal console does. What
//! the page shows comes from `board.rs` (specs/web-console.md); forms and event lines come from
//! the code that draws the terminal console.
//!
//! Only this user may act through it: every call carries a token made at start (in the URL's
//! fragment, so it is never sent in a Referer), the Host header must name 127.0.0.1 or
//! localhost at this port (no DNS rebinding), and a websocket must come from this origin.
//!
//! The page updates when fleetosd records an event: one long poll on the events feed here,
//! passed to the page as server-sent events, and one on each computer that joined with
//! `fleetos login`, whose agents, tasks and requests end in `@<its name>` here. A worker's terminal is a websocket carrying the
//! frames of fleetosd's `attach`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::Read;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fleetos_daemon::{Client, Paths};
use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

use crate::attach;
use crate::events::{self, Color};
use crate::top::console::Form;
use crate::top::view::Activity;

/// The port asked for first; another is taken when it is in use.
const PORT: u16 = 7480;

/// How many events the Events tab keeps.
const FEED_KEPT: usize = 500;

/// How long one wait on the events feed lasts before it is asked again.
const FEED_WAIT_S: u64 = 30;

/// The daemon methods the page may call by name, besides reading.
const CALLS: &[&str] =
    &["alerts", "approve", "cancel", "handle", "kill", "model", "pages", "plan", "resume", "schedule", "settings", "unpair"];

/// Input to a worker goes in frames under 64 KiB.
const CHUNK: usize = 32 * 1024;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const DOOR_JS: &str = include_str!("../web/door.js");
const VIEWS_JS: &str = include_str!("../web/views.js");
const LISTS_JS: &str = include_str!("../web/lists.js");
const PICKER_JS: &str = include_str!("../web/picker.js");
const PLANS_JS: &str = include_str!("../web/plans.js");
const PLACE_JS: &str = include_str!("../web/place.js");
const NEW_JS: &str = include_str!("../web/new.js");
const TEAM_JS: &str = include_str!("../web/team.js");
const TERMINAL_JS: &str = include_str!("../web/terminal.js");
/// More files of the page, each served under its own name.
const PAGE: [(&str, &str); 22] = [
    ("args.js", include_str!("../web/args.js")),
    ("alerts.js", include_str!("../web/alerts.js")),
    ("alerts.css", include_str!("../web/alerts.css")),
    ("browser.js", include_str!("../web/browser.js")),
    ("browser.css", include_str!("../web/browser.css")),
    ("files.js", include_str!("../web/files.js")),
    ("files.css", include_str!("../web/files.css")),
    ("pages.js", include_str!("../web/pages.js")),
    ("pages.css", include_str!("../web/pages.css")),
    ("rewind.js", include_str!("../web/rewind.js")),
    ("rewind.css", include_str!("../web/rewind.css")),
    ("search.js", include_str!("../web/search.js")),
    ("search.css", include_str!("../web/search.css")),
    ("ship.js", include_str!("../web/ship.js")),
    ("ship.css", include_str!("../web/ship.css")),
    ("tools.js", include_str!("../web/tools.js")),
    ("talk.js", include_str!("../web/talk.js")),
    ("notes.js", include_str!("../web/notes.js")),
    ("computers.js", include_str!("../web/computers.js")),
    ("graph.js", include_str!("../web/graph.js")),
    ("nav.js", include_str!("../web/nav.js")),
    ("work.css", include_str!("../web/work.css")),
];
/// What a browser asks for without signing in, so that it can install the page and run its alerts.
const SW_JS: &str = include_str!("../web/sw.js");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
/// The marks of the agents FleetOS knows (where each is from: docs/DESIGN.md 16.49), and its own.
const LOGOS: [(&str, &[u8]); 15] = [
    ("agentos.svg", include_bytes!("../web/logo/agentos.svg")),
    ("agy.png", include_bytes!("../web/logo/agy.png")),
    ("claude.svg", include_bytes!("../web/logo/claude.svg")),
    ("codex.svg", include_bytes!("../web/logo/codex.svg")),
    ("copilot.svg", include_bytes!("../web/logo/copilot.svg")),
    ("cursor.svg", include_bytes!("../web/logo/cursor.svg")),
    ("fleetos.svg", include_bytes!("../web/logo/fleetos.svg")),
    ("fleetos-192.png", include_bytes!("../web/logo/fleetos-192.png")),
    ("fleetos-512.png", include_bytes!("../web/logo/fleetos-512.png")),
    ("fleetos-maskable.png", include_bytes!("../web/logo/fleetos-maskable.png")),
    ("gemini.svg", include_bytes!("../web/logo/gemini.svg")),
    ("kimi.svg", include_bytes!("../web/logo/kimi.svg")),
    ("opencode.svg", include_bytes!("../web/logo/opencode.svg")),
    ("pi.svg", include_bytes!("../web/logo/pi.svg")),
    ("qwen.svg", include_bytes!("../web/logo/qwen.svg")),
];
const DS_CSS: &str = include_str!("../web/ds.css");
const APP_CSS: &str = include_str!("../web/app.css");
const XTERM_JS: &str = include_str!("../web/vendor/xterm.js");
const XTERM_CSS: &str = include_str!("../web/vendor/xterm.css");
const FIT_JS: &str = include_str!("../web/vendor/addon-fit.js");

/// Who may use the page.
enum Access {
    /// Whoever has the token of this start (`fleetos console --web`).
    Token(String),
    /// Every program on this computer (`fleetos standalone`): a call carries a header that
    /// another website cannot send.
    Standalone,
    /// The owners, signed in with Google (`[login]`, on a server).
    Login(Box<crate::login::Login>),
}

struct Web {
    paths: Paths,
    client: Client,
    access: Access,
    port: u16,
    zone: UtcOffset,
    host: String,
    cwd: String,
    live: Mutex<Live>,
    /// The event kinds asked for.
    kinds: Vec<&'static str>,
    /// Each batch of new events.
    changed: broadcast::Sender<Value>,
}

mod alerts;
mod browser;
mod door;
mod ship;
mod pages;
mod files;
mod search;
mod rewind;

#[derive(Default)]
struct Live {
    act: Activity,
    feed: VecDeque<Value>,
    /// The joined computers whose events are followed.
    followed: std::collections::HashSet<String>,
}

/// A token of 32 random bytes, in hex.
pub(crate) fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("no randomness for a token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Equal, in a time that does not depend on where they differ.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// A signed-in browser.
struct Session {
    email: String,
    left: Duration,
    hash: String,
    ended: broadcast::Receiver<String>,
}

/// When what a call opened must close: its session ended or ran out. Never without a session.
async fn over(session: Option<Session>) {
    let Some(mut s) = session else {
        return std::future::pending().await;
    };
    let ended = async {
        loop {
            match s.ended.recv().await {
                Ok(h) if h == "*" || h == s.hash => return,
                Ok(_) => {}
                // Missed some, or the page closes: the browser opens it again if it still may.
                Err(_) => return,
            }
        }
    };
    let _ = tokio::time::timeout(s.left, ended).await;
}

fn text_of<'h>(headers: &'h HeaderMap, name: &str) -> &'h str {
    headers.get(name).and_then(|h| h.to_str().ok()).unwrap_or("")
}

impl Web {
    /// The names this server answers to: its own on this computer, or its public one.
    fn hosts(&self) -> Vec<String> {
        match &self.access {
            Access::Login(l) => vec![l.cfg.url.split("://").nth(1).unwrap_or("").to_owned()],
            _ => vec![format!("127.0.0.1:{}", self.port), format!("localhost:{}", self.port)],
        }
    }

    /// Refuse a request for another host name.
    fn own_host(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let host = text_of(headers, header::HOST.as_str());
        if self.hosts().iter().any(|h| h == host) { Ok(()) } else { Err(StatusCode::FORBIDDEN) }
    }

    /// Whether a page of this server sent the request: a browser says so itself.
    fn own_origin(&self, headers: &HeaderMap) -> bool {
        let origin = text_of(headers, header::ORIGIN.as_str());
        match &self.access {
            Access::Login(l) => origin == l.cfg.url,
            _ => self.hosts().iter().any(|h| origin == format!("http://{h}")),
        }
    }

    /// The session of this browser, on a page with a sign-in.
    async fn signed_in(&self, headers: &HeaderMap) -> Option<Session> {
        let Access::Login(login) = &self.access else {
            return None;
        };
        let token = door::cookie(headers, crate::login::SESSION)?;
        // Before the session is read, so that its end is not missed in between.
        let ended = login.ended.subscribe();
        let (email, left) = login.session(&self.client, token).await?;
        Some(Session { email, left: Duration::from_secs(left), hash: crate::login::hash(token), ended })
    }

    /// Refuse a call that is not the person's. A page with a sign-in gives their session.
    async fn check(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        from_page: bool,
    ) -> Result<Option<Session>, StatusCode> {
        self.own_host(headers)?;
        // Another website can send neither this header nor, for a socket, our origin.
        let ours = !from_page || headers.contains_key("x-fleetos-ui");
        match &self.access {
            Access::Token(expected) => {
                let given = headers
                    .get("x-fleetos-token")
                    .and_then(|h| h.to_str().ok())
                    .or(token)
                    .unwrap_or("");
                if same(given, expected) { Ok(None) } else { Err(StatusCode::UNAUTHORIZED) }
            }
            _ if !ours => Err(StatusCode::FORBIDDEN),
            Access::Standalone => Ok(None),
            Access::Login(_) => {
                self.signed_in(headers).await.map(Some).ok_or(StatusCode::UNAUTHORIZED)
            }
        }
    }

    /// A websocket must come from this page: a browser lets no page set its headers, but sends
    /// where it comes from.
    async fn check_socket(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
    ) -> Result<Option<Session>, StatusCode> {
        let session = self.check(headers, token, false).await?;
        if self.own_origin(headers) { Ok(session) } else { Err(StatusCode::FORBIDDEN) }
    }

    /// The zone to show times in: the browser's, which says it with each call.
    fn zone_of(&self, headers: &HeaderMap) -> UtcOffset {
        text_of(headers, "x-fleetos-zone")
            .parse()
            .ok()
            .and_then(|m: i32| UtcOffset::from_whole_seconds(m.checked_mul(60)?).ok())
            .unwrap_or(self.zone)
    }

    /// An event's time as `HH:MM:SS` in `zone`.
    fn clock(e: &Value, zone: UtcOffset) -> String {
        e["at"]
            .as_str()
            .and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok())
            .map(|t| {
                let t = t.to_offset(zone);
                format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
            })
            .unwrap_or_else(|| "--:--:--".into())
    }

    /// One event as the feed draws it: pieces of text, each with its color.
    fn event_json(e: &Value, zone: UtcOffset) -> Value {
        let pieces: Vec<Value> = events::line_pieces(
            &Web::clock(e, zone),
            e["kind"].as_str().unwrap_or(""),
            &e["data"],
            e["worker"].as_str().unwrap_or(""),
            e["model"].as_str(),
        )
        .into_iter()
        .map(|(text, color)| json!([text, color_name(color)]))
        .collect();
        json!(pieces)
    }
}

/// A feed color for the page: a class name, or a 256-color palette entry as `#rrggbb`.
pub(crate) fn color_name(c: Color) -> String {
    match c {
        Color::Plain => String::new(),
        Color::Green => "green".into(),
        Color::Amber => "amber".into(),
        Color::Red => "red".into(),
        Color::Dim => "dim".into(),
        Color::Kind(n) => palette(n),
    }
}

/// The xterm 256-color palette entry `n` (16 and up; the 16 basic ones by name).
fn palette(n: u8) -> String {
    let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
    match n {
        16..=231 => {
            let i = n - 16;
            format!(
                "#{:02x}{:02x}{:02x}",
                level(i / 36),
                level(i / 6 % 6),
                level(i % 6)
            )
        }
        232..=255 => {
            let g = 8 + 10 * (n - 232);
            format!("#{g:02x}{g:02x}{g:02x}")
        }
        _ => String::new(),
    }
}

/// Follow fleetosd's events feed: keep what the tree and the feed need, and tell the pages.
/// `label` is the joined computer whose feed it is; none is this one's.
fn follow(web: Arc<Web>, label: Option<String>, since: Option<i64>) {
    let client = match &label {
        Some(l) => web.client.on(l),
        None => web.client.clone(),
    };
    tokio::spawn(async move {
        let mut cursor = since;
        loop {
            // Without a cursor the answer is the latest events, at once.
            let params = json!({ "since": cursor, "kinds": web.kinds, "timeout_s": FEED_WAIT_S });
            match client.call("events", params).await {
                Ok(v) => {
                    cursor = v["cursor"].as_i64().or(cursor);
                    let got = v["events"].as_array().cloned().unwrap_or_default();
                    web.heard(got, label.as_deref());
                }
                Err(e) => {
                    let _ = web.changed.send(json!({ "events": [] }));
                    if e.to_string().contains("control_not_allowed") {
                        // Standalone: it connects anew when that is turned off.
                        web.unfollow(label.as_deref());
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Some(l) = &label {
                        // Taken off first: a connection made from here on starts a new follower.
                        web.unfollow(Some(l));
                        if !web.connected(l).await || !web.followed(l) {
                            return;
                        }
                    }
                }
            }
        }
    });
}

impl Web {
    fn heard(self: &Arc<Self>, mut got: Vec<Value>, label: Option<&str>) {
        if got.is_empty() {
            return;
        }
        for e in &mut got {
            if let Some(l) = label {
                crate::board::theirs(e, &["worker", "task"], l);
            } else if e["kind"] == json!("computer_online") {
                self.follow_joined(e["worker"].as_str().unwrap_or(""));
            }
        }
        // Not for the feed: a page asks that computer for its agents again.
        let before = got.len();
        got.retain(|e| e["kind"] != json!("agents_changed"));
        let agents = (got.len() < before).then(|| label.unwrap_or(""));
        // A page came (specs/pages.md): an open list or page reads again.
        let pages = got.iter().any(|e| e["kind"] == json!("page"));
        // The tasks these events are of: an open work view of one reads it again.
        let tasks: Vec<Value> = got.iter().map(|e| e["task"].clone()).filter(Value::is_string).collect();
        // The agents whose conversation went on.
        let mut talks: Vec<Value> = got.iter().map(|e| e["worker"].clone()).filter(Value::is_string).collect();
        talks.dedup();
        let mut shown = Vec::new();
        if let Ok(mut live) = self.live.lock() {
            for e in got {
                live.act.add(&e);
                if !events::quiet(&e) {
                    shown.push(e.clone());
                    live.feed.push_back(e);
                }
            }
            while live.feed.len() > FEED_KEPT {
                live.feed.pop_front();
            }
        }
        // No page open is no error.
        let _ = self.changed.send(json!({ "events": shown, "tasks": tasks, "talks": talks, "agents": agents, "pages": pages }));
    }

    /// Follow the events of `label` when it joined with `fleetos login` and is not followed yet.
    fn follow_joined(self: &Arc<Self>, label: &str) {
        let (web, label) = (self.clone(), label.to_owned());
        tokio::spawn(async move {
            if web.joined(&label).await && web.followed(&label) {
                follow(web, Some(label), None);
            }
        });
    }

    /// Note that `label` is followed; false when it was already.
    fn followed(&self, label: &str) -> bool {
        self.live.lock().is_ok_and(|mut l| l.followed.insert(label.to_owned()))
    }

    fn unfollow(&self, label: Option<&str>) {
        if let (Some(l), Ok(mut live)) = (label, self.live.lock()) {
            live.followed.remove(l);
        }
    }

    async fn connected(&self, label: &str) -> bool {
        let hosts = self.client.call("hosts", json!({})).await.unwrap_or(Value::Null);
        crate::board::joined(&hosts).any(|h| h["label"] == json!(label) && h["connected"] == json!(true))
    }
}

#[derive(Deserialize)]
struct TokenQuery {
    t: Option<String>,
}

type Shared = State<Arc<Web>>;

fn asset(content_type: &'static str, body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

async fn index(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    if matches!(web.access, Access::Login(_)) && web.signed_in(&headers).await.is_none() {
        return door::sign_in(StatusCode::OK, "/", None);
    }
    let mut res = asset("text/html; charset=utf-8", INDEX);
    page_headers(&mut res);
    res
}

/// What a page may load and who may frame it.
fn page_headers(res: &mut Response) {
    // Only this server's own scripts and connections; no page may frame it. Styles may be
    // inline because xterm.js writes its own `<style>` to lay out the terminal grid.
    let csp = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; \
               img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, csp),
        (header::REFERRER_POLICY, "same-origin"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        res.headers_mut().insert(name, HeaderValue::from_static(value));
    }
}

async fn static_file(State(web): Shared, headers: HeaderMap, path: &'static str) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    match path {
        "app.js" => asset("text/javascript; charset=utf-8", APP_JS),
        "views.js" => asset("text/javascript; charset=utf-8", VIEWS_JS),
        "lists.js" => asset("text/javascript; charset=utf-8", LISTS_JS),
        "picker.js" => asset("text/javascript; charset=utf-8", PICKER_JS),
        "plans.js" => asset("text/javascript; charset=utf-8", PLANS_JS),
        "place.js" => asset("text/javascript; charset=utf-8", PLACE_JS),
        "new.js" => asset("text/javascript; charset=utf-8", NEW_JS),
        "team.js" => asset("text/javascript; charset=utf-8", TEAM_JS),
        "terminal.js" => asset("text/javascript; charset=utf-8", TERMINAL_JS),
        "sw.js" => asset("text/javascript; charset=utf-8", SW_JS),
        "manifest.webmanifest" => asset("application/manifest+json", MANIFEST),
        "app.css" => asset("text/css; charset=utf-8", APP_CSS),
        "door.js" => asset("text/javascript; charset=utf-8", DOOR_JS),
        "ds.css" => asset("text/css; charset=utf-8", DS_CSS),
        "xterm.js" => asset("text/javascript; charset=utf-8", XTERM_JS),
        "xterm.css" => asset("text/css; charset=utf-8", XTERM_CSS),
        "addon-fit.js" => asset("text/javascript; charset=utf-8", FIT_JS),
        _ => match PAGE.iter().find(|(name, _)| *name == path) {
            Some((_, text)) if path.ends_with(".css") => asset("text/css; charset=utf-8", *text),
            Some((_, text)) => asset("text/javascript; charset=utf-8", *text),
            None => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

async fn logo(State(web): Shared, headers: HeaderMap, axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    let Some((name, picture)) = LOGOS.iter().find(|(n, _)| *n == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    asset(if name.ends_with(".png") { "image/png" } else { "image/svg+xml" }, *picture)
}

/// Why it did not work, for the page to show. Never a 502: Cloudflare puts its own page in place
/// of one, and the reason is lost on the way.
fn error(code: StatusCode, message: impl Into<String>) -> Response {
    let code = if code == StatusCode::BAD_GATEWAY { StatusCode::FAILED_DEPENDENCY } else { code };
    (code, Json(json!({ "error": plainly(message.into()) }))).into_response()
}

/// The board: everything the page's main views show (specs/web-console.md).
async fn board(State(web): Shared, headers: HeaderMap) -> Response {
    let session = match web.check(&headers, None, true).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };
    let zone = web.zone_of(&headers);
    match crate::board::read(&web.client, web.zone).await {
        Ok(read) => {
            let server = matches!(web.access, Access::Login(_));
            let mut board = match web.live.lock() {
                Ok(live) => read.board(&live.act, &web.host, zone, server),
                Err(_) => read.board(&Activity::default(), &web.host, zone, server),
            };
            board["me"] = json!(session.map(|s| s.email));
            Json(board).into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

/// What a task changed in its files, from git (the window's Changes tab).
async fn changes(State(web): Shared, headers: HeaderMap, Query(q): Query<TaskQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let (client, id, _) = web.at(&q.id).await;
    let (row, events) = match crate::work::load(&client, &id).await {
        Ok(got) => got,
        Err(e) => return error(StatusCode::BAD_GATEWAY, e),
    };
    let work = crate::work::Work::from(&row, &events, web.zone);
    // Asked of the daemon where the files are.
    match client.call("changes", json!({ "as": "human", "task": id, "paths": work.paths })).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct TellRequest {
    agent: String,
    text: String,
    /// Files put there with `/api/file` (specs/message-files.md).
    #[serde(default)]
    files: Vec<String>,
}

/// Say something to an agent (R-011): into the task it runs, as its next task when it has none,
/// or as a message to a session FleetOS did not start. Answers how it was sent.
async fn tell(State(web): Shared, headers: HeaderMap, Json(r): Json<TellRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    match web.tell(r.agent.trim(), r.text.trim(), &r.files).await {
        Ok(message) => Json(json!({ "message": message })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct StartRequest {
    goal: String,
    /// The joined computer to start it on; none is this one.
    #[serde(default)]
    host: Option<String>,
    cwd: String,
    kind: String,
    /// A tier, or one model; the effort is the tier's or the model's own unless given.
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// Plain words for a schedule; none starts it now.
    #[serde(default)]
    when: Option<String>,
    /// What starts it instead of a time: `{"event": "files", "files": "*.md"}`.
    #[serde(default)]
    on: Option<Value>,
    /// Split it into steps first, and start nothing.
    #[serde(default)]
    plan: bool,
    /// Files put there with `/api/file`, for work that starts now.
    #[serde(default)]
    files: Vec<String>,
    /// Options of the agent's own program (specs/agent-args.md).
    #[serde(default)]
    args: Vec<String>,
}

/// What GitHub sends (specs/triggers.md R-008). No session: its signature says whose it is, and
/// fleetosd checks it. Every refusal looks the same.
async fn github(State(web): Shared, headers: HeaderMap, body: String) -> Response {
    if web.own_host(&headers).is_err() || !matches!(web.access, Access::Login(_)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let params = json!({ "as": "human", "event": text_of(&headers, "x-github-event"),
        "signature": text_of(&headers, "x-hub-signature-256"), "body": body });
    match web.client.call("github", params).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(fleetos_daemon::client::ClientError::Rpc(_)) => StatusCode::FORBIDDEN.into_response(),
        // GitHub shows it as failed, and the person can send it again there.
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
struct ConnectRequest {
    name: String,
}

/// Have GitHub tell this server about the repository an automation waits for (R-013).
async fn connect(State(web): Shared, headers: HeaderMap, Json(r): Json<ConnectRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    match web.connect(&r.name).await {
        Ok(repo) => Json(json!({ "message": format!("GitHub tells FleetOS about {repo} now") })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct ModelsQuery {
    kind: String,
    /// The joined computer to ask; empty is this one.
    #[serde(default)]
    host: String,
}

/// What an agent offers on the computer the work goes to: its models, tiers and efforts.
async fn models(State(web): Shared, headers: HeaderMap, Query(q): Query<ModelsQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let client = match web.on(Some(&q.host)).await {
        Ok((client, _)) => client,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match client.call("models", json!({ "kind": q.kind })).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn start(State(web): Shared, headers: HeaderMap, Json(r): Json<StartRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    match web.start(&r).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

/// A short name for work, from the words of its goal: `fix-login-test`.
fn name_of(goal: &str) -> String {
    const SMALL: [&str; 18] = [
        "the", "a", "an", "to", "for", "of", "and", "in", "on", "that", "this", "is", "it", "my",
        "me", "with", "please", "at",
    ];
    let words: Vec<String> = goal
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .map(|w| w.trim_matches('-').to_ascii_lowercase())
        .filter(|w| !w.is_empty() && !SMALL.contains(&w.as_str()))
        .take(3)
        .collect();
    if words.is_empty() { "new-work".into() } else { words.join("-") }
}

impl Web {
    async fn connect(&self, name: &str) -> Result<String, String> {
        let Access::Login(login) = &self.access else {
            return Err("GitHub can only reach a server. Connect it on your server's page.".into());
        };
        let said = |e: fleetos_daemon::client::ClientError| match e {
            fleetos_daemon::client::ClientError::Rpc(e) => e.message,
            e => e.to_string(),
        };
        let (client, there, _) = self.at(name).await;
        let list = client.call("schedule", json!({ "as": "human", "op": "list", "runs": 1 })).await.map_err(said)?;
        let repo = list
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["name"] == json!(there))
            .and_then(|s| s["when"]["on"]["repo"].as_str())
            .ok_or("This automation waits for nothing on GitHub.")?;
        let got = self.client.call("hook", json!({ "as": "human", "op": "get", "repo": repo })).await.map_err(said)?;
        let known = got["secret"].as_str().filter(|s| !s.is_empty());
        let secret = known.map_or_else(new_token, |s| Ok(s.to_owned()))?;
        let keep = |secret: String| {
            self.client.call("hook", json!({ "as": "human", "op": "set", "repo": repo, "secret": secret }))
        };
        // Kept first: GitHub sends its first event at once.
        keep(secret.clone()).await.map_err(said)?;
        let asked = json!({ "as": "human", "name": there, "secret": secret, "url": format!("{}/hook/github", login.cfg.url) });
        if let Err(e) = client.call("github_connect", asked).await {
            if known.is_none() {
                let _ = keep(String::new()).await;
            }
            return Err(said(e));
        }
        Ok(repo.to_owned())
    }

    async fn tell(&self, agent: &str, said: &str, files: &[String]) -> Result<String, String> {
        let said = if said.is_empty() && !files.is_empty() { "See the attached files." } else { said };
        if said.is_empty() {
            return Err("say something first".into());
        }
        let (client, name, joined) = &self.at(agent).await;
        let call = |method: &'static str, params: Value| async move {
            client.call(method, params).await.map_err(|e| e.to_string())
        };
        let read = crate::board::read(&self.client, self.zone).await?;
        let Some(worker) = read.fleet.workers.iter().find(|w| w["name"] == json!(agent)) else {
            call("send", json!({ "as": "human", "to": name, "kind": "tell", "text": said, "files": files })).await?;
            return Ok(format!("Sent to {agent}. It reads it at its next step."));
        };
        // Its task on a paired host is reached there.
        let host = agent.rsplit_once('@').map(|(_, h)| h).filter(|_| joined.is_none());
        let there = |id: &Value| {
            let id = id.as_str().unwrap_or("");
            if joined.is_some() { bare(id).to_owned() } else { id.to_owned() }
        };
        if let Some(task) = worker["current_task"].as_str()
            && matches!(worker["state"].as_str(), Some("busy" | "awaiting_approval"))
        {
            // It waits for an answer, and this is one: no, with what to do instead.
            let open = match host {
                None => call("approvals", json!({})).await?,
                Some(_) => Value::Null,
            };
            let asked: Vec<&Value> =
                open.as_array().into_iter().flatten().filter(|r| r["worker"] == json!(name)).collect();
            for (i, r) in asked.iter().enumerate() {
                let note = (i == 0).then_some(said);
                let with: &[String] = if i == 0 { files } else { &[] };
                call("approve", json!({ "as": "human", "request_id": r["request_id"], "allow": false, "note": note, "files": with })).await?;
            }
            if !asked.is_empty() {
                return Ok(format!("{agent} was told to do this instead"));
            }
            call("steer", json!({ "as": "human", "host": host, "task": there(&json!(task)), "text": said, "files": files })).await?;
            return Ok(format!("{agent} was told"));
        }
        call("dispatch", json!({ "as": "human", "worker": name, "prompt": said, "files": files })).await?;
        // Told what to change: the work that waited to be looked at was looked at.
        for t in read.fleet.tasks.iter().filter(|t| {
            t["worker"] == json!(agent) && matches!(t["state"].as_str(), Some("done" | "failed" | "cancelled"))
        }) {
            if host.is_none() {
                call("handle", json!({ "as": "human", "task": there(&t["id"]) })).await?;
            }
        }
        Ok(format!("{agent} works on it"))
    }

    async fn start(&self, r: &StartRequest) -> Result<Value, String> {
        let goal = r.goal.trim();
        if goal.is_empty() {
            return Err("say what to do first".into());
        }
        let (client, on) = self.on(r.host.as_deref()).await?;
        if on.is_empty() && !std::path::Path::new(&r.cwd).is_dir() {
            return Err(format!("{} is not a folder on this computer", r.cwd));
        }
        // A plan and a schedule start their workers later, with config.toml's options only.
        if !r.args.is_empty() && (r.plan || r.when.is_some() || r.on.is_some()) {
            return Err("Options for the agent's own program work only for work that starts now. \
                        Clear that field, or start it now."
                .into());
        }
        let name = name_of(goal);
        let client = &client;
        let call = |method: &'static str, params: Value| async move {
            client.call(method, params).await.map_err(|e| e.to_string())
        };
        if !r.files.is_empty() && (r.plan || r.when.is_some() || r.on.is_some()) {
            return Err("Files go only with work that starts now. Take them out, or start it now.".into());
        }
        if r.plan {
            let p = call("plan", json!({ "as": "human", "op": "add", "goal": goal, "kind": r.kind, "tier": r.tier,
                "model": r.model, "effort": r.effort, "cwd": r.cwd })).await?;
            return Ok(json!({ "plan": format!("{}{on}", p["id"].as_str().unwrap_or("")),
                "message": "An agent makes the plan. Nothing starts before you say so." }));
        }
        if r.when.is_some() || r.on.is_some() {
            let taken = call("schedule", json!({ "as": "human", "op": "list", "runs": 1 })).await?;
            let taken: Vec<&str> =
                taken.as_array().into_iter().flatten().filter_map(|s| s["name"].as_str()).collect();
            let name = free(&name, |n| taken.contains(&n));
            let s = call("schedule", json!({ "as": "human", "op": "add", "name": name, "cron": r.when, "on": r.on,
                "why": "You asked for it in the console", "kind": r.kind, "tier": r.tier,
                "model": r.model, "effort": r.effort, "cwd": r.cwd, "prompt": goal })).await?;
            return Ok(json!({ "schedule": format!("{}{on}", s["name"].as_str().unwrap_or(&name)),
                "message": format!("{} is on: {}", s["name"].as_str().unwrap_or(&name),
                    s["when"]["words"].as_str().unwrap_or("when it is time")) }));
        }
        let live = call("status", json!({})).await?;
        let names: Vec<&str> =
            live.as_array().into_iter().flatten().filter_map(|w| w["name"].as_str()).collect();
        let name = free(&name, |n| names.contains(&format!("{}.{n}", r.kind).as_str()));
        let w = call("spawn", json!({ "as": "human", "kind": r.kind, "tier": r.tier, "name": name,
            "model": r.model, "effort": r.effort, "cwd": r.cwd, "args": (!r.args.is_empty()).then_some(&r.args) }))
        .await?;
        let worker = w["name"].as_str().ok_or("fleetosd named no worker")?.to_owned();
        if let Err(e) = call("dispatch", json!({ "as": "human", "worker": worker, "prompt": goal, "files": r.files })).await {
            // A worker nobody gave work would stay up for nothing.
            let _ = call("kill", json!({ "as": "human", "worker": worker })).await;
            return Err(e);
        }
        Ok(json!({ "agent": format!("{worker}{on}"), "message": format!("{worker}{on} started") }))
    }
}

/// An id without the computer it is on.
fn bare(id: &str) -> &str {
    id.rsplit_once('@').map_or(id, |(id, _)| id)
}

impl Web {
    async fn joined(&self, label: &str) -> bool {
        let hosts = self.client.call("hosts", json!({})).await.unwrap_or(Value::Null);
        crate::board::joined(&hosts).any(|h| h["label"] == json!(label))
    }

    /// Where `id` (an agent, a task, a request, a schedule or a run as the board names it) is:
    /// the daemon to call, its id there, and the joined computer when it is on one.
    async fn at(&self, id: &str) -> (Client, String, Option<String>) {
        if let Some((there, label)) = id.rsplit_once('@')
            && self.joined(label).await
        {
            return (self.client.on(label), there.to_owned(), Some(label.to_owned()));
        }
        (self.client.clone(), id.to_owned(), None)
    }

    /// The daemon of the computer `host`, and what its names end with on the board.
    async fn on(&self, host: Option<&str>) -> Result<(Client, String), String> {
        match host.filter(|h| !h.is_empty()) {
            None => Ok((self.client.clone(), String::new())),
            Some(h) if self.joined(h).await => Ok((self.client.on(h), format!("@{h}"))),
            Some(h) => Err(format!("{h} is not among your computers")),
        }
    }
}

/// `why` in words that say what to do on the page, where there are some.
fn plainly(why: String) -> String {
    if why.contains("supervisor_limit") {
        "You have as many agents open as one may have. Close one that waits for work, or allow more on the page Computers.".into()
    } else if why.contains("machine_limit") {
        "That computer has as many agents open as it may. Close one that waits for work, or allow more on the page Computers.".into()
    } else if why.contains("no open approval") {
        "That was answered already.".into()
    } else if why.starts_with("unknown method") {
        "FleetOS on that computer is too old for this. Run fleetos update there.".into()
    } else if why.starts_with("cannot reach fleetosd") {
        "FleetOS is starting again, or it was stopped. This page goes on by itself when it is back.".into()
    } else {
        why
    }
}

/// `name`, or `name-2`, `name-3` when it is taken.
pub(crate) fn free(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut out = name.to_owned();
    let mut n = 2;
    while taken(&out) {
        out = format!("{name}-{n}");
        n += 1;
    }
    out
}

/// The events kept so far, as the feed draws them.
async fn feed(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let kept: Vec<Value> = match web.live.lock() {
        Ok(live) => live.feed.iter().cloned().collect(),
        Err(_) => Vec::new(),
    };
    let zone = web.zone_of(&headers);
    let drawn: Vec<Value> = kept.iter().map(|e| Web::event_json(e, zone)).collect();
    Json(json!({ "events": drawn })).into_response()
}

/// Each change, as it happens.
async fn stream(State(web): Shared, headers: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let session = match web.check(&headers, q.t.as_deref(), true).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };
    let zone = web.zone_of(&headers);
    let changes = BroadcastStream::new(web.changed.subscribe()).filter_map(move |got| {
        // A page that fell behind only misses lines; its next read of the fleet is whole.
        let mut v = got.unwrap_or_else(|_| json!({ "events": [] }));
        let drawn: Vec<Value> =
            v["events"].as_array().into_iter().flatten().map(|e| Web::event_json(e, zone)).collect();
        v["events"] = json!(drawn);
        Some(Ok::<_, Infallible>(Event::default().data(v.to_string())))
    });
    let changes = futures_util::StreamExt::take_until(changes, Box::pin(over(session)));
    Sse::new(changes)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn stats(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let usage = crate::board::usage(&web.client).await;
    match (web.client.call("stats", json!({})).await, usage) {
        (Ok(v), Ok(usage)) => {
            Json(json!({ "text": crate::stats::text(&v), "usage": usage })).into_response()
        }
        (Err(e), _) => error(StatusCode::BAD_GATEWAY, e.to_string()),
        (_, Err(e)) => error(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct TaskQuery {
    id: String,
}

/// One task's work, for a worker or a schedule's run: what it was asked, is doing, produced,
/// and every step it took (DESIGN.md section 16.31).
async fn task(State(web): Shared, headers: HeaderMap, Query(q): Query<TaskQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let (client, id, _) = web.at(&q.id).await;
    match crate::work::load(&client, &id).await {
        Ok((row, events)) => {
            Json(crate::work::Work::from(&row, &events, web.zone_of(&headers)).json()).into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct TalkQuery {
    agent: String,
    /// What was before this event.
    #[serde(default)]
    before: Option<i64>,
    /// What is new or changed from this event on.
    #[serde(default)]
    from: Option<i64>,
    /// Its folder, to name files from there.
    #[serde(default)]
    cwd: Option<String>,
}

/// The conversation with one agent (specs/conversation.md).
async fn talk(State(web): Shared, headers: HeaderMap, Query(q): Query<TalkQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let (client, worker, _) = web.at(&q.agent).await;
    let params = json!({ "as": "human", "worker": worker, "before": q.before, "from": q.from });
    match client.call("talk", params).await {
        Ok(v) => {
            let events = v["events"].as_array().map(Vec::as_slice).unwrap_or_default();
            Json(crate::talk::talk(events, v["more"] == json!(true), q.cwd.as_deref())).into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// One script run with its code and steps (DESIGN.md 16.34).
async fn script(State(web): Shared, headers: HeaderMap, Query(q): Query<TaskQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let (client, id, _) = web.at(&q.id).await;
    match client.call("scripts", json!({ "run": id })).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct FormRequest {
    kind: String,
    #[serde(default)]
    worker: String,
    #[serde(default)]
    task: String,
    #[serde(default)]
    request: String,
    #[serde(default)]
    what: String,
    /// For a new worker: the agent kind chosen, whose models the form offers.
    #[serde(default)]
    agent: String,
    /// The joined computer it is for; empty is this one.
    #[serde(default)]
    host: String,
    #[serde(default)]
    values: serde_json::Map<String, Value>,
}

impl Web {
    /// The form `kind` as the terminal console makes it; a new worker's with the models of the
    /// agent kind chosen (specs/model-choice.md R-003).
    async fn form(&self, r: &FormRequest) -> Result<Option<Form>, String> {
        let mut form = match r.kind.as_str() {
            "spawn" => Form::spawn(&self.cwd),
            "dispatch" => Form::dispatch(&r.worker),
            "steer" => Form::steer(&r.worker, &r.task),
            "deny" => Form::deny(&r.request, &r.what),
            "schedule" => Form::schedule(&self.cwd),
            _ => return Ok(None),
        };
        let agent = r.values.get("kind").and_then(Value::as_str).unwrap_or(&r.agent);
        if !agent.is_empty() {
            if !r.host.is_empty() {
                form.offer_kind(agent);
            }
            form.set("kind", agent)?;
        }
        if let Some(kind) = form.wants_models() {
            let answer = self
                .on(Some(&r.host))
                .await?
                .0
                .call("models", json!({ "kind": kind }))
                .await
                .map_err(|e| e.to_string());
            form.fill_models(&kind, answer);
        }
        Ok(Some(form))
    }
}

/// A form to fill: its title and fields.
async fn form_get(
    State(web): Shared,
    headers: HeaderMap,
    Query(r): Query<FormRequest>,
) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    match web.form(&r).await {
        Ok(Some(form)) => Json(form.json()).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, format!("no form {}", r.kind)),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

/// Send a filled form: the same checks and call as the terminal console's.
async fn form_send(State(web): Shared, headers: HeaderMap, Json(r): Json<FormRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let mut form = match web.form(&r).await {
        Ok(Some(form)) => form,
        Ok(None) => return error(StatusCode::NOT_FOUND, format!("no form {}", r.kind)),
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    for (label, value) in r.values.iter().filter(|(l, _)| *l != "kind") {
        if let Err(e) = form.set(label, value.as_str().unwrap_or("")) {
            return error(StatusCode::BAD_REQUEST, e);
        }
    }
    if let Some(i) = form.missing() {
        return error(
            StatusCode::BAD_REQUEST,
            format!("{} is required", form.fields[i].label),
        );
    }
    let (method, params) = form.call();
    let client = match web.on(Some(&r.host)).await {
        Ok((client, _)) => client,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match client.call(method, params).await {
        Ok(v) => Json(json!({ "message": form.done(&v) })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct CallRequest {
    method: String,
    #[serde(default)]
    params: serde_json::Map<String, Value>,
}

/// One of a few daemon calls, always as `human`.
async fn call(State(web): Shared, headers: HeaderMap, Json(r): Json<CallRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    if !CALLS.contains(&r.method.as_str()) {
        return error(
            StatusCode::FORBIDDEN,
            format!("{} is not called from here", r.method),
        );
    }
    let mut params = r.params;
    params.insert("as".into(), json!("human"));
    if r.method == "unpair" {
        let label = params.get("label").and_then(Value::as_str).unwrap_or("");
        if !web.joined(label).await {
            return error(StatusCode::BAD_REQUEST, format!("{label} did not join with fleetos login"));
        }
    }
    let mut client = web.client.clone();
    // These name the computer: its settings are its own daemon's, and a session is where it was.
    let of_computer = matches!(r.method.as_str(), "settings" | "resume");
    if of_computer && let Some(host) = params.remove("host") {
        client = match web.on(host.as_str()).await {
            Ok((there, _)) => there,
            Err(e) => return error(StatusCode::BAD_REQUEST, e),
        };
    }
    let about = if of_computer || r.method == "alerts" { None } else { ["request_id", "task", "worker", "schedule", "plan", "name"].into_iter().find(|k| params.contains_key(*k)) };
    if let Some(key) = about {
        let (there, id, joined) = web.at(params[key].as_str().unwrap_or("")).await;
        if joined.is_some() {
            client = there;
            params.insert(key.into(), json!(id));
            params.remove("host");
        }
    }
    match client.call(&r.method, Value::Object(params)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct AttachQuery {
    t: Option<String>,
    worker: String,
    rows: u16,
    cols: u16,
}

/// A worker's terminal over a websocket: binary messages are a kind byte then data, both ways
/// (0 the screen's bytes or keys, 1 a size as rows and cols).
async fn attach_ws(
    State(web): Shared,
    headers: HeaderMap,
    Query(q): Query<AttachQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match web.check_socket(&headers, q.t.as_deref()).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };
    let paths = web.paths.clone();
    let (_, worker, host) = web.at(&q.worker).await;
    upgrade.on_upgrade(move |ws| async move {
        // Dropping it detaches: no key reaches the agent after the session ended.
        tokio::select! {
            () = carry(ws, paths, worker, host, q.rows, q.cols) => {}
            () = over(session) => {}
        }
    })
}

/// What a terminal shows, sent as one message. An agent draws its screen in one go, but the
/// system hands it over in pieces (1 KiB on macOS), the first of which clears the screen: sent
/// one by one, the browser would show the cleared screen in between.
#[derive(Default)]
struct Gathered {
    data: Vec<u8>,
    /// When its first and its last piece came.
    came: Option<(tokio::time::Instant, tokio::time::Instant)>,
}

/// The pieces of one drawing come closer together than this, and no drawing waits longer than `AT_MOST`.
const QUIET: Duration = Duration::from_millis(6);
const AT_MOST: Duration = Duration::from_millis(30);

impl Gathered {
    fn add(&mut self, data: &[u8], now: tokio::time::Instant) {
        self.came = Some((self.came.map_or(now, |(first, _)| first), now));
        self.data.extend_from_slice(data);
    }

    /// When it is to be sent; nothing when there is nothing.
    fn due(&self) -> Option<tokio::time::Instant> {
        self.came.map(|(first, last)| (last + QUIET).min(first + AT_MOST))
    }

    fn take(&mut self) -> Message {
        self.came = None;
        let mut msg = vec![0u8];
        msg.append(&mut self.data);
        Message::Binary(msg.into())
    }
}

/// `host` is the joined computer the worker is on, when it is on one.
async fn carry(mut ws: WebSocket, paths: Paths, worker: String, host: Option<String>, rows: u16, cols: u16) {
    let refuse = |msg: String| Message::Text(json!({ "error": msg }).to_string().into());
    let stream = match UnixStream::connect(paths.socket()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = ws.send(refuse(format!("cannot reach fleetosd: {e}"))).await;
            return;
        }
    };
    let (read, mut write) = stream.into_split();
    let mut params = json!({ "worker": worker, "rows": rows.max(1), "cols": cols.max(1), "from": "page" });
    if let Some(host) = host {
        params["host"] = json!(host);
    }
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach", "params": params });
    let mut line = req.to_string().into_bytes();
    line.push(b'\n');
    if write.write_all(&line).await.is_err() {
        return;
    }
    let mut read = BufReader::new(read);
    let mut answer = String::new();
    let _ = read.read_line(&mut answer).await;
    let answer: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
    if answer.is_null() || answer.get("error").is_some() {
        let msg = answer
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("fleetosd closed the connection");
        let _ = ws.send(refuse(msg.to_owned())).await;
        return;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending = Vec::new();
    let mut shown = Gathered::default();
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(shown.due().unwrap_or_else(tokio::time::Instant::now)), if shown.due().is_some() => {
                if ws.send(shown.take()).await.is_err() {
                    return;
                }
            }
            got = read.read(&mut buf) => match got {
                Ok(0) | Err(_) => {
                    // The last thing it showed comes before the end.
                    if shown.due().is_some() && ws.send(shown.take()).await.is_err() {
                        return;
                    }
                    // A fleetosd that stopped is not the agent's end: the page says so.
                    if UnixStream::connect(paths.socket()).await.is_err() {
                        return;
                    }
                    let _ = ws.send(Message::Text(json!({ "ended": true }).to_string().into())).await;
                    return;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    for (kind, data) in attach::take_frames(&mut pending) {
                        if kind == 0 {
                            shown.add(&data, tokio::time::Instant::now());
                            continue;
                        }
                        if shown.due().is_some() && ws.send(shown.take()).await.is_err() {
                            return;
                        }
                        // Why it closes (crates/daemon/src/server/terminal.rs).
                        if kind == 2 {
                            let _ = ws.send(refuse(String::from_utf8_lossy(&data).into_owned())).await;
                            return;
                        }
                        let mut msg = vec![kind];
                        msg.extend(data);
                        if ws.send(Message::Binary(msg.into())).await.is_err() {
                            return;
                        }
                    }
                }
            },
            msg = ws.recv() => match msg {
                Some(Ok(Message::Binary(b))) if !b.is_empty() => {
                    for chunk in b[1..].chunks(CHUNK) {
                        if write.write_all(&attach::frame(b[0], chunk)).await.is_err() {
                            return;
                        }
                    }
                }
                // Closing the page detaches; the worker goes on.
                None | Some(Ok(Message::Close(_)) | Err(_)) => return,
                _ => {}
            },
        }
    }
}

/// Serve the console until interrupted. `port` is asked for first (7480 when none); `open`
/// opens the browser at it.
pub fn run(port: Option<u16>, open: bool) -> ExitCode {
    // Read before the runtime starts its threads: the offset cannot be read safely after.
    let zone = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return crate::fail(e),
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return crate::fail(e),
    };
    // Started here as the terminal console does (DESIGN.md 16.33).
    if let Err(e) = rt.block_on(crate::start_daemon(&paths)) {
        eprintln!("fleetos: could not start fleetosd: {e}");
    }
    // The page that is always there does the same.
    if port.is_none()
        && let Ok(v) = rt.block_on(Client::new(paths.clone()).call("standalone", json!({})))
        && let Some(url) = v["url"].as_str()
    {
        println!("FleetOS console at {url}");
        if open {
            open_browser(url);
        }
        return ExitCode::SUCCESS;
    }
    rt.block_on(serve(paths, port, open, zone))
}

/// `fleetos standalone`: turn the daemon's own page on or off.
pub async fn standalone(paths: &Paths, on: bool, port: Option<u16>, open: bool) -> ExitCode {
    if let Err(e) = crate::start_daemon(paths).await {
        return crate::fail(format!("could not start fleetosd: {e}"));
    }
    let params = json!({ "as": "human", "on": on, "port": port });
    let v = match Client::new(paths.clone()).call("standalone", params).await {
        Ok(v) => v,
        Err(e) => return crate::fail(e),
    };
    let Some(url) = v["url"].as_str() else {
        println!("Standalone is off. Computers paired with --control may control this one.");
        return ExitCode::SUCCESS;
    };
    println!("FleetOS console at {url}");
    println!("It is always there, also after a restart. No other computer controls this one.");
    println!("Turn it off with: fleetos standalone --off");
    if open {
        open_browser(url);
    }
    ExitCode::SUCCESS
}

pub(crate) fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// The page the daemon serves itself ([`fleetos_daemon::PageHost`]).
pub fn host(
    listener: std::net::TcpListener,
    paths: &Paths,
    zone: UtcOffset,
    page: fleetos_daemon::Page,
) -> Result<tokio::runtime::Runtime, String> {
    let access = match page {
        fleetos_daemon::Page::Standalone => Access::Standalone,
        fleetos_daemon::Page::Login(cfg) => Access::Login(Box::new(crate::login::Login::new(cfg)?)),
    };
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("console-page")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let paths = paths.clone();
    rt.spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => return eprintln!("fleetosd: the console page is not open: {e}"),
        };
        let home = std::env::var("HOME").unwrap_or_default();
        let web = web(paths, access, port, zone, home).await;
        if let Err(e) = axum::serve(listener, router(web)).await {
            eprintln!("fleetosd: the console page closed: {e}");
        }
    });
    Ok(rt)
}

async fn serve(paths: Paths, port: Option<u16>, open: bool, zone: UtcOffset) -> ExitCode {
    let token = match new_token() {
        Ok(t) => t,
        Err(e) => return crate::fail(e),
    };
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port.unwrap_or(PORT))).await {
        Ok(l) => l,
        // The usual port is taken: any free one will do. A port asked for is not changed.
        Err(_) if port.is_none() => match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(e) => return crate::fail(e),
        },
        Err(e) => {
            return crate::fail(format!(
                "cannot listen on 127.0.0.1:{}: {e}",
                port.unwrap_or(PORT)
            ));
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => return crate::fail(e),
    };
    let url = format!("http://127.0.0.1:{port}/#t={token}");
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
    let web = web(paths, Access::Token(token), port, zone, cwd).await;
    println!("FleetOS console at {url}");
    println!("Only this URL works (its token is new each start). Ctrl-C stops it.");
    if open {
        open_browser(&url);
    }
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match axum::serve(listener, router(web)).with_graceful_shutdown(stop).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => crate::fail(e),
    }
}

/// The page's state, following fleetosd's events from now on.
async fn web(paths: Paths, access: Access, port: u16, zone: UtcOffset, cwd: String) -> Arc<Web> {
    let client = Client::new(paths.clone());
    let mut kinds: Vec<&'static str> = crate::top::KINDS.to_vec();
    kinds.extend(
        events::KINDS
            .iter()
            .filter(|k| !crate::top::KINDS.contains(k)),
    );
    // Sessions that open, close, or get a title or a turn.
    kinds.extend(events::SESSIONS);
    kinds.push("session_changed");
    kinds.push("held_changed");
    kinds.push("page");
    kinds.push("agents_changed");
    // What a conversation has and the feed does not.
    kinds.extend(["tool_end", "went_back", "mail_delivered", "approval_blocked", "model_changed", "page"].iter().filter(|k| !kinds.contains(k)).copied().collect::<Vec<_>>());
    kinds.push("alerts_changed");
    let (changed, _) = broadcast::channel(64);
    let web = Arc::new(Web {
        paths,
        client,
        access,
        port,
        zone,
        host: crate::top::hostname(),
        cwd,
        live: Mutex::new(Live::default()),
        kinds,
        changed,
    });
    // The latest events, then everything after them.
    let first = web
        .client
        .call("events", json!({ "kinds": web.kinds, "timeout_s": 0 }))
        .await
        .unwrap_or(Value::Null);
    web.heard(first["events"].as_array().cloned().unwrap_or_default(), None);
    follow(web.clone(), None, first["cursor"].as_i64());
    alerts::start(web.clone());
    let hosts = web.client.call("hosts", json!({})).await.unwrap_or(Value::Null);
    for h in crate::board::joined(&hosts).filter(|h| h["connected"] == json!(true)) {
        web.follow_joined(h["label"].as_str().unwrap_or(""));
    }
    web
}

fn router(web: Arc<Web>) -> Router {
    let page = PAGE.iter().fold(Router::new(), |r, (name, _)| r.route(&format!("/{name}"), get(move |s, h| static_file(s, h, name))));
    page.route("/", get(index))
        .route("/app.js", get(|s, h| static_file(s, h, "app.js")))
        .route("/views.js", get(|s, h| static_file(s, h, "views.js")))
        .route("/lists.js", get(|s, h| static_file(s, h, "lists.js")))
        .route("/picker.js", get(|s, h| static_file(s, h, "picker.js")))
        .route("/plans.js", get(|s, h| static_file(s, h, "plans.js")))
        .route("/place.js", get(|s, h| static_file(s, h, "place.js")))
        .route("/new.js", get(|s, h| static_file(s, h, "new.js")))
        .route("/team.js", get(|s, h| static_file(s, h, "team.js")))
        .route("/terminal.js", get(|s, h| static_file(s, h, "terminal.js")))
        .route("/sw.js", get(|s, h| static_file(s, h, "sw.js")))
        .route("/manifest.webmanifest", get(|s, h| static_file(s, h, "manifest.webmanifest")))
        .route("/logo/{name}", get(logo))
        .route("/door.js", get(|s, h| static_file(s, h, "door.js")))
        .route("/app.css", get(|s, h| static_file(s, h, "app.css")))
        .route("/ds.css", get(|s, h| static_file(s, h, "ds.css")))
        .route(
            "/vendor/xterm.js",
            get(|s, h| static_file(s, h, "xterm.js")),
        )
        .route(
            "/vendor/xterm.css",
            get(|s, h| static_file(s, h, "xterm.css")),
        )
        .route(
            "/vendor/addon-fit.js",
            get(|s, h| static_file(s, h, "addon-fit.js")),
        )
        .route("/api/board", get(board))
        .route("/api/changes", get(changes))
        .route("/api/tell", post(tell))
        .route("/api/start", post(start))
        .route("/api/connect", post(connect))
        .route("/hook/github", post(github))
        .route("/api/models", get(models))
        .route("/api/events", get(feed))
        .route("/api/stream", get(stream))
        .route("/api/stats", get(stats))
        .route("/api/task", get(task))
        .route("/api/talk", get(talk))
        .route("/api/script", get(script))
        .route("/api/form", get(form_get).post(form_send))
        .route("/api/call", post(call))
        .route("/api/attach", get(attach_ws))
        .merge(browser::routes())
        .merge(door::routes())
        .merge(ship::routes())
        .merge(pages::routes())
        .merge(files::routes())
        .merge(search::routes())
        .merge(rewind::routes())
        .with_state(web)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: conversation.AC-014
    #[test]
    fn a_drawing_that_comes_in_pieces_is_shown_whole() {
        let (mut g, start, ms) = (Gathered::default(), tokio::time::Instant::now(), Duration::from_millis);
        assert_eq!(g.due(), None);
        for (at, piece) in [b"\x1b[2J".as_slice(), b"one", b"two"].into_iter().enumerate() {
            g.add(piece, start + ms(2 * at as u64));
        }
        assert_eq!(g.due(), Some(start + ms(4) + QUIET));
        assert_eq!(g.take(), Message::Binary(b"\0\x1b[2Jonetwo".to_vec().into()));
        assert_eq!(g.due(), None, "sent once");
        // An agent that never stops writing is shown all the same.
        for at in 0..20 {
            g.add(b"x", start + ms(3 * at));
        }
        assert_eq!(g.due(), Some(start + AT_MOST));
    }

    #[test]
    fn a_full_fleet_says_what_to_do() {
        let said = plainly("supervisor_limit: human has 6 live workers, and max_workers_per_supervisor is 6".into());
        assert!(said.contains("Close one") && !said.contains('_'), "{said}");
        assert_eq!(plainly("no open approval 01a2".into()), "That was answered already.");
        assert!(!plainly("cannot reach fleetosd at /h/fleetosd.sock: gone".into()).contains(".sock"));
        assert!(plainly("unknown method talk".into()).contains("fleetos update"));
        assert_eq!(plainly("no folder".into()), "no folder");
    }

    #[test]
    fn compares_tokens_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
        assert!(!same("", "a"));
    }

    #[test]
    fn work_is_named_by_the_words_that_matter() {
        assert_eq!(name_of("Fix the login test that fails sometimes"), "fix-login-test");
        assert_eq!(name_of("请检查"), "new-work");
        assert_eq!(free("a", |n| n == "a" || n == "a-2"), "a-3");
    }

    #[test]
    fn maps_the_256_color_palette() {
        assert_eq!(palette(16), "#000000");
        assert_eq!(palette(209), "#ff875f");
        assert_eq!(palette(75), "#5fafff");
        assert_eq!(palette(232), "#080808");
        assert_eq!(palette(3), "");
    }

    #[test]
    fn tokens_are_new_each_time() {
        let (a, b) = (
            new_token().unwrap_or_default(),
            new_token().unwrap_or_default(),
        );
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
