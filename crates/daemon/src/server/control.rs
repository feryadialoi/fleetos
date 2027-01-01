//! Control plane, DESIGN.md section 9: persistent workers a supervisor spawns, dispatches tasks
//! to, watches, steers, approves for, cancels and kills.
//!
//! Lock order: `workers` is never held while taking `store`, and the reverse; each step takes
//! one, copies what it needs, and releases it.

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};

use fleetos_proto::{BudgetWindow, Limits, Permissions};
use fleetos_workers::{Command, Event, Mcp, Outcome, Spec, Usage};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::*;

mod again;
mod starting;
mod rewind;
pub(super) use again::Again;
pub(super) use rewind::{RewindParams, RewindState};

/// What a worker is told when it asks for approval and no turn of a task is running.
const NO_TASK_TO_ASK_FOR: &str = "No task is running and no person typed this turn, so nobody \
    is asked. End your turn now. If this action is still needed, it goes in a task from your \
    supervisor (fleetos dispatch), or the person types the order in this pane and answers the \
    permission dialog there.";

/// How a scheduled run's denied request starts: nobody watches a run on a timetable.
const UNATTENDED: &str = "Unattended scheduled run";

/// The time limit of a done check on a task without `wall_s`.
const CHECK_TIMEOUT_S: u64 = 600;

impl WorkerSlot {
    pub(super) fn kind(&self) -> AgentKind {
        self.info.kind
    }
}

pub(super) struct WorkerSlot {
    info: WorkerInfo,
    commands: mpsc::UnboundedSender<Command>,
    kill: Option<oneshot::Sender<()>>,
    ready: bool,
    queue: VecDeque<Uuid>,
    /// Wall-clock budget per queued or running task.
    walls: HashMap<Uuid, u64>,
    /// `wall_s` of the current task.
    current_wall: Option<u64>,
    /// Set while the current task's check runs: send to cancel it, drop to abandon it.
    check: Option<oneshot::Sender<()>>,
    /// Public approval id -> the open request.
    approvals: HashMap<String, Approval>,
    /// Who is above it, as [`fleetos_store::Worker::lineage`].
    lineage: Vec<String>,
    /// The tier and model asked for at spawn, for a successor of the same kind.
    choice: ModelChoice,
    /// It starts every MCP server of the user's session, as [`fleetos_store::Worker::mcp_all`].
    mcp_all: bool,
    /// The options given at its spawn, as [`fleetos_store::Worker::args`].
    args: Vec<String>,
    /// What its process said as it ended.
    ended: Option<String>,
    /// Tools its supervisor allowed for the rest of the current task (approve `for_task`):
    /// their later requests in this task are allowed without asking. Cleared when a task
    /// starts or ends (DESIGN.md 16.33).
    task_tools: std::collections::HashSet<String>,
    /// The running task being cancelled with wrap-up.
    wrapping: Option<Uuid>,
    /// Set once it is to be stopped, which may be after the workers under it.
    stopping: bool,
    /// It is to start again with this once it is idle.
    again: Option<Again>,
    /// What it ran before it started again, until the new process is ready.
    former: Option<Again>,
    /// Turns of the current task tried again after a transient failure.
    retries: u32,
    /// Tool calls of the current task since its last file change (DESIGN.md 16.14).
    steps: steps::StepGuard,
    /// Counts the waits of the current task on background jobs, so a bound set for an
    /// earlier wait does not end a later one.
    background_waits: u64,
    /// When each tool call that has not ended began to run, by the CLI's id.
    calls: HashMap<String, Instant>,
    /// A terminal worker's PTY, which `fleetos attach` joins.
    pub(super) terminal: Option<std::sync::Arc<fleetos_workers::terminal::Terminal>>,
    /// Its process, which leads its own process group: what runs under it acts as it.
    pub(super) pid: Option<u32>,
}

/// The worker slots by name, which this derefs to, and the names reserved beside them. One
/// lock holds both, so a name is checked and reserved in one step.
#[derive(Default)]
pub(super) struct Workers {
    slots: HashMap<String, WorkerSlot>,
    /// Names no new worker may have, whatever the slots say: a spawn's, from when it is chosen
    /// until its worker has a slot, and an exiting worker's, until its end is recorded (its
    /// stored row and its supervisor are found by name). A spawn's holds the lineage of the
    /// worker to come, which the limits count; an exiting worker's holds none.
    reserved: HashMap<String, Option<Vec<String>>>,
}

impl Workers {
    /// Reserve `name` for a worker below `lineage`, if no worker has it or is about to. Fails
    /// when `limits` leave no room for that worker. One step under the lock, so of two spawns
    /// only one can have the last place.
    fn reserve(
        &mut self,
        name: &str,
        lineage: &[String],
        limits: &Limits,
    ) -> Result<bool, RpcError> {
        if self.orphaned(lineage) {
            let supervisor = lineage.last().map_or("", String::as_str);
            return Err(refused(
                "supervisor_stopping",
                format!("{supervisor} or a worker above it is stopping or has exited"),
            ));
        }
        self.check_limits(lineage, limits)?;
        let held = self
            .slots
            .get(name)
            .is_some_and(|w| w.info.state != "exited");
        if held || self.reserved.contains_key(name) {
            return Ok(false);
        }
        self.reserved.insert(name.to_owned(), Some(lineage.to_vec()));
        Ok(true)
    }

    /// Whether a worker of `lineage` would be below one that is stopping or has exited.
    fn orphaned(&self, lineage: &[String]) -> bool {
        lineage.iter().any(|above| {
            self.slots
                .get(above)
                .is_some_and(|w| w.stopping || w.info.state == "exited")
        })
    }

    /// The lineage of a worker `supervisor` spawns. A supervisor that is no worker, as any on a
    /// paired host is, is the root.
    fn lineage_under(&self, supervisor: &str) -> Vec<String> {
        let pending = self.reserved.get(supervisor).and_then(Option::as_ref);
        let above = pending.or_else(|| self.slots.get(supervisor).map(|w| &w.lineage));
        let mut lineage = above.cloned().unwrap_or_default();
        lineage.push(supervisor.to_owned());
        lineage
    }

    /// DESIGN.md section 10: depth, then the live workers of the supervisor, then of the
    /// machine. A spawn under way counts as the worker it will be.
    fn check_limits(&self, lineage: &[String], limits: &Limits) -> Result<(), RpcError> {
        let supervisor = lineage.last().map_or("", String::as_str);
        let depth = lineage.len();
        if depth > usize::from(limits.max_depth) {
            return Err(refused(
                "depth_limit",
                format!(
                    "a new worker under {supervisor} would be at depth {depth}, over max_depth \
                     {}: {} > new worker",
                    limits.max_depth,
                    lineage.join(" > ")
                ),
            ));
        }
        let live = self.slots.values().filter(|w| w.info.state != "exited");
        let pending = self.reserved.values().flatten();
        let supervisors: Vec<&str> = live
            .map(|w| w.info.supervisor.as_str())
            .chain(pending.filter_map(|l| l.last().map(String::as_str)))
            .collect();
        let own = supervisors.iter().filter(|s| **s == supervisor).count();
        if own >= usize::from(limits.max_workers_per_supervisor) {
            return Err(refused(
                "supervisor_limit",
                format!(
                    "{supervisor} has {own} live workers, and max_workers_per_supervisor is \
                     {}; kill one first, or raise [limits] max_workers_per_supervisor in \
                     config.toml (it applies to the next spawn, no restart)",
                    limits.max_workers_per_supervisor
                ),
            ));
        }
        if supervisors.len() >= usize::from(limits.max_workers) {
            return Err(refused(
                "machine_limit",
                format!(
                    "this machine has {} live workers, and max_workers is {}; one must end first, \
                     or raise [limits] max_workers in config.toml (it applies to the next spawn, \
                     no restart)",
                    supervisors.len(),
                    limits.max_workers
                ),
            ));
        }
        Ok(())
    }

    fn release(&mut self, name: &str) {
        self.reserved.remove(name);
    }
}

impl Deref for Workers {
    type Target = HashMap<String, WorkerSlot>;

    fn deref(&self) -> &Self::Target {
        &self.slots
    }
}

impl DerefMut for Workers {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.slots
    }
}

/// One worker of a subtree being stopped.
struct Target {
    depth: usize,
    name: String,
    /// Tells this process from a later one of its name.
    commands: mpsc::UnboundedSender<Command>,
    /// `None` when something else is stopping it already.
    kill: Option<oneshot::Sender<()>>,
}

/// What an exiting worker leaves to record, read as it was marked exited.
struct Exiting {
    /// Its model, as [`Daemon::event_of`] takes it.
    model: Option<String>,
    /// Its unfinished tasks.
    orphans: Vec<Uuid>,
    /// How they end: a worker that was told to stop did not fail. The kill can reach it before the
    /// prompt of a task that just started, so it does not say so itself.
    outcome: &'static str,
}

#[derive(Clone)]
struct Approval {
    /// The driver's own request id.
    request: String,
    task: Uuid,
    tool: String,
    /// Shortened by the driver.
    detail: String,
    /// All of the request, for whoever must read it before allowing it.
    full: String,
    /// Why the policy held it for an answer, when a hold rule did.
    held: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct WorkerInfo {
    name: String,
    kind: AgentKind,
    project: String,
    cwd: String,
    /// What the CLI says it runs; until it says, the model asked for.
    model: Option<String>,
    effort: Option<String>,
    /// How its approval requests are answered, and whether `[policy] hold` rules apply to it.
    permissions: Permissions,
    hold: bool,
    worktree: Option<String>,
    branch: Option<String>,
    supervisor: String,
    /// 1 when the supervisor is no worker, else one more than the supervisor's.
    depth: usize,
    /// The supervisor at the top of its chain, whose subtree the token budget is of.
    root: String,
    /// starting, idle, busy, checking, awaiting_approval, exited
    state: &'static str,
    current_task: Option<Uuid>,
    /// The current task's finish condition, as its dispatch gave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    done_when: Option<String>,
    queued: usize,
    session: Option<String>,
    /// Summed over the turns of this worker; null until its CLI reports any.
    usage: Option<Usage>,
    /// The tokens its last model call read: what each further turn pays to read again.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_tokens: Option<u64>,
    /// Why servers of `[workers] mcp` were left out, and how the kept ones are allowed; the
    /// spawn reply puts these in its `note`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mcp_notes: Vec<String>,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    /// Stopped by `kill`, itself or as one under what was killed: `fleetos console` does not show it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    killed: bool,
    /// It runs its real TUI in a terminal fleetosd holds: `fleetos attach` joins it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    terminal: bool,
    /// The options its program was started with, beside FleetOS's own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
}

impl WorkerInfo {
    /// The model as an event keeps it, empty for none.
    fn stamp(&self) -> String {
        self.model.clone().unwrap_or_default()
    }

    fn mode(&self) -> Mode {
        Mode {
            permissions: self.permissions,
            hold: self.hold,
        }
    }
}

/// How a worker's approval requests are answered (DESIGN.md section 9.7): the permission mode,
/// and whether the `[policy] hold` rules apply under `auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mode {
    pub(super) permissions: Permissions,
    pub(super) hold: bool,
}

impl Default for Mode {
    fn default() -> Self {
        Mode {
            permissions: Permissions::default(),
            hold: true,
        }
    }
}

/// The mode a task runs under, resolved in one place: the task's policy and hold when it has
/// them, else the worker's.
fn effective_mode(worker: Mode, task: Option<&fleetos_store::Task>) -> Mode {
    let permissions = task
        .and_then(|t| t.policy.as_deref())
        .and_then(|p| p.parse().ok())
        .unwrap_or(worker.permissions);
    Mode {
        permissions,
        hold: task.and_then(|t| t.hold).unwrap_or(worker.hold),
    }
}

/// What the approval policy does with a request.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Allow it now, by this rule.
    Allow(String),
    /// Leave it to the approver, with why the policy held it if it did.
    Ask(Option<String>),
}

/// Whether a request is allowed at once or goes to the approver, under `mode`.
fn approval_verdict(
    mode: Mode,
    cwd: &std::path::Path,
    tool: &str,
    full: &str,
    hold: &policy::Hold,
    allow_tools: &[String],
    extra: policy::Extra,
) -> Verdict {
    match mode.permissions {
        // Bypass never asks; if it got here, a person is the safest answer.
        Permissions::Ask | Permissions::Bypass => Verdict::Ask(None),
        Permissions::Worktree => match policy::decide(cwd, tool, full, hold, allow_tools, extra) {
            policy::Decision::Allow(rule) => Verdict::Allow(rule),
            policy::Decision::Ask(why) => Verdict::Ask(Some(why)),
        },
        // As under worktree, a hold rule wins over `[policy] allow_tools`.
        Permissions::Auto => {
            if mode.hold
                && let Some(why) = policy::held_in(cwd, tool, full, hold)
                    .or_else(|| policy::touches_real_fleetos(tool, full))
            {
                return Verdict::Ask(Some(why));
            }
            if policy::tool_allowed(allow_tools, tool) {
                return Verdict::Allow("allowed_tool".into());
            }
            Verdict::Allow("auto".into())
        }
    }
}

/// Where a new worker goes in the supervision tree.
enum Under {
    /// Spawned by this supervisor.
    Supervisor(String),
    /// Takes over from a worker of this lineage: the same supervisor, at the same depth.
    Lineage(Vec<String>),
}

/// A refusal by a limit of DESIGN.md section 10. The message starts with the reason, as an MCP
/// tool's error is only the message.
fn refused(reason: &str, why: String) -> RpcError {
    RpcError::app(reason, format!("{reason}: {why}"))
}

/// The session `row` can go on with. A claude session that was never sent a message has no
/// transcript, and `claude --resume` of it exits at once: such a worker starts anew.
fn resumable(row: &fleetos_store::Worker) -> Option<String> {
    row.session.clone().filter(|s| row.kind != AgentKind::Claude || claude_transcript_exists(s))
}

/// Whether claude wrote a transcript for `session`: `<config>/projects/<project>/<session>.jsonl`,
/// the config dir being `CLAUDE_CONFIG_DIR` or `~/.claude`.
fn claude_transcript_exists(session: &str) -> bool {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".claude")));
    let Some(projects) = config.map(|c| c.join("projects")) else {
        // Nowhere to look: resume, as before.
        return true;
    };
    let file = format!("{session}.jsonl");
    std::fs::read_dir(&projects)
        .into_iter()
        .flatten()
        .flatten()
        .any(|dir| dir.path().join(&file).is_file())
}

/// The lineage of a row older than the column, from the stored rows above it.
fn stored_lineage(row: &fleetos_store::Worker, rows: &[fleetos_store::Worker]) -> Vec<String> {
    let mut lineage = vec![row.supervisor.clone()];
    while let Some(above) = rows.iter().find(|r| r.name == lineage[0]) {
        if !above.lineage.is_empty() {
            lineage.splice(0..0, above.lineage.iter().cloned());
            break;
        }
        // A reused name can close a circle.
        if above.supervisor == row.name || lineage.contains(&above.supervisor) {
            break;
        }
        lineage.insert(0, above.supervisor.clone());
    }
    lineage
}

/// What a worker is steered with before a cancel with wrap-up (DESIGN.md section 9.7).
const WRAP_UP: &str = "Stop now: commit your work in progress as a WIP commit and write a \
handoff note: what is done, what you tried, what is next.";

/// Longest the wrap-up turn may take before it is interrupted.
const WRAP_UP_WALL: Duration = Duration::from_secs(120);

/// The caller acting through the CLI, outside any agent session.
pub(super) const HUMAN: &str = "human";

/// Longest the `[notify]` command may run.
const NOTIFY_WALL: Duration = Duration::from_secs(30);

/// Seconds to wait for a CLI to honor `Command::Cancel` before failing the task and killing the worker.
const CANCEL_ESCALATE_S: u64 = 30;

#[derive(Deserialize)]
pub(super) struct ModelsParams {
    kind: AgentKind,
}

#[derive(Deserialize)]
pub(super) struct SpawnParams {
    #[serde(rename = "as")]
    caller: String,
    kind: AgentKind,
    cwd: Option<String>,
    tier: Option<Tier>,
    model: Option<String>,
    /// Reasoning effort over the tier's; not for opencode (specs/model-choice.md R-002).
    effort: Option<String>,
    #[serde(default)]
    worktree: bool,
    /// Where the worktree's branch starts, as git names a commit (`origin/dev`); a remote's
    /// branch is fetched first. The repository's HEAD without it.
    base: Option<String>,
    /// How its approval requests are answered; `[policy] default`, else ask, without it.
    permissions: Option<Permissions>,
    /// Whether `[policy] hold` rules apply under `auto`; true without it.
    hold: Option<bool>,
    /// Run the CLI's own default model when the tier has none for this kind.
    #[serde(default)]
    allow_default_model: Option<bool>,
    /// What it is for, in at most 4 words: it is named `<kind>.<words-joined-by-dashes>`
    /// instead of `<kind>.<project>.w<n>`.
    name: Option<String>,
    /// Spawn it under this local worker or live agent session instead of the caller. Only the
    /// human may (DESIGN.md section 16.24).
    supervisor: Option<String>,
    /// Run its real TUI in a terminal (true) or headless (false), whatever config
    /// `[workers] terminal` says. For the kinds whose definition has `terminal`
    /// (DESIGN.md section 16.27).
    interactive: Option<bool>,
    /// `"all"`: start every MCP server the user's own session has, claude.ai connectors
    /// included, instead of only `[workers] mcp` (DESIGN.md section 16.32).
    #[serde(default)]
    mcp: Option<String>,
    /// Options of the agent's own program (specs/agent-args.md).
    #[serde(default)]
    args: Option<Vec<String>>,
}

/// The longest name a spawn may give, in words.
const NAME_WORDS: usize = 4;

/// `add receipt function` as a worker name's part: lowercase words of letters and digits,
/// joined by dashes. Words are what spaces split, so a ticket key or a name with dashes
/// (`CPL-2579 drop ngmis-admin`) is one word each and keeps its dashes inside. Refused when it
/// has no letters or digits, or more than [`NAME_WORDS`] words.
pub(super) fn name_part(name: &str) -> Result<String, RpcError> {
    let words: Vec<String> = name
        .split_whitespace()
        .map(|w| {
            // `-`, `_` and `.` inside a word become one dash; other characters are dropped.
            let mut part = String::new();
            for c in w.chars() {
                if c.is_ascii_alphanumeric() {
                    part.push(c.to_ascii_lowercase());
                } else if matches!(c, '-' | '_' | '.') && !part.is_empty() && !part.ends_with('-')
                {
                    part.push('-');
                }
            }
            part.trim_end_matches('-').to_owned()
        })
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return Err(RpcError::invalid_params(format!(
            "name {name:?} has no letters or digits to name a worker by"
        )));
    }
    if words.len() > NAME_WORDS {
        return Err(RpcError::invalid_params(format!(
            "name {name:?} has {} words; a worker's name is at most {NAME_WORDS} (words are \
             split by spaces)",
            words.len()
        )));
    }
    Ok(words.join("-"))
}

#[derive(Deserialize)]
pub(super) struct DispatchParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    prompt: String,
    approvals: Option<String>,
    policy: Option<String>,
    /// Whether `[policy] hold` rules apply to this task under `auto`; the worker's without it.
    hold: Option<bool>,
    wall_s: Option<u64>,
    check: Option<String>,
    /// Paths outside the worker's directory the worktree policy lets it read, or also write:
    /// a list, or one comma-separated string.
    #[serde(default, deserialize_with = "paths")]
    allow_read: Vec<String>,
    #[serde(default, deserialize_with = "paths")]
    allow_write: Vec<String>,
    /// Start the task in a new session: a new worker of the same kind and model in this
    /// worker's directory takes over from it, which must be idle.
    #[serde(default)]
    fresh: bool,
    /// The finish condition, told to the worker with the prompt (DESIGN.md 16.14).
    done_when: Option<String>,
    /// Steer the worker after this many tool calls without a file change; `0` is off. The
    /// `[workers]` default without it.
    max_steps_without_change: Option<u32>,
    /// `json`: the final text ends with one JSON object, stored as the task's `result_json`.
    expects: Option<String>,
    /// The shape of that object: text, or a JSON value taken as its text.
    shape: Option<Value>,
    /// The pull request the task is about: a URL or a number.
    pr: Option<String>,
    /// `implementer` or `reviewer`: whose the pull request is, for the task.
    role: Option<String>,
    /// Files that go with the prompt (specs/message-files.md).
    #[serde(default)]
    files: Vec<String>,
}

