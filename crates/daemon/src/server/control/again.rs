//! A worker that goes on in a new process with the session it has: with another model, or from
//! another point of its conversation (specs/conversation.md R-004, specs/rewind.md). Every CLI
//! can start a session again, so this works the same for each of them. And a session that ended
//! in the person's own terminal, continued here as a worker (R-006).

use super::*;
use crate::server::owner::human_only;

/// What a worker is started again with, once it is idle.
#[derive(Debug, Clone)]
pub(in crate::server) struct Again {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The session it goes on with; none is the one it has, and an empty one a new session.
    pub session: Option<String>,
}

#[derive(Deserialize)]
pub(in crate::server) struct ModelParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    model: String,
    #[serde(default)]
    effort: Option<String>,
}

#[derive(Deserialize)]
pub(in crate::server) struct ResumeParams {
    #[serde(rename = "as")]
    caller: String,
    kind: AgentKind,
    cwd: String,
    session: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// A session id goes into a command line: letters, digits and the marks ids have.
fn session_id(id: &str) -> Result<&str, RpcError> {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if id.is_empty() || id.len() > 200 || id.starts_with(['-', '.']) || !id.chars().all(fits) {
        return Err(RpcError::invalid_params("session: not the id of a session"));
    }
    Ok(id)
}

/// `effort` when `kind` takes one beside its model.
pub(super) fn effort_of(kind: AgentKind, effort: Option<String>) -> Result<Option<String>, RpcError> {
    let effort = effort.filter(|e| !e.trim().is_empty());
    if effort.is_some() && crate::models::efforts(kind).is_empty() {
        let form = kind.agent().variant_id.as_deref();
        let instead = form.map(|f| format!("; put the variant in the model id ({f})")).unwrap_or_default();
        return Err(RpcError::invalid_params(format!("effort: {kind} takes no effort of its own{instead}")));
    }
    Ok(effort)
}

impl Daemon {
    /// Run `worker` with another model from its next turn on.
    pub(in crate::server) fn change_model(self: &Arc<Self>, p: ModelParams) -> RpcResult {
        human_only(&p.caller)?;
        let model = p.model.trim().to_owned();
        if model.is_empty() || model.starts_with('-') {
            return Err(RpcError::invalid_params("model: name one"));
        }
        let kind = {
            let workers = self.workers();
            let w = workers
                .get(&p.worker)
                .filter(|w| w.info.state != "exited")
                .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {}", p.worker)))?;
            w.info.kind
        };
        let effort = effort_of(kind, p.effort)?;
        let now = self.go_again(&p.worker, Again { model: Some(model.clone()), effort: effort.clone(), session: None })?;
        self.event(None, &p.worker, "model_changed", json!({ "model": model, "effort": effort, "by": p.caller }));
        if now {
            self.start_next(&p.worker);
        }
        Ok(json!({ "ok": true, "now": now }))
    }

    /// Have `worker` start again with `again` when it is idle next. Whether that is now; then the
    /// caller calls `start_next`.
    pub(in crate::server) fn go_again(&self, worker: &str, again: Again) -> Result<bool, RpcError> {
        let mut workers = self.workers();
        let w = workers
            .get_mut(worker)
            .filter(|w| w.info.state != "exited" && !w.stopping)
            .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {worker}")))?;
        w.again = Some(again);
        Ok(w.ready && w.info.state == "idle")
    }

    /// End the process of an idle worker that is to start again. Its exit starts the next one.
    /// Whether it does.
    pub(super) fn ends_to_go_again(&self, worker: &str) -> bool {
        let mut workers = self.workers();
        let Some(w) = workers.get_mut(worker) else { return false };
        if w.again.is_none() || w.stopping {
            return false;
        }
        let Some(kill) = w.kill.take() else { return false };
        w.ready = false;
        w.info.state = "starting";
        let _ = kill.send(());
        true
    }

