//! Search (specs/search.md): this computer and each one that joined it are asked at once, and
//! one that does not answer is named.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use fleetos_daemon::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Shared, Web, asset, error};

const JS: &str = include_str!("../../web/search.js");
const CSS: &str = include_str!("../../web/search.css");

const MOST: usize = 50;
/// How long a joined computer has to answer before it is said to be away.
const WAIT: Duration = Duration::from_secs(5);

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/search.js", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/javascript; charset=utf-8", JS) }))
        .route("/search.css", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/css; charset=utf-8", CSS) }))
        .route("/api/search", get(search))
}

fn part(web: &Web, headers: &HeaderMap, kind: &'static str, body: &'static str) -> Response {
    match web.own_host(headers) {
        Ok(()) => asset(kind, body),
        Err(code) => code.into_response(),
    }
}

#[derive(Deserialize)]
struct Asked {
    #[serde(default)]
    q: String,
}

async fn ask(client: Client, text: String) -> Result<Vec<Value>, String> {
    let v = client.call("search", json!({ "as": "human", "text": text })).await.map_err(|e| e.to_string())?;
    Ok(v["found"].as_array().cloned().unwrap_or_default())
}

/// The best of each computer first, then the second of each, and so on: one computer's order
/// says nothing of another's.
fn together(lists: Vec<(String, Vec<Value>)>) -> Vec<Value> {
    let longest = lists.iter().map(|(_, l)| l.len()).max().unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..longest {
        for (host, list) in &lists {
            if let Some(found) = list.get(i) {
                let mut found = found.clone();
                found["host"] = json!(host);
                out.push(found);
            }
        }
    }
    out.truncate(MOST);
    out
}

async fn search(State(web): Shared, headers: HeaderMap, Query(asked): Query<Asked>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let text = asked.q.trim().to_owned();
    if text.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Say what to look for.");
    }
    let hosts = web.client.call("hosts", json!({})).await.unwrap_or(Value::Null);
    let mut missing = Vec::new();
    let mut others = Vec::new();
    for host in crate::board::joined(&hosts) {
        let label = host["label"].as_str().unwrap_or("").to_owned();
        if host["connected"] == json!(false) {
            missing.push(label);
            continue;
        }
        let call = ask(web.client.on(&label), text.clone());
        others.push((label, tokio::spawn(tokio::time::timeout(WAIT, call))));
    }
    let mine = match ask(web.client.clone(), text).await {
        Ok(found) => found,
        Err(e) => return error(StatusCode::BAD_GATEWAY, e),
    };
    let mut lists = vec![(String::new(), mine)];
    for (label, call) in others {
        match call.await {
            Ok(Ok(Ok(found))) => lists.push((label, found)),
            // Away, or with a FleetOS too old to search.
            _ => missing.push(label),
        }
    }
    Json(json!({ "found": together(lists), "missing": missing })).into_response()
}
