//! A spawn with options of the agent's own program (specs/agent-args.md R-005) answers only
//! once the program took them: one it does not know ends it as it starts, and then the spawn
//! fails with what the program said and no worker stays behind.

use super::*;

/// How long a program has to end over its options. One that is still starting then is answered
/// for as any other worker.
const START_WAIT: Duration = Duration::from_secs(20);

impl Daemon {
    pub(in crate::server) async fn spawn_started(self: &Arc<Self>, p: SpawnParams) -> RpcResult {
        let out = self.spawn_worker(p)?;
        if out["args"].is_null() {
            return Ok(out);
        }
        let name = out["name"].as_str().unwrap_or_default().to_owned();
        let deadline = Instant::now() + START_WAIT;
        let said = loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let workers = self.workers();
                let Some(w) = workers.get(&name) else { return Ok(out) };
                // Its end is recorded once the name is given back.
                if w.info.state == "exited" && !workers.reserved.contains_key(&name) {
                    match &w.ended {
                        Some(said) => break said.clone(),
                        None => return Ok(out),
                    }
                }
                if w.ready {
                    return Ok(out);
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(out);
            }
        };
        self.workers().slots.remove(&name);
        if let Err(e) = self.store().delete_worker(&name) {
            eprintln!("fleetosd: could not forget {name}: {e}");
        }
        // The copy is at <repository>/.fleetos/worktrees/<name>.
        if let Some(root) = out["worktree"].as_str().and_then(|w| std::path::Path::new(w).ancestors().nth(3)) {
            remove_worktree(&root.display().to_string(), &name);
        }
        let args: Vec<&str> = out["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let said = said.trim();
        Err(RpcError::app(
            "spawn_failed",
            format!(
                "{} ended as it started with the options {args:?}, and no worker was kept. It said: {}",
                out["kind"].as_str().unwrap_or("the program"),
                if said.is_empty() { "nothing" } else { said },
            ),
        ))
    }
}
