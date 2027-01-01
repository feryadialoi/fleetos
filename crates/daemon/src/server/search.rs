//! Finding what an agent did or said (specs/search.md). The index is kept by the store; here the
//! person asks it, and what is older than it is added after the daemon has started.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

use super::owner::human_only;
use super::{Daemon, RpcResult, store_err};
use crate::rpc::RpcError;

/// The most pieces of work one search gives.
const MOST: usize = 50;
/// Events added to the index while the store is held once, and the pause between.
const BATCH: u32 = 500;
const PAUSE: Duration = Duration::from_millis(10);

#[derive(Deserialize)]
pub(super) struct SearchParams {
    #[serde(rename = "as")]
    caller: String,
    text: String,
    #[serde(default)]
    limit: Option<usize>,
}

impl Daemon {
    /// The work that has the words of `text`. Only the person: an agent must not read the work
    /// of others with it.
    pub(super) async fn search(self: &Arc<Self>, p: SearchParams) -> RpcResult {
        human_only(&p.caller)?;
        if p.text.trim().is_empty() {
            return Err(RpcError::invalid_params("text: say what to look for"));
        }
        let limit = p.limit.unwrap_or(MOST).clamp(1, MOST);
        let d = self.clone();
        let found = tokio::task::spawn_blocking(move || d.store().search(&p.text, limit))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(store_err)?;
        let found: Vec<Value> = found
            .into_iter()
            .map(|f| {
                json!({ "task": f.task, "worker": f.worker, "title": f.title, "project": f.project,
                    "at": f.at.format(&Rfc3339).unwrap_or_default(), "seq": f.seq, "line": f.line })
            })
            .collect();
        Ok(json!({ "found": found }))
    }

    /// Add what was recorded before there was an index, a batch at a time, so that the daemon
    /// answers meanwhile. On a thread of its own, which an ending daemon does not wait for.
    pub(super) fn backfill_search(self: &Arc<Self>) {
        let d = self.clone();
        std::thread::spawn(move || {
            loop {
                let more = d.store().search_backfill(BATCH);
                match more {
                    Ok(true) => std::thread::sleep(PAUSE),
                    Ok(false) => return,
                    Err(e) => return eprintln!("fleetosd: could not index the earlier work: {e}"),
                }
            }
        });
    }
}
