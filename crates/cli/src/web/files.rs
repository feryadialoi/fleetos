//! The files of a message (specs/message-files.md): the page puts each one to the daemon of the
//! agent's computer, in pieces, and reads it back from there.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fleetos_daemon::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Shared, Web, asset, error};

const JS: &str = include_str!("../../web/files.js");
const CSS: &str = include_str!("../../web/files.css");

const MAX_BYTES: usize = 10 << 20;
/// A piece of one `put`: under a frame of the mesh with room to spare.
const PIECE: usize = 512 << 10;
/// The pictures a page draws. Everything else comes as a download, and none of it runs.
const PICTURES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/files.js", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/javascript; charset=utf-8", JS) }))
        .route("/files.css", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/css; charset=utf-8", CSS) }))
        .route("/api/file", get(read).post(put).layer(DefaultBodyLimit::max(MAX_BYTES + 1)))
}

fn part(web: &Web, headers: &HeaderMap, kind: &'static str, body: &'static str) -> Response {
    match web.own_host(headers) {
        Ok(()) => asset(kind, body),
        Err(code) => code.into_response(),
    }
}

#[derive(Deserialize)]
struct Which {
    /// The agent the file goes to or went to, or else
    #[serde(default)]
    agent: Option<String>,
    /// the computer it is on; none of both is this one.
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
    /// The page's token, where an address alone asks, as that of a picture does.
    #[serde(default)]
    t: Option<String>,
}

/// The daemon of the computer the file is on.
async fn there(web: &Web, q: &Which) -> Result<Client, String> {
    if let Some(agent) = q.agent.as_deref().filter(|a| !a.is_empty()) {
        let (client, _, joined) = web.at(agent).await;
        if joined.is_none() && agent.contains('@') {
            return Err("Files can only be sent to agents of this computer and of computers that joined it.".into());
        }
        return Ok(client);
    }
    Ok(web.on(q.host.as_deref()).await?.0)
}

async fn put(State(web): Shared, headers: HeaderMap, Query(q): Query<Which>, body: Bytes) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    if body.len() > MAX_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "A file is at most 10 MiB.");
    }
    let client = match there(&web, &q).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let name = q.name.unwrap_or_default();
    let mut id = Value::Null;
    let mut from = 0;
    loop {
        let end = (from + PIECE).min(body.len());
        let last = end == body.len();
        let params = json!({ "as": "human", "op": "put", "name": name, "id": id,
            "data": STANDARD.encode(&body[from..end]), "last": last });
        match client.call("files", params).await {
            Ok(v) if last => return Json(v).into_response(),
            Ok(v) => id = v["id"].clone(),
            Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string()),
        }
        from = end;
    }
}

/// `name` as a header says it: every byte that is not plain, by its number.
fn percent(name: &str) -> String {
    name.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

async fn read(State(web): Shared, headers: HeaderMap, Query(q): Query<Which>) -> Response {
    if let Err(code) = web.check(&headers, q.t.as_deref(), false).await {
        return code.into_response();
    }
    let client = match there(&web, &q).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let id = q.id.clone().unwrap_or_default();
    let mut bytes = Vec::new();
    let (name, kind) = loop {
        let v = match client.call("files", json!({ "as": "human", "op": "get", "id": id, "from": bytes.len() })).await {
            Ok(v) => v,
            Err(e) => return error(StatusCode::NOT_FOUND, e.to_string()),
        };
        let piece = v["data"].as_str().and_then(|d| STANDARD.decode(d).ok()).unwrap_or_default();
        let more = !piece.is_empty() && v["last"] != json!(true) && bytes.len() + piece.len() <= MAX_BYTES;
        bytes.extend(piece);
        if !more {
            break (v["name"].as_str().unwrap_or("file").to_owned(), v["type"].as_str().unwrap_or("").to_owned());
        }
    };
    let picture = PICTURES.iter().find(|p| **p == kind);
    let how = if picture.is_some() { "inline" } else { "attachment" };
    let mut res = asset(picture.copied().unwrap_or("application/octet-stream"), bytes);
    let disposition = format!("{how}; filename*=UTF-8''{}", percent(&name));
    for (key, value) in [
        (header::CONTENT_DISPOSITION, HeaderValue::from_str(&disposition).unwrap_or(HeaderValue::from_static("attachment"))),
        (header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; sandbox")),
        (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        (header::HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("same-origin")),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
    ] {
        res.headers_mut().insert(key, value);
    }
    res
}