/// A list of paths, or one string of them separated by commas.
fn paths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Paths {
        List(Vec<String>),
        Text(String),
    }
    Ok(match Option::<Paths>::deserialize(d)? {
        Some(Paths::List(list)) => list,
        Some(Paths::Text(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect(),
        None => Vec::new(),
    })
}

/// The allowed paths of a dispatch, each absolute (or under `~`), and none of them the whole
/// disk or the home directory, which would leave the policy nothing to hold.
fn allow_paths(read: &[String], write: &[String]) -> Result<fleetos_store::AllowPaths, RpcError> {
    let clean = |paths: &[String]| -> Result<Vec<String>, RpcError> {
        paths
            .iter()
            .map(|p| {
                let p = p.trim().trim_end_matches('/');
                let absolute = p.starts_with('/') || p.starts_with("~/");
                if !absolute || matches!(p, "" | "~") {
                    return Err(RpcError::invalid_params(format!(
                        "allowed path {p:?} must be an absolute path below / or ~"
                    )));
                }
                if p.split('/').any(|part| part == "..") {
                    return Err(RpcError::invalid_params(format!(
                        "allowed path {p:?} must not climb with .."
                    )));
                }
                Ok(p.to_owned())
            })
            .collect()
    };
    Ok(fleetos_store::AllowPaths {
        read: clean(read)?,
        write: clean(write)?,
    })
}

#[derive(Deserialize)]
pub(super) struct StatusParams {
    worker: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TasksParams {
    limit: Option<u32>,
}

#[derive(Deserialize)]
pub(super) struct ResultParams {
    pub(super) task: Uuid,
}

#[derive(Deserialize)]
pub(super) struct WatchParams {
    task: Uuid,
    #[serde(default)]
    since: i64,
    #[serde(default)]
    timeout_s: u64,
}

#[derive(Deserialize)]
pub(super) struct EventsParams {
    /// The cursor of an earlier answer; without it, the latest events.
    since: Option<i64>,
    worker: Option<String>,
    kinds: Vec<String>,
    #[serde(default)]
    timeout_s: u64,
}

#[derive(Deserialize)]
pub(super) struct SteerParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
    text: String,
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ApproveParams {
    #[serde(rename = "as")]
    caller: String,
    request_id: String,
    allow: bool,
    note: Option<String>,
    /// With `allow`: allow the same tool for the rest of this task without asking.
    #[serde(default)]
    for_task: bool,
    /// Files that go with the note.
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct TaskParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
    #[serde(default)]
    wrap_up: bool,
}

#[derive(Deserialize)]
pub(super) struct HandoverParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
    /// An agent kind to spawn, or an existing worker.
    to: String,
    #[serde(default)]
    kill_old: bool,
}

/// What a handover does once the old task has ended.
struct Handover {
    old: fleetos_store::Task,
    old_cwd: String,
    /// Tell the old worker's slot apart from a later one under the same name.
    old_commands: mpsc::UnboundedSender<Command>,
    next: Uuid,
    worker: String,
    by: String,
    kill_old: bool,
}

/// The original prompt plus what the next worker needs to carry on.
fn handover_prompt(
    prompt: &str,
    worker: &str,
    cwd: &str,
    head: Option<&str>,
    note: Option<&str>,
) -> String {
    let head = head.map_or_else(String::new, |h| format!("HEAD commit there: {h}\n"));
    let note = note
        .filter(|n| !n.trim().is_empty())
        .unwrap_or("(none: check the directory for what was already done)");
    format!(
        "{prompt}\n\n## Handover from {worker}\n\n\
         {worker} worked on this task in {cwd} and was stopped. Continue from where it left off.\n\
         {head}\nHandoff note:\n{note}\n"
    )
}

/// The HEAD commit of `cwd`, or `None` when it is not in a git repository.
async fn head_commit(cwd: &str) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[derive(Deserialize)]
pub(super) struct PruneParams {
    #[serde(rename = "as")]
    caller: String,
    /// Only workers that exited longer ago than this, as `30m` or `7d`; all without it.
    older_than: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct AdoptParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    /// The new supervisor: a local worker, a live agent session, or `human`.
    to: String,
}

#[derive(Deserialize)]
pub(super) struct KillParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
}

impl KillParams {
    pub(super) fn by_human(worker: &str) -> KillParams {
        KillParams {
            caller: HUMAN.to_owned(),
            worker: worker.to_owned(),
        }
    }
}

/// The body of the supervisor mail for a worker event (DESIGN.md section 9.6): one line of
/// state, then the detail. `None` for an event the supervisor is not mailed about.
///
/// The body stays within [`nudge::BODY_MAX`] characters (DESIGN.md 16.8): a long final text,
/// request detail or stderr is cut, with a note saying where the whole of it is. Only that part
/// is cut, never the lines around it: the state, the `request_id`, why the policy held the
/// request and how to answer.
fn mail_text(task: Option<Uuid>, worker: &str, kind: &str, data: &Value) -> Option<String> {
    let field = |key: &str| data[key].as_str().unwrap_or("");
    let subject = match task {
        Some(id) => format!("task {id} on {worker}"),
        None => format!("worker {worker}"),
    };
    // Where the whole text is: the task's events and result, or the worker's events.
    let whole = match task {
        // A final text is read whole with fleetos_result (DESIGN.md 16.14).
        Some(id) if kind == "turn_ended" => format!("fleetos_result {id}"),
        Some(id) => format!("fleetos_watch {id}"),
        None => format!("fleetos events --worker {worker}"),
    };
    // `long` between `before` and `after`, cut to what the other two leave of the cap.
    let fit = |before: String, long: &str, after: String| {
        let fixed = before.chars().count() + after.chars().count();
        let long = nudge::capped(long, nudge::BODY_MAX.saturating_sub(fixed), &whole);
        format!("{before}{long}{after}")
    };
    Some(match kind {
        "turn_ended" => {
            let limit = match data["usage_limit"]["resets"].as_str() {
                Some(at) => format!("\nusage limit: resets {at}; dispatch it again after that."),
                None if data["usage_limit"].is_object() => {
                    "\nusage limit: dispatch it again once it resets.".to_owned()
                }
                None => String::new(),
            };
            // The JSON a task was asked to end with is data, never cut.
            let json = match data.get("result_json") {
                Some(v) if !v.is_null() => format!("\n{}", result::json_mail_line(Some(v))),
                _ if data["expects"] == "json" => format!("\n{}", result::json_mail_line(None)),
                _ => String::new(),
            };
            let body = fit(
                format!("{subject}: {}\n", field("outcome")),
                field("text"),
                limit,
            );
            format!("{body}{json}")
        }
        "stalled" => format!("{subject}: {}", field("note")),
        "approval_needed" => {
            let id = field("request_id");
            let sup = field("supervisor");
            let human_sup = sup == HUMAN || sup.starts_with("human@");
            let answer = if field("approvals") == HUMAN || human_sup {
                "Only the human can answer it, with `fleetos approve` on the CLI.".to_owned()
            } else {
                format!("Answer with fleetos_approve: request_id {id}, allow true or false.")
            };
            let held = match data["held_by_policy"].as_str() {
                Some(why) => format!(
                    "held by the {} policy: {why}\n",
                    data["policy"].as_str().unwrap_or("worktree")
                ),
                None => String::new(),
            };
            fit(
                format!("{subject}: needs approval\ntool: {}\ndetail: ", field("tool")),
                field("detail"),
                format!("\nrequest_id: {id}\n{held}{answer}"),
            )
        }
        // Sent after the worker's supervisor changed, so it reaches the new one.
        "adopted" => format!(
            "{subject}: now supervised by you, moved from {} by {}. Its unfinished tasks and \
             open approvals come to you; fleetos_status shows it.",
            field("from"),
            field("by")
        ),
        "exited" => fit(
            format!("{subject}: exited\nexit code {}: ", data["code"]),
            field("stderr"),
            String::new(),
        ),
        _ => return None,
    })
}

/// Replace the prompt in a `dispatched` event's data with its length, `prompt_chars`.
fn shorten_prompt(event: &mut fleetos_store::TaskEvent) {
    if event.kind != "dispatched" {
        return;
    }
    let prompt = event.data.as_object_mut().and_then(|d| d.remove("prompt"));
    if let Some(prompt) = prompt.as_ref().and_then(Value::as_str) {
        event.data["prompt_chars"] = json!(prompt.chars().count());
    }
}

/// Why a turn failed, as far as its text tells.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The API or the network failed for a moment: the same turn is worth trying again.
    Transient,
    /// The account's usage limit; `resets` as the CLI words it (`11pm (Asia/Jakarta)`).
    UsageLimit { resets: Option<String> },
    /// The work itself failed.
    Other,
}

/// What a failed turn's text says of its cause. Only the CLI's own error lines count: an
/// `API Error:` with a network or server cause, or the usage limit notice, as real runs print
/// them (`API Error: Can't reach the API server ... (ENOTFOUND)`, `You've hit your 5-hour
/// limit · resets 11pm (Asia/Jakarta) · out of usage credits`).
pub(super) fn classify_failure(text: &str) -> Failure {
    let t = text.trim();
    let lower = t.to_lowercase();
    if lower.contains("hit your") && lower.contains("limit") || lower.contains("usage limit reached") {
        let resets = t
            .split_once("resets ")
            .map(|(_, rest)| rest.split(" ·").next().unwrap_or(rest).trim().to_owned())
            .filter(|r| !r.is_empty());
        return Failure::UsageLimit { resets };
    }
    const PASSING: [&str; 14] = [
        "enotfound", "econnreset", "econnrefused", "etimedout", "eai_again", "can't reach",
        "connection error", "overloaded", "timed out", "internal server error", " 500", " 502",
        " 503", " 529",
    ];
    if lower.starts_with("api error") && PASSING.iter().any(|p| lower.contains(p)) {
        return Failure::Transient;
    }
    Failure::Other
}

/// The most kept of one thing said, in characters: the person reads it whole on the page.
const SAID_MAX: usize = 20_000;

/// What a worker is told when its turn is tried again.
const RETRY_PROMPT: &str = "Your last turn stopped on an API or network error. Carry on with \
the task from where you were; do not repeat work that is already done.";

fn outcome_state(o: Outcome) -> &'static str {
    match o {
        Outcome::Done => "done",
        Outcome::Cancelled => "cancelled",
        Outcome::Failed => "failed",
    }
}

/// The project a worker in `cwd` belongs to: the folder's name, or for a FleetOS worktree
/// (`<repo>/.fleetos/worktrees/<worker>`) the repo's, so a worker started there (a handover) is
/// named after the project, not after the worker whose worktree it is.
fn project_of(cwd: &str) -> String {
    let path = std::path::Path::new(cwd);
    let base = cwd
        .find("/.fleetos/worktrees/")
        .map_or(path, |i| std::path::Path::new(&cwd[..i]));
    fleetos_store::clean_project(
        base.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .as_deref()
            .unwrap_or("default"),
    )
}

/// The top of the git repository that holds `cwd`.
pub(super) fn repo_root(cwd: &str) -> Result<String, RpcError> {
    let root = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| RpcError::app("worktree_failed", format!("cannot run git: {e}")))?;
    if !root.status.success() {
        let stderr = String::from_utf8_lossy(&root.stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            format!("git rev-parse failed with status {}", root.status)
        } else {
            stderr
        };
        return Err(RpcError::app(
            "worktree_failed",
            format!("cwd {cwd} is not in a git repository: {message}"),
        ));
    }
    Ok(String::from_utf8_lossy(&root.stdout).trim().to_owned())
}

/// Where a worker's worktree goes, and its branch.
pub(super) fn worktree_place(root: &str, worker: &str) -> (std::path::PathBuf, String) {
    let path = std::path::Path::new(root)
        .join(".fleetos")
        .join("worktrees")
        .join(worker);
    (path, format!("fleetos/{worker}"))
}

/// Take away the worktree and branch a spawn made for a worker that never started. Neither is
/// forced: git keeps whatever holds work.
fn remove_worktree(root: &str, worker: &str) {
    let (path, branch) = worktree_place(root, worker);
    let remove = [
        std::ffi::OsStr::new("worktree"),
        "remove".as_ref(),
        path.as_os_str(),
    ];
    let delete = ["branch".as_ref(), "-d".as_ref(), branch.as_ref()];
    for args in [remove, delete] {
        let output = std::process::Command::new("git")
            .args(["-C", root])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output();
        let failed = match output {
            Ok(o) if o.status.success() => continue,
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_owned(),
            Err(e) => e.to_string(),
        };
        eprintln!("fleetosd: could not clean up after the failed spawn of {worker}: {failed}");
    }
}

