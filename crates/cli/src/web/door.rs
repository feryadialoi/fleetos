//! The pages in front of the console on a server (specs/console-access.md): signing in with
//! Google, letting a computer join, and what `fleetos login` calls. Plain pages with links and
//! forms; what they show from outside is escaped.

use std::time::Duration;

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use super::{Access, Shared, Web, error, page_headers};
use crate::login::{Answer, Login, SESSION, SIGNING_IN};

/// How long one call of a waiting `fleetos login` is held.
const HOLD: Duration = Duration::from_secs(25);

/// How long a sign-in may take in the browser, in seconds.
const SIGNING_IN_S: u32 = 600;
const SESSION_S: u32 = 30 * 24 * 60 * 60;

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/auth/google/start", get(start))
        .route("/auth/google/callback", get(callback))
        .route("/api/logout", post(logout))
        .route("/join", get(join).post(decide))
        .route("/join/start", post(join_start))
        .route("/join/wait", post(join_wait))
}

pub fn cookie<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

/// A cookie no script reads and no other site's request carries; `seconds` 0 removes it.
fn set_cookie(res: &mut Response, name: &str, value: &str, seconds: u32) {
    let c = format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; Secure; SameSite=Lax");
    if let Ok(v) = HeaderValue::from_str(&c) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
}

