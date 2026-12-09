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
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fleetos_proto::{AgentKind, ModelChoice, Tier};
use fleetos_store::Schedule;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Notify;

use super::control::{HUMAN, KillParams, name_part};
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

/// Runs of each schedule shown by `list` unless asked for more.
const RUNS_SHOWN: u32 = 5;

#[derive(Default)]
pub(super) struct SchedState {
    /// Wakes the loop: a schedule was added or changed.
    wake: Notify,
    /// The run each scheduled worker is doing: worker name to (schedule, run id).
    running: Mutex<HashMap<String, (String, i64)>>,
}

impl SchedState {
    fn running(&self) -> MutexGuard<'_, HashMap<String, (String, i64)>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[derive(Deserialize)]
pub(super) struct ScheduleParams {
    #[serde(rename = "as")]
    caller: String,
    /// add, list, approve, on, off, remove, run
    op: String,
    name: Option<String>,
    cron: Option<String>,
    why: Option<String>,
    kind: Option<AgentKind>,
    cwd: Option<String>,
    tier: Option<Tier>,
    model: Option<String>,
    prompt: Option<String>,
    check: Option<String>,
    permissions: Option<String>,
    /// How many runs of each schedule `list` shows.
    runs: Option<u32>,
}

fn need<'a>(v: &'a Option<String>, what: &str) -> Result<&'a str, RpcError> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("{what} is required")))
}

impl Daemon {
    fn now(&self) -> OffsetDateTime {
        (self.clock)()
    }

    pub(super) fn schedule(self: &Arc<Self>, p: ScheduleParams) -> RpcResult {
        self.actor_of(&p.caller)?;
        match p.op.as_str() {
            "add" => self.schedule_add(p),
            "list" => self.schedule_list(p.runs.unwrap_or(RUNS_SHOWN)),
            "approve" | "on" | "off" | "remove" | "run" => {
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
                self.schedule_change(&p.op, s)
            }
            other => Err(RpcError::invalid_params(format!(
                "op {other:?}: use add, list, approve, on, off, remove or run"
            ))),
        }
    }

    fn schedule_add(self: &Arc<Self>, p: ScheduleParams) -> RpcResult {
        let name = name_part(need(&p.name, "name")?)?;
        // Plain words are kept as the cron they stand for.
        let line = crate::cron::to_cron(need(&p.cron, "cron")?).map_err(RpcError::invalid_params)?;
        let text = line.as_str();
        let cron = Cron::parse(text).map_err(RpcError::invalid_params)?;
        let now = self.now();
        if cron.next_after(now).is_none() {
            return Err(RpcError::invalid_params(format!(
                "cron {text:?} never comes due"
            )));
        }
        let why = need(&p.why, "why")?;
        let prompt = need(&p.prompt, "prompt")?;
        let kind = p
            .kind
            .ok_or_else(|| RpcError::invalid_params("kind is required"))?;
        let cwd = need(&p.cwd, "cwd")?;
        if !std::path::Path::new(cwd).is_dir() {
            return Err(RpcError::invalid_params(format!(
                "{cwd} is not a directory"
            )));
        }
        let choice = ModelChoice {
            tier: p.tier,
            model: p.model.clone(),
        };
        if self.cfg.model_for(kind, &choice).model.is_none() {
            return Err(RpcError::app(
                "no_model_for_tier",
                format!(
                    "no model for {kind} at that tier in [tiers.{kind}] of config.toml: pass model or map the tier"
                ),
            ));
        }
        let spec = json!({
            "kind": kind, "cwd": cwd, "tier": p.tier, "model": p.model, "prompt": prompt,
            "check": p.check.as_deref().map(str::trim).filter(|c| !c.is_empty()),
            "permissions": p.permissions,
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
            json!({ "by": p.caller, "cron": s.cron, "why": s.why }),
        );
        self.schedules.wake.notify_one();
        self.view(&s, RUNS_SHOWN)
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
            },
            "how": {
                "spawns": "a new worker for each run, ended when its task ends",
                "worker_name": format!("{}.{}", spec["kind"].as_str().unwrap_or("?"), s.name),
                "permissions": spec["permissions"].as_str().map_or_else(
                    || self.live.get().default.unwrap_or_default().as_str().to_owned(),
                    str::to_owned,
                ),
                "check": spec["check"],
                "approvals": "you (fleetos console, fleetos approve)",
            },
            "when": {
                "cron": s.cron,
                "words": cron.as_ref().map(Cron::describe),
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
        let going = self
            .schedules
            .running()
            .iter()
            .find(|(_, (name, _))| *name == s.name)
            .map(|(worker, _)| worker.clone());
        if let Some(worker) = going {
            let why = format!("the last run, on {worker}, was still going");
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
        let spec = &s.spec;
        let spawn = json!({
            "as": HUMAN, "kind": spec["kind"], "cwd": spec["cwd"], "tier": spec["tier"],
            "model": spec["model"], "permissions": spec["permissions"], "name": s.name,
        });
        let worker = match params(spawn).and_then(|p| self.spawn_worker(p)) {
            Ok(v) => v["name"].as_str().unwrap_or_default().to_owned(),
            Err(e) => return self.run_failed(id, None, &format!("could not spawn: {}", e.message)),
        };
        let dispatch = json!({
            "as": HUMAN, "worker": worker, "prompt": spec["prompt"], "check": spec["check"],
        });
        let task = match params(dispatch).and_then(|p| self.dispatch_task(p)) {
            Ok(v) => v["task"].as_str().unwrap_or_default().to_owned(),
            Err(e) => {
                let _ = self.kill_worker(KillParams::by_human(&worker));
                return self.run_failed(
                    id,
                    Some(&worker),
                    &format!("could not dispatch: {}", e.message),
                );
            }
        };
        self.schedules
            .running()
            .insert(worker.clone(), (s.name.clone(), id));
        if let Err(e) = self
            .store()
            .set_run(id, "running", Some(&worker), Some(&task), None)
        {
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

    fn run_failed(&self, id: i64, worker: Option<&str>, why: &str) -> Value {
        let _ = self.store().set_run(id, "error", worker, None, Some(why));
        json!({ "id": id, "outcome": "error", "note": why })
    }

    /// A task ended on `worker`: when it was a scheduled run, record how and end the worker.
    pub(super) fn scheduled_task_ended(self: &Arc<Self>, worker: &str, state: &str) {
        let Some((_, id)) = self.schedules.running().remove(worker) else {
            return;
        };
        if let Err(e) = self.store().set_run(id, state, None, None, None) {
            eprintln!("fleetosd: could not record the end of run {id}: {e}");
        }
        // After the caller is done with the worker's slot.
        let d = self.clone();
        let worker = worker.to_owned();
        tokio::spawn(async move {
            let _ = d.kill_worker(KillParams::by_human(&worker));
        });
    }

    /// A scheduled worker is killed before its task ended.
    pub(super) fn scheduled_worker_killed(&self, worker: &str, by: &str) {
        let Some((_, id)) = self.schedules.running().remove(worker) else {
            return;
        };
        let note = format!("killed by {by} before its task ended");
        let _ = self.store().set_run(id, "killed", None, None, Some(&note));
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

/// A time as the CLI and MCP show it: RFC 3339 in the daemon's zone.
fn fmt(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}