/// Whether a worker named `worker` could get a fresh worktree: neither its directory nor its
/// branch is left over from an earlier worker of that name.
pub(super) fn worktree_free(root: &str, worker: &str) -> bool {
    let (path, branch) = worktree_place(root, worker);
    let branch_exists = std::process::Command::new("git")
        .args(["-C", root, "rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    !path.exists() && !branch_exists
}

/// What `git remote get-url origin` says in `cwd`, without credentials; `None` for no remote.
pub(super) fn git_remote_url(cwd: &str) -> Option<String> {
    let out = git_in(cwd, &["remote", "get-url", "origin"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let url = strip_credentials(String::from_utf8_lossy(&out.stdout).trim());
    (!url.is_empty()).then_some(url)
}

/// The branch checked out in `cwd`; `None` for a detached HEAD or no repository.
fn git_branch(cwd: &str) -> Option<String> {
    let out = git_in(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !b.is_empty() && b != "HEAD").then_some(b)
}

/// `url` without a `user:pass@` or `token@` before the host (`scheme://user:pass@host/x`).
fn strip_credentials(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
        if let Some((_, host)) = authority.rsplit_once('@') {
            // ssh://git@host keeps its user: it is a login name, not a secret.
            if scheme != "ssh"
                || authority
                    .split_once('@')
                    .is_some_and(|(u, _)| u.contains(':'))
            {
                return if path.is_empty() && !rest.contains('/') {
                    format!("{scheme}://{host}")
                } else {
                    format!("{scheme}://{host}/{path}")
                };
            }
        }
    }
    url.to_string()
}

/// The pull request number at the end of a URL (`/pull/12`, `/pulls/12`, `/pull-requests/12`).
fn pr_number(pr: &str) -> Option<&str> {
    let pr = pr.trim().trim_end_matches('/');
    let last = pr.rsplit('/').next()?;
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        let before = pr[..pr.len() - last.len()].trim_end_matches('/');
        if before.is_empty()
            || before.ends_with("/pull")
            || before.ends_with("/pulls")
            || before.ends_with("/pull-requests")
        {
            return Some(last);
        }
    }
    None
}

/// Whether two pull request names are the same one: by full URL when both are URLs, by
/// number when one is a bare number.
fn same_pr(a: &str, b: &str) -> bool {
    let (a, b) = (
        a.trim().trim_end_matches('/'),
        b.trim().trim_end_matches('/'),
    );
    let url = |x: &str| x.contains("://");
    if url(a) && url(b) {
        return a.eq_ignore_ascii_case(b);
    }
    match (pr_number(a), pr_number(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// The warning for naming `pr` on `worker` when an unfinished task of another worker names it
/// as its implementer (a task without a role counts as one). A bare number matches only a
/// task in the same repo.
fn owner_conflict(
    worker: &str,
    repo: Option<&str>,
    pr: &str,
    open: &[fleetos_store::Task],
) -> Option<String> {
    open.iter()
        .filter(|t| t.worker != worker)
        .filter(|t| matches!(t.owner.role.as_deref(), None | Some("implementer")))
        .find(|t| {
            let Some(other) = t.owner.pr.as_deref() else {
                return false;
            };
            let bare = !pr.contains("://") || !other.contains("://");
            (!bare || repo.is_none() || t.owner.repo.is_none() || repo == t.owner.repo.as_deref())
                && same_pr(pr, other)
        })
        .map(|t| {
            format!(
                "PR {pr} is owned by {} (implementer, task {})",
                t.worker, t.id
            )
        })
}

/// git in `root`, as the daemon runs it: never in a repository the environment names.
fn git_in(root: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("git")
        .args(["-C", root])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
}

/// Make `base` ready to start a worktree from: a remote's branch (`origin/dev`) is fetched
/// first, so it is that remote's latest, and it must name a commit then.
fn prepare_base(root: &str, base: &str) -> Result<(), RpcError> {
    let base = base.trim();
    if base.is_empty() || base.starts_with('-') || base.chars().any(char::is_whitespace) {
        return Err(RpcError::invalid_params(format!(
            "base {base:?} is not a branch, tag or commit"
        )));
    }
    let failed = |what: &str, out: &std::process::Output| {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        RpcError::app("worktree_failed", format!("{what}: {stderr}"))
    };
    let run = |args: &[&str]| {
        git_in(root, args)
            .map_err(|e| RpcError::app("worktree_failed", format!("cannot run git: {e}")))
    };
    let remotes = run(&["remote"])?;
    let remotes = String::from_utf8_lossy(&remotes.stdout).into_owned();
    if let Some((remote, branch)) = base.split_once('/')
        && remotes.lines().any(|r| r == remote)
    {
        let out = run(&["fetch", "--quiet", remote, branch])?;
        if !out.status.success() {
            return Err(failed(&format!("cannot fetch {base}"), &out));
        }
    }
    let commit = format!("{base}^{{commit}}");
    let out = run(&["rev-parse", "--verify", "--quiet", &commit])?;
    if !out.status.success() {
        return Err(RpcError::invalid_params(format!(
            "base {base} is not a branch, tag or commit in {root}"
        )));
    }
    Ok(())
}

/// Make the worktree and branch of `worker`, from `base` or else the repository's HEAD. git
/// runs the repository's `post-checkout` hook there, so when a worker asked for the spawn
/// (`spawner`) the hook runs as that worker, like its shell and its done check (DESIGN.md
/// section 10), and not as the human.
pub(super) fn create_worktree(
    root: &str,
    worker: &str,
    spawner: Option<&str>,
    base: Option<&str>,
    delegated: &identity::Delegated,
) -> Result<(String, String), RpcError> {
    let (path, branch) = worktree_place(root, worker);
    let parent = path.parent().ok_or_else(|| {
        RpcError::app("worktree_failed", "worktree path has no parent directory")
    })?;
    std::fs::create_dir_all(parent).map_err(|e| {
        RpcError::app(
            "worktree_failed",
            format!("cannot create worktree parent: {e}"),
        )
    })?;
    // The copies are no part of the person's repository: git there does not list them.
    let ignore = std::path::Path::new(root).join(".fleetos").join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "*\n");
    }
    let mut git = std::process::Command::new("git");
    git.args(["-C", root, "worktree", "add"])
        .arg(&path)
        .args(["-b", &branch])
        .args(base.map(str::trim))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    if let Some(spawner) = spawner {
        git.env("FLEETOS_WORKER", spawner).env("FLEETOS_MANAGED", "1");
    }
    let cannot = |e: std::io::Error| {
        RpcError::app(
            "worktree_failed",
            format!("cannot run git worktree add: {e}"),
        )
    };
    let child = git
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(cannot)?;
    // Its hooks run for the spawner: the `fleetos` CLI in them is that worker.
    let _as_spawner = spawner.map(|s| delegated.hold(Some(child.id()), s));
    let output = child.wait_with_output().map_err(cannot)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            format!("git worktree add failed with status {}", output.status)
        } else {
            stderr
        };
        return Err(RpcError::app("worktree_failed", message));
    }
    Ok((path.display().to_string(), branch))
}

impl Daemon {
    /// Whether `name` supervises `worker`, directly or from higher up.
    pub(super) fn is_above(&self, name: &str, worker: &str) -> bool {
        self.workers()
            .get(worker)
            .is_some_and(|w| w.lineage.iter().any(|a| a == name))
    }

    pub(super) fn workers(&self) -> MutexGuard<'_, Workers> {
        self.workers.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What mail delivery needs to judge supervisor mail: the request ids of every open
    /// approval, and each worker's supervisor. Taken before the store is locked.
    pub(super) fn mail_snapshot(&self) -> nudge::MailSnapshot {
        let workers = self.workers();
        nudge::MailSnapshot {
            open: workers
                .values()
                .flat_map(|w| w.approvals.keys().cloned())
                .collect(),
            supervisors: workers
                .iter()
                .map(|(n, w)| (n.clone(), w.info.supervisor.clone()))
                .collect(),
        }
    }

    /// Whether any worker is still live (not `exited`).
    pub(super) fn has_live_workers(&self) -> bool {
        self.workers().values().any(|w| w.info.state != "exited")
    }

    pub(super) fn event(self: &Arc<Self>, task: Option<Uuid>, worker: &str, kind: &str, data: Value) {
        // The model of this moment: the name may later be another worker's.
        let model = self.workers().get(worker).map(|w| w.info.stamp());
        self.event_of(task, worker, model.as_deref(), kind, data);
    }

    /// [`Daemon::event`] of a worker that ran `model`: empty for none, `None` when no worker
    /// of that name is known.
    pub(super) fn event_of(
        self: &Arc<Self>,
        task: Option<Uuid>,
        worker: &str,
        model: Option<&str>,
        kind: &str,
        data: Value,
    ) {
        let now = OffsetDateTime::now_utc();
        let added = self
            .store()
            .add_event(task, worker, kind, &data, model, now);
        if let Err(e) = added {
            eprintln!("fleetosd: could not record {kind} for {worker}: {e}");
        }
        self.measure_event(task, worker, kind, &data, now);
        self.report(task, worker, kind, &data);
        // Its state may have changed with this event: its Rex panes follow (specs/rex.md).
        self.sync_rex_labels(worker);
        self.notify.notify_waiters();
    }

    /// Tell whoever must know about an event that needs the supervisor: an agent supervisor
    /// gets a `tell` from the worker in its inbox, on thread = the task id; the human gets the
    /// `[notify]` command, for a task with `human` approvals or a human supervisor. The caller
    /// wakes the waiters.
    fn report(self: &Arc<Self>, task: Option<Uuid>, worker: &str, kind: &str, data: &Value) {
        let Some(text) = mail_text(task, worker, kind, data) else {
            return;
        };
        // A task's mail goes to whoever dispatched it, the rest to the worker's supervisor.
        let found = match task {
            Some(id) => self
                .store()
                .task(id)
                .ok()
                .flatten()
                .map(|t| (t.supervisor, t.approvals == HUMAN)),
            None => self
                .workers()
                .get(worker)
                .map(|w| (w.info.supervisor.clone(), false)),
        };
        let Some((supervisor, human_approvals)) = found else {
            return;
        };
        let remote_human = supervisor
            .split_once('@')
            .and_then(|(name, host)| (name == HUMAN).then_some(host));
        if human_approvals || supervisor == HUMAN || remote_human.is_some() {
            let mut event = json!({ "worker": worker, "task": task, "kind": kind, "text": text });
            for key in ["request_id", "outcome"] {
                if let Some(v) = data.get(key) {
                    event[key] = v.clone();
                }
            }
            if human_approvals || supervisor == HUMAN {
                self.notify_human(event.clone());
            }
            if let Some(host) = remote_human {
                self.notify_remote_human(host, event);
            }
        }
        let mut env = Envelope::new(
            Address::Endpoint {
                name: worker.to_owned(),
                host: None,
            },
            Address::Endpoint {
                name: supervisor.clone(),
                host: None,
            },
            MessageKind::Tell,
            text,
        );
        if let Some(id) = task {
            env.thread = id;
        }
        // What the mail is about, for delivery to judge (DESIGN.md 9.6).
        env.data = Some(match data.get("request_id").filter(|_| kind == "approval_needed") {
            Some(id) => json!({ "mail": kind, "request_id": id }),
            None => json!({ "mail": kind }),
        });
        self.mail_supervisor(&supervisor, env);
    }

    /// Run the `[notify]` command, if any, with `event` as JSON on its stdin. It runs on its
    /// own task, so it never blocks the daemon; a failure is only logged.
    pub(super) fn notify_human(&self, event: Value) {
        let Some((program, args)) = self.cfg.notify.command.split_first() else {
            return;
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        let program = program.clone();
        tokio::spawn(async move {
            let run = async {
                let mut child = command.spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    // A command may exit without reading it all; its exit status decides.
                    let _ = stdin.write_all(event.to_string().as_bytes()).await;
                }
                child.wait().await
            };
            // Timing out drops `run`, which kills the child (kill_on_drop).
            match tokio::time::timeout(NOTIFY_WALL, run).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => eprintln!("fleetosd: notify command {program}: {status}"),
                Ok(Err(e)) => eprintln!("fleetosd: notify command {program}: {e}"),
                Err(_) => eprintln!(
                    "fleetosd: notify command {program}: killed after {}s",
                    NOTIFY_WALL.as_secs()
                ),
            }
        });
    }

    /// What the telemetry keeps of a worker with its tasks: its kind, its root supervisor and
    /// its model, empty for none.
    pub(super) fn measured_worker(&self, name: &str) -> Option<(AgentKind, String, String)> {
        let workers = self.workers();
        let info = &workers.get(name)?.info;
        Some((info.kind, info.root.clone(), info.stamp()))
    }

    /// Whether `name` is a worker of this daemon that is running or being launched.
    pub(super) fn is_worker(&self, name: &str) -> bool {
        let workers = self.workers();
        let launching = workers.reserved.get(name).is_some_and(Option::is_some);
        launching || workers.get(name).is_some_and(|w| w.info.state != "exited")
    }

    /// A caller on this machine other than the human: one of this daemon's workers, whose
    /// shell may call with no endpoint of its own, or a live endpoint.
    pub(super) fn check_local_caller(&self, caller: &str) -> Result<(), RpcError> {
        if self.is_worker(caller) {
            return Ok(());
        }
        self.check_caller(&self.store(), caller)
    }

    /// The endpoint making the call, or `None` when there is none here: for the human at the
    /// CLI, for a caller on a paired host (`<endpoint>@<host>`, which `on_control` sets), and
    /// for a worker without `fleetos mcp`.
    pub(super) fn actor(&self, caller: &str) -> Result<Option<fleetos_store::Endpoint>, RpcError> {
        if caller == HUMAN || caller.contains('@') {
            return Ok(None);
        }
        self.check_local_caller(caller)?;
        self.store().endpoint(caller).map_err(store_err)
    }

    /// The human and every supervisor above a worker may control it (DESIGN.md section 10):
    /// its own, and theirs up to the root. Never the worker itself.
    fn check_supervisor(slot: &WorkerSlot, caller: &str) -> Result<(), RpcError> {
        let WorkerInfo {
            name, supervisor, ..
        } = &slot.info;
        let above = caller == supervisor || slot.lineage.iter().any(|a| a == caller);
        if caller == HUMAN || (above && caller != name) {
            Ok(())
        } else {
            Err(RpcError::app(
                "not_supervisor",
                format!("{name} is supervised by {supervisor}"),
            ))
        }
    }

    /// Whether a supervisor above `worker` is a caller on the paired host `host`.
    pub(super) fn has_supervisor_from(&self, worker: &str, host: &str) -> bool {
        let workers = self.workers();
        let lineage = workers.get(worker).map(|w| &w.lineage);
        lineage.is_some_and(|l| l.iter().any(|a| super::mesh::supervised_from(a, host)))
    }

    /// The depth and supervisor of the worker that a task made at `made` was given to, or
    /// `None` once it is forgotten: a worker started after the task only has its name.
    pub(super) fn place_of(&self, worker: &str, made: OffsetDateTime) -> Option<(usize, String)> {
        let workers = self.workers();
        let info = &workers.get(worker)?.info;
        (info.started_at <= made).then(|| (info.depth, info.supervisor.clone()))
    }

    /// Stop the live workers under `name`, and `name` itself if it is one, deepest first: each
    /// depth is gone before the one above is told to stop, so none is left without its
    /// supervisor. Their stored rows go, so a restart brings none back; `name`'s own row is
    /// the caller's to keep or drop. Returns who is being stopped, in that order.
    fn stop_tree(self: &Arc<Self>, name: &str, by: &str) -> Vec<String> {
        let mut targets: Vec<Target> = self
            .workers()
            .slots
            .iter_mut()
            .filter(|(n, w)| {
                w.info.state != "exited" && (*n == name || w.lineage.iter().any(|a| a == name))
            })
            .map(|(n, w)| {
                w.stopping = true;
                Target {
                    depth: w.lineage.len(),
                    name: n.clone(),
                    commands: w.commands.clone(),
                    kill: w.kill.take(),
                }
            })
            .collect();
        targets.sort_by(|a, b| b.depth.cmp(&a.depth).then_with(|| a.name.cmp(&b.name)));
        for t in targets.iter().filter(|t| t.name != name) {
            if let Err(e) = self.store().delete_worker(&t.name) {
                eprintln!("fleetosd: could not forget worker {}: {e}", t.name);
            }
            if t.kill.is_some() {
                let data = json!({ "by": by, "under": name });
                self.event(None, &t.name, "kill_requested", data);
            }
        }
        let stopped = targets.iter().map(|t| t.name.clone()).collect();
        if !targets.is_empty() {
            tokio::spawn(self.clone().stop_in_order(targets));
        }
        stopped
    }

    /// Kill `targets`, which are sorted deepest first, one depth at a time.
    async fn stop_in_order(self: Arc<Self>, mut targets: Vec<Target>) {
        while let Some(depth) = targets.first().map(|t| t.depth) {
            let level = targets.iter().take_while(|t| t.depth == depth).count();
            let mut waiting = Vec::with_capacity(level);
            for t in targets.drain(..level) {
                if let Some(kill) = t.kill {
                    let _ = kill.send(());
                }
                waiting.push((t.name, t.commands));
            }
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let down = {
                    let workers = self.workers();
                    waiting.iter().all(|(name, commands)| {
                        workers.get(name).is_none_or(|w| {
                            !w.commands.same_channel(commands) || w.info.state == "exited"
                        })
                    })
                };
                if down {
                    break;
                }
                notified.await;
            }
        }
    }

    fn task_row(&self, id: Uuid) -> Result<fleetos_store::Task, RpcError> {
        self.store()
            .task(id)
            .map_err(store_err)?
            .ok_or_else(|| RpcError::app("unknown_task", format!("no task {id}")))
    }

    pub(super) fn spawn_worker(self: &Arc<Self>, p: SpawnParams) -> RpcResult {
        let me = self.actor(&p.caller)?;
        let supervisor = match p.supervisor.as_deref().filter(|s| *s != p.caller) {
            None => p.caller.clone(),
            Some(_) if p.caller != HUMAN => {
                return Err(refused(
                    "supervisor_not_yours",
                    format!(
                        "{} may spawn only under itself; only the human, from their own \
                         terminal, spawns under another supervisor",
                        p.caller
                    ),
                ));
            }
            Some(s) => {
                self.check_local_caller(s)?;
                s.to_owned()
            }
        };
        let cwd = p
            .cwd
            .clone()
            .or_else(|| me.as_ref().and_then(|e| e.cwd.clone()))
            .ok_or_else(|| RpcError::invalid_params("cwd is required"))?;
        if !std::path::Path::new(&cwd).is_dir() {
            return Err(RpcError::invalid_params(format!(
                "{cwd} is not a directory"
            )));
        }
        let named = p.name.as_deref().map(name_part).transpose()?;
        if p.interactive == Some(true) && !p.kind.agent().terminal {
            return Err(RpcError::invalid_params(format!(
                "interactive: {} cannot run its real TUI as a worker; these can: {}",
                p.kind,
                AgentKind::with_terminal()
            )));
        }
        // Without its screen an ACP agent is another command of its program, which does not know
        // the options of the one people use (specs/agent-args.md R-007).
        let screen = p.kind.agent().terminal && p.kind.agent().driver == fleetos_proto::agent::Driver::Acp;
        let interactive = p.interactive.or((screen && p.args.as_ref().is_some_and(|a| !a.is_empty())).then_some(true));
        // A worker has the user's own tools unless asked to be lean (specs/worker-tools.md).
        let mcp_all = match p.mcp.as_deref() {
            None | Some("") | Some("all") => true,
            Some("config") => false,
            Some(other) => {
                return Err(RpcError::invalid_params(format!(
                    "mcp: \"all\" (every server of your own session) or \"config\" ([workers] mcp), not {other:?}"
                )));
            }
        };
        let effort = again::effort_of(p.kind, p.effort)?;
        let choice = ModelChoice {
            tier: p.tier,
            model: p.model.filter(|m| !m.trim().is_empty()),
            effort,
        };
        // No model for this tier and kind: the CLI's own default would run, often its costliest.
        let unmapped = self.cfg.model_for(p.kind, &choice).model.is_none();
        let tier = serde_json::to_value(choice.tier.unwrap_or(self.cfg.defaults.tier))
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let kind = p.kind;
        // One with a model of the person's choice, named in its own configuration, needs none.
        if unmapped && !kind.agent().own_model && !(p.allow_default_model.unwrap_or(false) || self.cfg.tiers.allow_default_model) {
            return Err(RpcError::app(
                "no_model_for_tier",
                format!(
                    "tier {tier} has no model for {kind} in [tiers.{kind}] of config.toml; pass \
                     model, map the tier, or allow_default_model: true to run {kind}'s own \
                     default (often its most costly)"
                ),
            ));
        }
        let mode = Mode {
            permissions: p
                .permissions
                .unwrap_or_else(|| self.live.get().default.unwrap_or_default()),
            hold: p.hold.unwrap_or(true),
        };
        let under = Under::Supervisor(supervisor);
        let base = p.base.filter(|b| !b.trim().is_empty());
        if base.is_some() && !p.worktree {
            return Err(RpcError::invalid_params("base goes with worktree: true"));
        }
        if let Some(base) = &base {
            prepare_base(&repo_root(&cwd)?, base)?;
        }
        let deep = choice.tier == Some(Tier::Deep) && choice.model.is_none();
        let mut out =
            to_value(self.start_worker(p.kind, cwd, choice, under, p.worktree, base, mode, named, interactive, mcp_all, None, p.args.unwrap_or_default())?)?;
        // Said where the choice is made: the tier is most of a worker's cost.
        let mut notes = crate::agents::notes(kind);
        if unmapped {
            notes.push(format!(
                "tier {tier} has no model for {kind} in [tiers.{kind}] of config.toml, so it runs \
                 {kind}'s own default model, which is often its most costly; tell your user"
            ));
        }
        if kind == AgentKind::Pi && mode.permissions != Permissions::Bypass {
            notes.push(format!(
                "{}: pi never asks for permission, so no request reaches FleetOS: the policy and \
                 its hold rules cannot stop a pi worker's tool calls",
                mode.permissions.as_str()
            ));
        }
        if mode.permissions == Permissions::Bypass {
            let never_asks = kind == AgentKind::Pi;
            notes.push(format!(
                "bypass: the worker runs with {kind}'s own permission bypass: its tool calls run \
                 unattended and FleetOS keeps no audit of them{}.",
                if never_asks {
                    format!(" ({kind} never asks for permission anyway)")
                } else {
                    String::new()
                }
            ));
        }
        if deep {
            notes.push(
                "tier deep runs the most capable and most costly model (Opus for claude, about \
                 5x standard per token). Keep it for open design decisions and reviews; spawn \
                 implementation, tests and research on standard, and log reading on fast."
                    .to_owned(),
            );
        }
        if let Some(mcp) = out.as_object_mut().and_then(|o| o.remove("mcp_notes")) {
            let mcp: Vec<String> = serde_json::from_value(mcp).unwrap_or_default();
            if !mcp.is_empty() {
                notes.push(format!("[workers] mcp: {}", mcp.join("; ")));
            }
        }
        // A broken hold rule holds everything; the supervisor should know why, and tell its user.
        for w in &self.live.get().warnings {
            notes.push(format!("config.toml: {w}; tell your user"));
        }
        if !notes.is_empty() {
            out["note"] = json!(notes.join(" "));
        }
        Ok(out)
    }

    /// Start a new worker: name it, give it a worktree when asked, persist it, launch it.
    #[allow(clippy::too_many_arguments)]
    fn start_worker(
        self: &Arc<Self>,
        kind: AgentKind,
        cwd: String,
        choice: ModelChoice,
        under: Under,
        worktree: bool,
        base: Option<String>,
        mode: Mode,
        named: Option<String>,
        terminal: Option<bool>,
        mcp_all: bool,
        session: Option<String>,
        args: Vec<String>,
    ) -> Result<WorkerInfo, RpcError> {
        if let Some(why) = crate::agents::no_work(kind, mode.permissions) {
            return Err(RpcError::app("agent_cannot", why));
        }
        crate::agent_args::check_spawn(&self.cfg.workers, kind, self.in_terminal(kind, terminal), &args)?;
        let lineage = match under {
            Under::Supervisor(supervisor) => self.workers().lineage_under(&supervisor),
            Under::Lineage(lineage) => lineage,
        };
        let supervisor = lineage.last().cloned().unwrap_or_default();
        // The store is not read under the workers lock. A spawn uses no tokens, so spawns
        // side by side cannot pass the budget between them.
        self.check_budget(lineage.first().unwrap_or(&supervisor))?;
        let project = project_of(&cwd);
        let model = self.cfg.model_for(kind, &choice);
        let root = if worktree { Some(repo_root(&cwd)?) } else { None };
        // The first name that can be reserved and, for a worktree, whose directory and branch
        // are not left over from an earlier worker.
        let mut n = 0u32;
        let name = loop {
            n += 1;
            let name = match (&named, n) {
                (Some(part), 1) => format!("{kind}.{part}"),
                (Some(part), n) => format!("{kind}.{part}-{n}"),
                (None, n) => format!("{kind}.{project}.w{n}"),
            };
            if self.reserve_name(&name, &lineage, root.as_deref())? {
                break name;
            }
        };
        let row = fleetos_store::Worker {
            name: name.clone(),
            kind,
            project,
            cwd,
            model: model.model.clone(),
            effort: model.effort.clone(),
            permissions: mode.permissions,
            hold: mode.hold,
            terminal,
            mcp_all,
            supervisor,
            lineage,
            session,
            args,
            worktree: None,
            branch: None,
            exited: false,
            started_at: OffsetDateTime::now_utc(),
        };
        // A spawn that fails gives the name back. One that works has handed it to its slot.
        self.start_reserved(row, root.as_deref(), base.as_deref(), choice)
            .inspect_err(|_| self.workers().release(&name))
    }

    /// Reserve `name` for a spawn below `lineage`, which with `root` needs a fresh worktree
    /// there. An error is a limit that leaves no room, whatever the name.
    fn reserve_name(
        &self,
        name: &str,
        lineage: &[String],
        root: Option<&str>,
    ) -> Result<bool, RpcError> {
        let limits = self.live.get().limits;
        if !self.workers().reserve(name, lineage, &limits)? {
            return Ok(false);
        }
        // git runs outside the workers lock; the reservation keeps the name meanwhile.
        let usable = root.is_none_or(|r| worktree_free(r, name));
        if !usable {
            self.workers().release(name);
        }
        Ok(usable)
    }

    /// Where the budget's window starts and when it starts anew: the local midnights before
    /// and after now for a daily budget, neither for one of all time.
    fn budget_window(&self) -> Option<(OffsetDateTime, OffsetDateTime)> {
        match self.live.get().limits.budget_window {
            BudgetWindow::Day => {
                let start = (self.clock)().replace_time(time::Time::MIDNIGHT);
                Some((start, start + time::Duration::days(1)))
            }
            BudgetWindow::Total => None,
        }
    }

    /// Refuse more work under `root` once its subtree is over `subtree_token_budget`. The
    /// subtrees below it are parts of its own, so none of them can be over while it is not.
    fn check_budget(&self, root: &str) -> Result<(), RpcError> {
        let Some(budget) = self.live.get().limits.subtree_token_budget else {
            return Ok(());
        };
        let window = self.budget_window();
        let since = window.map(|(start, _)| start);
        let used = self.store().root_tokens(root, since).map_err(store_err)?;
        if used > budget {
            let why = match window {
                Some((_, resets)) => {
                    let left = (resets - (self.clock)()).whole_minutes().max(0);
                    format!(
                        "the workers under {root} have used {used} tokens today, over the \
                         subtree_token_budget of {budget} a day; it resets at local midnight, \
                         in {} h {} min",
                        left / 60,
                        left % 60
                    )
                }
                None => format!(
                    "the workers under {root} have used {used} tokens, over the \
                     subtree_token_budget of {budget}; it does not reset \
                     (budget_window = \"total\")"
                ),
            };
            return Err(refused("budget_exceeded", why));
        }
        Ok(())
    }

    /// The models `kind`'s CLI offers, the efforts it takes, and what each tier runs
    /// (specs/model-choice.md R-001).
    pub(super) async fn models(&self, p: ModelsParams) -> RpcResult {
        let models = self
            .models
            .get(p.kind, &self.cfg.program(p.kind))
            .await
            .map_err(|e| RpcError::app("model_list_failed", e))?;
        let tiers: serde_json::Map<String, Value> = [Tier::Deep, Tier::Standard, Tier::Fast]
            .into_iter()
            .map(|tier| {
                let choice = ModelChoice { tier: Some(tier), ..ModelChoice::default() };
                let m = self.cfg.model_for(p.kind, &choice);
                let name = serde_json::to_value(tier).ok().and_then(|v| v.as_str().map(str::to_owned));
                (name.unwrap_or_default(), json!({ "model": m.model, "effort": m.effort }))
            })
            .collect();
        Ok(json!({
            "kind": p.kind,
            "models": models,
            "efforts": crate::models::efforts(p.kind),
            "tiers": tiers,
        }))
    }

    /// The limits as enforced, and with a budget what each root supervisor's subtree has used.
    pub(super) fn limits(&self) -> RpcResult {
        let live = self.live.get();
        let limits = &live.limits;
        let mut used = HashMap::new();
        let window = self.budget_window();
        let since = window.map(|(start, _)| start);
        if limits.subtree_token_budget.is_some() {
            let roots: HashSet<String> = self
                .workers()
                .values()
                .map(|w| w.info.root.clone())
                .collect();
            let store = self.store();
            for root in roots {
                let tokens = store.root_tokens(&root, since).map_err(store_err)?;
                used.insert(root, tokens);
            }
        }
        Ok(json!({
            "max_depth": limits.max_depth,
            "max_workers_per_supervisor": limits.max_workers_per_supervisor,
            "max_workers": limits.max_workers,
            "subtree_token_budget": limits.subtree_token_budget,
            "budget_window": limits.budget_window,
            "budget_resets_at": window.and_then(|(_, resets)| {
                resets.format(&time::format_description::well_known::Rfc3339).ok()
            }),
            "subtree_tokens": used,
            "config_warnings": live.warnings,
        }))
    }

    /// Everything of a spawn that can fail, for a `row` whose name is reserved: make its
    /// worktree in `root` if there is one, persist it, launch it.
    fn start_reserved(
        self: &Arc<Self>,
        mut row: fleetos_store::Worker,
        root: Option<&str>,
        base: Option<&str>,
        choice: ModelChoice,
    ) -> Result<WorkerInfo, RpcError> {
        if let Some(root) = root {
            // git can fail after making both, as when the repository's checkout hook does.
            // Neither was there when the name was reserved, so what is there now is ours.
            let spawner = Some(row.supervisor.as_str()).filter(|s| self.is_worker(s));
            let (path, branch) = create_worktree(root, &row.name, spawner, base, &self.delegated).inspect_err(|_| {
                if !worktree_free(root, &row.name) {
                    remove_worktree(root, &row.name);
                }
            })?;
            row.cwd.clone_from(&path);
            row.worktree = Some(path);
            row.branch = Some(branch);
        }
        // A statement of its own, so the store is unlocked before the launch.
        let inserted = self.store().insert_worker(&row).map_err(store_err);
        let started = inserted.and_then(|()| {
            self.launch_worker(&row, row.session.clone(), choice).inspect_err(|_| {
                let _ = self.store().delete_worker(&row.name);
            })
        });
        // A leftover worktree would keep the name from the next worktree spawn.
        if let (Err(_), Some(root)) = (&started, root) {
            remove_worktree(root, &row.name);
        }
        started
    }

    pub(super) fn restore_workers(self: &Arc<Self>, rows: Vec<fleetos_store::Worker>) {
        // Restored workers had their place already, so no limit is checked.
        let mut lost = Vec::new();
        for mut row in rows.clone() {
            if row.exited {
                continue;
            }
            if row.lineage.is_empty() {
                row.lineage = stored_lineage(&row, &rows);
                if let Err(e) = self.store().set_worker_lineage(&row.name, &row.lineage) {
                    eprintln!("fleetosd: could not store the lineage of {}: {e}", row.name);
                }
            }
            // The tier is not stored; the model and effort the worker ran, or was asked to, are.
            let choice = ModelChoice {
                tier: None,
                model: row.model.clone(),
                effort: row.effort.clone(),
            };
            match self.launch_worker(&row, resumable(&row), choice) {
                Ok(_) => {
                    // Its total so far lived in the daemon that ended: sum it again.
                    let usage = self.stored_usage(&row);
                    if let Some(w) = self.workers().get_mut(&row.name) {
                        w.info.usage = usage;
                    }
                    self.resumed_notice(&row)
                }
                Err(e) => {
                    eprintln!("fleetosd: could not restore worker {}: {e:?}", row.name);
                    lost.push(row.name);
                }
            }
        }
        // Once all are up: the workers under one that did not come back have no supervisor.
        for name in lost {
            self.stop_tree(&name, "fleetosd");
        }
    }

    /// What the stored tasks of a worker say it has used. Only its own: an earlier worker of
    /// the same name had its tasks before this one started.
    fn stored_usage(&self, row: &fleetos_store::Worker) -> Option<Usage> {
        let tasks = self
            .store()
            .tasks_with_usage(&row.name)
            .inspect_err(|e| eprintln!("fleetosd: could not read the usage of {}: {e}", row.name))
            .unwrap_or_default();
        let mut sum = None;
        for task in tasks.iter().filter(|t| t.created_at >= row.started_at) {
            let Some(usage) = &task.usage else { continue };
            let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
            let turn = Usage {
                input_tokens: count("input_tokens"),
                output_tokens: count("output_tokens"),
                cached_tokens: count("cached_tokens"),
                cost_usd: usage.get("cost_usd").and_then(Value::as_f64),
            };
            Usage::merge(&mut sum, Some(turn));
        }
        sum
    }

    /// Tell the supervisor its worker came back after a daemon restart, here or over the mesh.
    fn resumed_notice(self: &Arc<Self>, row: &fleetos_store::Worker) {
        let endpoint = |name: &str| Address::Endpoint {
            name: name.to_owned(),
            host: None,
        };
        let mut env = Envelope::new(
            endpoint(&row.name),
            endpoint(&row.supervisor),
            MessageKind::Tell,
            format!("Worker {} resumed after daemon restart", row.name),
        );
        env.data = Some(json!({ "mail": "resumed" }));
        self.mail_supervisor(&row.supervisor, env);
    }

    pub(super) fn restore_queued(self: &Arc<Self>, tasks: Vec<fleetos_store::Task>) {
        let mut names = std::collections::HashSet::new();
        let mut workers = self.workers();
        for task in tasks {
            if let Some(w) = workers.get_mut(&task.worker) {
                names.insert(task.worker.clone());
                w.queue.push_back(task.id);
                w.info.queued = w.queue.len();
            }
        }
        drop(workers);
        for name in names {
            self.clone().start_next(&name);
        }
    }

    /// The variables an agent of the person's needs beside fleetosd's own.
    pub(super) fn env_for(&self, kind: AgentKind) -> Vec<(String, String)> {
        let (env, missing) = crate::agents::env_of(kind.agent());
        if !missing.is_empty() {
            eprintln!("fleetosd: {kind} names {}, set neither here nor in the login shell", missing.join(", "));
        }
        env
    }

    /// Whether a worker of `kind`, asked for a terminal or not, runs its real screen in one.
    fn in_terminal(&self, kind: AgentKind, asked: Option<bool>) -> bool {
        kind.agent().terminal && asked.unwrap_or_else(|| self.cfg.workers.terminal.contains(&kind))
    }

    /// Run the worker process for a persisted row: a new worker, or one resumed after a restart.
    fn launch_worker(
        self: &Arc<Self>,
        row: &fleetos_store::Worker,
        resume: Option<String>,
        choice: ModelChoice,
    ) -> Result<WorkerInfo, RpcError> {
        if let Some(why) = crate::agents::no_work(row.kind, row.permissions) {
            return Err(RpcError::app("agent_cannot", why));
        }
        // agy and opencode take MCP servers per ACP session; pi needs fleetos in its own config.
        let attach = self.cfg.wake.attach_mcp
            && (row.kind != AgentKind::Pi || self.cfg.wake.registered.contains(&AgentKind::Pi));
        let var = |name: &str| std::env::var_os(name);
        let env = user_mcp::Env { var: &var };
        let cwd = std::path::Path::new(&row.cwd);
        let (user_mcp, missing) = if row.mcp_all {
            user_mcp::all(&env, row.kind, cwd, self.cfg.workers.mcp_allow)
        } else {
            user_mcp::plan(
                &env,
                row.kind,
                cwd,
                &self.cfg.workers.mcp,
                self.cfg.workers.mcp_allow,
                &Paths::new(&self.home).worker_mcp(&row.name),
            )
        }
        .map_err(|e| RpcError::app("spawn_failed", format!("cannot write its MCP config: {e}")))?;
        let in_terminal = self.in_terminal(row.kind, row.terminal);
        let (args, left_out) =
            crate::agent_args::of_worker(&self.cfg.workers, row.kind, in_terminal, &row.args);
        let spec = Spec {
            args: args.clone(),
            mcp_all: row.mcp_all,
            user_mcp,
            name: row.name.clone(),
            kind: row.kind,
            program: self.cfg.program(row.kind),
            cwd: row.cwd.clone().into(),
            model: row.model.clone(),
            effort: row.effort.clone(),
            bypass: row.permissions == Permissions::Bypass,
            resume,
            env: self.env_for(row.kind),
            mcp: attach.then(|| Mcp {
                exe: self.exe.clone(),
                env: vec![
                    ("FLEETOS_HOME".into(), self.home.display().to_string()),
                    ("FLEETOS_ENDPOINT".into(), row.name.clone()),
                    ("FLEETOS_HOPS".into(), "1".into()),
                ],
            }),
        };
        let started = if in_terminal {
            fleetos_workers::terminal::spawn(&spec, &self.exe, &self.home)
        } else {
            fleetos_workers::spawn(&spec)
        };
        let mut handle = started.map_err(|e| {
            RpcError::app(
                "spawn_failed",
                format!("cannot start {}: {e}", spec.program),
            )
        })?;
        // Its prompts go by way of the task that keeps its files first (specs/rewind.md).
        handle.commands = self.keeping(row.name.clone(), row.cwd.clone().into(), handle.commands);
        let info = WorkerInfo {
            name: row.name.clone(),
            kind: row.kind,
            project: row.project.clone(),
            cwd: row.cwd.clone(),
            model: row.model.clone(),
            effort: row.effort.clone(),
            permissions: row.permissions,
            hold: row.hold,
            worktree: row.worktree.clone(),
            branch: row.branch.clone(),
            supervisor: row.supervisor.clone(),
            depth: row.lineage.len(),
            root: row.lineage.first().cloned().unwrap_or_default(),
            state: "starting",
            current_task: None,
            queued: 0,
            session: row.session.clone(),
            usage: None,
            context_tokens: None,
            done_when: None,
            mcp_notes: missing.clone(),
            started_at: row.started_at,
            killed: false,
            terminal: handle.terminal.is_some(),
            args,
        };
        let mut workers = self.workers();
        // From here the slot holds the name. Released in the same locked step, and before
        // anything the process says is handled, so this cannot undo its exit's reservation.
        workers.release(&row.name);
        workers.insert(
            row.name.clone(),
            WorkerSlot {
                info: info.clone(),
                commands: handle.commands,
                kill: Some(handle.kill),
                ready: false,
                queue: VecDeque::new(),
                walls: HashMap::new(),
                current_wall: None,
                check: None,
                approvals: HashMap::new(),
                lineage: row.lineage.clone(),
                choice,
                mcp_all: row.mcp_all,
                args: row.args.clone(),
                ended: None,
                task_tools: Default::default(),
                wrapping: None,
                stopping: false,
                again: None,
                former: None,
                retries: 0,
                steps: steps::StepGuard::default(),
                background_waits: 0,
                calls: HashMap::new(),
                terminal: handle.terminal,
                pid: handle.pgid,
            },
        );
        // A worker above may have been killed, or exited, while this one was launched.
        let orphaned = workers.orphaned(&row.lineage);
        drop(workers);
        self.note_activity();
        eprintln!("fleetosd: spawned worker {} for {}", row.name, row.supervisor);
        self.event(None, &row.name, "spawned", to_value(&info)?);
        if orphaned {
            self.stop_tree(&row.name, "fleetosd");
            self.store().delete_worker(&row.name).map_err(store_err)?;
        }
        if !missing.is_empty() {
            let text = format!("[workers] mcp for {}: {}", row.kind.as_str(), missing.join("; "));
            self.event(None, &row.name, "note", json!({ "text": text }));
        }
        for text in left_out {
            self.event(None, &row.name, "note", json!({ "text": text }));
        }
        let d = self.clone();
        let mut events = handle.events;
        let worker = row.name.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                d.keep_end(&worker, &ev).await;
                d.clone().on_worker_event(&worker, ev);
            }
            d.activity_ended();
        });
        Ok(info)
    }

    fn on_worker_event(self: Arc<Self>, name: &str, ev: Event) {
        let current = self.workers().get(name).and_then(|w| w.info.current_task);
        match ev {
            Event::Ready { session, model } => {
                if let Some(w) = self.workers().get_mut(name) {
                    w.ready = true;
                    w.former = None;
                    if session.is_some() {
                        w.info.session = session.clone();
                    }
                    if model.is_some() {
                        w.info.model = model.clone();
                    }
                    if w.info.state == "starting" {
                        w.info.state = "idle";
                    }
                }
                let _ = self.store().worker_session(name, session.as_deref());
                if let Some(model) = &model
                    && let Err(e) = self.store().worker_model(name, model)
                {
                    eprintln!("fleetosd: could not store the model of {name}: {e}");
                }
                self.event(
                    None,
                    name,
                    "ready",
                    json!({ "session": session, "model": model }),
                );
                self.start_next(name);
            }
            Event::Tool { call, name: tool, detail, full } => {
                let mut alert = None;
                if let Some(w) = self.workers().get_mut(name) {
                    w.calls.insert(call.clone(), Instant::now());
                    if current.is_some() && w.check.is_none() {
                        alert = w.steps.on_tool(&tool, &detail);
                    }
                }
                let mut data = json!({ "name": tool, "detail": detail });
                if !call.is_empty() {
                    data["call"] = json!(call);
                }
                if let Some(full) = full {
                    data["full"] = json!(full);
                }
                self.event(current, name, "tool", data);
                if let (Some(task), Some(alert)) = (current, alert) {
                    self.stalled(name, task, alert);
                }
            }
            Event::ToolEnd { call, ok, text, size, left_out, diff } => {
                let began = self.workers().get_mut(name).and_then(|w| w.calls.remove(&call));
                let took = began.map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
                let mut data = json!({ "call": call, "ok": ok, "took_ms": took, "size": size, "text": text });
                if left_out > 0 {
                    data["left_out"] = json!(left_out);
                }
                if !diff.is_empty() {
                    data["diff"] = json!(diff);
                }
                self.event(current, name, "tool_end", data);
            }
            Event::BackgroundWait { jobs } => {
                if let Some(task) = current {
                    self.bound_background_wait(name, task, jobs);
                }
            }
            Event::Said { text, before } => {
                let text: String = text.chars().take(SAID_MAX).collect();
                let mut data = json!({ "text": text });
                if let Some(call) = before {
                    data["before"] = json!(call);
                }
                self.event(current, name, "said", data);
            }
            Event::Context { tokens } => {
                if let Some(w) = self.workers().get_mut(name) {
                    w.info.context_tokens = Some(tokens);
                }
            }
            Event::ApprovalNeeded {
                request,
                tool,
                detail,
                full,
            } => {
                // A CLI can start a turn of its own, as claude does when a command it left in
                // the background ends. With no task, or with the task's turn over and its
                // check running, nobody will answer, and the CLI waits for good: the next
                // prompt only queues behind that turn.
                let running = self.workers().get(name).is_some_and(|w| w.check.is_none());
                let Some(task) = current.filter(|_| running) else {
                    if let Some(w) = self.workers().get(name) {
                        let _ = w.commands.send(Command::Answer {
                            request,
                            allow: false,
                            note: Some(NO_TASK_TO_ASK_FOR.into()),
                        });
                    }
                    let text = format!("denied {tool}, asked while no task was running: {detail}");
                    self.event(None, name, "note", json!({ "text": text }));
                    return;
                };
                // Reading what the person sent with a message asks nobody.
                if self.reads_sent_file(name, &tool, &full) {
                    if let Some(w) = self.workers().get(name) {
                        let _ = w.commands.send(Command::Answer { request, allow: true, note: None });
                    }
                    self.event(Some(task), name, "approval_auto", json!({ "tool": tool, "detail": detail, "rule": "a file you sent" }));
                    return;
                }
                // Its supervisor allowed this tool for the rest of the task.
                let for_task = self.workers().get(name).and_then(|w| {
                    (w.task_tools.contains(&tool) && !policy::is_unnamed(&tool)).then(|| (w.commands.clone(), w.info.cwd.clone()))
                });
                if let Some((commands, cwd)) = for_task {
                    let _ = commands.send(Command::Answer { request, allow: true, note: None });
                    self.event(
                        Some(task),
                        name,
                        "approval_auto",
                        json!({ "tool": tool, "detail": detail, "rule": "allowed for this task", "cwd": cwd }),
                    );
                    return;
                }
                let task_row = self.store().task(task).ok().flatten();
                // Why the policy left this one to the supervisor, shown in the mail.
                let mut held = None;
                let worker_ctx = self
                    .workers()
                    .get(name)
                    .map(|w| (w.info.cwd.clone(), w.commands.clone(), w.info.mode()));
                let mut policy_name = Permissions::Ask;
                if let Some((cwd, commands, worker_mode)) = worker_ctx {
                    let mode = effective_mode(worker_mode, task_row.as_ref());
                    policy_name = mode.permissions;
                    // The policy reads the whole request; `detail` is cut for display.
                    let allow = task_row.as_ref().map(|t| &t.allow);
                    let extra = policy::Extra {
                        read: allow.map_or(&[][..], |a| &a.read),
                        write: allow.map_or(&[][..], |a| &a.write),
                    };
                    let live = self.live.get();
                    match approval_verdict(
                        mode,
                        std::path::Path::new(&cwd),
                        &tool,
                        &full,
                        &live.hold,
                        &live.allow_tools,
                        extra,
                    ) {
                        Verdict::Allow(rule) => {
                            let _ = commands.send(Command::Answer {
                                request,
                                allow: true,
                                note: None,
                            });
                            self.event(
                                Some(task),
                                name,
                                "approval_auto",
                                json!({ "tool": tool, "detail": detail, "rule": rule, "cwd": cwd }),
                            );
                            return;
                        }
                        Verdict::Ask(why) => held = why,
                    }
                }
                // A scheduled run has nobody to answer: deny now rather than wait, so the run
                // ends and later due times are not skipped behind it (DESIGN.md section 16.30).
                let unattended = self
                    .schedules
                    .run_of(name)
                    .or_else(|| self.scripts.scheduled_run_of(name));
                if let Some(schedule) = unattended {
                    if let Some(w) = self.workers().get(name) {
                        let _ = w.commands.send(Command::Answer {
                            request,
                            allow: false,
                            note: Some(format!(
                                "{UNATTENDED}: nobody can approve {tool} {detail}. Do without it, or end your turn and say what you needed."
                            )),
                        });
                    }
                    if self.schedules.blocked().insert(name.to_owned()) {
                        self.tell_human(&schedule, "blocked", &format!("{name} was denied {tool}: nobody can approve a scheduled run"));
                    }
                    self.event(
                        Some(task),
                        name,
                        "approval_blocked",
                        json!({ "tool": tool, "detail": detail, "held_by_policy": held, "policy": policy_name.as_str() }),
                    );
                    return;
                }
                let public = Uuid::now_v7().to_string();
                let mut cwd = None;
                if let Some(w) = self.workers().get_mut(name) {
                    w.approvals.insert(
                        public.clone(),
                        Approval {
                            request,
                            task,
                            tool: tool.clone(),
                            detail: detail.clone(),
                            full,
                            held: held.clone(),
                        },
                    );
                    w.info.state = "awaiting_approval";
                    cwd = Some(w.info.cwd.clone());
                }
                let (approvals, supervisor) = task_row
                    .map(|t| (t.approvals, t.supervisor))
                    .unwrap_or_default();
                let _ = self.store().set_task_state(
                    task,
                    "awaiting_approval",
                    None,
                    OffsetDateTime::now_utc(),
                );
                self.event(
                    Some(task),
                    name,
                    "approval_needed",
                    json!({ "request_id": public, "tool": tool, "detail": detail, "approvals": approvals, "supervisor": supervisor, "held_by_policy": held, "policy": policy_name.as_str(), "cwd": cwd }),
                );
            }
            Event::TurnEnded {
                outcome,
                text,
                usage,
            } => {
                let mut checking = false;
                let mut outcome = outcome;
                let mut wrapped = false;
                if let Some(w) = self.workers().get_mut(name) {
                    Usage::merge(&mut w.info.usage, usage.clone());
                    w.calls.clear();
                    checking = w.check.is_some();
                    if current.is_none() {
                        w.info.state = "idle";
                        w.approvals.clear();
                    }
                    wrapped = w.wrapping.take().is_some_and(|t| Some(t) == current);
                }
                let Some(task) = current else {
                    self.start_next(name);
                    return;
                };
                // A turn the CLI ends on its own while the check runs changes nothing.
                if checking {
                    return;
                }
                if let Some(u) = &usage
                    && let Err(e) = self.store().set_task_usage(task, &json!(u), (self.clock)())
                {
                    eprintln!("fleetosd: could not store the usage of {task}: {e}");
                }
                // The turn a wrap-up ended: its final text is the handoff note (DESIGN.md 9.7).
                if wrapped {
                    outcome = Outcome::Cancelled;
                    if let Err(e) = self.store().set_task_handoff(task, &text) {
                        eprintln!("fleetosd: could not store the handoff of {task}: {e}");
                    }
                }
                // A failure of the API or the network for a moment: the same session tries
                // again after a pause, and the task stays its current one meanwhile.
                if outcome == Outcome::Failed
                    && !wrapped
                    && classify_failure(&text) == Failure::Transient
                    && self.retry_later(name, task, &text)
                {
                    return;
                }
                // The worker said it could not do it: failed, whatever its CLI reports, and no
                // check runs (DESIGN.md 16.33).
                if outcome == Outcome::Done && result::not_done(&text).is_some() {
                    outcome = Outcome::Failed;
                }
                // A statement of its own, so the store is unlocked before the next step.
                let row = self.store().task(task).ok().flatten();
                match row.and_then(|t| t.check) {
                    Some(command) if outcome == Outcome::Done => {
                        self.start_check(name, task, command, text, usage)
                    }
                    _ => self.finish_task(name, task, outcome_state(outcome), text, usage),
                }
            }
            Event::Note { text } => self.event(current, name, "note", json!({ "text": text })),
            Event::TypedApproval {
                request,
                tool,
                detail,
                full,
            } => {
                // A person typed this turn and is at the pane (specs/typed-prompt.md): what the
                // policy allows runs, and what it holds is left to them at the CLI's own
                // dialog. No supervisor is asked, and no task is involved.
                let ctx = self
                    .workers()
                    .get(name)
                    .map(|w| (w.info.cwd.clone(), w.commands.clone(), w.info.mode()));
                let Some((cwd, commands, worker_mode)) = ctx else {
                    return;
                };
                if self.reads_sent_file(name, &tool, &full) {
                    let _ = commands.send(Command::Answer { request, allow: true, note: None });
                    self.event(None, name, "approval_auto", json!({ "tool": tool, "detail": detail, "rule": "a file you sent" }));
                    return;
                }
                let live = self.live.get();
                let verdict = approval_verdict(
                    effective_mode(worker_mode, None),
                    std::path::Path::new(&cwd),
                    &tool,
                    &full,
                    &live.hold,
                    &live.allow_tools,
                    policy::Extra {
                        read: &[],
                        write: &[],
                    },
                );
                match verdict {
                    Verdict::Allow(rule) => {
                        let _ = commands.send(Command::Answer { request, allow: true, note: None });
                        self.event(
                            None,
                            name,
                            "approval_auto",
                            json!({ "tool": tool, "detail": detail, "rule": rule, "cwd": cwd }),
                        );
                    }
                    Verdict::Ask(why) => {
                        let _ = commands.send(Command::Defer { request });
                        let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
                        let text = format!(
                            "{tool} left to the person at the pane, who typed this turn{why}: {detail}"
                        );
                        self.event(None, name, "note", json!({ "text": text }));
                    }
                }
            }
            Event::ApprovalSettled { request } => {
                // Answered by a person in the worker's own terminal.
                let mut settled = None;
                if let Some(w) = self.workers().get_mut(name) {
                    let public = w
                        .approvals
                        .iter()
                        .find(|(_, a)| a.request == request)
                        .map(|(id, _)| id.clone());
                    if let Some(a) = public.as_ref().and_then(|id| w.approvals.remove(id)) {
                        settled = Some((public.unwrap_or_default(), a, w.info.cwd.clone()));
                    }
                    if w.approvals.is_empty() && w.info.state == "awaiting_approval" {
                        w.info.state = "busy";
                    }
                }
                if let Some((public, a, cwd)) = settled {
                    let _ = self.store().set_task_state(
                        a.task,
                        "running",
                        None,
                        OffsetDateTime::now_utc(),
                    );
                    self.event(
                        Some(a.task),
                        name,
                        "approval_answered",
                        json!({ "tool": a.tool, "detail": a.detail, "cwd": cwd,
                            "request_id": public, "by": "terminal" }),
                    );
                }
            }
            Event::Exited { code, stderr } => {
                let stderr = match self.went_again(name, &stderr) {
                    Ok(true) => return,
                    Ok(false) => stderr,
                    Err(e) => format!("it could not start again: {e}"),
                };
                if let Some(w) = self.workers().get_mut(name) {
                    w.ended = Some(stderr.clone());
                }
                let exiting = self.mark_exited(name);
                // However it ended, the workers under it have lost their supervisor.
                self.stop_tree(name, "fleetosd");
                self.record_exit(name, exiting, code, &stderr);
            }
        }
    }

    /// Mark the worker exited, and take what is left to record about it.
    fn mark_exited(&self, name: &str) -> Exiting {
        let mut workers = self.workers();
        let Workers { slots, reserved } = &mut *workers;
        let Some(w) = slots.get_mut(name) else {
            return Exiting {
                model: None,
                orphans: Vec::new(),
                outcome: "failed",
            };
        };
        reserved.insert(name.to_owned(), None);
        w.info.state = "exited";
        w.ready = false;
        w.approvals.clear();
        w.walls.clear();
        // Stops a running check; its task fails with the others.
        w.check = None;
        w.wrapping = None;
        w.info.queued = 0;
        Exiting {
            model: Some(w.info.stamp()),
            outcome: if w.stopping { "cancelled" } else { "failed" },
            orphans: w
                .info
                .current_task
                .take()
                .into_iter()
                .chain(w.queue.drain(..))
                .collect(),
        }
    }

    /// Fail the tasks an exited worker leaves and record its end, all under its own model, and
    /// then free its name.
    fn record_exit(
        self: &Arc<Self>,
        name: &str,
        exiting: Exiting,
        code: Option<i32>,
        stderr: &str,
    ) {
        let model = exiting.model.as_deref();
        let tail: String = stderr
            .trim()
            .chars()
            .rev()
            .take(500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let why = format!("worker {name} exited (code {code:?}): {tail}");
        for t in exiting.orphans {
            let _ = self.store().set_task_state(
                t,
                exiting.outcome,
                Some(&why),
                OffsetDateTime::now_utc(),
            );
            self.event_of(
                Some(t),
                name,
                model,
                "turn_ended",
                json!({ "outcome": exiting.outcome, "text": why }),
            );
        }
        eprintln!("fleetosd: {why}");
        // The work it was started for ended with it.
        self.scheduled_task_ended(name, "failed");
        self.plan_task_ended(name, "failed", &why);
        // It may hold tokens, and the next start writes it again.
        let file = Paths::new(&self.home).worker_mcp(name);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(user_mcp::agent_dir(&file));
        let _ = self.store().set_worker_exited(name, true);
        // Only what `mark_exited` reserved, which with no worker of the name was nothing. Freed
        // before the `exited` event, so whoever sees that event can have the name.
        if model.is_some() {
            self.workers().release(name);
        }
        self.event_of(
            None,
            name,
            model,
            "exited",
            json!({ "code": code, "stderr": tail }),
        );
        self.activity_ended();
    }

    /// Put `env` in the inbox of `supervisor`: stored here, or for `<endpoint>@<host>` sent
    /// over the mesh like any other tell. phase6/mail calls this for the `tell` a worker sends
    /// its supervisor on thread = task id. A human supervisor, local or remote, gets no mail.
    pub(super) fn mail_supervisor(self: &Arc<Self>, supervisor: &str, mut env: Envelope) {
        let (name, host) = match supervisor.split_once('@') {
            Some((name, host)) => (name, Some(host)),
            None => (supervisor, None),
        };
        if name == HUMAN {
            return;
        }
        env.to = Address::Endpoint {
            name: name.to_owned(),
            host: host.map(str::to_owned),
        };
        let sent = match host {
            Some(h) => self.forward(h, &env),
            None => self.store().insert(&env, name).map(drop).map_err(store_err),
        };
        if let Err(e) = sent {
            eprintln!("fleetosd: could not mail {supervisor}: {}", e.message);
        }
        self.notify.notify_waiters();
    }

    /// Run the task's done check. The worker takes no other task until it has ended.
    fn start_check(
        self: &Arc<Self>,
        name: &str,
        task: Uuid,
        command: String,
        text: String,
        usage: Option<Usage>,
    ) {
        let (cancel, cancelled) = oneshot::channel();
        let (cwd, limit) = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(name) else {
                return;
            };
            w.info.state = "checking";
            w.approvals.clear();
            w.check = Some(cancel);
            let limit = w.current_wall.unwrap_or(CHECK_TIMEOUT_S);
            (w.info.cwd.clone(), Duration::from_secs(limit))
        };
        let _ = self
            .store()
            .set_task_state(task, "checking", None, OffsetDateTime::now_utc());
        self.event(Some(task), name, "checking", json!({ "command": command }));
        let d = self.clone();
        let worker = name.to_owned();
        let log = self.home.join(format!("check-{task}.log"));
        tokio::spawn(async move {
            let report = tokio::select! {
                report = check::run(&worker, &command, &cwd, limit, &log, &d.delegated) => Some(report),
                signal = cancelled => match signal {
                    Ok(()) => None,
                    // The worker exited, which has already failed the task.
                    Err(_) => return,
                },
            };
            let (state, result, data) = match report {
                Some(r) => {
                    let data = json!({ "passed": r.passed, "code": r.code, "output": r.output });
                    if r.passed {
                        ("done", text, data)
                    } else {
                        ("failed", format!("check failed: {}", r.output), data)
                    }
                }
                None => (
                    "cancelled",
                    text,
                    json!({ "passed": false, "code": null, "output": "cancelled" }),
                ),
            };
            d.event(Some(task), &worker, "check", data);
            d.finish_task(&worker, task, state, result, usage);
        });
    }

    /// End the worker's current task and start its next one. Does nothing when the task is no
    /// longer current, because the worker exited in the meantime.
    fn finish_task(
        self: &Arc<Self>,
        name: &str,
        task: Uuid,
        state: &str,
        text: String,
        usage: Option<Usage>,
    ) {
        match self.workers().get_mut(name) {
            Some(w) if w.info.current_task == Some(task) => {
                w.info.current_task = None;
                w.info.done_when = None;
                w.info.state = "idle";
                w.approvals.clear();
                w.task_tools.clear();
                w.check = None;
                w.retries = 0;
            }
            _ => return,
        }
        let _ = self
            .store()
            .set_task_state(task, state, Some(&text), OffsetDateTime::now_utc());
        self.answer_mail_asks(name, task, &text);
        let mut data = json!({ "outcome": state, "text": text, "usage": usage });
        // A task asked to end with a JSON object: it is stored and mailed whole, or the mail
        // says it was missing or invalid; the outcome stays as it is.
        let expects = self.store().task(task).ok().flatten().and_then(|t| t.expects);
        if expects.as_deref() == Some("json") {
            data["expects"] = json!("json");
            if let Some(value) = result::last_json_object(&text) {
                if let Err(e) = self.store().set_task_result_json(task, &value) {
                    eprintln!("fleetosd: could not store the result_json of {task}: {e}");
                }
                data["result_json"] = value;
            }
        }
        // Out of usage: the supervisor dispatches it again once the limit resets.
        if state == "failed"
            && let Failure::UsageLimit { resets } = classify_failure(&text)
        {
            data["usage_limit"] = json!({ "resets": resets });
        }
        self.event(Some(task), name, "turn_ended", data);
        self.scheduled_task_ended(name, state);
        self.plan_task_ended(name, state, &text);
        self.start_next(name);
    }

    /// Replace an idle worker by a new one of the same kind and model, in its directory and
    /// under its supervisor, so the next task starts a new session there. Returns the new
    /// worker's name. The old one is stopped; its worktree stays, as the new worker uses it.
    fn fresh_successor(self: &Arc<Self>, caller: &str, old: &str) -> Result<String, RpcError> {
        let (kind, cwd, choice, lineage, mode, terminal, mcp_all, args) = {
            let workers = self.workers();
            let w = workers
                .get(old)
                .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {old}")))?;
            Self::check_supervisor(w, caller)?;
            if w.info.current_task.is_some() || !w.queue.is_empty() {
                return Err(RpcError::app(
                    "worker_busy",
                    format!("{old} has a task: fresh needs an idle worker"),
                ));
            }
            if workers.values().any(|o| o.info.supervisor == old && o.info.state != "exited") {
                return Err(RpcError::app(
                    "has_workers",
                    format!("{old} supervises workers: fresh would stop them"),
                ));
            }
            (
                w.info.kind,
                w.info.cwd.clone(),
                w.choice.clone(),
                w.lineage.clone(),
                w.info.mode(),
                w.info.terminal,
                w.mcp_all,
                w.args.clone(),
            )
        };
        // A fresh session runs as the old one did: in a terminal or headless.
        let info = self.start_worker(
            kind,
            cwd,
            choice,
            Under::Lineage(lineage),
            false,
            None,
            mode,
            None,
            Some(terminal),
            mcp_all,
            None,
            args,
        )?;
        self.event(None, old, "replaced", json!({ "by": info.name, "for": caller }));
        self.kill_worker(KillParams {
            caller: caller.to_owned(),
            worker: old.to_owned(),
        })?;
        Ok(info.name)
    }

    /// Try the current task's failed turn again after a pause, if it has tries left. Says
    /// whether it will; when not, the task fails as it would have.
    fn retry_later(self: &Arc<Self>, name: &str, task: Uuid, error: &str) -> bool {
        let attempt = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(name) else {
                return false;
            };
            let delays = &self.cfg.workers.retry_delays_s;
            let tried = usize::try_from(w.retries).unwrap_or(usize::MAX);
            if w.stopping || tried >= delays.len() {
                return false;
            }
            w.retries += 1;
            w.retries
        };
        let delays = &self.cfg.workers.retry_delays_s;
        let delay = delays[usize::try_from(attempt - 1).unwrap_or(0)];
        self.event(
            Some(task),
            name,
            "retrying",
            json!({ "attempt": attempt, "of": delays.len(), "in_s": delay, "error": error }),
        );
        let d = self.clone();
        let worker = name.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            // Only if it is still this task's turn to take: not cancelled, handed over or
            // stopped meanwhile.
            let commands = {
                let workers = d.workers();
                match workers.get(&worker) {
                    Some(w) if w.info.current_task == Some(task) && !w.stopping => {
                        Some(w.commands.clone())
                    }
                    _ => None,
                }
            };
            if let Some(commands) = commands {
                d.event(Some(task), &worker, "retried", json!({ "attempt": attempt }));
                let _ = commands.send(Command::Prompt(RETRY_PROMPT.into()));
            }
        });
        true
    }

    /// `task`, given to `worker` for mail, ended with `text`: each ask it held that is still
    /// open gets `text` as its reply (specs/messaging.md R-011). One the worker answered with
    /// fleetos_reply is closed already, so the asker never gets two replies.
    fn answer_mail_asks(self: &Arc<Self>, worker: &str, task: Uuid, text: &str) {
        let asks = self
            .mail_asks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&task);
        let Some(asks) = asks else {
            return;
        };
        let from = Address::Endpoint {
            name: worker.to_owned(),
            host: None,
        };
        for ask in asks {
            if self.ask_ended(ask.id) {
                continue;
            }
            let mut reply = ask.reply(from.clone(), text.to_owned());
            exchange::settle(&ask, &mut reply);
            self.post_reply(&ask, &reply);
        }
    }

    /// Whether `name` is a worker of this daemon that has not exited.
    pub(super) fn is_live_worker(&self, name: &str) -> bool {
        self.workers()
            .get(name)
            .is_some_and(|w| w.info.state != "exited")
    }



    /// Whether worker `name` has no task running or waiting; `None` when it is gone or exited.
    /// A worker's state (`idle`, `busy`, `awaiting_approval`, ...), `None` when unknown.
    pub(super) fn worker_state(&self, name: &str) -> Option<String> {
        self.workers().get(name).map(|w| w.info.state.to_string())
    }

    /// The lead at the top of a worker's chain and the task it runs now, when it is known.
    pub(super) fn standing_of(&self, name: &str) -> Option<(String, Option<Uuid>)> {
        self.workers().get(name).map(|w| (w.info.root.clone(), w.info.current_task))
    }

    /// The copy of its repository a worker works in, when it has one.
    pub(super) fn copy_of(&self, name: &str) -> Option<String> {
        self.workers().get(name)?.info.worktree.clone()
    }

    /// Idle workers with nobody working under them: closing one closes those too.
    pub(super) fn closable(&self) -> Vec<String> {
        let workers = self.workers();
        let up = |w: &&WorkerSlot| w.info.state != "exited";
        workers
            .iter()
            .filter(|(name, w)| {
                w.info.state == "idle"
                    && w.info.current_task.is_none()
                    && w.queue.is_empty()
                    && !workers.values().filter(up).any(|c| c.info.supervisor == **name)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub(super) fn worker_idle(&self, name: &str) -> Option<bool> {
        let workers = self.workers();
        let w = workers.get(name).filter(|w| w.info.state != "exited")?;
        Some(w.info.current_task.is_none() && w.queue.is_empty() && w.info.state == "idle")
    }

    /// Mail to a FleetOS worker, handed to it at once (specs/messaging.md): a worker has no
    /// hooks, so mail it is not given is never seen. A busy worker is steered with it; an idle
    /// one gets it as a task from its supervisor. A worker starting or waiting on an approval
    /// gets it when its task ends ([`Self::start_next`]). Progress notes stay in the inbox.
    pub(super) fn deliver_to_worker(self: &Arc<Self>, name: &str) {
        enum Way {
            Steer(mpsc::UnboundedSender<Command>, Uuid),
            Task(String),
        }
        let way = {
            let workers = self.workers();
            let Some(w) = workers.get(name) else {
                return;
            };
            match (w.info.state, w.info.current_task) {
                ("busy", Some(task)) => Way::Steer(w.commands.clone(), task),
                ("idle", None) if w.ready && w.queue.is_empty() => {
                    Way::Task(w.info.supervisor.clone())
                }
                _ => return,
            }
        };
        let msgs = match self.take_filtered(name, None, true) {
            Ok((msgs, _progress)) if !msgs.is_empty() => msgs,
            _ => return,
        };
        self.took(&msgs);
        let values: Vec<Value> = msgs
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let text = crate::mailtext::text(&values, &[]);
        let from: Vec<String> = msgs.iter().map(|m| m.envelope.from.to_string()).collect();
        match way {
            Way::Steer(commands, task) => {
                let words: String = text.chars().take(SAID_MAX).collect();
                let _ = commands.send(Command::Steer(text));
                self.event(
                    Some(task),
                    name,
                    "mail_delivered",
                    json!({ "how": "steer", "from": from, "text": words }),
                );
            }
            Way::Task(supervisor) => {
                // A worker without the fleetos tools (pi) can still answer (R-011).
                let text = if msgs.iter().any(|m| m.envelope.kind == MessageKind::Ask) {
                    format!(
                        "{text}\n\nWithout a fleetos_reply tool, just answer in your final \
                         message: FleetOS sends it back as your reply."
                    )
                } else {
                    text
                };
                let params = json!({ "as": supervisor, "worker": name, "prompt": text });
                match serde_json::from_value(params).map_err(|e| e.to_string()).and_then(|p| {
                    self.dispatch_task(p).map_err(|e| e.to_string())
                }) {
                    Ok(v) => {
                        let task = v["task"].as_str().and_then(|t| Uuid::parse_str(t).ok());
                        // The task's final text answers each ask the worker does not answer.
                        let asks: Vec<Envelope> = msgs
                            .iter()
                            .filter(|m| m.envelope.kind == MessageKind::Ask)
                            .map(|m| m.envelope.clone())
                            .collect();
                        if let Some(task) = task
                            && !asks.is_empty()
                        {
                            self.mail_asks
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(task, asks);
                        }
                        self.event(task, name, "mail_delivered", json!({ "how": "task", "from": from }));
                    }
                    Err(e) => eprintln!("fleetosd: could not hand mail to {name}: {e}"),
                }
            }
        }
    }

    /// Start the next queued task if the worker is ready and idle.
    pub(super) fn start_next(self: &Arc<Self>, name: &str) {
        let (task, wall, commands) = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(name) else {
                return;
            };
            if !w.ready || w.info.state != "idle" {
                return;
            }
            if w.again.is_some() {
                // Its queue waits for the process that takes its place.
                drop(workers);
                self.ends_to_go_again(name);
                return;
            }
            let Some(task) = w.queue.pop_front() else {
                // Free with no task queued: mail that came meanwhile is its next task.
                drop(workers);
                self.deliver_to_worker(name);
                return;
            };
            w.info.current_task = Some(task);
            w.info.state = "busy";
            w.info.queued = w.queue.len();
            w.current_wall = w.walls.remove(&task);
            (task, w.current_wall, w.commands.clone())
        };
        let row = match self.store().task(task) {
            Ok(Some(t)) => t,
            _ => return,
        };
        // The worker reads the finish condition and the answer format with the prompt.
        let prompt = result::task_prompt(
            &row.prompt,
            row.done_when.as_deref(),
            row.expects.as_deref() == Some("json"),
            row.shape.as_deref(),
        );
        if let Some(w) = self.workers().get_mut(name)
            && w.info.current_task == Some(task)
        {
            w.info.done_when = row.done_when.clone();
            w.task_tools.clear();
            w.steps = steps::StepGuard::new(row.max_steps.unwrap_or(0));
            w.background_waits = 0;
        }
        let _ = self
            .store()
            .set_task_state(task, "running", None, OffsetDateTime::now_utc());
        self.event(Some(task), name, "started", json!({}));
        let _ = commands.send(Command::Prompt(prompt));
        if let Some(secs) = wall {
            let d = self.clone();
            let worker = name.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                // A check has its own time limit, so only the turn is cancelled here.
                let running = d
                    .workers()
                    .get(&worker)
                    .is_some_and(|w| w.info.current_task == Some(task) && w.check.is_none());
                if running {
                    d.event(
                        Some(task),
                        &worker,
                        "note",
                        json!({ "text": format!("wall time {secs}s exceeded, cancelling") }),
                    );
                    let _ = commands.send(Command::Cancel);
                }
            });
        }
    }

    /// The worker of `task` has taken a run of tool calls without changing a file
    /// (DESIGN.md 16.14): steer it once, and tell the supervisor with a `stalled` event.
    fn stalled(self: &Arc<Self>, name: &str, task: Uuid, alert: steps::StepAlert) {
        let (n, steered, note) = match alert {
            steps::StepAlert::Steer(n) => {
                if let Some(w) = self.workers().get(name) {
                    let _ = w.commands.send(Command::Steer(steps::steer_text(n)));
                }
                (n, true, steps::steered_mail_text(n))
            }
            steps::StepAlert::Mail(n) => {
                let note = match self.workers().get(name) {
                    Some(w) => w.steps.mail_note(n),
                    None => steps::mail_text(n),
                };
                (n, false, note)
            }
        };
        self.event(
            Some(task),
            name,
            "stalled",
            json!({ "steps": n, "steered": steered, "note": note }),
        );
    }

    /// The worker's final text has arrived and it waits on background jobs: after
    /// `[workers] background_wait_s` with the task still waiting, end it and stop the jobs.
    fn bound_background_wait(self: &Arc<Self>, name: &str, task: Uuid, jobs: Vec<String>) {
        let secs = self.cfg.workers.background_wait_s;
        let wait = match self.workers().get_mut(name) {
            Some(w) if w.info.current_task == Some(task) => {
                w.background_waits += 1;
                w.background_waits
            }
            _ => return,
        };
        let d = self.clone();
        let worker = name.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            let commands = match d.workers().get(&worker) {
                Some(w)
                    if w.info.current_task == Some(task)
                        && w.background_waits == wait
                        && w.check.is_none() =>
                {
                    w.commands.clone()
                }
                _ => return,
            };
            let text = format!(
                "waited {secs}s for background jobs after the final report, ending the task \
                 and stopping them: {}",
                jobs.join("; ")
            );
            d.event(Some(task), &worker, "note", json!({ "text": text }));
            let _ = commands.send(Command::StopBackground);
        });
    }

    /// One task as stored, without its prompt: the whole final text and `result_json`, so a
    /// supervisor never needs the event log to read a report.
    pub(super) fn task_result(&self, p: ResultParams) -> RpcResult {
        let row = self.task_row(p.task)?;
        // Where its worker works, so the paths it reported can be shown from there. The store
        // keeps a worker that has ended, as a scheduled run's has.
        // One lock at a time: the workers' is let go before the store's is taken.
        let live = self.workers().get(&row.worker).map(|w| w.info.cwd.clone());
        let cwd = live.or_else(|| {
            let all = self.store().workers().ok()?;
            all.into_iter().find(|w| w.name == row.worker).map(|w| w.cwd)
        });
        let mut task = to_value(row)?;
        if let Some(fields) = task.as_object_mut() {
            fields.remove("prompt");
            fields.insert("cwd".into(), json!(cwd));
        }
        Ok(task)
    }

    pub(super) fn dispatch_task(self: &Arc<Self>, mut p: DispatchParams) -> RpcResult {
        self.actor(&p.caller)?;
        let files = self.files_of(&p.caller, &p.files)?;
        // A new session for this task: the context the worker carries is not read again.
        let replaced = if p.fresh {
            let old = p.worker.clone();
            p.worker = self.fresh_successor(&p.caller, &old)?;
            Some(old)
        } else {
            None
        };
        let approvals = p.approvals.clone().unwrap_or_else(|| "supervisor".into());
        if !matches!(approvals.as_str(), "supervisor" | "human") {
            return Err(RpcError::invalid_params(
                "approvals must be supervisor or human",
            ));
        }
        match p.policy.as_deref() {
            None | Some("worktree" | "auto" | "ask") => {}
            Some("bypass") => {
                return Err(RpcError::invalid_params(
                    "policy cannot be bypass: bypass is a mode chosen when the worker is spawned",
                ));
            }
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "policy must be worktree, auto or ask",
                ));
            }
        }
        if p.expects.as_deref().is_some_and(|e| e != "json") {
            return Err(RpcError::invalid_params("expects must be json"));
        }
        if p.shape.is_some() && p.expects.is_none() {
            return Err(RpcError::invalid_params("shape goes with expects json"));
        }
        let shape = match p.shape.take() {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s),
            Some(other) => Some(other.to_string()),
        };
        let max_steps = p
            .max_steps_without_change
            .unwrap_or(self.cfg.workers.max_steps_without_change);
        let role = p.role.as_deref().map(str::trim).filter(|r| !r.is_empty());
        if let Some(r) = role
            && !matches!(r, "implementer" | "reviewer")
        {
            return Err(RpcError::invalid_params(
                "role must be implementer or reviewer",
            ));
        }
        let allow = allow_paths(&p.allow_read, &p.allow_write)?;
        let root = {
            let workers = self.workers();
            let w = workers.get(&p.worker).ok_or_else(|| {
                RpcError::app("unknown_worker", format!("no worker {}", p.worker))
            })?;
            Self::check_supervisor(w, &p.caller)?;
            if w.info.state == "exited" {
                return Err(RpcError::app(
                    "worker_exited",
                    format!("{} has exited", p.worker),
                ));
            }
            // The task's own policy, else the worker's mode, as its approvals will be judged.
            let worker_mode = w.info.mode();
            let mode = match p.policy.as_deref().and_then(|s| s.parse().ok()) {
                Some(permissions) => Mode {
                    permissions,
                    ..worker_mode
                },
                None => worker_mode,
            };
            if !allow.is_empty() && mode.permissions != Permissions::Worktree {
                return Err(RpcError::invalid_params(
                    "allow_read and allow_write go with the worktree policy: the worker's, or \
                     policy worktree on the dispatch",
                ));
            }
            (
                w.info.root.clone(),
                w.info.cwd.clone(),
                w.info.branch.clone(),
            )
        };
        let (root, cwd, branch) = root;
        self.check_budget(&root)?;
        let owner = fleetos_store::Owner {
            repo: git_remote_url(&cwd),
            branch: branch.or_else(|| git_branch(&cwd)),
            pr: p
                .pr
                .as_deref()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from),
            role: role.map(String::from),
        };
        let ownership = owner
            .pr
            .as_deref()
            .and_then(|pr| self.ownership_warning(&p.worker, owner.repo.as_deref(), pr));
        let now = OffsetDateTime::now_utc();
        let task = fleetos_store::Task {
            id: Uuid::now_v7(),
            worker: p.worker.clone(),
            supervisor: p.caller.clone(),
            prompt: super::files::with_paths(&p.prompt, &files),
            approvals,
            policy: p.policy.clone(),
            hold: p.hold,
            state: "queued".into(),
            result: None,
            usage: None,
            check: p.check.clone(),
            handoff: None,
            handed_from: None,
            allow,
            done_when: p.done_when.clone().filter(|d| !d.trim().is_empty()),
            expects: p.expects.clone(),
            shape,
            max_steps: (max_steps > 0).then_some(max_steps),
            result_json: None,
            owner,
            created_at: now,
            updated_at: now,
        };
        self.insert_task(&task, &root)?;
        self.sent(&files, &p.worker, Some(task.id));
        self.event(
            Some(task.id),
            &p.worker,
            "dispatched",
            super::files::add_to(json!({ "by": p.caller, "prompt": p.prompt }), &files),
        );
        if let Some(w) = &ownership {
            self.event(
                Some(task.id),
                &p.worker,
                "ownership_warning",
                json!({ "warning": w }),
            );
        }
        if let Some(w) = self.workers().get_mut(&p.worker) {
            w.queue.push_back(task.id);
            w.info.queued = w.queue.len();
            if let Some(s) = p.wall_s {
                w.walls.insert(task.id, s);
            }
        }
        self.start_next(&p.worker);
        let mut out = json!({ "task": task.id, "worker": p.worker });
        if let Some(old) = replaced {
            out["replaced"] = json!(old);
        }
        // Every turn of the task pays to read the worker's context again.
        let warn_at = self.cfg.workers.context_warn_tokens;
        let carried = self.workers().get(&p.worker).and_then(|w| w.info.context_tokens);
        if let Some(tokens) = carried.filter(|t| warn_at > 0 && *t > warn_at) {
            out["warning"] = json!(format!(
                "{} carries {}k tokens of context, read again by every turn; dispatch with \
                 fresh: true to start a new session in its directory",
                p.worker,
                tokens / 1000
            ));
        }
        if let Some(w) = ownership {
            out["warning"] = match out["warning"].as_str() {
                Some(old) => json!(format!("{old} {w}")),
                None => json!(w),
            };
        }
        Ok(out)
    }

    /// A warning when another worker already holds the pull request `pr` as its implementer.
    fn ownership_warning(&self, worker: &str, repo: Option<&str>, pr: &str) -> Option<String> {
        let store = self.store();
        let candidates = store.tasks(500).ok()?;
        let open: Vec<_> = candidates
            .into_iter()
            .filter(|t| t.owner.pr.is_some() && !t.is_finished())
            .collect();
        owner_conflict(worker, repo, pr, &open)
    }

    /// Store a new task of a worker under the root supervisor `root`.
    fn insert_task(&self, task: &fleetos_store::Task, root: &str) -> Result<(), RpcError> {
        let store = self.store();
        store.insert_task(task).map_err(store_err)?;
        store.set_task_root(task.id, root).map_err(store_err)
    }

    pub(super) fn status(&self, p: StatusParams) -> RpcResult {
        let workers = self.workers();
        let mut list: Vec<&WorkerInfo> = workers
            .values()
            .map(|w| &w.info)
            .filter(|i| p.worker.as_deref().is_none_or(|n| n == i.name))
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        to_value(list)
    }

    /// Open approval requests across all workers, oldest first.
    pub(super) fn approvals(&self) -> RpcResult {
        let mut open: Vec<(String, String, Uuid, String, String, String)> = self
            .workers()
            .iter()
            .flat_map(|(name, w)| {
                w.approvals.iter().map(move |(id, a)| {
                    (
                        id.clone(),
                        name.clone(),
                        a.task,
                        a.tool.clone(),
                        a.detail.clone(),
                        a.full.clone(),
                    )
                })
            })
            .collect();
        open.sort(); // request ids are UUIDv7, so this is by age
        let mut out = Vec::with_capacity(open.len());
        for (request_id, worker, task, tool, detail, full) in open {
            let approvals = self.task_row(task)?.approvals;
            out.push(json!({
                "request_id": request_id, "worker": worker, "task": task,
                "parsed": policy::parse(&tool, &full),
                "tool": tool, "detail": detail, "full": full, "approvals": approvals,
            }));
        }
        // Requests agents raised for the human (DESIGN.md section 16.26).
        out.extend(self.human_asks_listed());
        Ok(Value::Array(out))
    }

    pub(super) fn tasks(&self, p: TasksParams) -> RpcResult {
        to_value(
            self.store()
                .tasks(p.limit.unwrap_or(50))
                .map_err(store_err)?,
        )
    }

    pub(super) async fn watch(&self, p: WatchParams) -> RpcResult {
        let deadline = Instant::now() + Duration::from_secs(p.timeout_s.min(MAX_WAIT_S));
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let task = self.task_row(p.task)?;
            let mut events = self
                .store()
                .events(p.task, p.since, 200)
                .map_err(store_err)?;
            if !events.is_empty() || task.is_finished() || Instant::now() >= deadline {
                let cursor = events.last().map(|e| e.seq).unwrap_or(p.since);
                // A supervisor polls this, so the prompt is not sent again and again.
                if p.since != 0 {
                    events.iter_mut().for_each(shorten_prompt);
                }
                events.iter_mut().for_each(super::talk::without_results);
                self.resolve_models(&mut events)?;
                let mut task = to_value(task)?;
                if let Some(fields) = task.as_object_mut() {
                    fields.remove("prompt");
                }
                return Ok(json!({ "task": task, "events": events, "cursor": cursor }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// Events across all workers and tasks, blocking like `watch` until there is one.
    pub(super) async fn events(&self, p: EventsParams) -> RpcResult {
        let deadline = Instant::now() + Duration::from_secs(p.timeout_s.min(MAX_WAIT_S));
        // How many a call without a cursor shows, and how many one with a cursor takes.
        let limit = if p.since.is_none() { 50 } else { 200 };
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut events = self
                .store()
                .all_events(p.since, p.worker.as_deref(), &p.kinds, limit)
                .map_err(store_err)?;
            if !events.is_empty() || Instant::now() >= deadline {
                let cursor = events.last().map(|e| e.seq).or(p.since).unwrap_or(0);
                events.iter_mut().for_each(super::talk::without_results);
                self.resolve_models(&mut events)?;
                return Ok(json!({ "events": events, "cursor": cursor }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// Make each event's `model` what a reader shows: the one stored with it, null for none.
    /// A row older than the column gets the model of the live worker of its name, else of the
    /// stored row.
    fn resolve_models(&self, events: &mut [fleetos_store::TaskEvent]) -> Result<(), RpcError> {
        if events.iter().any(|e| e.model.is_none()) {
            let mut models: HashMap<String, Option<String>> = self
                .workers()
                .iter()
                .map(|(name, w)| (name.clone(), w.info.model.clone()))
                .collect();
            for row in self.store().workers().map_err(store_err)? {
                models.entry(row.name).or_insert(row.model);
            }
            for event in events.iter_mut().filter(|e| e.model.is_none()) {
                event.model = models.get(&event.worker).cloned().flatten();
            }
        }
        for event in events {
            event.model.take_if(|m| m.is_empty());
        }
        Ok(())
    }

    /// The worker slot's command channel, after checking the caller supervises it.
    fn controlled(
        &self,
        worker: &str,
        caller: &str,
    ) -> Result<mpsc::UnboundedSender<Command>, RpcError> {
        let workers = self.workers();
        let w = workers
            .get(worker)
            .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {worker}")))?;
        Self::check_supervisor(w, caller)?;
        Ok(w.commands.clone())
    }

    pub(super) fn steer(self: &Arc<Self>, p: SteerParams) -> RpcResult {
        self.actor(&p.caller)?;
        let task = self.task_row(p.task)?;
        if !matches!(task.state.as_str(), "running" | "awaiting_approval") {
            return Err(RpcError::app(
                "not_running",
                format!("task {} is {}", task.id, task.state),
            ));
        }
        let commands = self.controlled(&task.worker, &p.caller)?;
        let in_place = self.workers().get(&task.worker).is_some_and(|w| {
            fleetos_workers::native_steer(w.info.kind, w.terminal.is_some())
        });
        let files = self.files_of(&p.caller, &p.files)?;
        self.sent(&files, &task.worker, Some(task.id));
        let _ = commands.send(Command::Steer(super::files::with_paths(&p.text, &files)));
        let how = if in_place {
            "in place"
        } else {
            "by interrupt"
        };
        self.event(
            Some(task.id),
            &task.worker,
            "steered",
            super::files::add_to(json!({ "by": p.caller, "text": p.text, "how": how }), &files),
        );
        Ok(json!({ "ok": true, "how": how }))
    }

    pub(super) fn approve(self: &Arc<Self>, p: ApproveParams) -> RpcResult {
        self.actor(&p.caller)?;
        if let Some(answered) =
            self.answer_human_ask(&p.caller, &p.request_id, p.allow, p.note.as_deref())
        {
            return answered;
        }
        let found = self.workers().iter().find_map(|(name, w)| {
            w.approvals.get(&p.request_id).map(|a| {
                (
                    name.clone(),
                    a.request.clone(),
                    a.task,
                    w.commands.clone(),
                    json!({ "tool": a.tool, "detail": a.detail, "cwd": w.info.cwd }),
                    a.held.clone(),
                    a.tool.clone(),
                )
            })
        });
        let (worker, request, task, commands, asked, held, tool) = found.ok_or_else(|| {
            RpcError::app(
                "unknown_request",
                format!("no open approval {}", p.request_id),
            )
        })?;
        self.controlled(&worker, &p.caller)?;
        let row = self.task_row(task)?;
        if row.approvals == HUMAN && p.caller != HUMAN {
            return Err(RpcError::app(
                "human_only",
                "this task's approvals go to the human: `fleetos approve` on the CLI",
            ));
        }
        let files = self.files_of(&p.caller, &p.files)?;
        self.sent(&files, &worker, Some(task));
        let for_task = p.allow && p.for_task;
        if let Some(w) = self.workers().get_mut(&worker) {
            w.approvals.remove(&p.request_id);
            // It runs from now: the wait for this answer is not its time.
            w.calls.values_mut().for_each(|began| *began = Instant::now());
            if for_task && w.info.current_task == Some(task) {
                w.task_tools.insert(tool.clone());
            }
            if w.approvals.is_empty() && w.info.state == "awaiting_approval" {
                w.info.state = "busy";
            }
        }
        let note = answer_note(p.allow, p.note.as_deref(), held.as_deref());
        let _ = commands.send(Command::Answer {
            request,
            allow: p.allow,
            note: (!files.is_empty()).then(|| super::files::with_paths(note.as_deref().unwrap_or(""), &files)).or_else(|| note.clone()),
        });
        let _ = self
            .store()
            .set_task_state(task, "running", None, OffsetDateTime::now_utc());
        // What was asked goes with the answer, so one event says what was allowed.
        let mut data = asked;
        data["request_id"] = json!(p.request_id);
        data["allow"] = json!(p.allow);
        data["by"] = json!(p.caller);
        data["note"] = json!(note);
        if for_task {
            data["for_task"] = json!(true);
        }
        let data = super::files::add_to(data, &files);
        self.event(Some(task), &worker, "approval_answered", data);
        Ok(json!({ "ok": true }))
    }

    pub(super) fn cancel(self: &Arc<Self>, p: TaskParams) -> RpcResult {
        self.actor(&p.caller)?;
        let task = self.task_row(p.task)?;
        let commands = self.controlled(&task.worker, &p.caller)?;
        if task.is_finished() {
            return Ok(json!({ "ok": true, "state": task.state }));
        }
        // Not running: queued, or a handover's task still waiting for the one before it.
        let waiting = match self.workers().get_mut(&task.worker) {
            Some(w) => {
                w.queue.retain(|t| *t != task.id);
                w.walls.remove(&task.id);
                w.info.queued = w.queue.len();
                w.info.current_task != Some(task.id)
            }
            None => false,
        };
        if waiting {
            let _ = self.store().set_task_state(
                task.id,
                "cancelled",
                Some(""),
                OffsetDateTime::now_utc(),
            );
            self.event(
                Some(task.id),
                &task.worker,
                "turn_ended",
                json!({ "outcome": "cancelled", "text": "" }),
            );
            return Ok(json!({ "ok": true, "state": "cancelled" }));
        }
        let check = self
            .workers()
            .get_mut(&task.worker)
            .filter(|w| w.info.current_task == Some(task.id))
            .and_then(|w| w.check.take());
        match check {
            Some(check) => {
                let _ = check.send(());
            }
            None if p.wrap_up => {
                self.wrap_up(&task, &p.caller, commands);
                return Ok(json!({ "ok": true, "state": "wrapping_up" }));
            }
            None => {
                let _ = commands.send(Command::Cancel);
            }
        }
        self.event(
            Some(task.id),
            &task.worker,
            "cancel_requested",
            json!({ "by": p.caller }),
        );
        self.escalate_cancel(&task.worker, task.id);
        Ok(json!({ "ok": true, "state": "cancelling" }))
    }

    /// Steer a running task to wrap up, and interrupt it if the turn has not ended after
    /// [`WRAP_UP_WALL`]. A second request while it wraps up changes nothing.
    /// DESIGN.md 9.7: a task still current `CANCEL_ESCALATE_S` after its interrupt fails with
    /// "cancel not honored", and its worker is killed.
    fn escalate_cancel(self: &Arc<Self>, worker: &str, task_id: Uuid) {
        let d = self.clone();
        let worker = worker.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(CANCEL_ESCALATE_S)).await;
            match d.workers().get_mut(&worker) {
                Some(w) if w.info.current_task == Some(task_id) => {
                    w.info.current_task = None;
                    w.info.done_when = None;
                    w.approvals.clear();
                }
                _ => return,
            }
            let why = "cancel not honored";
            let _ = d.store().set_task_state(
                task_id,
                "failed",
                Some(why),
                OffsetDateTime::now_utc(),
            );
            d.event(
                Some(task_id),
                &worker,
                "turn_ended",
                json!({ "outcome": "failed", "text": why }),
            );
            d.stop_tree(&worker, "fleetosd");
        });
    }

    fn wrap_up(
        self: &Arc<Self>,
        task: &fleetos_store::Task,
        by: &str,
        commands: mpsc::UnboundedSender<Command>,
    ) {
        let (id, worker) = (task.id, task.worker.clone());
        match self.workers().get_mut(&worker) {
            Some(w) if w.wrapping != Some(id) => w.wrapping = Some(id),
            _ => return,
        }
        let _ = commands.send(Command::Steer(WRAP_UP.into()));
        self.event(
            Some(id),
            &worker,
            "cancel_requested",
            json!({ "by": by, "wrap_up": true }),
        );
        let d = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(WRAP_UP_WALL).await;
            let running = d
                .workers()
                .get(&worker)
                .is_some_and(|w| w.info.current_task == Some(id));
            if running {
                d.event(
                    Some(id),
                    &worker,
                    "note",
                    json!({ "text": format!(
                        "wrap-up took more than {}s, cancelling",
                        WRAP_UP_WALL.as_secs()
                    ) }),
                );
                let _ = commands.send(Command::Cancel);
                d.escalate_cancel(&worker, id);
            }
        });
    }

    /// Move a running worker, with the workers below it, under another supervisor (DESIGN.md
    /// section 16.25). Its process, session, pane and running task stay as they are; its
    /// unfinished tasks and open approvals now go to the new supervisor. Only the human may.
    pub(super) fn adopt(self: &Arc<Self>, p: AdoptParams) -> RpcResult {
        if p.caller != HUMAN {
            return Err(refused(
                "adopt_human_only",
                format!(
                    "only the human, from their own terminal, moves a worker to another \
                     supervisor; this caller is {}",
                    p.caller
                ),
            ));
        }
        if p.to != HUMAN {
            self.check_local_caller(&p.to)?;
        }
        let limits = self.live.get().limits;
        // Everything checked and changed in one step under the lock.
        let (old, moved, root, approvals) = {
            let mut workers = self.workers();
            let Some(slot) = workers.get(&p.worker) else {
                return Err(RpcError::app("unknown_worker", format!("no worker {}", p.worker)));
            };
            if slot.info.state == "exited" || slot.stopping {
                return Err(refused(
                    "worker_exited",
                    format!("{} has exited or is stopping", p.worker),
                ));
            }
            let old = slot.info.supervisor.clone();
            if old == p.to {
                return Err(RpcError::invalid_params(format!(
                    "{} is already supervised by {}",
                    p.worker, p.to
                )));
            }
            if p.to == p.worker || workers.get(&p.to).is_some_and(|t| t.lineage.contains(&p.worker))
            {
                return Err(refused(
                    "adopt_cycle",
                    format!("{} is {} or below it", p.to, p.worker),
                ));
            }
            let new_lineage = workers.lineage_under(&p.to);
            if workers.orphaned(&new_lineage) {
                return Err(refused(
                    "supervisor_stopping",
                    format!("{} or a worker above it is stopping or has exited", p.to),
                ));
            }
            let old_len = slot.lineage.len();
            // The worker and each worker below it, with its lineage below the moved one.
            let mut subtree: Vec<(String, Vec<String>)> = workers
                .iter()
                .filter(|(n, w)| *n == &p.worker || w.lineage.contains(&p.worker))
                .map(|(n, w)| (n.clone(), w.lineage.get(old_len..).unwrap_or_default().to_vec()))
                .collect();
            subtree.sort_by_key(|(_, below)| below.len());
            let deepest = new_lineage.len() + subtree.last().map_or(0, |(_, b)| b.len());
            if deepest > usize::from(limits.max_depth) {
                return Err(refused(
                    "depth_limit",
                    format!(
                        "under {} the workers of {} would reach depth {deepest}, over max_depth \
                         {}",
                        p.to, p.worker, limits.max_depth
                    ),
                ));
            }
            let own = workers
                .values()
                .filter(|w| w.info.state != "exited" && w.info.supervisor == p.to)
                .count();
            if own >= usize::from(limits.max_workers_per_supervisor) {
                return Err(refused(
                    "supervisor_limit",
                    format!(
                        "{} has {own} live workers, and max_workers_per_supervisor is {}; raise \
                         [limits] max_workers_per_supervisor in config.toml (no restart)",
                        p.to, limits.max_workers_per_supervisor
                    ),
                ));
            }
            let root = new_lineage.first().cloned().unwrap_or_else(|| p.to.clone());
            let mut moved = Vec::with_capacity(subtree.len());
            for (name, below) in subtree {
                let Some(w) = workers.get_mut(&name) else { continue };
                let mut lineage = new_lineage.clone();
                lineage.extend(below);
                w.info.supervisor = lineage.last().cloned().unwrap_or_default();
                w.info.depth = lineage.len();
                w.info.root = root.clone();
                w.lineage = lineage.clone();
                moved.push((name, w.info.supervisor.clone(), lineage));
            }
            // Its open requests, and the mode and directory they were asked under.
            let approvals = workers
                .get(&p.worker)
                .map(|w| {
                    let open: Vec<(String, Approval)> =
                        w.approvals.iter().map(|(id, a)| (id.clone(), a.clone())).collect();
                    (open, w.info.mode(), w.info.cwd.clone())
                })
                .unwrap_or_default();
            (old, moved, root, approvals)
        };
        let tasks = {
            let store = self.store();
            for (name, supervisor, lineage) in &moved {
                store
                    .set_worker_supervisor(name, supervisor, lineage)
                    .map_err(store_err)?;
            }
            let tasks = store
                .set_open_tasks_supervisor(&p.worker, &p.to, &root)
                .map_err(store_err)?;
            // The workers below keep their supervisors; their open tasks count under the new root.
            for (name, ..) in moved.iter().filter(|(n, ..)| *n != p.worker) {
                store.set_open_tasks_root(name, &root).map_err(store_err)?;
            }
            tasks
        };
        eprintln!("fleetosd: {} adopted by {} from {old}", p.worker, p.to);
        self.event(
            None,
            &p.worker,
            "adopted",
            json!({ "from": old, "to": p.to, "by": p.caller, "tasks": tasks, "moved": moved.iter().map(|(n, ..)| n).collect::<Vec<_>>() }),
        );
        // What waits on an answer is asked of the new supervisor.
        let (open, mode, cwd) = approvals;
        for (request_id, a) in open {
            let approvals = self.store().task(a.task).ok().flatten().map(|t| t.approvals);
            self.event(
                Some(a.task),
                &p.worker,
                "approval_needed",
                json!({ "request_id": request_id, "tool": a.tool, "detail": a.detail, "approvals": approvals, "supervisor": p.to, "held_by_policy": a.held, "policy": mode.permissions.as_str(), "cwd": cwd }),
            );
        }
        let status = self.workers().get(&p.worker).map(|w| w.info.clone());
        Ok(json!({ "worker": p.worker, "from": old, "to": p.to, "tasks": tasks, "status": status }))
    }

    /// Move an unfinished task to another worker: cancel it with wrap-up, then give the new
    /// worker its prompt and the handoff note. Returns at once with the new worker and task,
    /// so the caller stays free to answer the approvals the wrap-up may ask for.
    pub(super) fn handover(self: &Arc<Self>, p: HandoverParams) -> RpcResult {
        self.actor(&p.caller)?;
        let old = self.task_row(p.task)?;
        let old_commands = self.controlled(&old.worker, &p.caller)?;
        if old.is_finished() {
            return Err(RpcError::app(
                "task_finished",
                format!(
                    "task {} is {}; dispatch a new task instead",
                    old.id, old.state
                ),
            ));
        }
        if self.store().has_successor(old.id).map_err(store_err)? {
            return Err(RpcError::app(
                "handover_pending",
                format!("task {} is being handed over already", old.id),
            ));
        }
        let (old_kind, old_cwd, choice, lineage, mode, mcp_all, args) = {
            let workers = self.workers();
            let w = workers.get(&old.worker).ok_or_else(|| {
                RpcError::app("unknown_worker", format!("no worker {}", old.worker))
            })?;
            (
                w.info.kind,
                w.info.cwd.clone(),
                w.choice.clone(),
                w.lineage.clone(),
                w.info.mode(),
                // The new worker keeps the tools the old one had.
                w.mcp_all,
                w.args.clone(),
            )
        };
        let (worker, supervisor, root) = match p.to.parse::<AgentKind>() {
            Ok(kind) => {
                // Another kind has its own models, and its program its own options.
                let (choice, args) = if kind == old_kind {
                    (choice, args)
                } else {
                    (ModelChoice::default(), Vec::new())
                };
                let under = Under::Lineage(lineage);
                let info =
                    self.start_worker(kind, old_cwd.clone(), choice, under, false, None, mode, None, None, mcp_all, None, args)?;
                (info.name, info.supervisor, info.root)
            }
            Err(_) => {
                if p.to == old.worker {
                    return Err(RpcError::invalid_params(
                        "to must be another worker or an agent kind",
                    ));
                }
                let (supervisor, root) = {
                    let workers = self.workers();
                    let w = workers.get(&p.to).ok_or_else(|| {
                        RpcError::app("unknown_worker", format!("no worker {}", p.to))
                    })?;
                    Self::check_supervisor(w, &p.caller)?;
                    if p.kill_old && w.lineage.contains(&old.worker) {
                        return Err(RpcError::invalid_params(
                            "to is under the old worker, which kill_old would stop with it",
                        ));
                    }
                    if w.info.state == "exited" {
                        return Err(RpcError::app(
                            "worker_exited",
                            format!("{} has exited", p.to),
                        ));
                    }
                    (w.info.supervisor.clone(), w.info.root.clone())
                };
                // The successor task is a dispatch like any other.
                self.check_budget(&root)?;
                (p.to.clone(), supervisor, root)
            }
        };
        let now = OffsetDateTime::now_utc();
        // The row exists from now on; its prompt is completed when the old task has ended.
        let next = fleetos_store::Task {
            id: Uuid::now_v7(),
            worker: worker.clone(),
            supervisor,
            prompt: old.prompt.clone(),
            approvals: old.approvals.clone(),
            policy: old.policy.clone(),
            hold: old.hold,
            state: "queued".into(),
            result: None,
            usage: None,
            // The done check still decides when the work is finished.
            check: old.check.clone(),
            handoff: None,
            handed_from: Some(old.id),
            allow: old.allow.clone(),
            // The successor is held to the same finish condition and answer format.
            done_when: old.done_when.clone(),
            expects: old.expects.clone(),
            shape: old.shape.clone(),
            max_steps: old.max_steps,
            result_json: None,
            owner: Default::default(),
            created_at: now,
            updated_at: now,
        };
        self.insert_task(&next, &root)?;
        self.cancel(TaskParams {
            caller: p.caller.clone(),
            task: old.id,
            wrap_up: true,
        })?;
        let answer = json!({ "task": next.id, "worker": worker, "handed_from": old.id });
        let handover = Handover {
            old,
            old_cwd,
            old_commands,
            next: next.id,
            worker,
            by: p.caller,
            kill_old: p.kill_old,
        };
        let d = self.clone();
        tokio::spawn(async move { d.finish_handover(handover).await });
        Ok(answer)
    }

    /// The task once it has finished.
    async fn finished_task(&self, id: Uuid) -> Result<fleetos_store::Task, RpcError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let task = self.task_row(id)?;
            if task.is_finished() {
                return Ok(task);
            }
            notified.await;
        }
    }

    async fn finish_handover(self: Arc<Self>, h: Handover) {
        // A task can finish by failing too (its worker exited); it is handed over all the same.
        let old = match self.finished_task(h.old.id).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("fleetosd: handover of {}: {}", h.old.id, e.message);
                return;
            }
        };
        let head = head_commit(&h.old_cwd).await;
        let prompt = handover_prompt(
            &old.prompt,
            &old.worker,
            &h.old_cwd,
            head.as_deref(),
            old.handoff.as_deref(),
        );
        self.dispatch_successor(&h, &prompt);
        if h.kill_old {
            let up = self
                .workers()
                .get(&old.worker)
                .is_some_and(|w| w.commands.same_channel(&h.old_commands) && w.kill.is_some());
            if up {
                self.event(None, &old.worker, "kill_requested", json!({ "by": h.by }));
                self.stop_tree(&old.worker, &h.by);
            }
        }
    }

    fn dispatch_successor(self: &Arc<Self>, h: &Handover, prompt: &str) {
        let now = OffsetDateTime::now_utc();
        // Not updated when the new task was cancelled while it waited.
        if !matches!(self.store().set_task_prompt(h.next, prompt, now), Ok(true)) {
            return;
        }
        self.event(
            Some(h.next),
            &h.worker,
            "dispatched",
            json!({ "by": h.by, "prompt": prompt, "handed_from": h.old.id }),
        );
        let queued = match self.workers().get_mut(&h.worker) {
            Some(w) if w.info.state != "exited" => {
                w.queue.push_back(h.next);
                w.info.queued = w.queue.len();
                true
            }
            _ => false,
        };
        if queued {
            self.start_next(&h.worker);
            return;
        }
        let why = format!("worker {} exited before the handover", h.worker);
        let _ = self
            .store()
            .set_task_state(h.next, "failed", Some(&why), now);
        self.event(
            Some(h.next),
            &h.worker,
            "turn_ended",
            json!({ "outcome": "failed", "text": why }),
        );
    }

    pub(super) fn kill_worker(self: &Arc<Self>, p: KillParams) -> RpcResult {
        self.actor(&p.caller)?;
        self.controlled(&p.worker, &p.caller)?;
        self.store().delete_worker(&p.worker).map_err(store_err)?;
        self.scheduled_worker_killed(&p.worker, &p.caller);
        self.plan_task_ended(&p.worker, "failed", "Its agent was ended.");
        self.event(None, &p.worker, "kill_requested", json!({ "by": p.caller }));
        // Also for one that has exited, which stops whatever is still under it.
        let stopped = self.stop_tree(&p.worker, &p.caller);
        for (name, w) in self.workers().slots.iter_mut() {
            if *name == p.worker || stopped.contains(name) || w.lineage.contains(&p.worker) {
                w.info.killed = true;
            }
        }
        Ok(json!({ "ok": true, "stopped": stopped }))
    }

    /// Forget the exited workers below the caller (the rule of `kill`), with their finished
    /// tasks and events. Token and cost totals stay.
    pub(super) fn prune(self: &Arc<Self>, p: PruneParams) -> RpcResult {
        self.actor(&p.caller)?;
        let age = p
            .older_than
            .as_deref()
            .map(|d| super::stats::window("older_than", d))
            .transpose()?;
        let before = age.map(|s| OffsetDateTime::now_utc() - time::Duration::seconds(s));
        let rows = self.store().workers().map_err(store_err)?;
        let mut found = self.exited_below(&p.caller, &rows);
        found.sort();
        let (mut pruned, mut tasks, mut events) = (Vec::new(), 0, 0);
        for (name, started_at) in found {
            if !self.hold_exited(&name, started_at) {
                continue;
            }
            let done = self.forget(&name, started_at, before);
            if matches!(done, Ok(Some(_))) {
                self.workers().slots.remove(&name);
            }
            self.workers().release(&name);
            if let Some((t, e)) = done? {
                tasks += t;
                events += e;
                pruned.push(name);
            }
        }
        self.sweep_files()?;
        self.notify.notify_waiters();
        Ok(json!({ "pruned": pruned, "tasks": tasks, "events": events }))
    }

    /// The exited workers `caller` is above, each with when it started: those this daemon
    /// ran, and those only an earlier one's stored rows know. One with a live worker still
    /// under it is left out.
    fn exited_below(
        &self,
        caller: &str,
        rows: &[fleetos_store::Worker],
    ) -> Vec<(String, OffsetDateTime)> {
        let workers = self.workers();
        let below = |name: &str, lineage: &[String]| {
            caller == HUMAN || (caller != name && lineage.iter().any(|a| a == caller))
        };
        let parent_of_live = |name: &str| {
            workers
                .values()
                .any(|w| w.info.state != "exited" && w.lineage.iter().any(|a| a == name))
        };
        let ran = workers
            .iter()
            .filter(|(name, w)| w.info.state == "exited" && below(name, &w.lineage))
            .map(|(name, w)| (name.clone(), w.info.started_at));
        let stored = rows
            .iter()
            .filter(|r| r.exited && !workers.contains_key(&r.name))
            .filter(|r| {
                let lineage = match r.lineage.is_empty() {
                    true => stored_lineage(r, rows),
                    false => r.lineage.clone(),
                };
                below(&r.name, &lineage)
            })
            .map(|r| (r.name.clone(), r.started_at));
        ran.chain(stored)
            .filter(|(name, _)| !parent_of_live(name))
            .collect()
    }

    /// Reserve the name of an exited worker while it is forgotten, so no spawn takes it
    /// meanwhile. False when the name has moved on, or its end is still being recorded.
    fn hold_exited(&self, name: &str, started_at: OffsetDateTime) -> bool {
        let mut workers = self.workers();
        let same = workers
            .get(name)
            .is_none_or(|w| w.info.state == "exited" && w.info.started_at == started_at);
        if !same || workers.reserved.contains_key(name) {
            return false;
        }
        workers.reserved.insert(name.to_owned(), None);
        true
    }

    /// Delete what is stored of a held exited worker, unless it exited at `before` or later,
    /// or a handover from it is under way. Returns how many tasks and events went.
    fn forget(
        &self,
        name: &str,
        started_at: OffsetDateTime,
        before: Option<OffsetDateTime>,
    ) -> Result<Option<(usize, usize)>, RpcError> {
        let store = self.store();
        // With an age, only a recorded exit that old will do: just after its name is free,
        // an exit is not recorded yet.
        if let Some(before) = before {
            let exited = store.exited_at(name, started_at).map_err(store_err)?;
            if exited.is_none_or(|exited| exited >= before) {
                return Ok(None);
            }
        }
        if store.worker_has_successor(name).map_err(store_err)? {
            return Ok(None);
        }
        drop(store);
        self.forget_kept(name)?;
        self.store().prune_worker(name, started_at).map(Some).map_err(store_err)
    }
}

