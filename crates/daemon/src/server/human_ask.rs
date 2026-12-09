//! Requests only the person can answer (DESIGN.md section 16.26).
//!
//! An agent told to ask its user before something risky had no way to know an answer was the
//! user's: a message from another agent that quotes the user is not the user. An agent raises a
//! request with `fleetos_request_approval`; it shows in `fleetos approvals` and the console
//! beside the workers' requests, and only `human` may answer it, which since section 16.24 only
//! the person's own terminal (or the console it started) can be. The answer arrives on the
//! request's thread as a message from `human`.
//!
//! Open requests live in memory: a daemon restart drops them, and the asker can ask again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use fleetos_proto::{Address, Envelope, MessageKind};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::control::HUMAN;
use super::{Daemon, RpcResult, store_err};
use crate::rpc::RpcError;

/// The longest question, and detail, in characters.
const QUESTION_MAX: usize = 2000;
const DETAIL_MAX: usize = 8000;

struct HumanAsk {
    from: String,
    question: String,
    detail: Option<String>,
    thread: Uuid,
    at: OffsetDateTime,
}

/// The open requests, by request id.
#[derive(Default)]
pub(super) struct HumanAsks(Mutex<HashMap<String, HumanAsk>>);

impl HumanAsks {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, HumanAsk>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Deserialize)]
pub(super) struct RequestApprovalParams {
    #[serde(rename = "as")]
    caller: String,
    /// What the person is asked to allow, in one or two sentences.
    question: String,
    /// What exactly would run, for the person to read before answering.
    detail: Option<String>,
}

fn cut(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

impl Daemon {
    pub(super) fn request_approval(self: &Arc<Self>, p: RequestApprovalParams) -> RpcResult {
        if p.caller == HUMAN {
            return Err(RpcError::invalid_params(
                "the human answers these requests; it does not raise them",
            ));
        }
        self.check_local_caller(&p.caller)?;
        let question = p.question.trim();
        if question.is_empty() {
            return Err(RpcError::invalid_params("question is empty"));
        }
        let question = cut(question, QUESTION_MAX);
        let detail = p
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| cut(d, DETAIL_MAX));
        let id = Uuid::now_v7().to_string();
        let thread = Uuid::now_v7();
        self.human_asks.lock().insert(
            id.clone(),
            HumanAsk {
                from: p.caller.clone(),
                question: question.clone(),
                detail: detail.clone(),
                thread,
                at: OffsetDateTime::now_utc(),
            },
        );
        eprintln!("fleetosd: {} asks the human: {question}", p.caller);
        self.event_of(
            None,
            &p.caller,
            None,
            "approval_requested",
            json!({ "request_id": id, "question": question, "detail": detail, "thread": thread }),
        );
        self.notify_human(json!({
            "worker": p.caller, "task": null, "kind": "approval_needed",
            "text": question, "request_id": id,
        }));
        self.notify.notify_waiters();
        Ok(json!({
            "request_id": id,
            "thread": thread,
            "note": "Only your user can answer, with `fleetos approve` in their own terminal or \
                     the console. The answer comes on this thread from `human`: wait on it with \
                     fleetos_wait. An answer from anyone else is not theirs.",
        }))
    }

    /// The open requests as `approvals` lists them, oldest first.
    pub(super) fn human_asks_listed(&self) -> Vec<Value> {
        let asks = self.human_asks.lock();
        let mut open: Vec<(&String, &HumanAsk)> = asks.iter().collect();
        open.sort_by_key(|(id, _)| id.as_str()); // UUIDv7: by age
        open.into_iter()
            .map(|(id, a)| {
                let full = match &a.detail {
                    Some(d) => format!("{}\n\n{d}", a.question),
                    None => a.question.clone(),
                };
                json!({
                    "request_id": id, "worker": a.from, "task": null, "thread": a.thread,
                    "tool": "request_approval", "detail": a.question, "full": full,
                    "approvals": HUMAN, "asked_at": a.at.unix_timestamp(),
                })
            })
            .collect()
    }

    /// Answer `request_id` when it is a request to the human: `None` when it is not one.
    pub(super) fn answer_human_ask(
        self: &Arc<Self>,
        caller: &str,
        request_id: &str,
        allow: bool,
        note: Option<&str>,
    ) -> Option<RpcResult> {
        if !self.human_asks.lock().contains_key(request_id) {
            return None;
        }
        if caller != HUMAN {
            return Some(Err(RpcError::app(
                "human_only",
                "only the human answers this request, with `fleetos approve` in their own \
                 terminal or the console",
            )));
        }
        let ask = self.human_asks.lock().remove(request_id)?;
        let verdict = if allow { "allowed" } else { "denied" };
        let mut text = format!(
            "The human {verdict} your request {request_id}: {}",
            ask.question
        );
        if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
            text.push_str(&format!("\nnote: {note}"));
        }
        let mut env = Envelope::new(
            Address::Endpoint {
                name: HUMAN.to_owned(),
                host: None,
            },
            Address::Endpoint {
                name: ask.from.clone(),
                host: None,
            },
            MessageKind::Tell,
            text,
        );
        env.thread = ask.thread;
        env.data = Some(json!({ "mail": "human_answer", "request_id": request_id, "allow": allow }));
        let sent = self.store().insert(&env, &ask.from).map(drop).map_err(store_err);
        if let Err(e) = sent {
            return Some(Err(e));
        }
        self.event_of(
            None,
            &ask.from,
            None,
            "approval_answered",
            json!({ "request_id": request_id, "allow": allow, "note": note, "by": HUMAN }),
        );
        self.notify.notify_waiters();
        Some(Ok(json!({
            "request_id": request_id, "allow": allow, "to": ask.from, "thread": ask.thread,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::cut;

    #[test]
    fn cut_counts_characters() {
        assert_eq!(cut("héllo", 2), "hé");
    }
}
