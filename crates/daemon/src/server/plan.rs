//! Plans (specs/plans.md): one goal split into steps that agents work on, some at the same
//! time. An agent proposes the steps, the person changes and starts them, and in a git
//! repository each step works in a copy of its own that is merged into the plan's one branch.
//!
//! What a step's end means is recorded at once; what takes time (git, spawning) runs after it,
//! one thing at a time, in `plan_advance`.

use std::collections::HashSet;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};

use fleetos_proto::{AgentKind, ModelChoice, Tier};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::control::{HUMAN, KillParams, create_worktree, name_part, repo_root, worktree_free};
use super::{Daemon, RpcResult, params, result, store_err, to_value};
use crate::rpc::RpcError;

/// Most steps of a plan, and steps of one that work at once.
const MOST_STEPS: usize = 12;
const AT_ONCE: usize = 3;
/// How often a step's agent is asked to settle a conflict before the step has failed.
const SETTLE_TRIES: u32 = 2;
/// Characters of a step's report that the steps after it are told, and that are kept.
const REPORT_TOLD: usize = 3000;
/// Finished plans `list` gives.
const FINISHED_SHOWN: usize = 20;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Step {
    id: String,
    title: String,
    prompt: String,
    /// Ids of the steps it waits for.
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    check: Option<String>,
    /// Its own agent; the plan's without it.
    #[serde(default)]
    kind: Option<AgentKind>,
    #[serde(default)]
    tier: Option<Tier>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// waiting, working, merging, done, failed, stopped or skipped.
    #[serde(default)]
    state: String,
    #[serde(default)]
    worker: Option<String>,
    #[serde(default)]
    task: Option<String>,
    /// Its own copy, while it has one.
    #[serde(default)]
    copy: Option<String>,
    /// The merge commit that brought it into the plan's branch.
    #[serde(default)]
    commit: Option<String>,
    /// Why it failed.
    #[serde(default)]
    note: Option<String>,
    /// What its agent said at the end.
    #[serde(default)]
    report: Option<String>,
    #[serde(default)]
    settled: u32,
    #[serde(default)]
    started: Option<i64>,
    #[serde(default)]
    ended: Option<i64>,
}

impl Step {
    fn is(&self, state: &str) -> bool {
        self.state == state
    }

    /// The steps after it may start.
    fn over(&self) -> bool {
        self.is("done") || self.is("skipped")
    }

    fn end(&mut self, state: &str, note: Option<String>) {
        state.clone_into(&mut self.state);
        self.note = note;
        self.ended = Some(now_ms());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Plan {
    id: Uuid,
    name: String,
    goal: String,
    cwd: String,
    kind: AgentKind,
    #[serde(default)]
    tier: Option<Tier>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// planning, failed, ready, running, stuck, stopped or done.
    state: String,
    /// Why planning failed.
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    steps: Vec<Step>,
    /// The agent that plans, while it does, and the repository whose copy it works in.
    #[serde(default)]
    planner: Option<String>,
    #[serde(default)]
    planner_task: Option<String>,
    #[serde(default)]
    planner_copy: Option<(String, String)>,
    /// It was told once already that its steps cannot work.
    #[serde(default)]
    corrected: bool,
    /// The repository, with the commit, branch and copy of the plan, once started in one.
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    copy: Option<String>,
    /// Files with changes that are not committed when it was planned: agents do not see them.
    #[serde(default)]
    left_out: usize,
    created_at: i64,
    #[serde(default)]
    started: Option<i64>,
    #[serde(default)]
    ended: Option<i64>,
}

impl Plan {
    fn step(&mut self, id: &str) -> Result<&mut Step, RpcError> {
        self.steps
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| RpcError::app("unknown_step", format!("no step {id}")))
    }

    fn going(&self) -> bool {
        matches!(self.state.as_str(), "planning" | "running")
    }

    /// The next step that can start: every step it waits for is over.
    fn next(&self) -> Option<&Step> {
        let over: HashSet<&str> =
            self.steps.iter().filter(|s| s.over()).map(|s| s.id.as_str()).collect();
        self.steps
            .iter()
            .find(|s| s.is("waiting") && s.after.iter().all(|a| over.contains(a.as_str())))
    }
}

#[derive(Default)]
pub(super) struct PlanState {
    all: Mutex<Vec<Plan>>,
    /// Held while git and spawns run for a plan: one thing at a time.
    work: Mutex<()>,
}

impl PlanState {
    fn all(&self) -> MutexGuard<'_, Vec<Plan>> {
        self.all.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A plan is being made or runs: the daemon stays up for it.
    pub(super) fn any_going(&self) -> bool {
        self.all().iter().any(Plan::going)
    }
}

#[derive(Deserialize)]
pub(super) struct PlanParams {
    #[serde(rename = "as")]
    caller: String,
    /// add, list, revise, change, start, stop, go_on, retry, skip, remove or changes
    op: String,
    plan: Option<Uuid>,
    goal: Option<String>,
    cwd: Option<String>,
    kind: Option<AgentKind>,
    tier: Option<Tier>,
    model: Option<String>,
    effort: Option<String>,
    /// What to change, in words: about the plan (revise) or a step (retry).
    text: Option<String>,
    step: Option<String>,
    steps: Option<Vec<Step>>,
}

/// What the planning agent answers with.
#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    name: String,
    steps: Vec<AnswerStep>,
}

#[derive(Deserialize)]
struct AnswerStep {
    id: Value,
    title: String,
    prompt: String,
    #[serde(default)]
    after: Vec<Value>,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    tier: Option<String>,
}

