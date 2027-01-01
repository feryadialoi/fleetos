//! Warm answerers, DESIGN.md section 16.9: a woken agent that stays up between asks.
//!
//! An ask to an agent with no live session starts a headless CLI, and the next ask a few
//! seconds later paid that cold start again. For a kind that can keep today's behaviour as a
//! persistent process (see [`warm_kind`]), the wake runs in a worker driver instead (one
//! [`Command`] in, [`Event`] out), and the process is kept for `[wake] warm_s` seconds after its
//! last turn, so the next ask to that endpoint is one more prompt to a running process.
//!
//! One actor task per endpoint owns the process and takes that endpoint's asks from a queue,
//! so they run one at a time, in the order they were sent. What stays as it was:
//!
//! - Permissions. The headless turn denies every tool call that needs approval; here every
//!   approval request is answered `deny`, except for the fleetos tools.
//! - `max_concurrent_wakes` counts a warm process only while it runs a turn.
//! - `answered_by_wake` and the hop limit: the ask is in `waking` for the turn, and every send
//!   the endpoint makes during it carries the ask's hops plus one.
//! - A failure of the warm process falls back to the one-shot headless turn for that ask.
//!
//! The process is in its own process group, like a worker. It ends after `warm_s` idle seconds,
//! with the daemon, or after its turn when more warm processes are up than
//! `max_concurrent_wakes`.

use fleetos_workers::{Command, Event, Outcome, Spec};
use tokio::sync::mpsc;

use super::*;
use crate::config::TierModel;

/// Kinds that can answer from a persistent process with the permissions of the headless turn.
///
/// - claude: `-p` denies what needs approval; with `--permission-prompt-tool stdio` the same
///   requests come here and are denied. Checked against the real CLI.
/// - codex: the app-server driver starts its thread with `sandbox: workspace-write` and
///   approval policy `untrusted`, where the headless turn is `-s read-only`. Denying approvals
///   is not the same as a read-only sandbox, so it stays one-shot.
/// - agy: ACP. Every tool call that needs approval comes here as `session/request_permission`
///   and is denied, but the fleetos tools, as the headless turn's `--settings` allow rule does.
///   Its fleetos server, from the session or from the user's agy config, gets the endpoint and
///   hops from the process environment as well (fleetos_workers::spawn_answerer).
/// - opencode: ACP, but it runs tools by its own permission config without asking, which is
///   not shown to equal `opencode run`. One-shot.
/// - pi: `pi --mode rpc` gets no endpoint name or hops for its fleetos server (the headless turn
///   passes them in the process env), so `answered_by_wake` and the hop limit would not hold.
pub(super) fn warm_kind(kind: AgentKind) -> bool {
    kind.agent().warm
}

/// Cancel the running turn and wait (10 s at most) for it to end. Returns whether it ended, so
/// the process can take the next ask.
async fn cancel_turn(handle: &mut fleetos_workers::Handle) -> bool {
    if handle.commands.send(Command::Cancel).is_err() {
        return false;
    }
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(until, handle.events.recv()).await {
            Ok(Some(Event::TurnEnded { .. })) => return true,
            Ok(Some(Event::Exited { .. }) | None) | Err(_) => return false,
            Ok(Some(_)) => {}
        }
    }
}

/// Whether an approval request is for a fleetos tool, by the names the CLIs use: claude
/// `mcp__fleetos__fleetos_ask`, agy `mcp_fleetos_fleetos_ask`.
fn is_fleetos_tool(tool: &str) -> bool {
    tool.contains("mcp__fleetos__") || tool.contains("mcp_fleetos_")
}

/// One ask for a warm endpoint. Dropping the guard takes it out of `waking`.
pub(super) struct Job {
    ask: Envelope,
    guard: WakeGuard,
}

