//! What was said and done with one agent, for its conversation (specs/conversation.md). Only the
//! person gets what its tool calls gave: `watch` and `events` answer without it.

use serde::Deserialize;
use serde_json::{Value, json};

use super::owner::human_only;
use super::{Daemon, RpcResult, store_err};

/// Events one call gives at most.
const PAGE: u32 = 400;

#[derive(Deserialize)]
pub(super) struct TalkParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    /// Those before this one, for what was earlier.
    #[serde(default)]
    before: Option<i64>,
    /// Those from this one on, for what is new or changed since.
    #[serde(default)]
    from: Option<i64>,
}

impl Daemon {
    pub(super) fn talk(&self, p: &TalkParams) -> RpcResult {
        human_only(&p.caller)?;
        // One more than is given says whether there are more.
        let (from, before) = (p.from.unwrap_or(0), p.before.unwrap_or(i64::MAX));
        let mut events = self.store().worker_events(&p.worker, from, before, PAGE + 1).map_err(store_err)?;
        let more = events.len() > PAGE as usize;
        if more {
            events.remove(0);
        }
        Ok(json!({ "events": events, "more": more }))
    }
}

/// How much of one thing an agent said others than the person get.
const SAID_MAX: usize = 2000;

/// Take out what only the person reads: what a call gave, its whole input, the mail of another
/// agent, and the rest of long words.
pub(super) fn without_results(event: &mut fleetos_store::TaskEvent) {
    let secret: &[&str] = match event.kind.as_str() {
        "tool" => &["full"],
        "tool_end" => &["text", "diff"],
        "mail_delivered" => &["text"],
        "said" => {
            if let Some((end, _)) = event.data["text"].as_str().and_then(|t| t.char_indices().nth(SAID_MAX)) {
                let cut = event.data["text"].as_str().map(|t| t[..end].to_owned());
                event.data["text"] = json!(cut);
            }
            return;
        }
        _ => return,
    };
    if let Value::Object(data) = &mut event.data {
        data.retain(|k, _| !secret.contains(&k.as_str()));
    }
}