    /// The process of `worker` has ended: start the one that takes its place, when there is to be
    /// one. That is what it was ended for, or the one it had when the new one does not start.
    /// Why it cannot, when it cannot.
    pub(super) fn went_again(self: &Arc<Self>, worker: &str, stderr: &str) -> Result<bool, String> {
        let (again, back, had) = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(worker).filter(|w| !w.stopping) else { return Ok(false) };
            let back = w.former.is_some() && !w.ready;
            let Some(again) = (if back { w.former.take() } else { w.again.take().filter(|_| w.kill.is_none()) }) else {
                return Ok(false);
            };
            let had = Again { model: w.info.model.clone(), effort: w.info.effort.clone(), session: w.info.session.clone() };
            (again, back, had)
        };
        let rows = self.store().workers().map_err(|e| e.to_string())?;
        let mut row = rows.into_iter().find(|r| r.name == worker).ok_or("it is no longer known")?;
        row.model.clone_from(&again.model);
        row.effort.clone_from(&again.effort);
        if again.session.is_some() {
            row.session = again.session.filter(|s| !s.is_empty());
        }
        self.store().insert_worker(&row).map_err(|e| e.to_string())?;
        let choice = ModelChoice { tier: None, model: row.model.clone(), effort: row.effort.clone() };
        let (queue, walls, usage) = match self.workers().get_mut(worker) {
            Some(w) => (std::mem::take(&mut w.queue), std::mem::take(&mut w.walls), w.info.usage.clone()),
            None => return Ok(false),
        };
        let started = self.launch_worker(&row, resumable(&row), choice);
        if let Some(w) = self.workers().get_mut(worker) {
            // Kept also when it did not start: its tasks fail with it then.
            w.info.queued = queue.len();
            w.queue = queue;
            w.walls = walls;
            w.info.usage = usage;
            w.former = (!back && started.is_ok()).then_some(had);
        }
        started.map_err(|e| e.message)?;
        if back {
            let last = stderr.trim().lines().last().unwrap_or("").trim();
            let why = if last.is_empty() { String::new() } else { format!(": {last}") };
            let text = format!("It did not start that way, so it goes on as it was{why}");
            self.event(None, worker, "went_back", json!({ "text": text }));
        }
        Ok(true)
    }

    /// Continue here, as a worker, a session the person had in their own terminal.
    pub(in crate::server) fn resume_session(self: &Arc<Self>, p: ResumeParams) -> RpcResult {
        human_only(&p.caller)?;
        let session = session_id(p.session.trim())?.to_owned();
        if !std::path::Path::new(&p.cwd).is_dir() {
            return Err(RpcError::invalid_params(format!("{} is not a directory", p.cwd)));
        }
        if let Some(open) = self.open_with(&session)? {
            return Err(RpcError::app("session_open", open));
        }
        if p.kind == AgentKind::Claude && !claude_transcript_exists(&session) {
            return Err(RpcError::app("unknown_session", "Claude Code has no conversation with this id on this computer"));
        }
        let choice = ModelChoice { tier: None, model: p.model.filter(|m| !m.trim().is_empty()), effort: None };
        let named = p.name.as_deref().map(name_part).transpose()?;
        let mode = Mode { permissions: self.live.get().default.unwrap_or_default(), hold: true };
        let under = Under::Supervisor(p.caller);
        to_value(self.start_worker(p.kind, p.cwd, choice, under, false, None, mode, named, None, true, Some(session), Vec::new())?)
    }

    /// Who has `session` open now, in a sentence: two programs that write one session spoil it.
    pub(in crate::server) fn open_with(&self, session: &str) -> Result<Option<String>, RpcError> {
        let worker = self
            .workers()
            .iter()
            .find(|(_, w)| w.info.state != "exited" && w.info.session.as_deref() == Some(session))
            .map(|(name, _)| name.clone());
        if let Some(name) = worker {
            return Ok(Some(format!("It goes on here already, as {name}.")));
        }
        let live = self.store().endpoints(None, None).map_err(store_err)?;
        // After a restart of fleetosd a session tells its id with its next turn. Until then it may
        // be the last one its name had; Claude Code says it itself.
        let last = |e: &fleetos_store::Endpoint| match self.nudges.about(&e.name).session {
            Some(id) => Ok(id == session),
            None if e.kind == AgentKind::Claude => Ok(false),
            None => self.store().last_own_session(&e.name).map(|id| id.as_deref() == Some(session)),
        };
        let mut told = false;
        for e in live.iter().filter(|e| e.live) {
            told |= last(e).map_err(store_err)?;
        }
        let open = told
            || live.iter().any(|e| e.live && e.session.as_deref() == Some(session))
            || self.held_with(session)
            || crate::server::sessions::claude_has_open(session);
        Ok(open.then(|| "It is still open in its terminal. Close it there first: two programs that write one session spoil it.".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_id_is_no_option_and_no_path() {
        for good in ["0198c0de-1111-7abc-8def-000000000001", "ses_4f2a", "thread.7"] {
            assert!(session_id(good).is_ok(), "{good}");
        }
        for bad in ["", "-p", "--resume", "../x", "a b", "a/b", ".x", "a;b"] {
            assert!(session_id(bad).is_err(), "{bad}");
        }
    }
}
