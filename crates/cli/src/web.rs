//! `fleetos console --web`: the console in a browser. This process serves the page on
//! 127.0.0.1 and passes each call to fleetosd as `human`, as the terminal console does. The
//! rows, header, forms, schedule text and event lines come from the same code that draws the
//! terminal console; the page only lays them out.
//!
//! Only this user may act through it: every call carries a token made at start (in the URL's
//! fragment, so it is never sent in a Referer), the Host header must name 127.0.0.1 or
//! localhost at this port (no DNS rebinding), and a websocket must come from this origin.
//!
//! The page updates when fleetosd records an event: one long poll on the events feed here,
//! passed to the page as server-sent events. A worker's terminal is a websocket carrying the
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
use crate::top::view::{self, Activity, Row};

/// The port asked for first; another is taken when it is in use.
const PORT: u16 = 7480;

/// How many events the Events tab keeps.
const FEED_KEPT: usize = 500;

/// How long one wait on the events feed lasts before it is asked again.
const FEED_WAIT_S: u64 = 30;

/// The daemon methods the page may call by name, besides reading. Spawn, dispatch and steer
/// go through forms.
const CALLS: [&str; 4] = ["approve", "cancel", "kill", "schedule"];

/// Input to a worker goes in frames under 64 KiB.
const CHUNK: usize = 32 * 1024;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");
const XTERM_JS: &str = include_str!("../web/vendor/xterm.js");
const XTERM_CSS: &str = include_str!("../web/vendor/xterm.css");
const FIT_JS: &str = include_str!("../web/vendor/addon-fit.js");

struct Web {
    paths: Paths,
    client: Client,
    token: String,
    port: u16,
    zone: UtcOffset,
    host: String,
    cwd: String,
    live: Mutex<Live>,
    /// Each batch of new events, as the page draws them.
    changed: broadcast::Sender<Value>,
}

#[derive(Default)]
struct Live {
    act: Activity,
    feed: VecDeque<Value>,
}

