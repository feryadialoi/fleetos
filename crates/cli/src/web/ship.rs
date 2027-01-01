//! The page's calls for the pull request of a task (specs/ship.md). The daemon does the work in
//! git and `gh`; this adds what only the page's server knows: the files the agent's tools wrote,
//! so that "its files" can be told from the others.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use super::{Shared, Web, error};

pub fn routes() -> Router<Arc<Web>> {
    Router::new().route("/api/ship", post(ship))
}

/// `{ id, op, ...}`: `id` is the task as the board names it. The rest goes to the daemon's `ship`.
async fn ship(State(web): Shared, headers: HeaderMap, Json(mut r): Json<Value>) -> Response {
    if let Err(code) = web.check(&headers, None, true).await {
        return code.into_response();
    }
    let Some(fields) = r.as_object_mut() else {
        return error(StatusCode::BAD_REQUEST, "give an object");
    };
    let Some(id) = fields.remove("id").and_then(|v| v.as_str().map(str::to_owned)) else {
        return error(StatusCode::BAD_REQUEST, "give the id of the task");
    };
    let (client, id, _) = web.at(&id).await;
    // Only the person's page gets here: the caller is always the person.
    fields.insert("as".into(), json!("human"));
    fields.insert("task".into(), json!(id));
    if fields.get("op") == Some(&json!("state")) {
        let (row, events) = match crate::work::load(&client, &id).await {
            Ok(got) => got,
            Err(e) => return error(StatusCode::BAD_GATEWAY, e),
        };
        let work = crate::work::Work::from(&row, &events, web.zone);
        fields.insert("paths".into(), json!(work.paths));
    }
    match client.call("ship", r).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}
