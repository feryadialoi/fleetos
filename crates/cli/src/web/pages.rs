//! Pages made by agents, served (specs/pages.md). A page is code of an agent and is not
//! trusted, so it is answered only with a policy that gives it no origin of its own and no way
//! to reach anything: it cannot read the console, its session or other pages, nor call FleetOS,
//! and nothing leaves the browser from it. That holds in the console's frame and when the page
//! is opened by itself.
//!
//! `/page/<id>` is the person's: the same sign-in as the console. `/p/<secret>` is a link the
//! person shared, and needs none. Whatever is wrong with a request, it is the same 404.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fleetos_daemon::client::ClientError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Access, Shared, Web, asset, error, new_token};

const PAGES_JS: &str = include_str!("../../web/pages.js");
const PAGES_CSS: &str = include_str!("../../web/pages.css");

/// What a page may do: nothing outside itself. `sandbox` without `allow-same-origin` gives it
/// an opaque origin, also when it is the top page; without `allow-top-navigation`,
/// `allow-popups` and `allow-forms` it cannot move the window, open another or submit. Inline
/// script and style and `data:` pictures and fonts are its own.
const POLICY: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; \
                      style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; \
                      form-action 'none'; base-uri 'none'; frame-ancestors 'self'";

/// How long the ticket of a console opened with a key lasts.
const TICKET_FOR: Duration = Duration::from_secs(300);
const TICKETS: usize = 256;

/// The page a ticket opens, and until when.
static TICKETS_GIVEN: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/pages.js", get(|s, h| script(s, h, "pages.js")))
        .route("/pages.css", get(|s, h| script(s, h, "pages.css")))
        .route("/page/{id}", get(private))
        .route("/p/{secret}", get(shared))
        .route("/api/page/ticket", post(ticket))
}

async fn script(State(web): Shared, headers: HeaderMap, which: &'static str) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    match which {
        "pages.js" => asset("text/javascript; charset=utf-8", PAGES_JS),
        _ => asset("text/css; charset=utf-8", PAGES_CSS),
    }
}

/// A page's HTML, or the 404, with the headers every answer here has.
fn sealed(status: StatusCode, body: String) -> Response {
    let mut res = (status, body).into_response();
    let h = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
        (HeaderName::from_static("x-robots-tag"), "noindex, nofollow, noarchive"),
        (HeaderName::from_static("cross-origin-resource-policy"), "same-origin"),
        (
            HeaderName::from_static("permissions-policy"),
            "camera=(), microphone=(), geolocation=(), payment=(), usb=(), display-capture=(), clipboard-read=()",
        ),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    res
}

/// The answer to everything that is not a page the asker may open: a page that is not there,
/// one that is private, a link taken back, a bad id, no sign-in.
fn not_found() -> Response {
    sealed(StatusCode::NOT_FOUND, "Not found\n".into())
}

/// What the daemon's answer to a request for a page comes to. Only a refusal is a page that is
/// not there: a daemon that does not answer is said, to someone who is allowed to know it has
/// a page at all (a link is asked by anyone, and is given the 404 for it too).
fn answered(got: Result<Value, ClientError>, signed_in: bool) -> Response {
    match got {
        Ok(v) => html_of(&v),
        Err(ClientError::Rpc(_)) => not_found(),
        Err(_) if signed_in => sealed(StatusCode::SERVICE_UNAVAILABLE, "FleetOS does not answer now. Reload this page in a moment.\n".into()),
        Err(_) => not_found(),
    }
}

fn html_of(answer: &Value) -> Response {
    match answer["html"].as_str() {
        Some(html) => sealed(StatusCode::OK, html.to_owned()),
        None => not_found(),
    }
}

/// Ids and secrets are hex: anything else cannot be one.
fn is_token(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn lock() -> std::sync::MutexGuard<'static, Vec<(String, String, Instant)>> {
    TICKETS_GIVEN.lock().unwrap_or_else(|p| p.into_inner())
}

impl Web {
    /// Whether this request may open the person's page `id`. A console opened with a key has
    /// no cookie a frame could send, so its page asks for a ticket that opens this page only.
    async fn may_open(&self, headers: &HeaderMap, id: &str, ticket: Option<&str>) -> bool {
        match &self.access {
            Access::Login(_) => self.signed_in(headers).await.is_some(),
            Access::Standalone => true,
            Access::Token(_) => {
                let mut given = lock();
                given.retain(|(_, _, at)| at.elapsed() < TICKET_FOR);
                ticket.is_some_and(|t| given.iter().any(|(k, of, _)| super::same(k, t) && of == id))
            }
        }
    }
}

/// `GET /page/<id>?v=<version>`: a page of the person's.
async fn private(
    State(web): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    if !is_token(&id, 32) || !web.may_open(&headers, &id, q.get("k").map(String::as_str)).await {
        return not_found();
    }
    let mut params = json!({ "as": "human", "op": "get", "id": id });
    if let Some(v) = q.get("v") {
        match v.parse::<i64>() {
            Ok(v) => params["version"] = json!(v),
            Err(_) => return not_found(),
        }
    }
    answered(web.client.call("pages", params).await, true)
}

/// `GET /p/<secret>`: what the person shared, for anyone who has the link.
async fn shared(State(web): Shared, headers: HeaderMap, Path(secret): Path<String>) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    if !is_token(&secret, 64) {
        return not_found();
    }
    answered(web.client.call("pages", json!({ "as": "human", "op": "get", "secret": secret })).await, false)
}

#[derive(Deserialize)]
struct TicketRequest {
    id: String,
}

/// A ticket to open page `id` with, for a console opened with a key. Others have none: the
/// sign-in cookie is what opens a page there.
async fn ticket(State(web): Shared, headers: HeaderMap, Json(r): Json<TicketRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    if !matches!(web.access, Access::Token(_)) {
        return Json(json!({ "k": null })).into_response();
    }
    if !is_token(&r.id, 32) {
        return error(StatusCode::BAD_REQUEST, "that is not a page");
    }
    let k = match new_token() {
        Ok(k) => k,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut given = lock();
    given.retain(|(_, _, at)| at.elapsed() < TICKET_FOR);
    if given.len() >= TICKETS {
        given.remove(0);
    }
    given.push((k.clone(), r.id, Instant::now()));
    Json(json!({ "k": k })).into_response()
}