#[derive(Default)]
pub(super) struct WarmState {
    /// Endpoint -> the queue of its actor. An entry means asks to it go to that queue.
    actors: Mutex<HashMap<String, mpsc::UnboundedSender<Job>>>,
    /// Endpoint -> the hops its sends carry, while it answers an ask.
    hops: Mutex<HashMap<String, u8>>,
    /// Endpoint -> the process group of its running process, ended when the daemon stops.
    groups: Mutex<HashMap<String, u32>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl WarmState {
    /// Whether a warm answerer holds this endpoint.
    pub(super) fn has(&self, endpoint: &str) -> bool {
        lock(&self.actors).contains_key(endpoint)
    }

    /// The least hops a send from `endpoint` carries now: one more than the ask it answers.
    pub(super) fn hops(&self, endpoint: &str) -> u8 {
        lock(&self.hops).get(endpoint).copied().unwrap_or(0)
    }

    /// End every warm process group: the daemon is stopping, and the drivers that would end
    /// them go with its runtime.
    pub(super) fn stop_all(&self) {
        let groups: Vec<u32> = lock(&self.groups).drain().map(|(_, g)| g).collect();
        for g in groups {
            #[cfg(unix)]
            fleetos_workers::reap_group(g, Duration::from_secs(2));
            #[cfg(not(unix))]
            let _ = g;
        }
    }
}

/// The running process and what it was started with.
struct Proc {
    handle: fleetos_workers::Handle,
    model: TierModel,
}

impl Proc {
    fn stop(self, warm: &WarmState, endpoint: &str) {
        lock(&warm.groups).remove(endpoint);
        // The driver cancels, then ends the whole process group.
        let _ = self.handle.kill.send(());
    }
}

enum Failed {
    /// The wall clock ran out: not retried, the one-shot turn would only take as long again.
    TimedOut(String),
    /// Anything else: the one-shot turn answers this ask.
    Warm(String),
    /// The ask's deadline passed and its turn was cancelled; `clean`: the turn ended, so the
    /// process stays warm for the next ask.
    Expired { clean: bool },
}

impl Daemon {
    /// Whether wakes of `kind` are kept warm on this daemon.
    pub(super) fn keeps_warm(&self, kind: AgentKind) -> bool {
        // Without its fleetos server the process never holds the endpoint live, so the next ask
        // to the bare kind would not find it.
        // One without a command for one turn has no other way to answer.
        !kind.agent().one_shot || (self.cfg.wake.warm_s > 0 && warm_kind(kind) && self.cfg.wake.attaches(kind))
    }

    /// The wake job for an endpoint a warm answerer already holds.
    pub(super) fn warm_job(&self, store: &Store, name: &str) -> Result<WakeJob, RpcError> {
        let ep = store.endpoint(name).map_err(store_err)?.ok_or_else(|| {
            RpcError::app("unknown_endpoint", format!("no endpoint named {name}"))
        })?;
        Ok(WakeJob {
            endpoint: ep.name,
            kind: ep.kind,
            cwd: ep.cwd.unwrap_or_default(),
            resume: ep.session,
            new_session: None,
        })
    }

