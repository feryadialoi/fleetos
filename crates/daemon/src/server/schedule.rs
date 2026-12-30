//! Schedules, DESIGN.md section 16.20: work that runs on a timetable, each schedule open about
//! what it runs, how, when and why.
//!
//! A run spawns a new worker named after the schedule, under the human, dispatches the prompt
//! with the check, and kills the worker when the task ends. Every due time is recorded: run,
//! missed (the daemon was not running then), skipped (the last run was still going) or error.
//! After a gap the latest due time runs once and the earlier ones are recorded as missed.
//!
//! An agent's schedule starts `proposed` and never runs until the human approves it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fleetos_proto::{AgentKind, ModelChoice, Tier};
use fleetos_store::Schedule;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Notify;

use super::control::{HUMAN, KillParams, name_part};
use super::trigger::{self, TriggerParams};
use super::{Daemon, RpcResult, params, store_err, to_value};
use crate::cron::Cron;
use crate::rpc::RpcError;

/// Longest the loop sleeps between looks at the clock. Tokio's timer runs on the monotonic
/// clock, which stops while the machine sleeps, so one long sleep would wake hours late after
/// a night with the lid closed; macOS reports waking only through IOKit, which this crate
/// cannot call without unsafe code. A look is a comparison of times, no store read unless due.
const MAX_SLEEP: Duration = Duration::from_secs(60);

/// A run that starts later than this after its due time says how late it is, and why.
const LATE: time::Duration = time::Duration::minutes(2);

/// Missed due times recorded one by one; more than that are counted in one more record.
const MISSED_KEPT: usize = 100;

/// Longest a command schedule's command runs before it is stopped.
const COMMAND_LIMIT: Duration = Duration::from_secs(60 * 60);

/// Runs of each schedule shown by `list` unless asked for more.
const RUNS_SHOWN: u32 = 5;

#[derive(Default)]
pub(super) struct SchedState {
    /// Wakes the loop: a schedule was added or changed.
    wake: Notify,
    /// The run each scheduled worker is doing: worker name to (schedule, run id).
    running: Mutex<HashMap<String, (String, i64)>>,
    /// Some schedule is on: the daemon must be up at its due times, so it does not idle-exit.
    any_on: AtomicBool,
    /// Workers of runs that had a request denied: told once, then quiet until the run ends.
    blocked: Mutex<std::collections::HashSet<String>>,
    /// Runs whose command failed and whose agent works on it: they end failed, whatever the
    /// agent's task does, since the command failed.
    fixing: Mutex<std::collections::HashSet<i64>>,
    /// When the last run of each schedule ended.
    ended: Mutex<HashMap<String, std::time::Instant>>,
    /// Held while an event's run is started, so that two ends at once do not start two.
    starting: Mutex<()>,
}

impl SchedState {
    fn running(&self) -> MutexGuard<'_, HashMap<String, (String, i64)>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What does the run of `schedule` that goes now, if one does.
    pub(super) fn goes(&self, schedule: &str) -> Option<String> {
        self.running().iter().find(|(_, (name, _))| name == schedule).map(|(worker, _)| worker.clone())
    }

    /// The run that `worker` did is over.
    fn over(&self, worker: &str) -> Option<(String, i64)> {
        let got = self.running().remove(worker)?;
        self.ended
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(got.0.clone(), std::time::Instant::now());
        Some(got)
    }

    pub(super) fn ended_at(&self, schedule: &str) -> Option<std::time::Instant> {
        self.ended.lock().unwrap_or_else(|p| p.into_inner()).get(schedule).copied()
    }

    /// The schedule whose run `worker` is doing, if it is doing one.
    pub(super) fn run_of(&self, worker: &str) -> Option<String> {
        self.running().get(worker).map(|(schedule, _)| schedule.clone())
    }

    /// Runs whose worker had a request denied, so the human was told once already.
    pub(super) fn blocked(&self) -> MutexGuard<'_, std::collections::HashSet<String>> {
        self.blocked.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether some schedule is on, as the loop last read the store.
    pub(super) fn any_on(&self) -> bool {
        self.any_on.load(Ordering::SeqCst)
    }
}

#[derive(Deserialize)]
pub(super) struct ScheduleParams {
    #[serde(rename = "as")]
    caller: String,
    /// add, list, approve, on, off, remove, run, mcp, cron
    op: String,
    name: Option<String>,
    cron: Option<String>,
    /// What starts a run, instead of a time (specs/triggers.md).
    on: Option<TriggerParams>,
    why: Option<String>,
    kind: Option<AgentKind>,
    cwd: Option<String>,
    tier: Option<Tier>,
    model: Option<String>,
    prompt: Option<String>,
    /// A shell command a run runs instead of an agent; with `on_fail`, an agent only when it
    /// fails.
    run: Option<String>,
    on_fail: Option<String>,
    /// A script a run runs as the human (DESIGN.md 16.34), instead of an agent or a command.
    script: Option<String>,
    check: Option<String>,
    permissions: Option<String>,
    /// `"all"`: a run's worker starts every MCP server of the user's own session, claude.ai
    /// connectors included; `"config"` (or none): only `[workers] mcp`. DESIGN.md 16.32.
    mcp: Option<String>,
    /// How many runs of each schedule `list` shows.
    runs: Option<u32>,
}

