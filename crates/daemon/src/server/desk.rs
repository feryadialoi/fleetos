//! What the person has dealt with, for the console (specs/web-console.md): finished and failed
//! work waits for them until they accept or dismiss it.

use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::control::{HUMAN, ResultParams};
use super::{Daemon, RpcResult, store_err};
use crate::rpc::RpcError;

/// Marks `handled` gives; older work is out of the console's `tasks` long before.
const HANDLED_SHOWN: u32 = 5000;

#[derive(Deserialize)]
pub(super) struct HandleParams {
    #[serde(rename = "as")]
    caller: String,
    /// A finished task, or
    task: Option<Uuid>,
    /// a schedule, whose runs up to now are handled.
    schedule: Option<String>,
    /// or a finished plan.
    plan: Option<Uuid>,
}

#[derive(Deserialize)]
pub(super) struct ChangesParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
    /// The files its tools wrote.
    paths: Vec<String>,
}

impl Daemon {
    /// Mark finished work as handled. Only the person may: it is what they still have to see.
    pub(super) fn handle(self: &std::sync::Arc<Self>, p: HandleParams) -> RpcResult {
        if p.caller != HUMAN {
            return Err(RpcError::app(
                "human_only",
                "only the human marks work as handled",
            ));
        }
        if let Some(id) = p.plan {
            let name = self.plan_accepted(id)?;
            let what = format!("plan:{id}");
            let new = self.store().mark_handled(&what, OffsetDateTime::now_utc()).map_err(store_err)?;
            if new {
                self.event(None, &format!("plan.{name}"), "handled", json!({ "by": HUMAN }));
            }
            return Ok(json!({ "handled": what }));
        }
        let (what, task, about) = match (p.task, p.schedule) {
            (Some(id), None) => {
                let task = self.store().task(id).map_err(store_err)?.ok_or_else(|| {
                    RpcError::app("unknown_task", format!("no task {id}"))
                })?;
                if !task.is_finished() {
                    return Err(RpcError::app(
                        "not_finished",
                        format!("task {id} is {}", task.state),
                    ));
                }
                (format!("task:{id}"), Some(id), task.worker)
            }
            (None, Some(name)) => {
                let last = self.store().runs(&name, 1).map_err(store_err)?;
                let run = last.first().ok_or_else(|| {
                    RpcError::app("unknown_schedule", format!("{name} has no runs"))
                })?;
                (format!("run:{}", run.id), None, format!("schedule.{name}"))
            }
            _ => return Err(RpcError::invalid_params("give task or schedule")),
        };
        let new = self
            .store()
            .mark_handled(&what, OffsetDateTime::now_utc())
            .map_err(store_err)?;
        if new {
            self.event(task, &about, "handled", json!({ "by": HUMAN }));
        }
        Ok(json!({ "handled": what }))
    }

    /// What a task changed in `paths`, from git in the folder it worked in.
    pub(super) async fn changes(&self, p: ChangesParams) -> RpcResult {
        if p.caller != HUMAN {
            return Err(RpcError::app("human_only", "only the human reads changes here"));
        }
        let row = self.task_result(ResultParams { task: p.task })?;
        let cwd = row["cwd"].as_str().unwrap_or("").to_owned();
        let since = row["created_at"].as_str().unwrap_or("").to_owned();
        let got = tokio::task::spawn_blocking(move || crate::changes::of(&cwd, &since, &p.paths)).await;
        match got.map_err(|e| RpcError::app("internal", e.to_string()))? {
            Ok(files) => Ok(json!({ "files": files })),
            Err(why) => Ok(json!({ "files": [], "why": why })),
        }
    }

    pub(super) fn handled(&self) -> RpcResult {
        let all = self.store().handled(HANDLED_SHOWN).map_err(store_err)?;
        Ok(json!(all))
    }

    /// Tokens of the turns that ended in the last 24 hours, by worker.
    pub(super) fn usage(&self) -> RpcResult {
        let since = OffsetDateTime::now_utc() - time::Duration::hours(24);
        let by = self.store().tokens_by_worker(since).map_err(store_err)?;
        let workers: Vec<Value> = by
            .iter()
            .map(|(worker, tokens)| json!({ "worker": worker, "tokens": tokens }))
            .collect();
        Ok(json!({ "tokens": by.iter().map(|(_, n)| n).sum::<u64>(), "workers": workers }))
    }
}