/// The note a worker gets with an answer. A denied request that a hold rule held may be one call
/// of several commands (`git add x && git commit && git push`), all refused with the one held, so
/// the worker is told which rule held it and that the rest may run on their own.
fn answer_note(allow: bool, note: Option<&str>, held: Option<&str>) -> Option<String> {
    let note = note.map(str::trim).filter(|n| !n.is_empty());
    match (allow, held) {
        (false, Some(why)) => {
            let hint = format!(
                "Held for an answer ({why}) and denied. Only the commands matching that rule are \
                 refused: if this call also ran other commands, run those again on their own."
            );
            Some(match note {
                Some(n) => format!("{n}\n{hint}"),
                None => hint,
            })
        }
        _ => note.map(str::to_owned),
    }
}

#[cfg(test)]
pub(super) mod tests {

    #[test]
    fn a_spawn_name_is_at_most_four_words() {
        assert_eq!(name_part("Add receipt function").ok().as_deref(), Some("add-receipt-function"));
        assert_eq!(name_part("fix  the_login-bug!").ok().as_deref(), Some("fix-the-login-bug"));
        assert!(name_part("one two three four five").is_err());
        assert!(name_part(" -- ").is_err());
        // Spaces split words; dashes inside a ticket key or a name do not.
        assert_eq!(
            name_part("CPL-2579 drop ngmis-admin").ok().as_deref(),
            Some("cpl-2579-drop-ngmis-admin")
        );
        assert!(name_part("a b c d e-f").is_err());
    }


