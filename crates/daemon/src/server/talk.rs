//! What was said and done with one agent, for its conversation (specs/conversation.md). Only the
//! person gets what its tool calls gave: `watch` and `events` answer without it.

use std::collections::HashSet;

use fleetos_store::TaskEvent;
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
        let (from, before) = (p.from.unwrap_or(0), p.before.unwrap_or(i64::MAX));
        let mut events = self.store().worker_events(&p.worker, from, before, 2 * PAGE).map_err(store_err)?;
        let cut = whole_calls(&events, events.len().saturating_sub(PAGE as usize));
        let events = events.split_off(cut);
        Ok(json!({ "events": events, "more": cut > 0 }))
    }
}

/// Where a page that would begin at `cut` begins so that no call has its start before it and its
/// end in it: that end would have nothing to belong to, and the call would seem to run for ever.
fn whole_calls(events: &[TaskEvent], mut cut: usize) -> usize {
    let call = |e: &TaskEvent| e.data["call"].as_str().map(str::to_owned);
    let mut ends: HashSet<String> = events[cut..].iter().filter(|e| e.kind == "tool_end").filter_map(call).collect();
    for at in (0..cut).rev() {
        let Some(id) = call(&events[at]) else { continue };
        if events[at].kind == "tool" && ends.contains(&id) {
            // What is between comes too, and with it the ends there.
            ends.extend(events[at..cut].iter().filter(|e| e.kind == "tool_end").filter_map(call));
            cut = at;
        }
    }
    cut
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_never_begins_between_a_call_and_its_end() {
        let list = [
            ("tool", "old"), ("tool_end", "old"), ("tool", "a"), ("tool", "b"), ("tool_end", "a"), ("said", ""), ("tool_end", "b"), ("said", ""),
        ];
        let events: Vec<TaskEvent> = list
            .iter()
            .enumerate()
            .map(|(i, (kind, call))| TaskEvent {
                seq: i as i64,
                task: None,
                worker: "w".into(),
                kind: (*kind).into(),
                data: json!({ "call": call }),
                model: None,
                at: time::OffsetDateTime::UNIX_EPOCH,
            })
            .collect();
        // The end of b is in it, so b is, and then a with it, whose end came between.
        assert_eq!(whole_calls(&events, 6), 2);
        assert_eq!(whole_calls(&events, 7), 7, "nothing is cut there");
        assert_eq!(whole_calls(&events, 1), 0);
        assert_eq!(whole_calls(&events, 0), 0);
    }
}