fn to(url: &str) -> Response {
    let mut res = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(url) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    page_headers(&mut res);
    res
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// One of the pages: `title` and `text` are escaped here, `more` is ours.
fn page(code: StatusCode, title: &str, text: &str, more: &str) -> Response {
    let html = include_str!("../../web/door.html")
        .replace("{{title}}", &escape(title))
        .replace("{{text}}", &escape(text))
        // Last, so nothing in the texts above is taken for a place to fill.
        .replace("{{more}}", more);
    let mut res = (code, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    page_headers(&mut res);
    res
}

/// Google's own mark, as its rules for the button ask.
const GOOGLE: &str = "<svg viewBox=\"0 0 48 48\" aria-hidden=\"true\">\
<path fill=\"#EA4335\" d=\"M24 9.5c3.54 0 6.71 1.22 9.21 3.6l6.85-6.85C35.9 2.38 30.47 0 24 0 14.62 0 6.51 5.38 2.56 13.22l7.98 6.19C12.43 13.72 17.74 9.5 24 9.5z\"/>\
<path fill=\"#4285F4\" d=\"M46.98 24.55c0-1.57-.15-3.09-.38-4.55H24v9.02h12.94c-.58 2.96-2.26 5.48-4.78 7.18l7.73 6c4.51-4.18 7.09-10.36 7.09-17.65z\"/>\
<path fill=\"#FBBC05\" d=\"M10.53 28.59c-.48-1.45-.76-2.99-.76-4.59s.27-3.14.76-4.59l-7.98-6.19C.92 16.46 0 20.12 0 24c0 3.88.92 7.54 2.56 10.78l7.97-6.19z\"/>\
<path fill=\"#34A853\" d=\"M24 48c6.48 0 11.93-2.13 15.89-5.81l-7.73-6c-2.15 1.45-4.92 2.3-8.16 2.3-6.26 0-11.57-4.22-13.47-9.91l-7.98 6.19C6.51 42.62 14.62 48 24 48z\"/></svg>";

pub fn sign_in(code: StatusCode, next: &str, trouble: Option<&str>) -> Response {
    let next: String = next
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() { char::from(b).to_string() } else { format!("%{b:02X}") })
        .collect();
    let go = format!(
        "<a class=\"ds-btn google\" href=\"/auth/google/start?next={next}\">{GOOGLE}Sign in with Google</a>\
         <p class=\"note\">Only the owner of this server can sign in.</p>"
    );
    let (title, text) = match trouble {
        None => ("Sign in to FleetOS", "See your agents on every computer and tell them what to do."),
        Some(t) => ("Not signed in", t),
    };
    page(code, title, text, &go)
}

impl Web {
    /// The login of this page, for a request to its own address; 404 where there is none.
    fn door(&self, headers: &HeaderMap) -> Result<&Login, Response> {
        self.own_host(headers).map_err(IntoResponse::into_response)?;
        match &self.access {
            Access::Login(l) => Ok(l),
            _ => Err(StatusCode::NOT_FOUND.into_response()),
        }
    }
}

#[derive(Deserialize)]
struct StartQuery {
    #[serde(default)]
    next: String,
}

async fn start(State(web): Shared, headers: HeaderMap, Query(q): Query<StartQuery>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    match login.start(&q.next).await {
        Ok((cookie, url)) => {
            let mut res = to(&url);
            set_cookie(&mut res, SIGNING_IN, &cookie, SIGNING_IN_S);
            res
        }
        Err(e) => {
            eprintln!("fleetosd: cannot start a sign-in: {e}");
            sign_in(StatusCode::BAD_GATEWAY, &q.next, Some("Google does not answer. Try again in a moment."))
        }
    }
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

async fn callback(State(web): Shared, headers: HeaderMap, Query(q): Query<CallbackQuery>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    let browser = cookie(&headers, SIGNING_IN).unwrap_or("");
    let done = login.finish(&web.client, browser, &q.code, &q.state).await;
    let mut res = match &done {
        // Backing out at Google gives no code.
        Err(_) if q.code.is_empty() => sign_in(StatusCode::OK, "/", None),
        Err(why) => sign_in(StatusCode::FORBIDDEN, "/", Some(why)),
        Ok((_, next)) => to(next),
    };
    set_cookie(&mut res, SIGNING_IN, "", 0);
    if let Ok((session, _)) = done {
        set_cookie(&mut res, SESSION, &session, SESSION_S);
    }
    res
}

#[derive(Deserialize)]
struct LogoutRequest {
    /// Every browser, not only this one.
    #[serde(default)]
    all: bool,
}

async fn logout(State(web): Shared, headers: HeaderMap, Json(r): Json<LogoutRequest>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let Access::Login(login) = &web.access else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let token = cookie(&headers, SESSION).unwrap_or("");
    match login.end(&web.client, token, r.all).await {
        Ok(()) => {
            let mut res = Json(json!({ "message": "Signed out" })).into_response();
            set_cookie(&mut res, SESSION, "", 0);
            res
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct JoinQuery {
    #[serde(default)]
    code: String,
}

const RAN_OUT: &str = "Run fleetos login on that computer again to get a new link.";

async fn join(State(web): Shared, headers: HeaderMap, Query(q): Query<JoinQuery>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    if web.signed_in(&headers).await.is_none() {
        return sign_in(StatusCode::OK, &format!("/join?code={}", q.code), None);
    }
    let Some(name) = login.asking(&q.code) else {
        return page(StatusCode::NOT_FOUND, "This link ran out", RAN_OUT, HOME);
    };
    let code = escape(&q.code);
    let more = format!(
        "<p class=\"code\">{code}</p>\
         <p class=\"note\">Allow it only if you just ran fleetos login on that computer and it shows this code.</p>\
         <form method=\"post\" action=\"/join\"><input type=\"hidden\" name=\"code\" value=\"{code}\">\
         <button class=\"ds-btn ds-btn-primary\" name=\"allow\" value=\"true\">Allow</button>\
         <button class=\"ds-btn\" name=\"allow\" value=\"false\">Refuse</button></form>"
    );
    let text = "This page will show everything its agents do, and can start agents, stop them and answer them there.";
    page(StatusCode::OK, &format!("Let {name} join?"), text, &more)
}

const HOME: &str = "<a class=\"ds-btn ds-btn-primary\" href=\"/\">Open FleetOS</a>";

#[derive(Deserialize)]
struct Decision {
    code: String,
    allow: bool,
}

async fn decide(State(web): Shared, headers: HeaderMap, Form(d): Form<Decision>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    // A form of another site: the cookie would not come along either.
    if !web.own_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if web.signed_in(&headers).await.is_none() {
        return sign_in(StatusCode::OK, &format!("/join?code={}", d.code), None);
    }
    match login.decide(&d.code, d.allow) {
        Ok(name) if d.allow => page(
            StatusCode::OK,
            &format!("{name} may join"),
            "It shows up under Computers in a moment. You can close this page.",
            HOME,
        ),
        Ok(name) => page(StatusCode::OK, &format!("{name} was refused"), "Nothing was changed on either computer.", HOME),
        Err(_) => page(StatusCode::NOT_FOUND, "This link ran out", RAN_OUT, HOME),
    }
}

const NO_MESH: &str = "this server takes no computers yet: set [mesh] listen in its config.toml, \
                       such as \"0.0.0.0:7443\", and open that UDP port";

/// Where a joined computer dials this one: `[login] mesh_addr`, or the page's own host at the
/// port the mesh listens on.
fn dial_here(login: &Login, hosts: &Value) -> Result<String, String> {
    if let Some(a) = &login.cfg.mesh_addr {
        return Ok(a.clone());
    }
    let port = hosts["listen"].as_str().and_then(|l| l.rsplit_once(':')).map(|(_, p)| p);
    let host = login.cfg.url.split("://").nth(1).and_then(|h| h.split(':').next());
    match (host, port) {
        (Some(host), Some(port)) => Ok(format!("{host}:{port}")),
        _ => Err(NO_MESH.into()),
    }
}

#[derive(Deserialize)]
struct JoinStart {
    name: String,
    fingerprint: String,
    challenge: String,
}

/// Anyone may ask: only the signed-in owner says yes.
async fn join_start(State(web): Shared, headers: HeaderMap, Json(r): Json<JoinStart>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    let hosts = match web.client.call("hosts", json!({})).await {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_GATEWAY, e.to_string()),
    };
    // Said now, not after the owner said yes.
    if hosts["listens"] != json!(true) {
        return error(StatusCode::CONFLICT, NO_MESH);
    }
    match login.ask(&r.name, &r.fingerprint, &r.challenge) {
        Ok(code) => Json(json!({ "code": code })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct JoinWait {
    code: String,
    secret: String,
}

async fn join_wait(State(web): Shared, headers: HeaderMap, Json(r): Json<JoinWait>) -> Response {
    let login = match web.door(&headers) {
        Ok(l) => l,
        Err(r) => return r,
    };
    let (name, fingerprint) = match login.answer(&r.code, &r.secret, HOLD).await {
        Answer::Waiting => return Json(json!({ "state": "waiting" })).into_response(),
        Answer::No(why) => return error(StatusCode::FORBIDDEN, why),
        Answer::Joined { name, fingerprint } => (name, fingerprint),
    };
    match web.pair(login, &name, &fingerprint).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

impl Web {
    /// Pin the certificate of the computer the owner let in, and say who we are.
    async fn pair(&self, login: &Login, name: &str, fingerprint: &str) -> Result<Value, String> {
        let hosts = self.client.call("hosts", json!({})).await.map_err(|e| e.to_string())?;
        let label = crate::login::label_for(&hosts, fingerprint, name);
        let pair = json!({ "label": label, "fingerprint": fingerprint, "link": "computer" });
        self.client.call("pair", pair).await.map_err(|e| e.to_string())?;
        // Pairing the first computer starts the listener.
        let hosts = self.client.call("hosts", json!({})).await.map_err(|e| e.to_string())?;
        let addr = dial_here(login, &hosts)?;
        // The laptop's name for us: the page's own, not the server's.
        let here = login.cfg.url.split("://").nth(1).and_then(|h| h.split([':', '.']).next());
        Ok(json!({ "state": "joined", "name": here.unwrap_or("fleetos"),
            "fingerprint": hosts["fingerprint"], "addr": addr }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_one_cookie_among_others() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; __Host-fleetos-signin=x; __Host-fleetos=y"));
        assert_eq!(cookie(&h, SESSION), Some("y"));
        assert_eq!(cookie(&h, SIGNING_IN), Some("x"));
        assert_eq!(cookie(&h, "b"), None);
    }

    #[test]
    fn a_name_from_outside_is_text() {
        assert_eq!(escape("<b a='1'>&\""), "&lt;b a=&#39;1&#39;&gt;&amp;&quot;");
    }
}
