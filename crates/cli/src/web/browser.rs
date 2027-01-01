//! The browser of an agent on the page (specs/browser.md): a websocket that carries the frames
//! of fleetosd's `browser` request. Binary messages to the page are JPEG pictures, text messages
//! are JSON (`{at, title}`, `{part}`, `{error}`); text from the page is a JSON command.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use fleetos_daemon::Paths;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{Shared, Web, asset, over};

const BROWSER_JS: &str = include_str!("../../web/browser.js");
const BROWSER_CSS: &str = include_str!("../../web/browser.css");

/// Frame kinds (crates/daemon/src/server/browser.rs).
const PICTURE: u8 = 0;
const TEXT: u8 = 1;
const WHY: u8 = 2;

/// A command of the page is small.
const MOST_COMMAND: usize = 64 * 1024;

pub fn routes() -> Router<Arc<Web>> {
    Router::new()
        .route("/api/browser", get(browser_ws))
        .route("/browser.js", get(|s, h| file(s, h, true)))
        .route("/browser.css", get(|s, h| file(s, h, false)))
}

async fn file(State(web): Shared, headers: HeaderMap, script: bool) -> Response {
    if let Err(code) = web.own_host(&headers) {
        return code.into_response();
    }
    if script {
        asset("text/javascript; charset=utf-8", BROWSER_JS)
    } else {
        asset("text/css; charset=utf-8", BROWSER_CSS)
    }
}

#[derive(Deserialize)]
struct Query_ {
    t: Option<String>,
    agent: String,
    width: Option<u32>,
    height: Option<u32>,
}

async fn browser_ws(State(web): Shared, headers: HeaderMap, Query(q): Query<Query_>, upgrade: WebSocketUpgrade) -> Response {
    let session = match web.check_socket(&headers, q.t.as_deref()).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };
    if q.agent.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let paths = web.paths.clone();
    // On a computer that joined this one, the request names it and fleetosd carries it there.
    let (_, agent, host) = web.at(&q.agent).await;
    upgrade.on_upgrade(move |ws| async move {
        // Dropping it looks away: no command reaches the browser after the session ended.
        tokio::select! {
            () = carry(ws, paths, agent, host, (q.width, q.height)) => {}
            () = over(session) => {}
        }
    })
}

/// A frame of the request: its kind, the length of its data, its data.
fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + data.len());
    f.push(kind);
    f.extend((data.len() as u32).to_be_bytes());
    f.extend_from_slice(data);
    f
}

/// The whole frames at the start of `pending`, taken out of it.
fn frames(pending: &mut Vec<u8>) -> Vec<(u8, Vec<u8>)> {
    let mut got = Vec::new();
    while pending.len() >= 5 {
        let len = u32::from_be_bytes([pending[1], pending[2], pending[3], pending[4]]) as usize;
        if pending.len() < 5 + len {
            break;
        }
        let rest = pending.split_off(5 + len);
        let whole = std::mem::replace(pending, rest);
        got.push((whole[0], whole[5..].to_vec()));
    }
    got
}

async fn carry(mut ws: WebSocket, paths: Paths, agent: String, host: Option<String>, (width, height): (Option<u32>, Option<u32>)) {
    let refuse = |msg: String| Message::Text(json!({ "error": msg }).to_string().into());
    let stream = match UnixStream::connect(paths.socket()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = ws.send(refuse(format!("cannot reach fleetosd: {e}"))).await;
            return;
        }
    };
    let (read, mut write) = stream.into_split();
    let mut params = json!({ "agent": agent, "width": width, "height": height });
    if let Some(host) = host {
        params["host"] = json!(host);
    }
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "browser", "params": params });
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
        let msg = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or("fleetosd closed the connection");
        let _ = ws.send(refuse(msg.to_owned())).await;
        return;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending = Vec::new();
    loop {
        tokio::select! {
            got = read.read(&mut buf) => match got {
                // It ended: what it says about why came before.
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    for (kind, data) in frames(&mut pending) {
                        let sent = match kind {
                            PICTURE => ws.send(Message::Binary(data.into())).await,
                            TEXT => ws.send(Message::Text(String::from_utf8_lossy(&data).into_owned().into())).await,
                            WHY => {
                                let _ = ws.send(Message::Text(json!({ "error": String::from_utf8_lossy(&data), "closed": true }).to_string().into())).await;
                                return;
                            }
                            _ => Ok(()),
                        };
                        if sent.is_err() {
                            return;
                        }
                    }
                }
            },
            msg = ws.recv() => match msg {
                Some(Ok(Message::Text(t))) if t.len() <= MOST_COMMAND => {
                    let sent = write.write_all(&frame(TEXT, t.as_bytes())).await;
                    if sent.is_err() {
                        return;
                    }
                }
                // Closing the page looks away; the browser goes on until nobody has looked for a while.
                None | Some(Ok(Message::Close(_)) | Err(_)) => return,
                _ => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_frames_are_taken_and_the_rest_waits() {
        let mut pending = frame(0, b"abc");
        pending.extend(frame(1, b"{}"));
        pending.extend_from_slice(&[1, 0, 0, 0, 9, b'x']);
        let got = frames(&mut pending);
        assert_eq!(got, vec![(0, b"abc".to_vec()), (1, b"{}".to_vec())]);
        assert_eq!(pending, vec![1, 0, 0, 0, 9, b'x']);
    }
}