const SHAPE: &str = r#"{"name": "two or three words", "steps": [{"id": "1", "title": "what it does, in at most 8 words", "prompt": "the whole work for its agent", "after": ["ids of the steps it needs"], "check": "a shell command that must pass, or null", "tier": "fast, standard or deep"}]}"#;

fn now_ms() -> i64 {
    fleetos_store::unix_ms(time::OffsetDateTime::now_utc())
}

fn clean(v: Option<String>) -> Option<String> {
    v.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

fn cut(text: &str, most: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= most {
        return text.to_owned();
    }
    text.chars().take(most).collect::<String>() + " (cut)"
}

/// Why these steps cannot work, if they cannot.
fn flaw(steps: &[Step]) -> Option<String> {
    if steps.is_empty() {
        return Some("a plan needs at least one step".into());
    }
    if steps.len() > MOST_STEPS {
        return Some(format!("{} steps are more than the {MOST_STEPS} a plan may have", steps.len()));
    }
    let mut ids = HashSet::new();
    for s in steps {
        if s.id.is_empty() || !ids.insert(s.id.as_str()) {
            return Some(format!("two steps have the id {:?}", s.id));
        }
        if s.title.is_empty() || s.prompt.is_empty() {
            return Some(format!("step {} needs a title and what to do", s.id));
        }
    }
    for s in steps {
        if let Some(a) = s.after.iter().find(|a| !ids.contains(a.as_str())) {
            return Some(format!("{:?} waits for step {a}, which does not exist", s.title));
        }
    }
    // Take away what can start until nothing is left; what stays waits for itself.
    let mut over: HashSet<&str> = HashSet::new();
    loop {
        let before = over.len();
        for s in steps {
            if s.after.iter().all(|a| over.contains(a.as_str())) {
                over.insert(&s.id);
            }
        }
        if over.len() == steps.len() {
            return None;
        }
        if over.len() == before {
            let stuck: Vec<String> = steps
                .iter()
                .filter(|s| !over.contains(s.id.as_str()))
                .map(|s| format!("{:?}", s.title))
                .collect();
            return Some(format!("these steps wait for each other: {}", stuck.join(", ")));
        }
    }
}

/// git without anything the repository could make it run: no hooks, no signing, no file watcher.
fn git(at: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false", "-C", at])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_EDITOR", "true")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
    if out.status.success() {
        return Ok(text(&out.stdout));
    }
    let (err, said) = (text(&out.stderr), text(&out.stdout));
    Err(if err.is_empty() { said } else { err })
}

/// Take away a copy FleetOS made and its branch, whatever is in them: a plan's, whose work is
/// merged, or a planning agent's, which is thrown away.
fn drop_copy(root: &str, worker: &str) {
    let (path, branch) = super::control::worktree_place(root, worker);
    let path = path.display().to_string();
    if let Err(e) = git(root, &["worktree", "remove", "--force", &path]) {
        eprintln!("fleetosd: could not remove the copy {path}: {e}");
    }
    if let Err(e) = git(root, &["branch", "-D", &branch]) {
        eprintln!("fleetosd: could not remove the branch {branch}: {e}");
    }
}

impl Daemon {
    fn plan_of(&self, id: Uuid) -> Result<Plan, RpcError> {
        self.plans
            .all()
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or_else(|| RpcError::app("unknown_plan", format!("no plan {id}")))
    }