    #[test]
    fn a_denied_held_request_tells_the_worker_the_rest_may_run() {
        let held = Some("matched hold rule: cmd:git push *");
        let n = answer_note(false, None, held).expect("note");
        assert!(n.contains("cmd:git push *") && n.contains("on their own"), "{n}");
        let n = answer_note(false, Some("not now"), held).expect("note");
        assert!(n.starts_with("not now\n"), "{n}");
        // Allowed, or not held by a rule: the supervisor's note as it was.
        assert_eq!(answer_note(true, None, held), None);
        assert_eq!(answer_note(false, Some("no"), None).as_deref(), Some("no"));
        assert_eq!(answer_note(false, Some("  "), None), None);
    }
    use super::*;

    fn owned(worker: &str, repo: &str, pr: &str, role: Option<&str>) -> fleetos_store::Task {
        let now = OffsetDateTime::now_utc();
        fleetos_store::Task {
            id: Uuid::now_v7(),
            worker: worker.into(),
            supervisor: HUMAN.into(),
            prompt: "p".into(),
            approvals: "supervisor".into(),
            policy: None,
            state: "running".into(),
            result: None,
            usage: None,
            check: None,
            handoff: None,
            handed_from: None,
            allow: Default::default(),
            done_when: None,
            expects: None,
            shape: None,
            max_steps: None,
            result_json: None,
            hold: None,
            owner: fleetos_store::Owner {
                repo: Some(repo.into()),
                branch: None,
                pr: Some(pr.into()),
                role: role.map(String::from),
            },
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn pull_requests_compare_by_url_or_number() {
        let u = "https://bitbucket.org/a/b/pull-requests/12";
        assert!(same_pr(u, u));
        assert!(same_pr("12", u));
        assert!(same_pr("https://github.com/a/b/pull/12", "12"));
        assert!(same_pr("https://github.com/a/b/pulls/12/", "12"));
        assert!(!same_pr(u, "https://bitbucket.org/a/c/pull-requests/12"));
        assert!(!same_pr("13", u));
        assert!(same_pr("12", "12"));
    }

    #[test]
    fn credentials_are_stripped_from_remotes() {
        assert_eq!(
            strip_credentials("https://user:secret@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            strip_credentials("https://token@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            strip_credentials("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
        assert_eq!(
            strip_credentials("ssh://git@github.com/a/b.git"),
            "ssh://git@github.com/a/b.git"
        );
        assert_eq!(
            strip_credentials("https://github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
    }

    #[test]
    fn another_workers_implementer_triggers_a_warning() {
        let open = [
            owned("w1", "r", "12", Some("implementer")),
            owned("w3", "r", "14", Some("reviewer")),
            owned("w4", "r", "15", None),
        ];
        let w = owner_conflict("w2", Some("r"), "12", &open).expect("warned");
        assert!(w.starts_with("PR 12 is owned by w1 (implementer, task "));
        assert!(owner_conflict("w1", Some("r"), "12", &open).is_none());
        assert!(owner_conflict("w2", Some("r"), "14", &open).is_none());
        assert!(owner_conflict("w2", Some("r"), "15", &open).is_some());
        assert!(owner_conflict("w2", Some("other"), "12", &open).is_none());
    }

    /// A daemon that serves nothing: a store in memory and no workers yet.
    pub(in crate::server) fn daemon(home: &std::path::Path) -> Arc<Daemon> {
        let paths = Paths::new(home);
        let cfg = Config::load(&paths.config()).expect("default config");
        let mesh = mesh::MeshState::new(&paths, None).expect("mesh");
        let live = live::LiveConfig::new(
            paths.config(),
            live::Live {
                hold: policy::Hold::default(),
                ..live::Live::from_config(&cfg)
            },
        );
        Arc::new(Daemon {
            store: Mutex::new(Store::open_in_memory().expect("store")),
            notify: Notify::new(),
            wake_slots: Semaphore::new(1),
            cfg,
            home: paths.home.clone(),
            exe: "fleetos".into(),
            wakes_per_thread: Mutex::new(HashMap::new()),
            waking: Mutex::new(HashSet::new()),
            mail_asks: Mutex::new(HashMap::new()),
            rex_panes: Mutex::new(HashMap::new()),
            rex_labels: std::sync::OnceLock::new(),
            models: Default::default(),
            workers: Mutex::default(),
            mesh,
            nudges: nudge::NudgeState::default(),
            sessions: Mutex::default(),
            own_agents: Mutex::default(),
            held: Mutex::default(),
            warm: warm::WarmState::default(),
            expired: exchange::Expired::default(),
            answering: exchange::Answering::default(),
            live,
            delegated: identity::Delegated::default(),
            human_asks: human_ask::HumanAsks::default(),
            connections: AtomicUsize::new(0),
            activity_seq: AtomicU64::new(0),
            idle_notify: Notify::new(),
            clock: Box::new(OffsetDateTime::now_utc),
            schedules: schedule::SchedState::default(),
            plans: Default::default(),
            triggers: Default::default(),
            ship: Default::default(),
            scripts: super::script::ScriptState::default(),
            page: crate::server::page::PageState::new(None, time::UtcOffset::UTC),
            uploads: Default::default(),
            rewinding: Default::default(),
            browsers: Default::default(),
        })
    }

    /// A runtime to enter and never run: what a daemon needs can be made in it, and no spawned
    /// task runs, so nothing a worker process says is handled behind a test's back.
    fn idle_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// A daemon whose claude is the program at `claude`, and a git repository `p` for its
    /// workers.
    fn spawning_daemon(home: &std::path::Path, claude: &str) -> (Arc<Daemon>, String) {
        let config = format!("[programs]\nclaude = \"{claude}\"\n");
        std::fs::write(home.join("config.toml"), config).expect("write config");
        let repo = home.join("p");
        std::fs::create_dir(&repo).expect("create repo");
        let hooks = repo.join(".git/hooks").display().to_string();
        for args in [
            &["init", "-q", "-b", "scratch"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.hooksPath", &hooks],
            &["commit", "-q", "--allow-empty", "-m", "start"],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?}");
        }
        (daemon(home), repo.display().to_string())
    }

    fn spawn_in(
        d: &Arc<Daemon>,
        cwd: &str,
        model: &str,
        supervisor: &str,
        worktree: bool,
    ) -> Result<String, RpcError> {
        let choice = ModelChoice {
            tier: None,
            model: Some(model.into()),
            effort: None,
        };
        let under = Under::Supervisor(supervisor.into());
        d.start_worker(
            AgentKind::Claude,
            cwd.into(),
            choice,
            under,
            worktree,
            None,
            Mode::default(),
            None,
            None,
            false,
            None,
            Vec::new(),
        )
            .map(|w| w.name)
    }

    fn write_program(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write program");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// A busy worker running `model`, with one task current and one queued; no process.
    fn slot(name: &str, model: &str, current: Uuid, queued: Uuid) -> WorkerSlot {
        WorkerSlot {
            info: WorkerInfo {
                name: name.into(),
                kind: AgentKind::Claude,
                project: "p".into(),
                cwd: "/w".into(),
                model: Some(model.into()),
                effort: None,
                permissions: Permissions::default(),
                hold: true,
                worktree: None,
                branch: None,
                supervisor: HUMAN.into(),
                depth: 1,
                root: HUMAN.into(),
                state: "busy",
                current_task: Some(current),
                queued: 1,
                session: None,
                usage: None,
                context_tokens: None,
            done_when: None,
                mcp_notes: Vec::new(),
                started_at: OffsetDateTime::now_utc(),
                killed: false,
                terminal: false,
                args: Vec::new(),
            },
            commands: mpsc::unbounded_channel().0,
            kill: None,
            ready: true,
            queue: VecDeque::from([queued]),
            walls: HashMap::new(),
            current_wall: None,
            check: None,
            approvals: HashMap::new(),
            lineage: vec![HUMAN.into()],
            choice: ModelChoice::default(),
            mcp_all: false,
            args: Vec::new(),
            ended: None,
            task_tools: Default::default(),
            wrapping: None,
            stopping: false,
            again: None,
            former: None,
            retries: 0,
            steps: steps::StepGuard::default(),
            background_waits: 0,
            calls: HashMap::new(),
            terminal: None,
            pid: None,
        }
    }

    fn at(time: &str) -> OffsetDateTime {
        let format = time::format_description::well_known::Rfc3339;
        OffsetDateTime::parse(time, &format).expect("a time")
    }

    /// A daemon with `limits` whose clock is the returned time, and under the root supervisor
    /// `claude.home.1` a worker whose turn of 1234 tokens ended at `ended`, as its CLI told it.
    fn budgeted(
        home: &std::path::Path,
        limits: &str,
        ended: &str,
    ) -> (Arc<Daemon>, Arc<Mutex<OffsetDateTime>>) {
        let config = format!("[limits]\nsubtree_token_budget = 1000\n{limits}");
        std::fs::write(home.join("config.toml"), config).expect("write config");
        let mut d = daemon(home);
        let time = Arc::new(Mutex::new(at(ended)));
        let read = time.clone();
        let clock: Clock = Box::new(move || *read.lock().expect("clock"));
        Arc::get_mut(&mut d).expect("the only holder").clock = clock;

        let (current, queued) = (Uuid::now_v7(), Uuid::now_v7());
        let mut worker = slot("claude.p.w1", "m", current, queued);
        worker.info.root = "claude.home.1".into();
        d.workers().insert("claude.p.w1".into(), worker);
        let task = fleetos_store::Task {
            id: current,
            worker: "claude.p.w1".into(),
            supervisor: HUMAN.into(),
            prompt: "p".into(),
            approvals: "supervisor".into(),
            policy: None,
            hold: None,
            state: "running".into(),
            result: None,
            usage: None,
            check: None,
            handoff: None,
            handed_from: None,
            allow: Default::default(),
            done_when: None,
            expects: None,
            shape: None,
            max_steps: None,
            result_json: None,
            owner: Default::default(),
            created_at: at(ended),
            updated_at: at(ended),
        };
        d.insert_task(&task, "claude.home.1").expect("insert task");
        let usage = Usage {
            input_tokens: 1000,
            output_tokens: 200,
            cached_tokens: 34,
            cost_usd: None,
        };
        let ended = Event::TurnEnded {
            outcome: Outcome::Done,
            text: "done".into(),
            usage: Some(usage),
        };
        d.clone().on_worker_event("claude.p.w1", ended);
        (d, time)
    }

    #[test]
    fn a_failed_turn_is_classed_by_the_cli_s_own_error_lines() {
        use Failure::*;
        for transient in [
            "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}",
            "API Error: Request timed out.",
            "API Error: Connection error.",
            "API Error: 500 Internal server error",
        ] {
            assert_eq!(classify_failure(transient), Transient, "{transient}");
        }
        assert_eq!(
            classify_failure("You've hit your 5-hour limit · resets 11pm (Asia/Jakarta) · out of usage credits"),
            UsageLimit { resets: Some("11pm (Asia/Jakarta)".into()) }
        );
        assert_eq!(
            classify_failure("Claude AI usage limit reached"),
            UsageLimit { resets: None }
        );
        // The work failing, or a worker's own words about errors, is no passing failure.
        for other in [
            "check failed: 1 test failed",
            "The test timed out against the dev server.",
            "API Error: 400 invalid_request_error: prompt is too long",
            "",
        ] {
            assert_eq!(classify_failure(other), Other, "{other}");
        }
    }

    #[test]
    fn a_daily_budget_counts_from_local_midnight_and_says_when_it_resets() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let (d, time) = budgeted(home.path(), "", "2026-11-30T21:00:00+07:00");
        let set = |to: &str| *time.lock().expect("clock") = at(to);
        let root = "claude.home.1";
        let used = |d: &Daemon| d.limits().expect("limits")["subtree_tokens"][root].clone();

        set("2026-11-30T21:30:00+07:00");
        let refusal = d.check_budget(root).expect_err("over the budget");
        assert_eq!(refusal.reason(), Some("budget_exceeded"));
        assert_eq!(
            refusal.message,
            "budget_exceeded: the workers under claude.home.1 have used 1234 tokens today, \
             over the subtree_token_budget of 1000 a day; it resets at local midnight, in 2 h \
             30 min"
        );
        let limits = d.limits().expect("limits");
        assert_eq!(limits["budget_window"], json!("day"));
        assert_eq!(limits["budget_resets_at"], json!("2026-12-01T00:00:00+07:00"));
        assert_eq!(used(&d), json!(1234));
        // Another root's day is empty.
        d.check_budget(HUMAN).expect("another root");

        // The last second of the day is still the day; midnight starts a new one.
        set("2026-11-30T23:59:59+07:00");
        let refusal = d.check_budget(root).expect_err("still today");
        assert!(refusal.message.ends_with("in 0 h 0 min"), "{}", refusal.message);
        set("2026-12-01T00:00:00+07:00");
        d.check_budget(root).expect("a new day");
        assert_eq!(used(&d), json!(0));
        let limits = d.limits().expect("limits");
        assert_eq!(limits["budget_resets_at"], json!("2026-12-02T00:00:00+07:00"));

        // The midnight is the clock's zone's: the same moment is still the turn's day in UTC.
        set("2026-11-30T17:00:00Z");
        d.check_budget(root).expect_err("the same day in UTC");
        set("2026-12-01T00:00:00Z");
        d.check_budget(root).expect("the next day in UTC");
    }

    #[test]
    fn a_total_budget_never_resets() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let limits = "budget_window = \"total\"\n";
        let (d, time) = budgeted(home.path(), limits, "2026-11-30T21:00:00+07:00");
        *time.lock().expect("clock") = at("2027-03-01T08:00:00+07:00");
        let refusal = d.check_budget("claude.home.1").expect_err("over for good");
        assert_eq!(
            refusal.message,
            "budget_exceeded: the workers under claude.home.1 have used 1234 tokens, over the \
             subtree_token_budget of 1000; it does not reset (budget_window = \"total\")"
        );
        let limits = d.limits().expect("limits");
        assert_eq!(limits["budget_window"], json!("total"));
        assert_eq!(limits["budget_resets_at"], json!(null));
        assert_eq!(limits["subtree_tokens"]["claude.home.1"], json!(1234));
    }

    #[test]
    fn an_exiting_workers_last_events_keep_its_model_when_its_name_is_taken() {
        // The mesh endpoint needs a runtime to be made in.
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let d = daemon(home.path());
        let name = "claude.p.w1";
        let (current, queued) = (Uuid::now_v7(), Uuid::now_v7());
        let add = |model: &str, current, queued| {
            let worker = slot(name, model, current, queued);
            d.workers().insert(name.into(), worker);
        };
        add("old-model", current, queued);
        let exiting = d.mark_exited(name);
        assert_eq!(d.workers()[name].info.state, "exited");
        // Another worker under the name before the old one's end is recorded. No spawn does
        // this while the name is reserved; the events must not depend on that.
        add("new-model", Uuid::now_v7(), Uuid::now_v7());
        d.record_exit(name, exiting, Some(3), "boom");
        d.event(None, name, "ready", json!({}));

        let kinds = ["turn_ended", "exited", "ready"].map(String::from);
        let recorded: Vec<(String, Option<Uuid>, Option<String>)> = d
            .store()
            .all_events(Some(0), None, &kinds, 10)
            .expect("events")
            .into_iter()
            .map(|e| (e.kind, e.task, e.model))
            .collect();
        let of = |kind: &str, task, model: &str| (kind.to_owned(), task, Some(model.to_owned()));
        assert_eq!(
            recorded,
            [
                of("turn_ended", Some(current), "old-model"),
                of("turn_ended", Some(queued), "old-model"),
                of("exited", None, "old-model"),
                // A lookup by name would have given the old events this one.
                of("ready", None, "new-model"),
            ]
        );
        // The new worker is untouched by the old one's end.
        let new = &d.workers()[name];
        assert_eq!((new.info.state, new.queue.len()), ("busy", 1));
    }

    #[test]
    fn an_exiting_workers_name_is_reserved_until_its_end_is_recorded() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        // `true` stands in for the claude CLI.
        let (d, cwd) = spawning_daemon(home.path(), "true");
        let spawn = |model: &str, supervisor: &str| {
            spawn_in(&d, &cwd, model, supervisor, false).expect("spawn")
        };

        let old = spawn("old-model", "claude.old.1");
        assert_eq!(old, "claude.p.w1");
        let exiting = d.mark_exited(&old);
        // In the gap the name is not to be had, and nothing waits for it.
        let during = spawn("during-model", "claude.during.1");
        assert_eq!(during, "claude.p.w2");
        d.record_exit(&old, exiting, Some(3), "boom");

        // The notice went to the old worker's supervisor and to nobody else.
        let mail = d.store().log(None, 100).expect("mail");
        let notices: Vec<(&str, bool)> = mail
            .iter()
            .map(|m| {
                let text = m.envelope.body.text.as_str();
                let exited = text.starts_with("worker claude.p.w1: exited\n");
                (m.to_endpoint.as_str(), exited)
            })
            .collect();
        assert_eq!(notices, [("claude.old.1", true)]);
        // The row marked exited is the old worker's.
        let rows = || -> Vec<(String, Option<String>, bool)> {
            d.store()
                .workers()
                .expect("rows")
                .into_iter()
                .map(|w| (w.name, w.model, w.exited))
                .collect()
        };
        let row = |name: &str, model: &str, exited| (name.to_owned(), Some(model.into()), exited);
        assert_eq!(
            rows(),
            [
                row("claude.p.w1", "old-model", true),
                row("claude.p.w2", "during-model", false),
            ]
        );

        // Recorded, the name can be had again.
        assert_eq!(spawn("after-model", "claude.after.1"), "claude.p.w1");
        assert_eq!(
            rows(),
            [
                row("claude.p.w1", "after-model", false),
                row("claude.p.w2", "during-model", false),
            ]
        );
    }

    #[test]
    fn spawns_whose_launches_overlap_get_different_names() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let (d, cwd) = spawning_daemon(home.path(), "true");
        // git runs this in a new worktree. In w1's it says so, then holds that spawn between
        // choosing its name and launching until the test lets it go.
        let (reached, go) = (home.path().join("reached"), home.path().join("go"));
        let hook = format!(
            "#!/bin/sh\ncase \"$PWD\" in */claude.p.w1)\n  : > '{}'\n  n=0\n  \
             while [ ! -e '{}' ]; do n=$((n+1)); [ $n -gt 1200 ] && exit 1; sleep 0.05; done\n\
             esac\n",
            reached.display(),
            go.display(),
        );
        write_program(&std::path::Path::new(&cwd).join(".git/hooks/post-checkout"), &hook);

        let (first, second, third) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let _inside = runtime.handle().enter();
                spawn_in(&d, &cwd, "m1", HUMAN, true)
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !reached.exists() {
                assert!(std::time::Instant::now() < deadline, "the hook never ran");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(d.workers().is_empty(), "the first spawn has no worker yet");
            let second = spawn_in(&d, &cwd, "m2", HUMAN, false);
            let third = spawn_in(&d, &cwd, "m3", HUMAN, true);
            std::fs::write(&go, "").expect("let the first spawn go on");
            (first.join().expect("first spawn"), second, third)
        });
        assert_eq!(
            [first, second, third].map(|name| name.expect("spawn")),
            ["claude.p.w1", "claude.p.w2", "claude.p.w3"]
        );
        // Each name is its slot's now.
        assert!(d.workers().reserved.is_empty());
        assert_eq!(d.workers().len(), 3);
    }

    #[test]
    fn a_spawn_under_way_holds_its_place_under_the_limits() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let (d, cwd) = spawning_daemon(home.path(), "true");
        d.live.edit(|l| l.limits.max_workers = 1);
        // The first spawn is held in its worktree's hook: it has a name and no worker yet.
        let (reached, go) = (home.path().join("reached"), home.path().join("go"));
        let hook = format!(
            "#!/bin/sh\n: > '{}'\nn=0\nwhile [ ! -e '{}' ]; do n=$((n+1)); \
             [ $n -gt 1200 ] && exit 1; sleep 0.05; done\n",
            reached.display(),
            go.display(),
        );
        write_program(&std::path::Path::new(&cwd).join(".git/hooks/post-checkout"), &hook);

        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let _inside = runtime.handle().enter();
                spawn_in(&d, &cwd, "m1", HUMAN, true)
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !reached.exists() {
                assert!(std::time::Instant::now() < deadline, "the hook never ran");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(d.workers().is_empty(), "the first spawn has no worker yet");
            let second = spawn_in(&d, &cwd, "m2", "claude.other.1", true);
            std::fs::write(&go, "").expect("let the first spawn go on");
            (first.join().expect("first spawn"), second)
        });
        assert_eq!(first.expect("the first has the place"), "claude.p.w1");
        let refusal = second.expect_err("no place is left");
        assert_eq!(refusal.reason(), Some("machine_limit"), "{refusal:?}");
        assert!(d.workers().reserved.is_empty());
        assert_eq!(d.workers().len(), 1);
        assert!(!std::path::Path::new(&cwd).join(".fleetos/worktrees/claude.p.w2").exists());
    }

