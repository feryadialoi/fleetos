//! Going back in a conversation (specs/rewind.md), asked of the daemon of the agent's computer.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Shared, Web, asset, error};

const JS: &str = include_str!("../../web/rewind.js");
const CSS: &str = include_str!("../../web/rewind.css");

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/rewind.js", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/javascript; charset=utf-8", JS) }))
        .route("/rewind.css", get(|State(web): Shared, headers: HeaderMap| async move { part(&web, &headers, "text/css; charset=utf-8", CSS) }))
        .route("/api/rewind", post(rewind))
}

fn part(web: &Web, headers: &HeaderMap, kind: &'static str, body: &'static str) -> Response {
    match web.own_host(headers) {
        Ok(()) => asset(kind, body),
        Err(code) => code.into_response(),
    }
}

#[derive(Deserialize)]
struct Asked {
    agent: String,
    op: String,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    seq: Option<i64>,
    #[serde(default)]
    undo: Option<String>,
}

async fn rewind(State(web): Shared, headers: HeaderMap, Json(r): Json<Asked>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let (client, _, joined) = web.at(&r.agent).await;
    if joined.is_none() && r.agent.contains('@') {
        return error(StatusCode::BAD_REQUEST, "Only agents of this computer and of computers that joined it can go back.");
    }
    let mut p = json!({ "as": "human", "op": r.op });
    for (name, value) in [("task", r.task.map(Value::from)), ("seq", r.seq.map(Value::from)), ("undo", r.undo.map(Value::from))] {
        if let Some(value) = value {
            p[name] = value;
        }
    }
    match client.call("rewind", p).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e.to_string()),
    }
}