    /// Queue `ask` for the endpoint's actor, starting one if none runs. Called in the order
    /// the asks were stored, which is the order they are answered in.
    pub(super) fn warm_enqueue(self: &Arc<Self>, job: WakeJob, ask: Envelope, guard: WakeGuard) {
        let mut actors = lock(&self.warm.actors);
        let mut queued = Job { ask, guard };
        if let Some(tx) = actors.get(&job.endpoint) {
            match tx.send(queued) {
                Ok(()) => return,
                // Its actor is gone (it cannot be while listed, short of a panic): start over.
                Err(mpsc::error::SendError(back)) => queued = back,
            }
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(queued);
        actors.insert(job.endpoint.clone(), tx);
        drop(actors);
        tokio::spawn(self.clone().warm_actor(job, rx));
    }

    /// Answer one endpoint's asks in order, keeping its process between them.
    async fn warm_actor(self: Arc<Self>, mut job: WakeJob, mut rx: mpsc::UnboundedReceiver<Job>) {
        let idle = Duration::from_secs(self.cfg.wake.warm_s);
        let most = usize::from(self.cfg.limits.max_concurrent_wakes.max(1));
        let mut proc: Option<Proc> = None;
        loop {
            // With no process there is nothing to keep warm: take what is queued, or leave.
            let wait = if proc.is_some() { idle } else { Duration::ZERO };
            let next = match tokio::time::timeout(wait, rx.recv()).await {
                Ok(next) => next,
                Err(_) => {
                    if let Some(p) = proc.take() {
                        eprintln!("fleetosd: warm {} idle, stopping it", job.endpoint);
                        p.stop(&self.warm, &job.endpoint);
                    }
                    // Idle now, not when its fleetos server's connection closes: until then a
                    // send would find it live, out of the warm path, and nobody would answer.
                    // Asks sent before this still come to this queue.
                    if let Err(e) =
                        self.store()
                            .set_live(&job.endpoint, false, OffsetDateTime::now_utc())
                    {
                        eprintln!("fleetosd: could not mark {} idle: {e}", job.endpoint);
                    }
                    // Leave under the lock `warm_enqueue` sends under, so no ask is lost.
                    let mut actors = lock(&self.warm.actors);
                    let last = rx.try_recv().ok();
                    if last.is_none() {
                        actors.remove(&job.endpoint);
                    }
                    last
                }
            };
            let Some(Job { ask, guard }) = next else {
                break;
            };
            let outcome = self.warm_turn(&mut job, &mut proc, &ask).await;
            self.wake_ended(ask.id, outcome.as_ref().err().map(String::as_str));
            self.finish_wake(&job, &ask, outcome);
            drop(guard);
            // A burst of asks to a bare kind starts one process each; keep only so many.
            if lock(&self.warm.actors).len() > most
                && let Some(p) = proc.take()
            {
                p.stop(&self.warm, &job.endpoint);
            }
        }
        if let Some(p) = proc {
            p.stop(&self.warm, &job.endpoint);
        }
    }

    /// One ask: a turn of the warm process, or the one-shot headless turn when that fails.
    async fn warm_turn(
        self: &Arc<Self>,
        job: &mut WakeJob,
        proc: &mut Option<Proc>,
        ask: &Envelope,
    ) -> Result<adapters::Outcome, String> {
        // Counted in max_concurrent_wakes for the turn only, not while the process idles.
        let _slot = self.wake_slots.acquire().await.map_err(|e| e.to_string())?;
        // Its deadline passed while it was queued here: nothing to answer.
        if self.ask_ended(ask.id) {
            return Err(format!("{} while it was queued", exchange::DEADLINE_PASSED));
        }
        self.wake_started(ask.id);
        self.store()
            .mark_read(ask.id, OffsetDateTime::now_utc())
            .map_err(|e| e.to_string())?;
        self.receipt(ask, Some(fleetos_proto::AskState::Read), None);
        let hops = ask.hops.saturating_add(1);
        lock(&self.warm.hops).insert(job.endpoint.clone(), hops);
        let tried = self.warm_try(job, proc, ask).await;
        let outcome = match tried {
            Ok(out) => Ok(out),
            Err(failed) => {
                // A turn cancelled cleanly at its deadline leaves the process warm.
                if !matches!(failed, Failed::Expired { clean: true })
                    && let Some(p) = proc.take()
                {
                    p.stop(&self.warm, &job.endpoint);
                }
                match failed {
                    Failed::Expired { .. } => Err(exchange::DEADLINE_PASSED.into()),
                    Failed::TimedOut(msg) => Err(msg),
                    Failed::Warm(why) if !job.kind.agent().one_shot => Err(why),
                    Failed::Warm(why) => {
                        eprintln!(
                            "fleetosd: warm {} failed ({why}); answering with a one-shot turn",
                            job.endpoint
                        );
                        self.one_shot(job, ask).await
                    }
                }
            }
        };
        lock(&self.warm.hops).remove(&job.endpoint);
        outcome
    }

    async fn warm_try(
        &self,
        job: &mut WakeJob,
        proc: &mut Option<Proc>,
        ask: &Envelope,
    ) -> Result<adapters::Outcome, Failed> {
        let model = self.cfg.model_for(job.kind, &ask.model);
        // Another tier or model than the process runs: start it again, on the same session.
        if proc.as_ref().is_some_and(|p| p.model != model)
            && let Some(p) = proc.take()
        {
            p.stop(&self.warm, &job.endpoint);
        }
        let p = match proc {
            Some(p) => p,
            None => {
                // The same tools a worker has by default: every MCP server of the user's own
                // session (specs/worker-tools.md).
                let var = |name: &str| std::env::var_os(name);
                let user_mcp = user_mcp::all(
                    &user_mcp::Env { var: &var },
                    job.kind,
                    std::path::Path::new(&job.cwd),
                    self.cfg.workers.mcp_allow,
                )
                .map(|(plan, _missing)| plan)
                .unwrap_or_default();
                let spec = Spec {
                    mcp_all: true,
                    args: Vec::new(),
                    user_mcp,
                    name: job.endpoint.clone(),
                    kind: job.kind,
                    program: self.cfg.program(job.kind),
                    cwd: job.cwd.clone().into(),
                    model: model.model.clone(),
                    effort: model.effort.clone(),
                    resume: job.resume.clone(),
                    env: self.env_for(job.kind),
                    bypass: false,
                    mcp: Some(fleetos_workers::Mcp {
                        exe: self.exe.clone(),
                        env: vec![
                            ("FLEETOS_HOME".into(), self.home.display().to_string()),
                            ("FLEETOS_ENDPOINT".into(), job.endpoint.clone()),
                            // The floor for any answer; each turn's sends carry that ask's
                            // hops (WarmState::hops), so a later ask with fewer is not overcounted.
                            ("FLEETOS_HOPS".into(), "1".into()),
                        ],
                    }),
                };
                eprintln!(
                    "fleetosd: waking {} warm ({} model={} resume={})",
                    job.endpoint,
                    job.kind,
                    model.model.as_deref().unwrap_or("default"),
                    job.resume.as_deref().unwrap_or("-"),
                );
                let handle = fleetos_workers::spawn_answerer(&spec)
                    .map_err(|e| Failed::Warm(format!("cannot start {}: {e}", spec.program)))?;
                if let Some(g) = handle.pgid {
                    lock(&self.warm.groups).insert(job.endpoint.clone(), g);
                }
                proc.insert(Proc {
                    handle,
                    model: model.clone(),
                })
            }
        };
        p.handle
            .commands
            .send(Command::Prompt(wake_prompt(ask)))
            .map_err(|_| Failed::Warm("the process is gone".into()))?;
        let wall = Duration::from_secs(u64::from(self.live.get().limits.wake_wall_s));
        let deadline = Instant::now() + wall;
        loop {
            let next = tokio::select! {
                next = tokio::time::timeout_at(deadline, p.handle.events.recv()) => next,
                _ = self.expired.of(ask.id) => {
                    return Err(Failed::Expired { clean: cancel_turn(&mut p.handle).await });
                }
            };
            let ev = match next {
                Err(_) => {
                    return Err(Failed::TimedOut(format!(
                        "timed out after {}s",
                        wall.as_secs()
                    )));
                }
                Ok(None) => return Err(Failed::Warm("the process is gone".into())),
                Ok(Some(ev)) => ev,
            };
            match ev {
                Event::Ready {
                    session: Some(s), ..
                } => {
                    if let Err(e) = self.store().set_session(&job.endpoint, &s) {
                        eprintln!("fleetosd: could not save session for {}: {e}", job.endpoint);
                    }
                    job.resume = Some(s);
                }
                // As the headless turn: nothing that needs approval runs, but the fleetos tools.
                Event::Tool { name, detail, .. } => {
                    let doing = if detail.is_empty() {
                        name
                    } else {
                        format!("{name}: {detail}")
                    };
                    self.answering.touch(ask.id, Some(doing));
                }
                Event::ApprovalNeeded { request, tool, .. } => {
                    self.answering.touch(ask.id, None);
                    let allow = is_fleetos_tool(&tool);
                    let note = (!allow).then(|| {
                        "denied: a woken agent answers without tools that need approval".to_owned()
                    });
                    let _ = p.handle.commands.send(Command::Answer {
                        request,
                        allow,
                        note,
                    });
                }
                Event::TurnEnded {
                    outcome: Outcome::Done,
                    text,
                    usage,
                } if !text.trim().is_empty() => {
                    // As a headless wake's: the turn's tokens count in fleetos stats.
                    let usage = usage.map(|u| adapters::Usage {
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        cached_tokens: u.cached_tokens,
                        cost_usd: u.cost_usd,
                        model: None,
                    });
                    self.wake_usage(ask.id, model.model.as_deref(), usage);
                    return Ok(adapters::Outcome {
                        text: text.trim().to_owned(),
                        session: job.resume.clone(),
                    });
                }
                Event::TurnEnded { outcome, text, .. } => {
                    return Err(Failed::Warm(format!("the turn ended {outcome:?}: {text}")));
                }
                Event::Exited { code, stderr } => {
                    let tail: String = stderr
                        .trim()
                        .chars()
                        .rev()
                        .take(400)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    return Err(Failed::Warm(format!("exited with {code:?}: {tail}")));
                }
                _ => self.answering.touch(ask.id, None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_fleetos_tools_pass_a_warm_answerers_approvals() {
        assert!(is_fleetos_tool("mcp__fleetos__fleetos_ask"));
        assert!(is_fleetos_tool("Run mcp_fleetos_fleetos_whoami"));
        for other in [
            "Bash",
            "Write",
            "mcp__github__create_issue",
            "fleetos",
            "Run mcp_other_tool",
        ] {
            assert!(!is_fleetos_tool(other), "{other}");
        }
    }

    #[test]
    fn only_kinds_that_keep_the_headless_permissions_are_kept_warm() {
        let warm: Vec<AgentKind> = AgentKind::ALL
            .into_iter()
            .filter(|k| warm_kind(*k))
            .collect();
        assert_eq!(warm, [AgentKind::Claude, AgentKind::Agy]);
    }
}