    #[test]
    fn a_spawn_that_fails_at_any_step_frees_its_name() {
        let runtime = idle_runtime();
        let _inside = runtime.enter();
        let home = tempfile::tempdir().expect("tempdir");
        let cli = home.path().join("claude-cli");
        let (d, cwd) = spawning_daemon(home.path(), &cli.display().to_string());
        // A store on disk, so that a second connection can make it refuse a row.
        let db = home.path().join("fleetos.db");
        *d.store() = Store::open(&db).expect("store");
        let worktrees = std::path::Path::new(&cwd).join(".fleetos/worktrees");
        let branch_exists = || {
            let root = std::path::Path::new(&cwd);
            root.join(".git/refs/heads/fleetos/claude.p.w1").exists()
        };
        let nothing_left = |after: &str| {
            assert!(d.workers().reserved.is_empty(), "{after}");
            assert!(d.workers().is_empty(), "{after}");
            assert!(d.store().workers().expect("rows").is_empty(), "{after}");
            assert!(!worktrees.join("claude.p.w1").exists(), "{after}");
            assert!(!branch_exists(), "{after}");
        };
        let fail = |worktree: bool| {
            spawn_in(&d, &cwd, "m", HUMAN, worktree).expect_err("the spawn must fail")
        };

        // The launch: there is no CLI yet.
        for worktree in [false, true] {
            assert_eq!(fail(worktree).reason(), Some("spawn_failed"));
            nothing_left("spawn_failed");
        }
        write_program(&cli, "#!/bin/sh\n");

        // The worktree: a file is where its parent directory goes.
        std::fs::remove_dir(&worktrees).expect("the empty parent");
        std::fs::write(&worktrees, "").expect("block the parent");
        assert_eq!(fail(true).reason(), Some("worktree_failed"));
        assert!(d.workers().reserved.is_empty(), "worktree_failed");
        std::fs::remove_file(&worktrees).expect("unblock");
        nothing_left("worktree_failed");

        // The worktree again, failing only once git has made it: the repository's hook says no.
        let hook = std::path::Path::new(&cwd).join(".git/hooks/post-checkout");
        write_program(&hook, "#!/bin/sh\nexit 1\n");
        assert_eq!(fail(true).reason(), Some("worktree_failed"));
        nothing_left("a failing hook");
        std::fs::remove_file(&hook).expect("remove the hook");

        // The store.
        let other = rusqlite::Connection::open(&db).expect("second connection");
        other
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON workers
                 BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;",
            )
            .expect("trigger");
        for worktree in [false, true] {
            let error = fail(worktree);
            assert!(error.message.contains("refused by the test"), "{error:?}");
            nothing_left("store error");
        }
        other.execute_batch("DROP TRIGGER refuse").expect("drop");