/// A schedule's `mcp`: `"all"`, the default, so a run has the user's own tools (specs/
/// worker-tools.md R-005), or `"config"` for a lean run with only `[workers] mcp`.
fn mcp_choice(mcp: Option<&str>) -> Result<&'static str, RpcError> {
    match mcp.map(str::trim) {
        None | Some("") | Some("all") => Ok("all"),
        Some("config") => Ok("config"),
        Some(other) => Err(RpcError::invalid_params(format!(
            "mcp {other:?}: all (every server of your own session, claude.ai connectors too) or config ([workers] mcp)"
        ))),
    }
}

fn need<'a>(v: &'a Option<String>, what: &str) -> Result<&'a str, RpcError> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("{what} is required")))
}

impl Daemon {
    pub(super) fn now(&self) -> OffsetDateTime {
        (self.clock)()
    }

    /// The permissions a run of `spec` gets: its own, else `[policy] default`, else worktree.
    /// A default of ask is no default for a run: nobody is there to answer, so every request
    /// would be denied (DESIGN.md section 16.30).
    pub(super) fn run_permissions(&self, spec: &Value) -> String {
        if let Some(own) = spec["permissions"].as_str().filter(|p| !p.is_empty()) {
            return own.to_owned();
        }
        match self.live.get().default {
            Some(p) if p != fleetos_proto::Permissions::Ask => p.as_str().to_owned(),
            _ => fleetos_proto::Permissions::Worktree.as_str().to_owned(),
        }
    }

    pub(super) fn schedule(self: &Arc<Self>, p: ScheduleParams) -> RpcResult {
        self.actor_of(&p.caller)?;
        match p.op.as_str() {
            "add" => self.schedule_add(p),
            "list" => self.schedule_list(p.runs.unwrap_or(RUNS_SHOWN)),
            "approve" | "on" | "off" | "remove" | "run" | "mcp" | "cron" => {
                let name = need(&p.name, "name")?.to_owned();
                let s = self
                    .store()
                    .schedule(&name)
                    .map_err(store_err)?
                    .ok_or_else(|| {
                        RpcError::app("unknown_schedule", format!("no schedule {name}"))
                    })?;
                let own_proposal =
                    p.op == "remove" && s.state == "proposed" && s.created_by == p.caller;
                if p.caller != HUMAN && !own_proposal {
                    return Err(RpcError::app(
                        "human_only",
                        format!(
                            "only the human may {} a schedule; agents propose them",
                            p.op
                        ),
                    ));
                }
                if p.op == "mcp" {
                    return self.schedule_mcp(s, p.mcp.as_deref());
                }
                if p.op == "cron" {
                    return self.schedule_cron(s, need(&p.cron, "cron")?);
                }
                self.schedule_change(&p.op, s)
            }
            other => Err(RpcError::invalid_params(format!(
                "op {other:?}: use add, list, approve, on, off, remove, run, mcp or cron"
            ))),
        }
    }