/// A token of 32 random bytes, in hex.
fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("no randomness for a token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Equal, in a time that does not depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl Web {
    /// The two names this server answers to.
    fn hosts(&self) -> [String; 2] {
        [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ]
    }

    /// Refuse a request for another host name; with `token`, also one without the token.
    fn check(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        need_token: bool,
    ) -> Result<(), StatusCode> {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !self.hosts().iter().any(|h| h == host) {
            return Err(StatusCode::MISDIRECTED_REQUEST);
        }
        if !need_token {
            return Ok(());
        }
        let given = headers
            .get("x-fleetos-token")
            .and_then(|h| h.to_str().ok())
            .or(token)
            .unwrap_or("");
        if same(given, &self.token) {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }

    /// A websocket must also come from this page.
    fn check_origin(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if self.hosts().iter().any(|h| origin == format!("http://{h}")) {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    }

    /// An event's time as `HH:MM:SS` in this machine's zone.
    fn clock(&self, e: &Value) -> String {
        e["at"]
            .as_str()
            .and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok())
            .map(|t| {
                let t = t.to_offset(self.zone);
                format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
            })
            .unwrap_or_else(|| "--:--:--".into())
    }

    /// One event as the feed draws it: pieces of text, each with its color.
    fn event_json(&self, e: &Value) -> Value {
        let pieces: Vec<Value> = events::line_pieces(
            &self.clock(e),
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

/// One row of the tree for the page.
fn row_json(r: &Row) -> Value {
    match r {
        Row::Root(name, model) => json!({ "root": name, "model": model }),
        Row::Worker(w) => json!({
            "name": w.name, "prefix": w.prefix, "what": w.what,
            "standing": w.standing.label(),
            "class": format!("{:?}", w.standing).to_lowercase(),
            "since": w.since, "title": w.title, "note": w.note, "terminal": w.terminal,
            "task": w.task, "approval": w.approval, "tokens": w.tokens,
            "peer": w.standing == view::Standing::Peer,
        }),
    }
}

/// Follow fleetosd's events feed: keep what the tree and the feed need, and tell the pages.
fn follow(web: Arc<Web>, since: Option<i64>, kinds: Vec<&'static str>) {
    tokio::spawn(async move {
        let mut cursor = since;
        loop {
            let params = json!({ "since": cursor, "kinds": kinds, "timeout_s": FEED_WAIT_S });
            match web.client.call("events", params).await {
                Ok(v) => {
                    cursor = v["cursor"].as_i64().or(cursor);
                    let got = v["events"].as_array().cloned().unwrap_or_default();
                    if got.is_empty() {
                        continue;
                    }
                    let drawn: Vec<Value> = got
                        .iter()
                        .filter(|e| !events::quiet(e))
                        .map(|e| web.event_json(e))
                        .collect();
                    // The tasks these events are of: an open work view of one reads it again.
                    let tasks: Vec<Value> = got.iter().map(|e| e["task"].clone()).filter(|t| t.is_string()).collect();
                    if let Ok(mut live) = web.live.lock() {
                        for e in got {
                            live.act.add(&e);
                            if events::quiet(&e) {
                                continue;
                            }
                            live.feed.push_back(e);
                        }
                        while live.feed.len() > FEED_KEPT {
                            live.feed.pop_front();
                        }
                    }
                    // No page open is no error.
                    let _ = web.changed.send(json!({ "events": drawn, "tasks": tasks }));
                }
                Err(_) => {
                    let _ = web.changed.send(json!({ "events": [] }));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    });
}

#[derive(Deserialize)]
struct TokenQuery {
    t: Option<String>,
}

type Shared = State<Arc<Web>>;

fn asset(content_type: &'static str, body: &'static str) -> Response {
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
    if let Err(code) = web.check(&headers, None, false) {
        return code.into_response();
    }
    let mut res = asset("text/html; charset=utf-8", INDEX);
    // Only this server's own scripts and connections; no page may frame it. Styles may be
    // inline because xterm.js writes its own `<style>` to lay out the terminal grid.
    let csp = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; \
               img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    if let Ok(v) = HeaderValue::from_str(csp) {
        res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
    }
    res.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

async fn static_file(State(web): Shared, headers: HeaderMap, path: &'static str) -> Response {
    if let Err(code) = web.check(&headers, None, false) {
        return code.into_response();
    }
    match path {
        "app.js" => asset("text/javascript; charset=utf-8", APP_JS),
        "app.css" => asset("text/css; charset=utf-8", APP_CSS),
        "xterm.js" => asset("text/javascript; charset=utf-8", XTERM_JS),
        "xterm.css" => asset("text/css; charset=utf-8", XTERM_CSS),
        "addon-fit.js" => asset("text/javascript; charset=utf-8", FIT_JS),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn error(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(json!({ "error": message.into() }))).into_response()
}

/// The tree, its header, the schedules with their text, and the open approvals.
async fn fleet(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    let fleet = match crate::top::read(&web.client).await {
        Ok(f) => f,
        Err(e) => return error(StatusCode::BAD_GATEWAY, format!("no daemon: {e}")),
    };
    let now_ms = view_now();
    let rows = match web.live.lock() {
        Ok(live) => view::rows(&fleet, &live.act, now_ms, None),
        Err(_) => view::rows(&fleet, &Activity::default(), now_ms, None),
    };
    let workers: Vec<Value> = crate::top::console::worker_rows(rows.clone())
        .iter()
        .map(|r| {
            let mut v = row_json(r);
            // The task its work view opens: the one it runs, else its latest (DESIGN.md 16.31).
            if let Row::Worker(w) = r {
                v["work_task"] = json!(
                    w.task
                        .clone()
                        .or_else(|| crate::top::latest_task(&fleet.tasks, &w.name))
                );
            }
            v
        })
        .collect();
    let now = OffsetDateTime::now_utc().to_offset(web.zone);
    let schedules: Vec<Value> = fleet
        .schedules
        .iter()
        .map(|s| {
            let mut s = s.clone();
            s["text"] = json!(crate::schedule::render(&s, now));
            s
        })
        .collect();
    let approvals: Vec<Value> = fleet
        .approvals
        .iter()
        .map(|a| {
            let mut a = a.clone();
            a["summary"] = json!(events::call_text(&a));
            a
        })
        .collect();
    Json(json!({
        "header": view::header(&web.host, &rows, &fleet),
        "rows": workers,
        "schedules": schedules,
        "approvals": approvals,
        "scripts": fleet.scripts,
        "unreachable": fleet.unreachable,
    }))
    .into_response()
}

fn view_now() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// The events kept so far, as the feed draws them.
async fn feed(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    let kept: Vec<Value> = match web.live.lock() {
        Ok(live) => live.feed.iter().cloned().collect(),
        Err(_) => Vec::new(),
    };
    let drawn: Vec<Value> = kept.iter().map(|e| web.event_json(e)).collect();
    Json(json!({ "events": drawn })).into_response()
}

/// Each change, as it happens.
async fn stream(State(web): Shared, headers: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(code) = web.check(&headers, q.t.as_deref(), true) {
        return code.into_response();
    }
    let changes = BroadcastStream::new(web.changed.subscribe()).filter_map(|got| {
        // A page that fell behind only misses lines; its next read of the fleet is whole.
        let v = got.unwrap_or_else(|_| json!({ "events": [] }));
        Some(Ok::<_, Infallible>(Event::default().data(v.to_string())))
    });
    Sse::new(changes)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn hosts(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    match web.client.call("hosts", json!({})).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn stats(State(web): Shared, headers: HeaderMap) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    match web.client.call("stats", json!({})).await {
        Ok(v) => Json(json!({ "text": crate::stats::text(&v) })).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct TaskQuery {
    id: String,
}

/// One task's work, for a worker or a schedule's run: what it was asked, is doing, produced,
/// and every step it took (DESIGN.md section 16.31).
async fn task(State(web): Shared, headers: HeaderMap, Query(q): Query<TaskQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    match crate::work::load(&web.client, &q.id).await {
        Ok((row, events)) => {
            Json(crate::work::Work::from(&row, &events, web.zone).json()).into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

/// One script run with its code and steps (DESIGN.md 16.34).
async fn script(State(web): Shared, headers: HeaderMap, Query(q): Query<TaskQuery>) -> Response {
    if let Err(code) = web.check(&headers, None, true) {
        return code.into_response();
    }
    match web.client.call("scripts", json!({ "run": q.id })).await {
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
            form.set("kind", agent)?;
        }
        if let Some(kind) = form.wants_models() {
            let answer = self
                .client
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
    if let Err(code) = web.check(&headers, None, true) {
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
    if let Err(code) = web.check(&headers, None, true) {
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
    match web.client.call(method, params).await {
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
    if let Err(code) = web.check(&headers, None, true) {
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
    match web.client.call(&r.method, Value::Object(params)).await {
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
    if let Err(code) = web
        .check(&headers, q.t.as_deref(), true)
        .and_then(|()| web.check_origin(&headers))
    {
        return code.into_response();
    }
    let paths = web.paths.clone();
    upgrade.on_upgrade(move |ws| async move {
        carry(ws, paths, q.worker, q.rows, q.cols).await;
    })
}

async fn carry(mut ws: WebSocket, paths: Paths, worker: String, rows: u16, cols: u16) {
    let refuse = |msg: String| Message::Text(json!({ "error": msg }).to_string().into());
    let stream = match UnixStream::connect(paths.socket()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = ws.send(refuse(format!("cannot reach fleetosd: {e}"))).await;
            return;
        }
    };
    let (read, mut write) = stream.into_split();
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach",
        "params": { "worker": worker, "rows": rows.max(1), "cols": cols.max(1) } });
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
    loop {
        tokio::select! {
            got = read.read(&mut buf) => match got {
                Ok(0) | Err(_) => {
                    let _ = ws.send(Message::Text(json!({ "ended": true }).to_string().into())).await;
                    return;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    for (kind, data) in attach::take_frames(&mut pending) {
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
    rt.block_on(serve(paths, port, open, zone))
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
    let client = Client::new(paths.clone());
    let mut kinds: Vec<&'static str> = crate::top::KINDS.to_vec();
    kinds.extend(
        events::KINDS
            .iter()
            .filter(|k| !crate::top::KINDS.contains(k)),
    );
    let (changed, _) = broadcast::channel(64);
    let web = Arc::new(Web {
        paths,
        client,
        token,
        port,
        zone,
        host: crate::top::hostname(),
        cwd: std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        live: Mutex::new(Live::default()),
        changed,
    });
    // The latest events, then everything after them.
    let first = web
        .client
        .call("events", json!({ "kinds": kinds, "timeout_s": 0 }))
        .await
        .unwrap_or(Value::Null);
    if let Ok(mut live) = web.live.lock() {
        for e in first["events"].as_array().into_iter().flatten() {
            live.act.add(e);
            if !events::quiet(e) {
                live.feed.push_back(e.clone());
            }
        }
    }
    follow(web.clone(), first["cursor"].as_i64(), kinds);

    let app = Router::new()
        .route("/", get(index))
        .route("/app.js", get(|s, h| static_file(s, h, "app.js")))
        .route("/app.css", get(|s, h| static_file(s, h, "app.css")))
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
        .route("/api/fleet", get(fleet))
        .route("/api/events", get(feed))
        .route("/api/stream", get(stream))
        .route("/api/hosts", get(hosts))
        .route("/api/stats", get(stats))
        .route("/api/task", get(task))
        .route("/api/script", get(script))
        .route("/api/form", get(form_get).post(form_send))
        .route("/api/call", post(call))
        .route("/api/attach", get(attach_ws))
        .with_state(web.clone());

    let url = format!("http://127.0.0.1:{port}/#t={}", web.token);
    println!("FleetOS console at {url}");
    println!("Only this URL works (its token is new each start). Ctrl-C stops it.");
    if open {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener)
            .arg(&url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match axum::serve(listener, app)
        .with_graceful_shutdown(stop)
        .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => crate::fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_tokens_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
        assert!(!same("", "a"));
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