        // After all of that the first name is still the next one, worktree and all.
        let name = spawn_in(&d, &cwd, "m", HUMAN, true).expect("spawn");
        assert_eq!(name, "claude.p.w1");
        assert!(worktrees.join(&name).exists() && branch_exists());
        assert!(d.workers().reserved.is_empty());
    }

    #[test]
    fn a_row_without_a_lineage_gets_one_from_the_rows_above_it() {
        let row = |name: &str, supervisor: &str, lineage: &[&str]| fleetos_store::Worker {
            name: name.into(),
            kind: AgentKind::Pi,
            project: "p".into(),
            cwd: "/w".into(),
            model: None,
            effort: None,
            permissions: Permissions::default(),
            hold: true,
            terminal: None,
            mcp_all: false,
            args: Vec::new(),
            supervisor: supervisor.into(),
            lineage: lineage.iter().map(|s| s.to_string()).collect(),
            session: None,
            worktree: None,
            branch: None,
            exited: false,
            started_at: OffsetDateTime::now_utc(),
        };
        let rows = [
            row("w1", "boss", &[]),
            row("w2", "w1", &[]),
            row("w3", "w2", &[]),
            row("w4", "kept", &["boss", "gone", "kept"]),
            row("w5", "w4", &[]),
            row("a", "b", &[]),
            row("b", "a", &[]),
        ];
        let of = |i: usize| stored_lineage(&rows[i], &rows);
        assert_eq!(of(2), ["boss", "w1", "w2"]);
        assert_eq!(of(4), ["boss", "gone", "kept", "w4"]);
        // A circle ends.
        assert_eq!(of(5), ["b"]);
    }

    #[test]
    fn a_long_final_text_is_cut_in_the_mail_with_a_pointer_to_the_task() {
        let id = Uuid::now_v7();
        let text = "x".repeat(6000);
        let data = json!({ "outcome": "done", "text": text });
        let mail = super::mail_text(Some(id), "claude.p.w1", "turn_ended", &data).expect("mail");
        assert_eq!(mail.chars().count(), 2000);
        let head = format!("task {id} on claude.p.w1: done\n");
        assert!(mail.starts_with(&head), "{mail}");
        let kept = mail.matches('x').count();
        let note = format!("\n(cut, {} more characters: fleetos_result {id})", 6000 - kept);
        assert!(mail.ends_with(&note), "{mail}");
        assert_eq!(mail.chars().count(), head.chars().count() + kept + note.chars().count());

        // A short one is the mail it always was.
        let data = json!({ "outcome": "done", "text": "all green" });
        let mail = super::mail_text(Some(id), "claude.p.w1", "turn_ended", &data).expect("mail");
        assert_eq!(mail, format!("{head}all green"));
    }

    #[test]
    fn a_long_request_is_cut_in_the_mail_but_never_its_request_id_or_hold_reason() {
        let id = Uuid::now_v7();
        let data = json!({ "tool": "Bash", "detail": "#".repeat(9000), "request_id": "req-77",
            "approvals": "supervisor", "held_by_policy": "matched hold rule: git push" });
        let mail = super::mail_text(Some(id), "w", "approval_needed", &data).expect("mail");
        assert!(mail.chars().count() <= 2000, "{}", mail.chars().count());
        let tail = "\nrequest_id: req-77\nheld by the worktree policy: matched hold rule: git push\n\
                    Answer with fleetos_approve: request_id req-77, allow true or false.";
        assert!(mail.ends_with(tail), "{mail}");
        let kept = mail.matches('#').count();
        let note = format!("\n(cut, {} more characters: fleetos_watch {id})\nrequest_id", 9000 - kept);
        assert!(mail.contains(&note), "{mail}");
    }

    #[test]
    fn held_approval_mail_says_why_the_policy_held_it() {
        let data = serde_json::json!({ "request_id": "r1", "tool": "Bash", "detail": "git push",
            "approvals": "supervisor", "held_by_policy": "matched hold rule: git push" });
        let text = super::mail_text(None, "w", "approval_needed", &data).expect("mail");
        assert!(text.contains("held by the worktree policy: matched hold rule: git push"), "{text}");
        let data = serde_json::json!({ "request_id": "r1", "tool": "Bash", "detail": "x",
            "approvals": "supervisor" });
        let text = super::mail_text(None, "w", "approval_needed", &data).expect("mail");
        assert!(!text.contains("worktree policy"), "{text}");
    }

    #[test]
    fn a_worker_in_a_fleetos_worktree_is_named_after_the_repo() {
        assert_eq!(super::project_of("/w/e2e/.fleetos/worktrees/pi.e2e.w1"), "e2e");
        assert_eq!(super::project_of("/w/e2e"), "e2e");
    }

    fn task_with(policy: Option<&str>, hold: Option<bool>) -> fleetos_store::Task {
        let now = OffsetDateTime::now_utc();
        fleetos_store::Task {
            id: Uuid::now_v7(),
            worker: "w".into(),
            supervisor: HUMAN.into(),
            prompt: "p".into(),
            approvals: "supervisor".into(),
            policy: policy.map(str::to_owned),
            hold,
            state: "queued".into(),
            result: None,
            usage: None,
            check: None,
            handoff: None,
            handed_from: None,
            allow: Default::default(),
            done_when: None,
            expects: None,
            shape: None,
            max_steps: None,
            result_json: None,
            owner: Default::default(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn effective_mode_takes_the_task_over_the_worker() {
        use super::{Mode, Permissions, effective_mode};
        let worker = Mode { permissions: Permissions::Auto, hold: false };
        assert_eq!(effective_mode(worker, None), worker);
        let plain = task_with(None, None);
        assert_eq!(effective_mode(worker, Some(&plain)), worker);
        let policy = task_with(Some("worktree"), None);
        let got = effective_mode(worker, Some(&policy));
        assert_eq!((got.permissions, got.hold), (Permissions::Worktree, false));
        let hold = task_with(None, Some(true));
        let got = effective_mode(worker, Some(&hold));
        assert_eq!((got.permissions, got.hold), (Permissions::Auto, true));
    }

    // spec: gh-read-only.AC-004
    #[test]
    fn auto_with_hold_on_lets_the_read_only_gh_commands_through() {
        use super::{Mode, Permissions, Verdict, approval_verdict};
        let hold = policy::compile_hold(&crate::config::default_hold_rules()).expect("defaults");
        let auto = |cmd: &str| {
            approval_verdict(
                Mode { permissions: Permissions::Auto, hold: true },
                std::path::Path::new("/w"),
                "Bash",
                &serde_json::json!({ "command": cmd }).to_string(),
                &hold,
                &[],
                policy::Extra::default(),
            )
        };
        for cmd in [
            "gh run view 1",
            "gh run list --limit 1",
            "gh run watch 1 --exit-status",
            "gh release view v1",
            "gh release list",
            "gh run view 1 --json status -q .status | tail -5",
            "gh run view 1 > out.txt",
        ] {
            assert_eq!(auto(cmd), Verdict::Allow("auto".into()), "{cmd}");
        }
        for cmd in ["gh pr create", "gh run view 1; gh pr create", "gh run view 1 --web"] {
            let asked = matches!(auto(cmd), Verdict::Ask(Some(why)) if why.contains("builtin:gh"));
            assert!(asked, "{cmd}");
        }
    }

    #[test]
    fn auto_allows_all_but_what_is_held() {
        use super::{Mode, Permissions, Verdict, approval_verdict};
        let hold = policy::compile_hold(&["\\bgit\\s+push\\b".to_owned()]).expect("rules");
        let allow_tools = vec!["mcp__x__tool".to_owned()];
        let decide = |permissions: Permissions, hold_on: bool, tool: &str, detail: &str| {
            approval_verdict(
                Mode { permissions, hold: hold_on },
                std::path::Path::new("/w"),
                tool,
                detail,
                &hold,
                &allow_tools,
                policy::Extra::default(),
            )
        };
        let auto = |hold_on: bool, tool: &str, detail: &str| {
            decide(Permissions::Auto, hold_on, tool, detail)
        };
        let push = serde_json::json!({ "command": "git push origin x" }).to_string();
        let build = serde_json::json!({ "command": "cargo build" }).to_string();
        assert_eq!(auto(true, "Bash", &build), Verdict::Allow("auto".into()));
        assert!(matches!(auto(true, "Bash", &push), Verdict::Ask(Some(why)) if why.contains("git")));
        assert_eq!(auto(false, "Bash", &push), Verdict::Allow("auto".into()));
        // A hold rule wins over `[policy] allow_tools`.
        let bash_allowed = approval_verdict(
            Mode { permissions: Permissions::Auto, hold: true },
            std::path::Path::new("/w"),
            "Bash",
            &push,
            &hold,
            &["Bash".to_owned()],
            policy::Extra::default(),
        );
        assert!(matches!(bash_allowed, Verdict::Ask(Some(_))), "{bash_allowed:?}");
        assert_eq!(auto(true, "mcp__x__tool", &build), Verdict::Allow("allowed_tool".into()));
        let home = std::env::var("HOME").unwrap_or_default();
        let fleetos = serde_json::json!({ "command": format!("echo x > {home}/.fleetos/config.toml") })
            .to_string();
        if !home.is_empty() {
            assert!(matches!(auto(true, "Bash", &fleetos), Verdict::Ask(Some(_))));
        }
        assert_eq!(decide(Permissions::Ask, true, "Bash", &build), Verdict::Ask(None));
    }
}