    fn schedule_add(self: &Arc<Self>, p: ScheduleParams) -> RpcResult {
        let name = name_part(need(&p.name, "name")?)?;
        let now = self.now();
        let line = if p.on.is_some() {
            if p.cron.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                return Err(RpcError::invalid_params("cron or on, not both"));
            }
            // It never comes due.
            String::new()
        } else {
            // Plain words are kept as the cron they stand for.
            let line = crate::cron::to_cron(need(&p.cron, "cron")?).map_err(RpcError::invalid_params)?;
            let cron = Cron::parse(&line).map_err(RpcError::invalid_params)?;
            if cron.next_after(now).is_none() {
                return Err(RpcError::invalid_params(format!(
                    "cron {line:?} never comes due"
                )));
            }
            line
        };
        let text = line.as_str();
        let why = need(&p.why, "why")?;
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let (run, on_fail, prompt) = (clean(&p.run), clean(&p.on_fail), clean(&p.prompt));
        let script = clean(&p.script);
        match [run.is_some(), prompt.is_some(), script.is_some()].iter().filter(|x| **x).count() {
            0 => {
                return Err(RpcError::invalid_params(
                    "prompt, run or script is required: what an agent does, a command to run, or a script",
                ));
            }
            1 => {}
            _ if run.is_some() && prompt.is_some() => {
                return Err(RpcError::invalid_params(
                    "prompt or run, not both: give the agent's prompt as on_fail to run it when the command fails",
                ));
            }
            _ => {
                return Err(RpcError::invalid_params(
                    "one of prompt, run or script: a script spawns the agents it needs itself",
                ));
            }
        }
        if let Some(code) = &script
            && code.len() > super::script::MAX_CODE_BYTES
        {
            return Err(RpcError::invalid_params(format!(
                "the script is {} bytes, over the {} a script may have",
                code.len(),
                super::script::MAX_CODE_BYTES
            )));
        }
        if on_fail.is_some() && run.is_none() {
            return Err(RpcError::invalid_params("on_fail goes with run"));
        }
        // An agent runs for a prompt, or for on_fail when the command fails.
        let agent = prompt.is_some() || on_fail.is_some();
        let kind = match (p.kind, agent) {
            (Some(k), _) => Some(k),
            (None, true) => return Err(RpcError::invalid_params("kind is required")),
            (None, false) => None,
        };
        let cwd = need(&p.cwd, "cwd")?;
        if !std::path::Path::new(cwd).is_dir() {
            return Err(RpcError::invalid_params(format!(
                "{cwd} is not a directory"
            )));
        }
        if script.is_some() && p.on.is_some() {
            return Err(RpcError::invalid_params("a script runs at a time: give an agent's prompt or a command with on"));
        }
        let on = p.on.as_ref().map(|t| trigger::trigger_for(t, cwd)).transpose()?;
        if run.is_some() && on.as_ref().is_some_and(|on| trigger::in_copy(&json!({ "on": on }))) {
            return Err(RpcError::invalid_params(
                "a command runs in the folder itself, and what GitHub tells of is on another branch: give an agent's prompt",
            ));
        }
        let choice = ModelChoice {
            tier: p.tier,
            model: p.model.clone(),
            effort: None,
        };
        if let Some(kind) = kind
            && self.cfg.model_for(kind, &choice).model.is_none()
        {
            return Err(RpcError::app(
                "no_model_for_tier",
                format!(
                    "no model for {kind} at that tier in [tiers.{kind}] of config.toml: pass model or map the tier"
                ),
            ));
        }
        if let Some(perm) = p.permissions.as_deref().filter(|p| !p.is_empty()) {
            perm.parse::<fleetos_proto::Permissions>()
                .map_err(|_| RpcError::invalid_params(format!(
                    "permissions {perm:?}: use worktree, auto, bypass or ask"
                )))?;
        }
        let spec = json!({
            "kind": kind, "cwd": cwd, "tier": p.tier, "model": p.model, "prompt": prompt,
            "run": run, "on_fail": on_fail, "script": script, "on": on,
            "check": p.check.as_deref().map(str::trim).filter(|c| !c.is_empty()),
            "permissions": p.permissions,
            "mcp": mcp_choice(p.mcp.as_deref())?,
        });
        let proposed = p.caller != HUMAN;
        let s = Schedule {
            name: name.clone(),
            cron: text.to_owned(),
            why: why.to_owned(),
            spec,
            state: if proposed { "proposed" } else { "on" }.to_owned(),
            created_by: p.caller.clone(),
            created_at: now,
            approved_at: None,
            handled_until: now,
        };
        self.store()
            .add_schedule(&s)
            .map_err(|e| RpcError::app("schedule_exists", e.to_string()))?;
        self.event(
            None,
            &format!("schedule.{name}"),
            if proposed {
                "schedule_proposed"
            } else {
                "schedule_added"
            },
            json!({ "by": p.caller, "cron": s.cron, "why": s.why,
                    "words": s.spec["on"].is_object().then(|| trigger::words(&s.spec["on"])) }),
        );
        self.schedules.wake.notify_one();
        self.view(&s, RUNS_SHOWN)
    }

    /// Which MCP servers the runs of `s` start from now on: `all` or `config`.
    fn schedule_mcp(self: &Arc<Self>, s: Schedule, mcp: Option<&str>) -> RpcResult {
        let mut spec = s.spec.clone();
        spec["mcp"] = json!(mcp_choice(mcp)?);
        self.store().set_schedule_spec(&s.name, &spec).map_err(store_err)?;
        self.event(
            None,
            &format!("schedule.{}", s.name),
            "schedule_mcp",
            json!({ "by": HUMAN, "mcp": spec["mcp"] }),
        );
        let now_s = self.store().schedule(&s.name).map_err(store_err)?;
        match now_s {
            Some(s) => self.view(&s, RUNS_SHOWN),
            None => to_value(json!({ "removed": s.name })),
        }
    }

    /// Run `s` at other times from now on: plain words or cron (specs/web-console.md R-008).
    fn schedule_cron(self: &Arc<Self>, s: Schedule, cron: &str) -> RpcResult {
        if s.spec["on"].is_object() {
            return Err(RpcError::invalid_params(format!("{} starts {}, not at a time", s.name, trigger::words(&s.spec["on"]))));
        }
        let now = self.now();
        let line = crate::cron::to_cron(cron).map_err(RpcError::invalid_params)?;
        let parsed = Cron::parse(&line).map_err(RpcError::invalid_params)?;
        if parsed.next_after(now).is_none() {
            return Err(RpcError::invalid_params(format!("cron {line:?} never comes due")));
        }
        self.store()
            .set_schedule_cron(&s.name, &line, now)
            .map_err(store_err)?;
        self.event(
            None,
            &format!("schedule.{}", s.name),
            "schedule_cron",
            json!({ "by": HUMAN, "cron": line, "words": parsed.describe() }),
        );
        self.schedules.wake.notify_one();
        let now_s = self.store().schedule(&s.name).map_err(store_err)?;
        match now_s {
            Some(s) => self.view(&s, RUNS_SHOWN),
            None => to_value(json!({ "removed": s.name })),
        }
    }

    fn schedule_change(self: &Arc<Self>, op: &str, s: Schedule) -> RpcResult {
        let now = self.now();
        let set = |state: &str, approved: Option<OffsetDateTime>| -> Result<(), RpcError> {
            // Turned on now: the time it was off or waiting is not counted as missed.
            self.store()
                .set_schedule_state(&s.name, state, approved, now)
                .map(|_| ())
                .map_err(store_err)
        };
        match op {
            "approve" if s.state != "proposed" => {
                return Err(RpcError::app(
                    "not_proposed",
                    format!("{} is {}, not proposed", s.name, s.state),
                ));
            }
            "approve" => set("on", Some(now))?,
            "on" if s.state == "proposed" => {
                return Err(RpcError::app(
                    "proposed",
                    format!("{} is proposed: approve it", s.name),
                ));
            }
            "on" => set("on", None)?,
            "off" => set("off", None)?,
            "remove" => {
                self.store().remove_schedule(&s.name).map_err(store_err)?;
            }
            // "run": now, whatever its state, as the human asked.
            _ => {
                let run = self.start_run(&s, now, Some("started by hand"));
                return to_value(json!({ "schedule": s.name, "run": run }));
            }
        }
        let kind = match op {
            "approve" => "schedule_approved",
            "remove" => "schedule_removed",
            "on" => "schedule_on",
            _ => "schedule_off",
        };
        self.event(
            None,
            &format!("schedule.{}", s.name),
            kind,
            json!({ "by": HUMAN }),
        );
        self.schedules.wake.notify_one();
        // Read first: a guard in the match would hold the store while view locks it again.
        let now_s = self.store().schedule(&s.name).map_err(store_err)?;
        match now_s {
            Some(s) => self.view(&s, RUNS_SHOWN),
            None => to_value(json!({ "removed": s.name })),
        }
    }

    fn schedule_list(self: &Arc<Self>, runs: u32) -> RpcResult {
        let all = self.store().schedules().map_err(store_err)?;
        let views = all
            .iter()
            .map(|s| self.view(s, runs))
            .collect::<Result<Vec<_>, _>>()?;
        to_value(views)
    }

    /// One run, and what its task did: the result, the check, how long it took, its tokens and
    /// tool calls. The task's whole report and events are `result` and `watch` on `task`.
    fn run_view(&self, r: &fleetos_store::ScheduleRun) -> RpcResult {
        let mut v = to_value(r)?;
        let Some(id) = r.task.as_deref().and_then(|t| t.parse::<uuid::Uuid>().ok()) else {
            return Ok(v);
        };
        let store = self.store();
        let Some(task) = store.task(id).map_err(store_err)? else {
            return Ok(v);
        };
        let events = store.events(id, 0, 2000).map_err(store_err)?;
        let tools = events.iter().filter(|e| e.kind == "tool").count();
        let blocked: Vec<Value> = events
            .iter()
            .filter(|e| e.kind == "approval_blocked")
            .map(|e| json!({ "tool": e.data["tool"], "detail": e.data["detail"] }))
            .collect();
        let check = events.iter().rev().find(|e| e.kind == "check").map(|e| {
            json!({ "passed": e.data["passed"], "code": e.data["code"] })
        });
        let tokens = task.usage.as_ref().map(|u| {
            ["input_tokens", "output_tokens", "cached_tokens"]
                .iter()
                .filter_map(|k| u[k].as_u64())
                .sum::<u64>()
        });
        let finished = !matches!(
            task.state.as_str(),
            "queued" | "running" | "awaiting_approval" | "checking"
        );
        let fields = v.as_object_mut().expect("a run is an object");
        fields.insert("task_state".into(), json!(task.state));
        fields.insert("result".into(), json!(task.result));
        fields.insert("tools".into(), json!(tools));
        fields.insert("blocked".into(), json!(blocked));
        fields.insert("check".into(), json!(check));
        fields.insert("tokens".into(), json!(tokens));
        if finished {
            let took = (task.updated_at - task.created_at).whole_seconds().max(0);
            fields.insert("took_s".into(), json!(took));
        }
        Ok(v)
    }

    /// One schedule as `list` shows it: what, how, when, why, by whom, and its last runs.
    fn view(&self, s: &Schedule, runs: u32) -> RpcResult {
        let now = self.now();
        let cron = Cron::parse(&s.cron).ok();
        let mut next = Vec::new();
        if s.state == "on"
            && let Some(c) = &cron
        {
            let mut t = now;
            while next.len() < 3 {
                match c.next_after(t) {
                    Some(n) => {
                        next.push(n);
                        t = n;
                    }
                    None => break,
                }
            }
        }
        let spec = &s.spec;
        let mut on = spec["on"].clone();
        if let Some(repo) = spec["on"]["repo"].as_str() {
            // Whether GitHub tells anybody about it yet.
            on["connected"] = json!(self.store().hook(&repo.to_lowercase()).map_err(store_err)?.is_some());
        }
        // Its own statement: the store's lock ends here, and run_view takes it again.
        let runs = self.store().runs(&s.name, runs).map_err(store_err)?;
        let runs: Vec<Value> = runs
            .iter()
            .map(|r| self.run_view(r))
            .collect::<Result<_, _>>()?;
        // The model a run gets today: the tier's mapping can change in config.toml.
        let model = serde_json::from_value::<AgentKind>(spec["kind"].clone())
            .ok()
            .and_then(|kind| {
                let choice = ModelChoice {
                    tier: serde_json::from_value(spec["tier"].clone()).ok().flatten(),
                    model: spec["model"].as_str().map(str::to_owned),
                    effort: None,
                };
                self.cfg.model_for(kind, &choice).model
            });
        let zone = now
            .offset()
            .format(time::macros::format_description!(
                "[offset_hour sign:mandatory]:[offset_minute]"
            ))
            .unwrap_or_default();
        to_value(json!({
            "name": s.name,
            "state": s.state,
            "what": {
                "kind": spec["kind"], "tier": spec["tier"], "model": model,
                "cwd": spec["cwd"], "prompt": spec["prompt"],
                "run": spec["run"], "on_fail": spec["on_fail"], "script": spec["script"],
            },
            "how": {
                "spawns": if spec["script"].is_string() {
                    "the script runs as you; the workers it spawns are headless, are denied every approval, and are stopped when it ends"
                } else if spec["run"].is_string() {
                    if spec["on_fail"].is_string() {
                        "no agent: the command runs; a new worker only when it fails"
                    } else {
                        "no agent: the command runs, and its pass or fail is kept"
                    }
                } else {
                    "a new worker for each run, ended when its task ends"
                },
                "worker_name": format!("{}.{}", spec["kind"].as_str().unwrap_or("?"), s.name),
                "permissions": self.run_permissions(spec),
                "check": spec["check"],
                "mcp": if spec["mcp"] == "all" {
                    "all of your own session's, claude.ai connectors too"
                } else {
                    "only [workers] mcp of config.toml (fleetos schedule mcp <name> all gives it every one)"
                },
                "approvals": "none: nobody watches a run, so a request its permissions do not allow is denied and the run goes on without it",
            },
            "when": {
                "cron": s.cron,
                "words": if spec["on"].is_object() { Some(trigger::words(&spec["on"])) } else { cron.as_ref().map(Cron::describe) },
                "on": on,
                "zone": zone,
                "next": next.iter().map(|t| fmt(*t)).collect::<Vec<_>>(),
            },
            "why": s.why,
            "by": s.created_by,
            "created_at": fmt(s.created_at),
            "approved_at": s.approved_at.map(fmt),
            "runs": runs,
        }))
    }

    /// On start: runs the last daemon left going are lost, their workers stopped. Then the loop.
    pub(super) fn start_schedules(self: &Arc<Self>) {
        let left = self.store().running_runs().unwrap_or_default();
        for r in left {
            let note = "fleetosd ended during the run";
            if let Err(e) = self.store().set_run(r.id, "lost", None, None, Some(note)) {
                eprintln!(
                    "fleetosd: could not mark run {} of {} lost: {e}",
                    r.id, r.schedule
                );
            }
            if let Some(worker) = r.worker {
                let _ = self.kill_worker(KillParams::by_human(&worker));
            }
        }
        let all = self.store().schedules().unwrap_or_default();
        for s in all {
            self.start_waiting(&s.name);
        }
        let d = self.clone();
        tokio::spawn(async move { d.schedule_loop().await });
    }

    async fn schedule_loop(self: Arc<Self>) {
        loop {
            let woken = self.schedules.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let now = self.now();
            let wait = match self.run_due(now) {
                Some(next) => Duration::try_from(next - now)
                    .unwrap_or_default()
                    .min(MAX_SLEEP),
                None => MAX_SLEEP,
            };
            tokio::select! {
                _ = &mut woken => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Start what is due by `now`, record what was missed. Returns the next due time.
    fn run_due(self: &Arc<Self>, now: OffsetDateTime) -> Option<OffsetDateTime> {
        let schedules = match self.store().schedules() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("fleetosd: could not read schedules: {e}");
                return None;
            }
        };
        self.watch_triggers(&schedules);
        let on = schedules.iter().any(|s| s.state == "on");
        if self.schedules.any_on.swap(on, Ordering::SeqCst) != on {
            // The idle timer counts schedules: let it look again.
            self.activity_ended();
        }
        let mut soonest: Option<OffsetDateTime> = None;
        for s in schedules.iter().filter(|s| s.state == "on") {
            let Ok(cron) = Cron::parse(&s.cron) else {
                continue;
            };
            let mut due = Vec::new();
            let mut more = 0usize;
            let mut t = s.handled_until.to_offset(now.offset());
            while let Some(n) = cron.next_after(t).filter(|n| *n <= now) {
                if due.len() > MISSED_KEPT {
                    due.remove(0);
                    more += 1;
                }
                due.push(n);
                t = n;
            }
            if let Some(&last) = due.last() {
                let missed = &due[..due.len() - 1];
                if more > 0 {
                    let note = format!("{more} due times before this were missed too");
                    let _ = self
                        .store()
                        .add_run(&s.name, missed[0], None, "missed", Some(&note));
                }
                for &m in missed {
                    let note = format!(
                        "fleetosd was not running at {} (stopped, or the machine slept); the run due at {} ran instead",
                        fmt(m),
                        fmt(last)
                    );
                    let _ = self
                        .store()
                        .add_run(&s.name, m, None, "missed", Some(&note));
                }
                if !missed.is_empty() {
                    let count = missed.len() + more;
                    self.tell_human(
                        &s.name,
                        "missed",
                        &format!("{count} due times passed while fleetosd was not running; the latest runs now"),
                    );
                }
                let late = now - last;
                let note = (late > LATE).then(|| {
                    format!(
                        "started {} min late: fleetosd was not running at the due time",
                        late.whole_minutes()
                    )
                });
                self.start_run(s, last, note.as_deref());
                if let Err(e) = self.store().set_handled_until(&s.name, last) {
                    eprintln!("fleetosd: could not move schedule {} on: {e}", s.name);
                }
            }
            if let Some(n) = cron.next_after(now) {
                soonest = Some(soonest.map_or(n, |s| s.min(n)));
            }
        }
        soonest
    }

    /// Spawn and dispatch one run. Returns the run as recorded.
    fn start_run(self: &Arc<Self>, s: &Schedule, due: OffsetDateTime, note: Option<&str>) -> Value {
        let now = self.now();
        if let Some(worker) = self.schedules.goes(&s.name) {
            let why = if worker.starts_with("command:") {
                "the last run's command was still going".to_owned()
            } else if worker.starts_with("script:") {
                "the last run's script was still going".to_owned()
            } else {
                format!("the last run, on {worker}, was still going")
            };
            let id = self
                .store()
                .add_run(&s.name, due, None, "skipped", Some(&why));
            return json!({ "id": id.ok(), "outcome": "skipped", "note": why });
        }
        let id = match self
            .store()
            .add_run(&s.name, due, Some(now), "starting", note)
        {
            Ok(id) => id,
            Err(e) => return json!({ "outcome": "error", "note": e.to_string() }),
        };
        self.go_run(s, id, due, note, None)
    }

    /// Start the oldest event of `name` that waits, unless a run goes (specs/triggers.md R-005).
    /// Called whenever a run ended. Off the caller's thread: git may fetch the branch.
    pub(super) fn start_waiting(self: &Arc<Self>, name: &str) {
        let (d, name) = (self.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || d.start_waiting_now(&name));
    }

    fn start_waiting_now(self: &Arc<Self>, name: &str) {
        let _one = self.schedules.starting.lock().unwrap_or_else(|p| p.into_inner());
        let mut told = false;
        loop {
            if self.schedules.goes(name).is_some() {
                return;
            }
            let waiting = self.store().waiting_run(name).unwrap_or_default();
            let schedule = self.store().schedule(name).unwrap_or_default();
            let Some(run) = waiting else { return };
            let skip = |why: &str| self.store().set_run(run.id, "skipped", None, None, Some(why));
            let Some(s) = schedule.filter(|s| s.state == "on") else {
                let _ = skip("it was turned off before this ran");
                continue;
            };
            let now = self.now();
            let lately = self.store().runs_since(name, now - time::Duration::hours(1)).unwrap_or(0);
            if lately >= trigger::MOST_AN_HOUR {
                let why = format!("{lately} runs started within the hour, the most one trigger may start");
                let _ = skip(&why);
                if !told {
                    self.tell_human(name, "skipped", &why);
                    told = true;
                }
                continue;
            }
            if self.store().start_waiting_run(run.id, now).is_err() {
                return;
            }
            // One that could not start leaves room for the next.
            self.go_run(&s, run.id, run.due_at, None, run.event.as_ref());
        }
    }

    /// Do run `id`: its command, script or agent, told what started it.
    fn go_run(
        self: &Arc<Self>,
        s: &Schedule,
        id: i64,
        due: OffsetDateTime,
        note: Option<&str>,
        event: Option<&Value>,
    ) -> Value {
        if let Some(command) = s.spec["run"].as_str().filter(|c| !c.trim().is_empty()) {
            self.schedules
                .running()
                .insert(command_key(&s.name), (s.name.clone(), id));
            let _ = self.store().set_run(id, "running", None, None, None);
            let shown = json!({ "id": id, "outcome": "running", "command": command, "note": note });
            let d = self.clone();
            let (s, command, event) = (s.clone(), command.to_owned(), event.cloned());
            tokio::spawn(async move { d.command_run(s, id, due, command, event).await });
            return shown;
        }
        if let Some(code) = s.spec["script"].as_str().filter(|c| !c.trim().is_empty()) {
            self.schedules
                .running()
                .insert(script_key(&s.name), (s.name.clone(), id));
            let permissions = self.run_permissions(&s.spec);
            return match self.start_scheduled_script(&s.name, id, code, permissions) {
                Ok(run) => {
                    let _ = self.store().run_began(id, None, &run);
                    json!({ "id": id, "outcome": "running", "script": run, "note": note })
                }
                Err(e) => {
                    self.schedules.running().remove(&script_key(&s.name));
                    self.run_failed(id, None, &format!("could not start the script: {}", e.message))
                }
            };
        }
        let prompt = s.spec["prompt"].as_str().unwrap_or_default().to_owned();
        self.start_agent(s, id, due, &prompt, note, event)
    }

    /// A scheduled script ended (DESIGN.md 16.34): record how, keep what it returned or why
    /// it failed, and tell the human when it did not end done.
    pub(super) fn scheduled_script_ended(&self, schedule: &str, id: i64, state: &str, said: &str) {
        self.schedules.over(&script_key(schedule));
        let outcome = match state {
            "done" | "cancelled" => state,
            _ => "failed",
        };
        if let Err(e) = self.store().set_run_output(id, said) {
            eprintln!("fleetosd: could not keep the output of run {id}: {e}");
        }
        if let Err(e) = self.store().set_run(id, outcome, None, None, None) {
            eprintln!("fleetosd: could not record the end of run {id}: {e}");
        }
        if outcome != "done" {
            self.tell_human(schedule, outcome, said.lines().next().unwrap_or_default());
        }
    }

    /// Spawn a worker for run `id` and give it `prompt` with the schedule's check.
    fn start_agent(
        self: &Arc<Self>,
        s: &Schedule,
        id: i64,
        due: OffsetDateTime,
        prompt: &str,
        note: Option<&str>,
        event: Option<&Value>,
    ) -> Value {
        let spec = &s.spec;
        let prompt = &match event {
            Some(e) => format!("{prompt}\n\n{}", trigger::told(e)),
            None => prompt.to_owned(),
        };
        let base = match self.base_for(spec, event) {
            Ok(b) => b,
            Err(e) => return self.run_failed(id, None, &e),
        };
        let spawn = json!({
            "as": HUMAN, "kind": spec["kind"], "cwd": spec["cwd"], "tier": spec["tier"],
            "model": spec["model"], "permissions": self.run_permissions(spec), "name": s.name,
            // Headless: a run's own TUI could wait on a dialog nobody sees.
            "interactive": false,
            "mcp": spec["mcp"],
            "worktree": trigger::in_copy(spec), "base": base,
        });
        let worker = match params(spawn).and_then(|p| self.spawn_worker(p)) {
            Ok(v) => v["name"].as_str().unwrap_or_default().to_owned(),
            Err(e) => return self.run_failed(id, None, &format!("could not spawn: {}", e.message)),
        };
        let dispatch = json!({
            "as": HUMAN, "worker": worker, "prompt": prompt, "check": spec["check"],
        });
        // Known as a run before its task starts, so its first request is already unattended.
        self.schedules
            .running()
            .insert(worker.clone(), (s.name.clone(), id));
        let task = match params(dispatch).and_then(|p| self.dispatch_task(p)) {
            Ok(v) => v["task"].as_str().unwrap_or_default().to_owned(),
            Err(e) => {
                self.schedules.running().remove(&worker);
                let _ = self.kill_worker(KillParams::by_human(&worker));
                return self.run_failed(
                    id,
                    Some(&worker),
                    &format!("could not dispatch: {}", e.message),
                );
            }
        };
        if let Err(e) = self.store().run_began(id, Some(&worker), &task) {
            eprintln!("fleetosd: could not record run {id} of {}: {e}", s.name);
        }
        let task_id = task.parse().ok();
        self.event(
            task_id,
            &worker,
            "scheduled",
            json!({ "schedule": s.name, "due": fmt(due), "cron": s.cron, "why": s.why, "note": note }),
        );
        json!({ "id": id, "outcome": "running", "worker": worker, "task": task, "note": note })
    }

    /// Run a command schedule's command in its cwd: no model, no tokens. Its summary is kept on
    /// the run; when it fails and the schedule has `on_fail`, an agent gets that prompt with
    /// the summary (DESIGN.md section 16.30).
    async fn command_run(
        self: Arc<Self>,
        s: Schedule,
        id: i64,
        due: OffsetDateTime,
        command: String,
        event: Option<Value>,
    ) {
        let cwd = s.spec["cwd"].as_str().unwrap_or(".").to_owned();
        self.event(
            None,
            &format!("schedule.{}", s.name),
            "schedule_command",
            json!({ "schedule": s.name, "command": command, "cwd": cwd }),
        );
        let started = std::time::Instant::now();
        let run = tokio::process::Command::new("sh")
            .args(["-c", &format!("{command} 2>&1")])
            .current_dir(&cwd)
            // What started it, for a command that needs to know.
            .env("FLEETOS_EVENT", event.as_ref().map(Value::to_string).unwrap_or_default())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let (code, text, limit) = match tokio::time::timeout(COMMAND_LIMIT, run).await {
            Ok(Ok(out)) => (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                false,
            ),
            Ok(Err(e)) => (None, format!("could not run sh: {e}"), false),
            Err(_) => (None, String::new(), true),
        };
        let secs = started.elapsed().as_secs_f64();
        let dir = self.home.join("runs");
        let log = dir.join(format!("{}-{id}.log", s.name));
        let kept = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&log, &text));
        let log_text = match kept {
            Ok(()) => log.display().to_string(),
            Err(e) => format!("(not kept: {e})"),
        };
        let mut summary = crate::summary::summary(&command, code, secs, &text, 20, 10, &log_text);
        if limit {
            summary.insert_str(0, &format!("stopped after {} min\n", COMMAND_LIMIT.as_secs() / 60));
        }
        if let Err(e) = self.store().set_run_output(id, &summary) {
            eprintln!("fleetosd: could not keep the output of run {id}: {e}");
        }
        self.schedules.over(&command_key(&s.name));
        let passed = code == Some(0) && !limit;
        let on_fail = s.spec["on_fail"].as_str().filter(|p| !p.trim().is_empty());
        match (passed, on_fail) {
            (true, _) => {
                let _ = self.store().set_run(id, "done", None, None, None);
            }
            (false, Some(prompt)) => {
                let prompt = format!(
                    "{prompt}\n\nThe scheduled command failed. What it printed, in short:\n{summary}"
                );
                let note = "the command failed: an agent looks into it";
                let _ = self.store().set_run(id, "starting", None, None, Some(note));
                self.schedules
                    .fixing
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id);
                self.start_agent(&s, id, due, &prompt, Some(note), event.as_ref());
            }
            (false, None) => {
                let _ = self.store().set_run(id, "failed", None, None, None);
                self.tell_human(&s.name, "failed", summary.lines().next().unwrap_or_default());
            }
        }
        self.start_waiting(&s.name);
    }

    /// Tell the human a run went wrong: the `[notify]` command when there is one, else a
    /// desktop notification on macOS. A run that passed says nothing.
    pub(super) fn tell_human(&self, schedule: &str, outcome: &str, line: &str) {
        let text = format!("{schedule}: {outcome}. {line}");
        if !self.cfg.notify.command.is_empty() {
            self.notify_human(json!({
                "kind": "schedule_run", "schedule": schedule, "outcome": outcome, "text": text,
            }));
            return;
        }
        if cfg!(target_os = "macos") {
            let quote = |t: &str| t.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!(
                "display notification \"{}\" with title \"FleetOS\"",
                quote(&text)
            );
            let _ = tokio::process::Command::new("osascript")
                .args(["-e", &script])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(false)
                .spawn();
        }
    }

    fn run_failed(&self, id: i64, worker: Option<&str>, why: &str) -> Value {
        let _ = self.store().set_run(id, "error", worker, None, Some(why));
        json!({ "id": id, "outcome": "error", "note": why })
    }

    /// A task ended on `worker`: when it was a scheduled run, record how and end the worker.
    pub(super) fn scheduled_task_ended(self: &Arc<Self>, worker: &str, state: &str) {
        let Some((schedule, id)) = self.schedules.over(worker) else {
            return;
        };
        let fixing = self
            .schedules
            .fixing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        // A command that failed fails the run; the agent's report says what it found.
        let (outcome, note) = if fixing {
            let note = format!("the command failed; {worker} looked into it ({state})");
            ("failed", Some(note))
        } else {
            (state, None)
        };
        if let Err(e) = self.store().set_run(id, outcome, None, None, note.as_deref()) {
            eprintln!("fleetosd: could not record the end of run {id}: {e}");
        }
        let told = self.schedules.blocked().remove(worker);
        if (outcome != "done" && !told) || fixing {
            let line = format!("fleetos console shows what {worker} did");
            self.tell_human(&schedule, outcome, &line);
        }
        // Kept up for `schedule_keep_s` first, so a person can still attach, read or give it a
        // follow-up (specs/schedule-keep.md); after the caller is done with the worker's slot.
        let keep = std::time::Duration::from_secs(self.cfg.workers.schedule_keep_s);
        let d = self.clone();
        let worker = worker.to_owned();
        self.start_waiting(&schedule);
        let its = self.store().schedule(&schedule).ok().flatten();
        let copy = its.filter(|s| trigger::in_copy(&s.spec)).and_then(|_| self.copy_of(&worker));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(keep).await;
                match d.worker_idle(&worker) {
                    // Busy with a follow-up: another full keep from now.
                    Some(false) => continue,
                    Some(true) => {
                        let _ = d.kill_worker(KillParams::by_human(&worker));
                    }
                    None => {}
                }
                if let Some(copy) = copy {
                    let _ = tokio::task::spawn_blocking(move || trigger::tidy_copy(&copy)).await;
                }
                return;
            }
        });
    }

    /// A scheduled worker is killed before its task ended.
    pub(super) fn scheduled_worker_killed(self: &Arc<Self>, worker: &str, by: &str) {
        let Some((schedule, id)) = self.schedules.over(worker) else {
            return;
        };
        self.schedules.blocked().remove(worker);
        self.schedules
            .fixing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        let note = format!("killed by {by} before its task ended");
        let _ = self.store().set_run(id, "killed", None, None, Some(&note));
        self.start_waiting(&schedule);
    }

    fn actor_of(&self, caller: &str) -> Result<(), RpcError> {
        if caller == HUMAN {
            return Ok(());
        }
        if caller.contains('@') {
            return Err(RpcError::app(
                "human_only",
                "schedules are made on their own machine",
            ));
        }
        self.check_local_caller(caller)
    }
}

/// The `running` key of a command run, which has no worker: never a worker's name.
fn command_key(schedule: &str) -> String {
    format!("command:{schedule}")
}

/// The `running` key of a script run.
fn script_key(schedule: &str) -> String {
    format!("script:{schedule}")
}

/// A time as the CLI and MCP show it: RFC 3339 in the daemon's zone.
fn fmt(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}