    /// Change a plan, keep it and tell the pages.
    fn with_plan<R>(
        self: &Arc<Self>,
        id: Uuid,
        change: impl FnOnce(&mut Plan) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let (out, plan) = {
            let mut all = self.plans.all();
            let plan = all
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| RpcError::app("unknown_plan", format!("no plan {id}")))?;
            let mut next = plan.clone();
            let out = change(&mut next)?;
            *plan = next.clone();
            // Stored under the lock, so that a later change is not overwritten by this one.
            self.keep_plan(&next);
            (out, next)
        };
        self.event(
            None,
            &format!("plan.{}", plan.name),
            "plan",
            json!({ "plan": plan.id, "state": plan.state,
                    "done": plan.steps.iter().filter(|s| s.over()).count(), "steps": plan.steps.len() }),
        );
        self.activity_ended();
        Ok(out)
    }

    fn keep_plan(&self, plan: &Plan) {
        let at = time::OffsetDateTime::from_unix_timestamp(plan.created_at / 1000)
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let kept = to_value(plan)
            .and_then(|v| self.store().put_plan(&plan.id.to_string(), &v, at).map_err(store_err));
        if let Err(e) = kept {
            eprintln!("fleetosd: could not keep plan {}: {}", plan.name, e.message);
        }
    }

    /// On start: the plans as they were. What a restart cut off is said, not hidden (R-013).
    pub(super) fn restore_plans(self: &Arc<Self>) {
        const CUT: &str = "FleetOS restarted while it worked.";
        let mut plans: Vec<Plan> = match self.store().plans() {
            Ok(all) => all.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect(),
            Err(e) => {
                eprintln!("fleetosd: could not read plans: {e}");
                return;
            }
        };
        let mut merging = Vec::new();
        let mut planners = Vec::new();
        for p in &mut plans {
            if p.is_planning() {
                "failed".clone_into(&mut p.state);
                p.note = Some("FleetOS restarted while it planned.".into());
                planners.extend(p.planner.take().map(|w| (w, p.planner_copy.take())));
            }
            for s in p.steps.iter_mut().filter(|s| s.is("working")) {
                s.end("failed", Some(CUT.into()));
            }
            if p.steps.iter().any(|s| s.is("merging")) || p.state == "running" {
                merging.push(p.id);
            }
            self.keep_plan(p);
        }
        *self.plans.all() = plans;
        for (worker, copy) in planners {
            self.end_planner(&worker, copy);
        }
        for id in merging {
            self.plan_kick(id);
        }
    }

    pub(super) async fn plan(self: &Arc<Self>, p: PlanParams) -> RpcResult {
        if p.caller != HUMAN {
            return Err(RpcError::app(
                "human_only",
                "only the human makes, changes and starts plans",
            ));
        }
        let d = self.clone();
        // git and spawns block.
        tokio::task::spawn_blocking(move || d.plan_op(p))
            .await
            .map_err(|e| RpcError::app("internal", e.to_string()))?
    }

    fn plan_op(self: &Arc<Self>, p: PlanParams) -> RpcResult {
        match p.op.as_str() {
            "list" => return self.plan_list(),
            "add" => return self.plan_add(p),
            _ => {}
        }
        let id = p.plan.ok_or_else(|| RpcError::invalid_params("plan is required"))?;
        let not = |plan: &Plan, may: &[&str]| {
            if may.contains(&plan.state.as_str()) {
                return Ok(());
            }
            Err(RpcError::app(
                "plan_state",
                format!("{} is {}, so this cannot be done now", plan.name, plan.state),
            ))
        };
        let step = || p.step.as_deref().ok_or_else(|| RpcError::invalid_params("step is required"));
        match p.op.as_str() {
            "revise" => {
                let text = clean(p.text).unwrap_or_default();
                let plan = self.with_plan(id, |plan| {
                    not(plan, &["ready", "failed"])?;
                    if text.is_empty() && plan.state == "ready" {
                        return Err(RpcError::invalid_params("say what to change"));
                    }
                    "planning".clone_into(&mut plan.state);
                    plan.note = None;
                    plan.corrected = false;
                    Ok(plan.clone())
                })?;
                self.start_planner(&plan, &text)?;
            }
            "change" => {
                let given = p.steps.ok_or_else(|| RpcError::invalid_params("steps is required"))?;
                let steps: Vec<Step> = given
                    .into_iter()
                    .map(|s| Step {
                        id: s.id.trim().to_owned(),
                        title: s.title.trim().to_owned(),
                        prompt: s.prompt.trim().to_owned(),
                        after: s.after,
                        check: clean(s.check),
                        kind: s.kind,
                        tier: s.tier,
                        model: clean(s.model),
                        effort: clean(s.effort),
                        state: "waiting".into(),
                        ..Step::default()
                    })
                    .collect();
                if let Some(why) = flaw(&steps) {
                    return Err(RpcError::invalid_params(why));
                }
                self.with_plan(id, |plan| {
                    not(plan, &["ready"])?;
                    plan.steps = steps;
                    Ok(())
                })?;
            }
            "start" => {
                self.plan_start(id)?;
                self.plan_kick(id);
            }
            "stop" => {
                let plan = self.with_plan(id, |plan| {
                    not(plan, &["running", "stuck"])?;
                    "stopped".clone_into(&mut plan.state);
                    let was = plan.clone();
                    for s in plan.steps.iter_mut().filter(|s| s.is("working")) {
                        s.end("stopped", Some("You stopped it.".into()));
                    }
                    Ok(was)
                })?;
                for s in plan.steps.iter().filter(|s| s.is("working")) {
                    self.stop_step(s);
                }
            }
            "go_on" => {
                self.stopping(&self.plan_of(id)?, None)?;
                self.with_plan(id, |plan| {
                    not(plan, &["stopped", "stuck"])?;
                    for s in plan.steps.iter_mut().filter(|s| s.is("stopped") || s.is("failed")) {
                        "waiting".clone_into(&mut s.state);
                        s.settled = 0;
                    }
                    "running".clone_into(&mut plan.state);
                    Ok(())
                })?;
                self.plan_kick(id);
            }
            "retry" => {
                let (which, text) = (step()?, clean(p.text.clone()));
                self.stopping(&self.plan_of(id)?, Some(which))?;
                self.with_plan(id, |plan| {
                    not(plan, &["running", "stuck", "stopped"])?;
                    let s = plan.step(which)?;
                    if !(s.is("failed") || s.is("stopped")) {
                        return Err(RpcError::app("step_state", format!("this step is {}", s.state)));
                    }
                    "waiting".clone_into(&mut s.state);
                    s.settled = 0;
                    if let Some(t) = text {
                        s.note = Some(format!("{}\nThe person says: {t}", s.note.as_deref().unwrap_or("")));
                    }
                    "running".clone_into(&mut plan.state);
                    Ok(())
                })?;
                self.plan_kick(id);
            }
            "skip" => {
                let which = step()?;
                let worker = self.with_plan(id, |plan| {
                    not(plan, &["running", "stuck", "stopped"])?;
                    let s = plan.step(which)?;
                    if !(s.is("failed") || s.is("stopped")) {
                        return Err(RpcError::app("step_state", format!("this step is {}", s.state)));
                    }
                    let worker = s.worker.clone();
                    s.end("skipped", None);
                    if plan.state == "stuck" {
                        "running".clone_into(&mut plan.state);
                    }
                    Ok(worker)
                })?;
                if let Some(w) = worker {
                    self.end_worker(&w);
                }
                self.plan_kick(id);
            }
            "remove" => {
                let plan = self.plan_of(id)?;
                not(&plan, &["ready", "failed", "stopped", "stuck", "done"])?;
                self.plan_leave(&plan);
                self.plans.all().retain(|x| x.id != id);
                self.store().remove_plan(&id.to_string()).map_err(store_err)?;
                self.event(None, &format!("plan.{}", plan.name), "plan", json!({ "plan": id, "state": "removed" }));
                return Ok(json!({ "removed": id }));
            }
            "changes" => {
                let plan = self.plan_of(id)?;
                let got = match (&plan.root, &plan.base, &plan.branch, p.step.as_deref()) {
                    (Some(root), _, _, Some(which)) => {
                        let commit = plan.steps.iter().find(|s| s.id == which).and_then(|s| s.commit.clone());
                        match commit {
                            Some(c) => crate::changes::between(root, &format!("{c}^1"), &c),
                            None => Err("It has not added anything to the plan's branch.".into()),
                        }
                    }
                    (Some(root), Some(base), Some(branch), None) => crate::changes::between(root, base, branch),
                    _ => Err("This folder has no git, so its changes are not kept apart.".into()),
                };
                return Ok(match got {
                    Ok(files) => json!({ "files": files }),
                    Err(why) => json!({ "files": [], "why": why }),
                });
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "op {other:?}: use add, list, revise, change, start, stop, go_on, retry, skip, remove or changes"
                )));
            }
        }
        to_value(self.plan_of(id)?)
    }

    /// Refuse to go on with steps whose agent is still being stopped: its end would be taken for
    /// the end of the new try.
    fn stopping(&self, plan: &Plan, only: Option<&str>) -> Result<(), RpcError> {
        let busy = plan
            .steps
            .iter()
            .filter(|s| (s.is("stopped") || s.is("failed")) && only.is_none_or(|o| o == s.id))
            .filter_map(|s| s.worker.as_deref())
            .find(|w| self.worker_idle(w) == Some(false) && self.worker_state(w).as_deref() != Some("exited"));
        match busy {
            Some(w) => Err(RpcError::app("still_stopping", format!("{w} is still stopping. Try again in a moment."))),
            None => Ok(()),
        }
    }

    /// Every open plan and the last finished ones, oldest first.
    fn plan_list(&self) -> RpcResult {
        let all = self.plans.all().clone();
        let mut skip = all.iter().filter(|p| p.state == "done").count().saturating_sub(FINISHED_SHOWN);
        let shown: Vec<&Plan> = all
            .iter()
            .filter(|p| {
                let old = p.state == "done" && skip > 0;
                skip -= usize::from(old);
                !old
            })
            .collect();
        to_value(shown)
    }

    fn plan_add(self: &Arc<Self>, p: PlanParams) -> RpcResult {
        let goal = clean(p.goal).ok_or_else(|| RpcError::invalid_params("say what to do first"))?;
        let cwd = clean(p.cwd).ok_or_else(|| RpcError::invalid_params("cwd is required"))?;
        let cwd = if cwd == "/" { cwd } else { cwd.trim_end_matches('/').to_owned() };
        if !std::path::Path::new(&cwd).is_dir() {
            return Err(RpcError::invalid_params(format!("{cwd} is not a folder")));
        }
        let kind = p.kind.ok_or_else(|| RpcError::invalid_params("kind is required"))?;
        let plan = Plan {
            id: Uuid::now_v7(),
            // Until its planner names it: the first words of the goal.
            name: name_part(&goal.split_whitespace().take(4).collect::<Vec<_>>().join(" ")).unwrap_or_else(|_| "new-plan".into()),
            goal,
            kind,
            tier: p.tier,
            model: clean(p.model),
            effort: clean(p.effort),
            state: "planning".into(),
            note: None,
            steps: Vec::new(),
            planner: None,
            planner_task: None,
            planner_copy: None,
            corrected: false,
            root: None,
            base: None,
            branch: None,
            copy: None,
            left_out: repo_root(&cwd)
                .ok()
                .and_then(|r| git(&r, &["status", "--porcelain"]).ok())
                .map_or(0, |s| s.lines().filter(|l| !l.contains(" .fleetos/")).count()),
            cwd,
            created_at: now_ms(),
            started: None,
            ended: None,
        };
        let id = plan.id;
        self.plans.all().push(plan.clone());
        if let Err(e) = self.start_planner(&plan, "") {
            self.plans.all().retain(|x| x.id != id);
            let _ = self.store().remove_plan(&id.to_string());
            return Err(e);
        }
        to_value(self.plan_of(id)?)
    }

    /// The repository to make copies of, when the folder has one with a commit.
    fn plan_root(cwd: &str) -> Option<(String, String)> {
        let root = repo_root(cwd).ok()?;
        let head = git(&root, &["rev-parse", "--verify", "HEAD"]).ok()?;
        Some((root, head))
    }

    /// Let an agent propose the steps, in a copy of the repository that is thrown away (R-002).
    fn start_planner(self: &Arc<Self>, plan: &Plan, change: &str) -> Result<(), RpcError> {
        let root = Self::plan_root(&plan.cwd).map(|(root, _)| root);
        let fail = |e: RpcError| {
            let _ = self.with_plan(plan.id, |p| {
                "failed".clone_into(&mut p.state);
                p.note = Some(e.message.clone());
                Ok(())
            });
            e
        };
        let spawn = json!({
            "as": HUMAN, "kind": plan.kind, "cwd": plan.cwd, "tier": plan.tier, "model": plan.model,
            "effort": plan.effort, "name": "plan", "worktree": root.is_some(),
            "permissions": self.run_permissions(&Value::Null),
        });
        let worker = params(spawn)
            .and_then(|p| self.spawn_worker(p))
            .map(|v| v["name"].as_str().unwrap_or_default().to_owned())
            .map_err(fail)?;
        let copy = root.map(|r| (r, worker.clone()));
        self.with_plan(plan.id, |p| {
            p.planner = Some(worker.clone());
            p.planner_copy = copy.clone();
            Ok(())
        })?;
        let mut prompt = format!(
            "Plan the steps: {}\n\nMake a plan for this goal. Do not do the work itself and do not change any file: read \
             what you need, then answer.\n\nThe goal:\n{}\n\n\
             Split it into 1 to {MOST_STEPS} steps. Each step is done by an agent of its own that sees only \
             its own prompt, the goal and what the steps before it reported, so say in its prompt \
             which files and names it is about and when it is done. Steps that do not need each \
             other run at the same time, each in its own copy of the repository, and are merged: \
             let them change different files, and use `after` only where a step needs the result \
             of another. Use as few steps as the goal needs; a small goal is one step. When there \
             are several steps, end with one that waits for all others, runs the whole test suite \
             and mends what does not fit together. Give a `check` only for a command that exists in \
             this project and passes when the step is done. Tier: fast for simple and mechanical \
             work, standard for most, deep only for hard design.",
            plan.goal.lines().next().unwrap_or_default(),
            plan.goal
        );
        if !change.is_empty() {
            let now: Vec<Value> = plan
                .steps
                .iter()
                .map(|s| json!({ "id": s.id, "title": s.title, "prompt": s.prompt, "after": s.after, "check": s.check, "tier": s.tier }))
                .collect();
            prompt.push_str(&format!(
                "\n\nThis is the plan so far:\n{}\n\nThe person wants this changed:\n{change}\n\nAnswer with the whole changed plan and keep what need not change.",
                json!(now)
            ));
        }
        self.ask_planner(plan.id, &worker, &prompt).map_err(|e| {
            self.end_planner(&worker, copy);
            fail(e)
        })
    }

    fn ask_planner(self: &Arc<Self>, id: Uuid, worker: &str, prompt: &str) -> Result<(), RpcError> {
        let dispatch = json!({ "as": HUMAN, "worker": worker, "prompt": prompt, "expects": "json", "shape": SHAPE });
        let got = self.plan_task(dispatch)?;
        self.with_plan(id, |p| {
            p.planner_task = got["task"].as_str().map(str::to_owned);
            Ok(())
        })
    }

    /// Give a worker of a plan its task. The plan reports how it went, so the task itself never
    /// waits for the person (R-017).
    fn plan_task(self: &Arc<Self>, dispatch: Value) -> RpcResult {
        let got = params(dispatch).and_then(|p| self.dispatch_task(p))?;
        let what = format!("task:{}", got["task"].as_str().unwrap_or(""));
        self.store().mark_handled(&what, time::OffsetDateTime::now_utc()).map_err(store_err)?;
        Ok(got)
    }

    fn end_planner(self: &Arc<Self>, worker: &str, copy: Option<(String, String)>) {
        self.end_worker(worker);
        if let Some((root, name)) = copy {
            drop_copy(&root, &name);
        }
    }

    /// End a worker of a plan, if it is still there.
    fn end_worker(self: &Arc<Self>, worker: &str) {
        if self.worker_state(worker).is_some() {
            let _ = self.kill_worker(KillParams::by_human(worker));
        }
    }

    /// A task ended on `worker`, or the worker itself did: when it plans or does a step, go on.
    pub(super) fn plan_task_ended(self: &Arc<Self>, worker: &str, state: &str, text: &str) {
        let of = |p: &Plan| {
            (p.is_planning() && p.planner.as_deref() == Some(worker))
                || p.steps.iter().any(|s| s.is("working") && s.worker.as_deref() == Some(worker))
        };
        let Some((id, planning)) = self.plans.all().iter().find(|p| of(p)).map(|p| (p.id, p.is_planning())) else {
            return;
        };
        if planning {
            let (d, worker, state, text) = (self.clone(), worker.to_owned(), state.to_owned(), text.to_owned());
            tokio::task::spawn_blocking(move || d.planned(id, &worker, &state, &text));
            return;
        }
        let _ = self.with_plan(id, |p| {
            let git = p.branch.is_some();
            let Some(s) = p.steps.iter_mut().find(|s| s.is("working") && s.worker.as_deref() == Some(worker)) else {
                return Ok(());
            };
            if state == "done" {
                s.report = Some(cut(text, REPORT_TOLD));
                s.end(if git { "merging" } else { "done" }, None);
            } else {
                let why = result::not_done(text).unwrap_or_else(|| cut(text, REPORT_TOLD));
                let why = if state == "cancelled" { "It was stopped.".into() } else { why };
                s.end("failed", Some(why));
            }
            Ok(())
        });
        self.plan_kick(id);
    }

    /// The planning agent answered.
    fn planned(self: &Arc<Self>, id: Uuid, worker: &str, state: &str, text: &str) {
        let Ok(plan) = self.plan_of(id) else { return };
        let read = || -> Result<(String, Vec<Step>), String> {
            if state != "done" {
                let why = result::not_done(text).unwrap_or_else(|| cut(text, 500));
                return Err(if state == "cancelled" { "It was stopped.".into() } else { why });
            }
            let v = result::last_json_object(text).ok_or("the answer has no JSON object")?;
            let a: Answer = serde_json::from_value(v).map_err(|e| format!("the answer is not in the shape asked for: {e}"))?;
            let word = |v: Value| v.as_str().map_or_else(|| v.to_string(), |s| s.trim().to_owned());
            let steps: Vec<Step> = a
                .steps
                .into_iter()
                .map(|s| Step {
                    id: word(s.id),
                    title: s.title.trim().to_owned(),
                    prompt: s.prompt.trim().to_owned(),
                    after: s.after.into_iter().map(word).collect(),
                    check: clean(s.check),
                    tier: self.step_tier(&plan, s.tier.as_deref()),
                    state: "waiting".into(),
                    ..Step::default()
                })
                .collect();
            match flaw(&steps) {
                Some(why) => Err(why),
                None => Ok((a.name, steps)),
            }
        };
        let got = read();
        if let Err(why) = &got
            && state == "done"
            && !plan.corrected
        {
            let again = self
                .with_plan(id, |p| {
                    p.corrected = true;
                    Ok(())
                })
                .and_then(|()| {
                    let prompt = format!("This plan cannot be used: {why}. Answer again with the whole plan, mended.");
                    self.ask_planner(id, worker, &prompt)
                });
            if again.is_ok() {
                return;
            }
        }
        let told = self.with_plan(id, |p| {
            p.planner = None;
            p.planner_copy = None;
            match got {
                Ok((name, steps)) => {
                    let words = name.split_whitespace().take(4).collect::<Vec<_>>().join(" ");
                    if let Ok(name) = name_part(&words) {
                        p.name = name;
                    }
                    p.steps = steps;
                    "ready".clone_into(&mut p.state);
                    Ok((p.name.clone(), "ready", format!("{} steps to look at", p.steps.len())))
                }
                Err(why) => {
                    p.note = Some(why.clone());
                    // Steps it had before stay to be used.
                    if p.steps.is_empty() { "failed" } else { "ready" }.clone_into(&mut p.state);
                    Ok((p.name.clone(), "not planned", why))
                }
            }
        });
        self.end_planner(worker, plan.planner_copy);
        if let Ok((name, how, line)) = told {
            self.tell_human(&name, how, &line);
        }
    }

    /// The tier the planning agent chose for a step, when the plan's agent has a model for it
    /// and the person chose none by name.
    fn step_tier(&self, plan: &Plan, tier: Option<&str>) -> Option<Tier> {
        if plan.model.is_some() {
            return None;
        }
        let tier: Tier = serde_json::from_value(json!(tier?.trim().to_lowercase())).ok()?;
        let choice = ModelChoice { tier: Some(tier), model: None, effort: None };
        self.cfg.model_for(plan.kind, &choice).model.map(|_| tier)
    }

    /// Start: in a repository, make the plan's branch and its copy.
    fn plan_start(self: &Arc<Self>, id: Uuid) -> Result<(), RpcError> {
        let _one = self.plans.work.lock().unwrap_or_else(|p| p.into_inner());
        let plan = self.plan_of(id)?;
        if plan.state != "ready" {
            return Err(RpcError::app("plan_state", format!("{} is {}, not ready", plan.name, plan.state)));
        }
        let mut made = None;
        if let Some((root, base)) = Self::plan_root(&plan.cwd) {
            let mut n = 1;
            let mut name = format!("plan.{}", plan.name);
            while !worktree_free(&root, &name) {
                n += 1;
                name = format!("plan.{}-{n}", plan.name);
            }
            let (copy, branch) = create_worktree(&root, &name, None, Some(&base), &self.delegated)?;
            made = Some((root, base, branch, copy));
        }
        self.with_plan(id, |p| {
            if let Some((root, base, branch, copy)) = made {
                (p.root, p.base, p.branch, p.copy) = (Some(root), Some(base), Some(branch), Some(copy));
            }
            p.note = None;
            p.started = Some(now_ms());
            "running".clone_into(&mut p.state);
            Ok(())
        })
    }

    /// Do what comes next for a plan, off the caller's thread.
    fn plan_kick(self: &Arc<Self>, id: Uuid) {
        let d = self.clone();
        tokio::task::spawn_blocking(move || {
            let _one = d.plans.work.lock().unwrap_or_else(|p| p.into_inner());
            d.plan_advance(id);
        });
    }

    fn plan_advance(self: &Arc<Self>, id: Uuid) {
        loop {
            let Ok(plan) = self.plan_of(id) else { return };
            if let Some(step) = plan.steps.iter().find(|s| s.is("merging")) {
                self.plan_merge(&plan, step);
                continue;
            }
            if plan.state != "running" {
                return;
            }
            let working = plan.steps.iter().filter(|s| s.is("working")).count();
            let most = if plan.branch.is_some() { AT_ONCE } else { 1 };
            if let Some(step) = plan.next().filter(|_| working < most) {
                match self.plan_step(&plan, step) {
                    Ok(()) => continue,
                    // No room for another agent now: it starts when one of this plan's ends.
                    Err(e) if working > 0 && e.reason() == Some("supervisor_limit") => return,
                    Err(e) => {
                        let _ = self.with_plan(id, |p| {
                            p.step(&step.id)?.end("failed", Some(e.message));
                            Ok(())
                        });
                        continue;
                    }
                }
            }
            if working > 0 {
                return;
            }
            let done = plan.steps.iter().all(Step::over);
            let _ = self.with_plan(id, |p| {
                if done { "done" } else { "stuck" }.clone_into(&mut p.state);
                p.ended = done.then(now_ms);
                Ok(())
            });
            if done {
                self.tell_human(&plan.name, "done", "Every step is done: look at the result in the console");
            } else {
                let failed = plan.steps.iter().find(|s| s.is("failed")).map_or("", |s| s.title.as_str());
                self.tell_human(&plan.name, "stuck", &format!("This step failed: {failed}"));
            }
            return;
        }
    }

    /// Start a step, or let its agent go on when it is still there.
    fn plan_step(self: &Arc<Self>, plan: &Plan, step: &Step) -> Result<(), RpcError> {
        if let Some(worker) = step.worker.as_deref().filter(|w| self.worker_idle(w) == Some(true)) {
            let prompt = format!(
                "This step is not done yet: {}\nGo on from where you are, and end with a report.",
                step.note.as_deref().unwrap_or("it was stopped.")
            );
            return self.plan_dispatch(plan, step, worker, &prompt);
        }
        // What an agent that is gone left: its copy goes when nothing in it would be lost.
        if let (Some(root), Some(old)) = (&plan.root, &step.copy)
            && std::path::Path::new(old).exists()
            && let Err(e) = git(root, &["worktree", "remove", old])
        {
            eprintln!("fleetosd: kept the copy {old}: {e}");
        }
        // From what the plan has so far.
        let base = match (&plan.copy, &plan.branch) {
            (Some(copy), Some(_)) => Some(git(copy, &["rev-parse", "HEAD"]).map_err(|e| RpcError::app("git", e))?),
            _ => None,
        };
        let own = step.kind.is_some_and(|k| k != plan.kind) || step.model.is_some();
        let title: String = step.title.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
        let spawn = json!({
            "as": HUMAN, "kind": step.kind.unwrap_or(plan.kind), "cwd": plan.cwd,
            "tier": step.tier.or(if own { None } else { plan.tier }),
            // A tier given to the step chooses the model, over the plan's own.
            "model": step.model.clone().or_else(|| if own || step.tier.is_some() { None } else { plan.model.clone() }),
            "effort": step.effort.clone().or_else(|| if own || step.tier.is_some() { None } else { plan.effort.clone() }),
            "name": name_part(&title).unwrap_or_else(|_| format!("{}-{}", plan.name, step.id)),
            "worktree": base.is_some(), "base": base,
            "permissions": self.run_permissions(&Value::Null),
        });
        let w = params(spawn).and_then(|p| self.spawn_worker(p))?;
        let worker = w["name"].as_str().unwrap_or_default().to_owned();
        self.with_plan(plan.id, |p| {
            let s = p.step(&step.id)?;
            s.worker = Some(worker.clone());
            s.copy = w["worktree"].as_str().map(str::to_owned);
            Ok(())
        })?;
        let prompt = self.step_prompt(plan, step, base.is_some());
        self.plan_dispatch(plan, step, &worker, &prompt).inspect_err(|_| self.end_worker(&worker))
    }

    fn plan_dispatch(self: &Arc<Self>, plan: &Plan, step: &Step, worker: &str, prompt: &str) -> Result<(), RpcError> {
        // Working before its task starts, so that an end that comes at once is seen.
        let stopped = self.with_plan(plan.id, |p| {
            let stopped = p.state != "running";
            let s = p.step(&step.id)?;
            if !stopped {
                "working".clone_into(&mut s.state);
                s.note = None;
                s.started = s.started.or(Some(now_ms()));
                s.ended = None;
            }
            Ok(stopped)
        })?;
        if stopped {
            return Ok(());
        }
        let dispatch = json!({ "as": HUMAN, "worker": worker, "prompt": prompt, "check": step.check });
        let got = self.plan_task(dispatch)?;
        let late = self.with_plan(plan.id, |p| {
            let s = p.step(&step.id)?;
            s.task = got["task"].as_str().map(str::to_owned);
            // Stopped in between, before there was a task to stop.
            Ok(s.is("stopped").then(|| s.clone()))
        })?;
        if let Some(s) = late {
            self.stop_step(&s);
        }
        Ok(())
    }

    fn stop_step(self: &Arc<Self>, step: &Step) {
        if let Some(task) = &step.task
            && let Err(e) = params(json!({ "as": HUMAN, "task": task })).and_then(|p| self.cancel(p))
        {
            eprintln!("fleetosd: could not stop {task}: {}", e.message);
        }
    }

    fn step_prompt(&self, plan: &Plan, step: &Step, copy: bool) -> String {
        let mut out = format!(
            "{}\n\nThis is your step of a plan:\n{}\n\nThe goal of the whole plan:\n{}\n",
            step.title, step.prompt, plan.goal
        );
        let before: Vec<&Step> = plan.steps.iter().filter(|s| step.after.contains(&s.id)).collect();
        if !before.is_empty() {
            out.push_str("\nThe steps before yours reported:\n");
            for s in before {
                let said = if s.is("skipped") { "(skipped by the person: its work is not there)" } else { s.report.as_deref().unwrap_or("(nothing)") };
                out.push_str(&format!("\n{}:\n{said}\n", s.title));
            }
        }
        let others: Vec<&str> = plan
            .steps
            .iter()
            .filter(|s| s.id != step.id && !s.over() && !step.after.contains(&s.id))
            .map(|s| s.title.as_str())
            .collect();
        if !others.is_empty() {
            out.push_str(&format!("\nOther agents do these steps, so leave them alone: {}.\n", others.join("; ")));
        }
        if copy {
            out.push_str(
                "\nYou work in your own copy of the repository, on a branch of its own that has the work of \
                 the steps before yours. Commit your work there. Do not push, switch branches or \
                 merge: FleetOS brings your branch together with the others.\n",
            );
            let root = plan.root.as_deref().unwrap_or("");
            if let Some(inner) = plan.cwd.strip_prefix(root).map(|c| c.trim_matches('/')).filter(|c| !c.is_empty()) {
                out.push_str(&format!("The goal is about the folder {inner} in it.\n"));
            }
        }
        out.push_str("\nEnd with a short report of what you did and what the steps after yours must know.");
        out
    }

    /// Bring a finished step into the plan's branch (R-007), or have its agent settle what does
    /// not fit (R-008).
    fn plan_merge(self: &Arc<Self>, plan: &Plan, step: &Step) {
        let (Some(root), Some(branch), Some(onto), Some(copy), Some(worker)) =
            (&plan.root, &plan.branch, &plan.copy, &step.copy, &step.worker)
        else {
            let _ = self.with_plan(plan.id, |p| {
                p.step(&step.id)?.end("done", None);
                Ok(())
            });
            return;
        };
        let failed = |why: String| {
            let _ = self.with_plan(plan.id, |p| {
                p.step(&step.id)?.end("failed", Some(why));
                Ok(())
            });
        };
        let message = format!("{}\n\nA step of the plan {}.", step.title, plan.name);
        let head = (|| {
            if git(copy, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]).is_ok()
                && !git(copy, &["diff", "--name-only", "--diff-filter=U"])?.is_empty()
            {
                return Err("its agent left a merge half done".to_owned());
            }
            if !git(copy, &["status", "--porcelain"])?.is_empty() {
                git(copy, &["add", "-A"])?;
                git(copy, &["commit", "--no-verify", "-m", &message])?;
            }
            git(copy, &["rev-parse", "HEAD"])
        })();
        let head = match head {
            Ok(h) => h,
            Err(e) => return failed(format!("Its work could not be committed: {e}")),
        };
        let before = git(onto, &["rev-parse", "HEAD"]).ok();
        if let Err(e) = git(onto, &["merge", "--no-ff", "--no-verify", "-m", &message, &head]) {
            let _ = git(onto, &["merge", "--abort"]);
            let live = self.worker_idle(worker) == Some(true);
            if step.settled >= SETTLE_TRIES || !live {
                return failed(format!("Its work does not fit with that of the other steps: {e}"));
            }
            let prompt = format!(
                "Other steps of the plan changed the same places as you, so your work could not be \
                 merged. Run `git merge {branch}` here, settle each conflict so that both changes \
                 keep their meaning, commit the merge, and end with a report as before."
            );
            let again = self
                .with_plan(plan.id, |p| {
                    let s = p.step(&step.id)?;
                    s.settled += 1;
                    if p.state == "running" {
                        return Ok(true);
                    }
                    // Stopped meanwhile: it is settled when the person goes on.
                    p.step(&step.id)?.end("stopped", Some(prompt.clone()));
                    Ok(false)
                })
                .and_then(|go| if go { self.plan_dispatch(plan, step, worker, &prompt) } else { Ok(()) });
            if let Err(e) = again {
                failed(e.message);
            }
            return;
        }
        // A step that changed nothing makes no merge commit.
        let commit = git(onto, &["rev-parse", "HEAD"]).ok().filter(|c| before.as_ref() != Some(c));
        self.end_worker(worker);
        drop_copy(root, worker);
        let _ = self.with_plan(plan.id, |p| {
            let s = p.step(&step.id)?;
            s.commit = commit;
            s.copy = None;
            s.end("done", None);
            Ok(())
        });
    }

    /// The person is through with a plan: end its agents and take away the copies with nothing
    /// in them that is not committed. Its branch stays.
    fn plan_leave(self: &Arc<Self>, plan: &Plan) {
        for s in &plan.steps {
            if let Some(w) = &s.worker {
                self.end_worker(w);
            }
        }
        let (Some(root), Some(copy)) = (&plan.root, &plan.copy) else { return };
        for c in plan.steps.iter().filter_map(|s| s.copy.as_ref()).chain([copy]) {
            // Not forced: git keeps a copy that holds work.
            if std::path::Path::new(c).exists()
                && let Err(e) = git(root, &["worktree", "remove", c])
            {
                eprintln!("fleetosd: kept the copy {c}: {e}");
            }
        }
    }

    /// Accept a finished plan.
    pub(super) fn plan_accepted(self: &Arc<Self>, id: Uuid) -> Result<String, RpcError> {
        let plan = self.plan_of(id)?;
        if plan.state != "done" {
            return Err(RpcError::app("not_finished", format!("{} is {}", plan.name, plan.state)));
        }
        let d = self.clone();
        let name = plan.name.clone();
        tokio::task::spawn_blocking(move || d.plan_leave(&plan));
        Ok(name)
    }
}

impl Plan {
    fn is_planning(&self) -> bool {
        self.state == "planning"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, after: &[&str]) -> Step {
        Step {
            id: id.into(),
            title: format!("step {id}"),
            prompt: "do it".into(),
            after: after.iter().map(|a| (*a).to_owned()).collect(),
            state: "waiting".into(),
            ..Step::default()
        }
    }

    #[test]
    fn steps_that_cannot_work_are_named() {
        assert_eq!(flaw(&[step("1", &[]), step("2", &["1"]), step("3", &["1", "2"])]), None);
        let why = |steps: &[Step]| flaw(steps).unwrap_or_default();
        assert!(why(&[]).contains("at least one"));
        assert!(why(&[step("1", &["2"]), step("2", &["1"]), step("3", &[])]).ends_with("wait for each other: \"step 1\", \"step 2\""));
        assert!(why(&[step("1", &["1"])]).contains("wait for each other"));
        assert!(why(&[step("1", &["9"])]).contains("step 9, which does not exist"));
        assert!(why(&[step("1", &[]), step("1", &[])]).contains("two steps"));
        let many: Vec<Step> = (0..13).map(|i| step(&i.to_string(), &[])).collect();
        assert!(why(&many).contains("13 steps"));
    }
}
