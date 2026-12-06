//! What `fleetos top` knows and where the user is in it: the daemon's answers, the history built
//! from its events, the supervision tree with its rollups, and keys as state changes. No IO.

use std::collections::{HashMap, HashSet, VecDeque};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;

use super::layout;
use super::request::{self, Refusal, Seen, Sight};
use crate::events;

/// How far back the timeline reaches.
pub const WINDOW_MS: i64 = 30 * 60 * 1000;

/// How many turns the usage sparkline shows.
const TURNS: usize = 8;

/// Events kept for the detail card, of a task and of a worker.
const LOG: usize = 100;

/// Events kept per worker for the focused activity card.
const ACTIVITY: usize = 50;

/// How long a request that just appeared on the approval card ignores `a`, `d` and `n`, so a key
/// aimed at what was there before cannot answer it.
const SWAP_GUARD_MS: i64 = 500;

/// How long the result of an action stays on the last line.
const NOTICE_MS: i64 = 6000;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

impl Usage {
    /// Every token, the cached ones too.
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cached_tokens
    }
}

/// One worker of the `status` answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkerRow {
    pub name: String,
    pub project: String,
    pub model: Option<String>,
    pub cwd: String,
    pub branch: Option<String>,
    pub supervisor: String,
    /// 1 under a supervisor that is no worker; 0 from a daemon older than the field.
    #[serde(default)]
    pub depth: usize,
    /// The supervisor at the top of its chain, whose subtree the token budget is of.
    #[serde(default)]
    pub root: String,
    pub state: String,
    /// Stopped by `fleetos_kill`: never shown. A daemon older than the field says nothing.
    #[serde(default)]
    pub killed: bool,
    pub current_task: Option<String>,
    pub usage: Option<Usage>,
    /// The tokens its last model call read; a daemon older than the field sends none.
    #[serde(default)]
    pub context_tokens: Option<u64>,
    pub started_at: String,
}

impl WorkerRow {
    pub fn tokens(&self) -> u64 {
        self.usage.as_ref().map_or(0, Usage::total)
    }
}

/// The `limits` answer: what the daemon enforces on workers.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LimitsRow {
    pub max_depth: usize,
    pub max_workers_per_supervisor: usize,
    pub max_workers: usize,
    pub subtree_token_budget: Option<u64>,
    /// `day` when the budget is of the tokens since local midnight. A daemon from before the
    /// daily budget says nothing, and counts all of them.
    #[serde(default)]
    pub budget_window: Option<String>,
    /// With a budget, root supervisor -> the tokens its subtree has used in that window.
    #[serde(default)]
    pub subtree_tokens: HashMap<String, u64>,
}

/// One endpoint of the `peers` answer: enough to name a supervisor's model.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PeerRow {
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
}

/// One task of the `tasks` answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TaskRow {
    pub id: String,
    pub worker: String,
    pub prompt: String,
    pub state: String,
    pub handed_from: Option<String>,
    /// The done check's command.
    pub check: Option<String>,
    pub created_at: String,
    /// When the task last changed; an older daemon does not send it.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// The worker's git remote, the branch, the pull request and the role: each absent when unset.
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub pr: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

impl TaskRow {
    /// Whether the task is over.
    pub fn finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "cancelled" | "failed")
    }

    /// When the task last changed, as Unix milliseconds.
    pub fn changed_ms(&self) -> Option<i64> {
        self.updated_at
            .as_deref()
            .and_then(millis)
            .or_else(|| millis(&self.created_at))
    }
}

/// One open request of the `approvals` answer, oldest first.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApprovalRow {
    pub request_id: String,
    pub worker: String,
    pub tool: String,
    pub detail: String,
    /// All of the request; an older daemon does not send it.
    pub full: Option<String>,
}

/// One open ask of the `asks` answer, newest first: any agent's, workers' or not.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AskRow {
    pub id: String,
    pub from: String,
    pub to: String,
    pub state: String,
    /// The first line of the ask.
    #[serde(default)]
    pub text: String,
    /// Unix seconds.
    pub created_at: i64,
    pub progress: Option<String>,
    /// What the woken turn answering it is doing.
    pub answering: Option<Answering>,
}

/// `answering` of an ask: how long its turn has run, how long since its last event, and its
/// last tool call.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Answering {
    pub for_s: u64,
    pub quiet_s: Option<u64>,
    pub doing: Option<String>,
}

/// One event of the `events` or `watch` answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FeedEvent {
    pub seq: i64,
    pub task: Option<String>,
    pub worker: String,
    pub kind: String,
    #[serde(default)]
    pub data: Value,
    /// The model the worker ran when this happened.
    pub model: Option<String>,
    pub at: String,
}

/// An RFC 3339 time as Unix milliseconds.
pub fn millis(at: &str) -> Option<i64> {
    let at = OffsetDateTime::parse(at, &Rfc3339).ok()?;
    i64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// What a worker was doing, in the order the timeline prefers them when one cell covers several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Not spawned yet, or exited.
    Gone,
    Idle,
    /// Busy or running its done check.
    Busy,
    /// Waiting on an approval.
    Waiting,
}

/// What the events so far say about one worker.
#[derive(Debug, Default)]
pub struct History {
    /// `started_at` of the worker process the rest is about; a name can be used again.
    incarnation: String,
    /// Each change of phase with its time, oldest first.
    pub segments: Vec<(i64, Phase)>,
    current: Option<String>,
    open: HashSet<String>,
    /// When the current task started.
    pub task_started: Option<i64>,
    /// When the current task's done check began.
    check_started: Option<i64>,
    /// Tokens of the latest turns, oldest first.
    pub turns: VecDeque<u64>,
    /// The latest done check: its task, and its result once it has ended.
    pub check: Option<(String, Option<Value>)>,
    /// Events that belong to the worker and to no task.
    pub log: VecDeque<FeedEvent>,
}

impl History {
    fn enter(&mut self, at: i64, phase: Phase) {
        if self.segments.last().map(|(_, p)| *p) != Some(phase) {
            self.segments.push((at, phase));
        }
    }

    pub fn apply(&mut self, event: &FeedEvent) {
        let at = millis(&event.at).unwrap_or(0);
        let data = &event.data;
        if event.task.is_none() {
            if event.kind == "spawned" {
                let started = data["started_at"].as_str().unwrap_or("");
                // A daemon restart spawns the same worker again; a new worker starts afresh.
                if started != self.incarnation {
                    self.incarnation = started.to_owned();
                    self.turns.clear();
                    self.log.clear();
                    self.check = None;
                }
            }
            self.log.push_back(event.clone());
            if self.log.len() > LOG {
                self.log.pop_front();
            }
        }
        match event.kind.as_str() {
            "spawned" => {
                self.current = None;
                self.task_started = None;
                self.open.clear();
                self.enter(at, Phase::Idle);
            }
            "started" => {
                self.current = event.task.clone();
                self.task_started = Some(at);
                self.check_started = None;
                self.open.clear();
                self.enter(at, Phase::Busy);
            }
            "check" => {
                self.check = event.task.clone().map(|t| (t, Some(data.clone())));
            }
            "checking" => {
                self.check = event.task.clone().map(|t| (t, None));
                self.check_started = Some(at);
                self.open.clear();
                self.enter(at, Phase::Busy);
            }
            "approval_needed" => {
                let id = data["request_id"].as_str().unwrap_or("");
                self.open.insert(id.to_owned());
                self.enter(at, Phase::Waiting);
            }
            "approval_answered" => {
                self.open.remove(data["request_id"].as_str().unwrap_or(""));
                if self.open.is_empty() {
                    self.enter(at, Phase::Busy);
                }
            }
            "turn_ended" => {
                if let Ok(usage) = Usage::deserialize(&data["usage"]) {
                    self.turns.push_back(usage.total());
                    if self.turns.len() > TURNS {
                        self.turns.pop_front();
                    }
                }
                // Cancelling a task that is only queued ends it while another one runs.
                if event.task == self.current {
                    self.current = None;
                    self.task_started = None;
                    self.open.clear();
                    self.enter(at, Phase::Idle);
                }
            }
            "exited" => {
                self.current = None;
                self.task_started = None;
                self.open.clear();
                self.enter(at, Phase::Gone);
            }
            _ => {}
        }
    }

    /// Drop changes the timeline can no longer show, keeping the one in force at `from`.
    fn prune(&mut self, from: i64) {
        let old = self
            .segments
            .iter()
            .take_while(|(at, _)| *at <= from)
            .count();
        self.segments.drain(..old.saturating_sub(1));
    }
}

/// A node of the supervision tree: a worker, or a supervisor that is not one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeId {
    Supervisor(String),
    Worker(String),
}

impl NodeId {
    pub fn name(&self) -> &str {
        match self {
            NodeId::Supervisor(name) | NodeId::Worker(name) => name,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub id: NodeId,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

/// What focus mode draws: the focused supervisor, its workers under it, and the agents they
/// asked that are none of them, each under whoever asked it.
#[derive(Debug, Clone, Default)]
pub struct FocusTree {
    pub tree: Tree,
    /// The nodes that are asked agents, not workers.
    pub asked: HashSet<usize>,
}

/// Who supervises whom. Siblings are in the order they were spawned.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
    pub roots: Vec<usize>,
}

/// The workers `top` shows: none that was killed, and an exited one only with `exited`, or
/// while a worker under it is live, so that one keeps its place in the tree.
fn visible(workers: &[WorkerRow], exited: bool) -> Vec<WorkerRow> {
    let mut keep: HashSet<&str> = HashSet::new();
    for w in workers.iter().filter(|w| !w.killed) {
        if !exited && w.state == "exited" {
            continue;
        }
        let mut at = Some(w);
        while let Some(w) = at.filter(|w| !w.killed && keep.insert(w.name.as_str())) {
            at = workers.iter().find(|up| up.name == w.supervisor);
        }
    }
    workers
        .iter()
        .filter(|w| keep.contains(w.name.as_str()))
        .cloned()
        .collect()
}

impl Tree {
    pub fn build(workers: &[WorkerRow]) -> Tree {
        let mut order: Vec<&WorkerRow> = workers.iter().collect();
        order.sort_by_key(|w| (millis(&w.started_at), w.name.clone()));
        // Worker -> the worker above it, when its supervisor is one.
        let mut above: HashMap<&str, &str> = order
            .iter()
            .filter(|w| order.iter().any(|o| o.name == w.supervisor))
            .map(|w| (w.name.as_str(), w.supervisor.as_str()))
            .collect();
        // A name used again can close a loop (a supervises b, b spawned the new a). The oldest
        // worker of a loop goes under its supervisor's name as a root instead.
        for w in &order {
            let mut seen = HashSet::new();
            let mut at = w.name.as_str();
            while let Some(up) = above.get(at) {
                if *up == w.name {
                    above.remove(w.name.as_str());
                    break;
                }
                if !seen.insert(*up) {
                    break;
                }
                at = up;
            }
        }
        let mut tree = Tree::default();
        let mut index: HashMap<NodeId, usize> = HashMap::new();
        for w in &order {
            let id = NodeId::Worker(w.name.clone());
            index.insert(id.clone(), tree.nodes.len());
            tree.nodes.push(Node {
                id,
                parent: None,
                children: Vec::new(),
            });
        }
        for (at, w) in order.iter().enumerate() {
            let up = match above.get(w.name.as_str()) {
                Some(up) => NodeId::Worker((*up).to_owned()),
                None => NodeId::Supervisor(w.supervisor.clone()),
            };
            let parent = *index.entry(up.clone()).or_insert_with(|| {
                tree.roots.push(tree.nodes.len());
                tree.nodes.push(Node {
                    id: up,
                    parent: None,
                    children: Vec::new(),
                });
                tree.nodes.len() - 1
            });
            tree.nodes[parent].children.push(at);
            tree.nodes[at].parent = Some(parent);
        }
        tree
    }

    pub fn find(&self, id: &NodeId) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == *id)
    }

    /// Every node under `at`, parents before their children.
    pub fn descendants(&self, at: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut stack: Vec<usize> = self.nodes[at].children.iter().rev().copied().collect();
        while let Some(next) = stack.pop() {
            out.push(next);
            stack.extend(self.nodes[next].children.iter().rev());
        }
        out
    }

    /// Every node, parents before their children.
    pub fn all(&self) -> Vec<usize> {
        self.roots
            .iter()
            .flat_map(|r| std::iter::once(*r).chain(self.descendants(*r)))
            .collect()
    }
}

/// What a branch adds up to, shown when it is collapsed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rollup {
    /// Workers under the node.
    pub workers: usize,
    /// How many of those wait on an approval.
    pub waiting: usize,
    /// Tokens of the node and of everything under it.
    pub tokens: u64,
}

impl Rollup {
    pub fn summary(&self) -> String {
        let plural = if self.workers == 1 { "" } else { "s" };
        let waiting = match self.waiting {
            0 => String::new(),
            n => format!(", {n} waiting"),
        };
        format!(
            "{} worker{plural}{waiting} · {} tokens",
            self.workers,
            layout::tokens(self.tokens)
        )
    }
}

/// A worker's state as one glyph and one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Starting,
    Busy,
    Checking,
    Waiting,
    Done,
    Idle,
    Exited,
}

impl Shown {
    pub fn glyph(self) -> &'static str {
        match self {
            Shown::Busy => "●",
            Shown::Checking => "◐",
            Shown::Waiting => "⏸",
            Shown::Done => "✓",
            Shown::Starting | Shown::Idle | Shown::Exited => "○",
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Shown::Starting => "starting",
            Shown::Busy => "busy",
            Shown::Checking => "checking",
            Shown::Waiting => "waiting on you",
            Shown::Done => "done",
            Shown::Idle => "idle",
            Shown::Exited => "exited",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum View {
    Tree,
    Graph,
    Timeline,
    /// The `stats` report of the last hour.
    Stats,
    /// Every open ask, between any agents.
    Asks,
    /// The tasks as a table: who works where, on which pull request.
    Board,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Typing why a request is denied.
    Note {
        request_id: String,
        worker: String,
        text: String,
    },
    /// y or n before a cancel.
    ConfirmCancel {
        task: String,
        worker: String,
    },
    /// Typing who takes over.
    Handover {
        task: String,
        worker: String,
        text: String,
    },
    /// Typing a message for a worker's running task.
    Steer {
        task: String,
        worker: String,
        text: String,
    },
}

/// What a key asks the outside world to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    Approve {
        request_id: String,
        allow: bool,
        note: Option<String>,
    },
    Cancel {
        task: String,
    },
    Handover {
        task: String,
        to: String,
    },
    Steer {
        task: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Online,
    /// No daemon answers; the reason.
    Offline(String),
}

/// What one poll of the daemon brought.
#[derive(Debug, Default)]
pub struct Update {
    pub workers: Vec<WorkerRow>,
    /// `None` from a daemon older than `limits`.
    pub limits: Option<LimitsRow>,
    pub peers: Vec<PeerRow>,
    pub approvals: Vec<ApprovalRow>,
    /// `None` when nothing happened that could change a task.
    pub tasks: Option<Vec<TaskRow>>,
    /// New events of all workers.
    pub events: Vec<FeedEvent>,
    /// Tool calls of the focused workers.
    pub tools: Vec<FeedEvent>,
    /// New events of the watched task: its id, whether they start over, and the events.
    pub watched: Option<(String, bool, Vec<FeedEvent>)>,
    /// The `stats` report of the last hour, when the stats view asked for it and the daemon
    /// has it.
    pub stats: Option<serde_json::Value>,
    /// Every open ask; empty from a daemon older than `asks`.
    pub asks: Vec<AskRow>,
}

pub struct App {
    pub host: String,
    /// Offset of local time, read while the process still had one thread.
    pub zone: UtcOffset,
    pub link: Link,
    pub workers: Vec<WorkerRow>,
    pub limits: Option<LimitsRow>,
    /// Endpoint name -> the model its hooks last reported.
    pub peer_models: HashMap<String, String>,
    pub approvals: Vec<ApprovalRow>,
    pub tasks: Vec<TaskRow>,
    pub tree: Tree,
    pub history: HashMap<String, History>,
    /// Worker -> its latest feed events and, once focused, tool calls, by `seq`.
    activity: HashMap<String, VecDeque<FeedEvent>>,
    /// Request id -> why the worktree policy held it.
    pub held: HashMap<String, String>,
    /// The task whose events were read last, and those events.
    watched: Option<(String, VecDeque<FeedEvent>)>,
    pub view: View,
    /// The `stats` report last read, for the stats view.
    pub stats: Option<serde_json::Value>,
    pub asks: Vec<AskRow>,
    /// The ask selected in the asks view, by id.
    pub ask_selected: Option<String>,
    pub selected: Option<NodeId>,
    pub collapsed: HashSet<NodeId>,
    /// What is folded in focus mode, apart from the views': a branch folded there shows whole
    /// when focused.
    pub focus_collapsed: HashSet<NodeId>,
    pub detail_open: bool,
    /// Whether the views show exited workers too.
    pub show_exited: bool,
    /// The supervisor whose workers are all that shows.
    pub focus: Option<String>,
    /// A name to focus once the workers are read (`--focus`).
    pub wanted_focus: Option<String>,
    pub mode: Mode,
    /// What the last frame showed of each request's command or path.
    pub seen: Seen,
    /// The request whose whole text fills the screen.
    pub reading: Option<String>,
    /// The agent whose live view fills the screen, and how many rows it is scrolled up from
    /// its latest.
    pub inside: Option<NodeId>,
    pub inside_scroll: usize,
    /// What the last action came to, whether it failed, and when.
    notice: Option<(String, bool, i64)>,
    /// A shorter way to say the notice.
    notice_short: Option<&'static str>,
    /// When a poll last put another request on the approval card.
    swapped_at: Option<i64>,
}

impl App {
    pub fn new(host: String, zone: UtcOffset) -> App {
        App {
            host,
            zone,
            link: Link::Connecting,
            workers: Vec::new(),
            limits: None,
            peer_models: HashMap::new(),
            approvals: Vec::new(),
            tasks: Vec::new(),
            tree: Tree::default(),
            history: HashMap::new(),
            activity: HashMap::new(),
            held: HashMap::new(),
            watched: None,
            view: View::Tree,
            stats: None,
            asks: Vec::new(),
            ask_selected: None,
            selected: None,
            collapsed: HashSet::new(),
            focus_collapsed: HashSet::new(),
            detail_open: true,
            show_exited: false,
            focus: None,
            wanted_focus: None,
            mode: Mode::Normal,
            seen: Seen::new(),
            reading: None,
            inside: None,
            inside_scroll: 0,
            notice: None,
            notice_short: None,
            swapped_at: None,
        }
    }

    /// Take in one poll.
    pub fn apply(&mut self, update: Update, now: i64) {
        let card = self.card_approval().map(|a| a.request_id.clone());
        self.link = Link::Online;
        self.workers = update.workers;
        self.limits = update.limits;
        if update.stats.is_some() {
            self.stats = update.stats;
        }
        self.peer_models = update
            .peers
            .into_iter()
            .filter_map(|p| Some((p.name, p.model?)))
            .collect();
        self.approvals = update.approvals;
        self.asks = update.asks;
        self.keep_ask_selection();
        if let Some(tasks) = update.tasks {
            self.tasks = tasks;
        }
        for event in &update.events {
            if event.kind == "approval_needed"
                && let Some(why) = event.data["held_by_policy"].as_str()
                && let Some(id) = event.data["request_id"].as_str()
            {
                self.held.insert(id.to_owned(), why.to_owned());
            }
            self.history
                .entry(event.worker.clone())
                .or_default()
                .apply(event);
            if events::KINDS.contains(&event.kind.as_str()) {
                self.keep(event);
            }
        }
        for event in &update.tools {
            self.keep(event);
        }
        for history in self.history.values_mut() {
            history.prune(now - WINDOW_MS);
        }
        let open: HashSet<&str> = self
            .approvals
            .iter()
            .map(|a| a.request_id.as_str())
            .collect();
        self.held.retain(|id, _| open.contains(id.as_str()));
        if let Some((task, start_over, events)) = update.watched {
            let same = self.watched.as_ref().is_some_and(|(t, _)| *t == task);
            if start_over || !same {
                self.watched = Some((task, VecDeque::new()));
            }
            if let Some((_, log)) = &mut self.watched {
                log.extend(events);
                let extra = log.len().saturating_sub(LOG);
                log.drain(..extra);
            }
        }
        // An answered request has nothing left to read.
        let approvals = &self.approvals;
        self.reading
            .take_if(|id| !approvals.iter().any(|a| a.request_id == *id));
        self.rebuild(now);
        if let Some(name) = self.wanted_focus.take()
            && let Err(e) = self.focus_named(&name)
        {
            self.notify(e, true, now);
        }
        self.keep_selection();
        let next = self.card_approval().map(|a| a.request_id.clone());
        if next.is_some() && next != card {
            self.swapped_at = Some(now);
        }
    }

    /// Build the tree of the workers that show, and leave a focus that has none of them.
    fn rebuild(&mut self, now: i64) {
        self.tree = Tree::build(&visible(&self.workers, self.show_exited));
        if self.focus_root().is_none()
            && let Some(gone) = self.focus.take()
        {
            self.notify(format!("{gone} has no workers any more"), true, now);
        }
    }

    /// How many exited workers there are that `e` shows or hides: all but the killed ones,
    /// and but those that show either way for the live workers under them.
    pub fn exited_count(&self) -> usize {
        visible(&self.workers, true).len() - visible(&self.workers, false).len()
    }

    /// Fill the screen with `node`'s live view, from its latest.
    fn go_inside(&mut self, node: Option<NodeId>) {
        if let Some(node) = node {
            self.selected = Some(node.clone());
            self.inside = Some(node);
            self.inside_scroll = 0;
        }
    }

    /// Keep the asks view's selection on an ask still open, else the first.
    fn keep_ask_selection(&mut self) {
        let open = |id: &String| self.asks.iter().any(|a| a.id == *id);
        if !self.ask_selected.as_ref().is_some_and(open) {
            self.ask_selected = self.asks.first().map(|a| a.id.clone());
        }
    }

    /// Where the selected ask is in the list.
    pub fn ask_index(&self) -> Option<usize> {
        let id = self.ask_selected.as_ref()?;
        self.asks.iter().position(|a| a.id == *id)
    }

    fn step_ask(&mut self, by: isize) {
        let at = self.ask_index().unwrap_or(0);
        let last = self.asks.len().saturating_sub(1);
        let next = at.saturating_add_signed(by).min(last);
        self.ask_selected = self.asks.get(next).map(|a| a.id.clone());
    }

    pub fn worker(&self, name: &str) -> Option<&WorkerRow> {
        self.workers.iter().find(|w| w.name == name)
    }

    /// Whether `name` is the human supervisor (local or remote), who runs no model.
    pub fn is_human(name: &str) -> bool {
        name == "human" || name.starts_with("human@")
    }

    /// The model of an agent supervisor, or `None` for `human`.
    /// An agent supervisor whose hooks have not reported one yet shows as `unknown`.
    pub fn supervisor_model(&self, name: &str) -> Option<String> {
        if Self::is_human(name) {
            return None;
        }
        Some(events::supervisor_model_name(
            self.peer_models.get(name).map(String::as_str),
        ))
    }

    /// Whether `supervisor` has all the live workers it may have.
    pub fn full(&self, supervisor: &str) -> bool {
        self.limits.as_ref().is_some_and(|limits| {
            let live = self
                .workers
                .iter()
                .filter(|w| w.supervisor == supervisor && w.state != "exited")
                .count();
            live >= limits.max_workers_per_supervisor
        })
    }

    /// What a worker's card or row adds about the limits: its depth when it is under another
    /// worker, and `full` when it can have no more workers of its own.
    pub fn limit_tags(&self, worker: &WorkerRow) -> Option<String> {
        let limits = self.limits.as_ref()?;
        let depth = (worker.depth > 1)
            .then(|| format!("depth {} of {}", worker.depth, limits.max_depth));
        let full = self.full(&worker.name).then(|| "full".to_owned());
        let tags: Vec<String> = depth.into_iter().chain(full).collect();
        (!tags.is_empty()).then(|| tags.join(" · "))
    }

    /// With a budget, what the focused subtree has used and may use. The daemon counts it from
    /// the root of the chain, which is the focused supervisor unless its own record is gone.
    /// The last says whether both are of today only.
    pub fn focus_budget(&self) -> Option<(u64, u64, bool)> {
        let limits = self.limits.as_ref()?;
        let budget = limits.subtree_token_budget?;
        let (worker, _) = *self.focus_cards().first()?;
        let used = limits.subtree_tokens.get(&worker.root).copied();
        let daily = limits.budget_window.as_deref() == Some("day");
        Some((used.unwrap_or(0), budget, daily))
    }

    pub fn selected_worker(&self) -> Option<&WorkerRow> {
        match &self.selected {
            Some(NodeId::Worker(name)) => self.worker(name),
            _ => None,
        }
    }

    pub fn waits(&self, worker: &str) -> bool {
        self.approvals.iter().any(|a| a.worker == worker)
            || self
                .worker(worker)
                .is_some_and(|w| w.state == "awaiting_approval")
    }

    pub fn shown(&self, w: &WorkerRow) -> Shown {
        if w.state == "exited" {
            return Shown::Exited;
        }
        if self.waits(&w.name) {
            return Shown::Waiting;
        }
        match w.state.as_str() {
            "busy" => Shown::Busy,
            "checking" => Shown::Checking,
            "starting" => Shown::Starting,
            _ => match self.latest_task(w) {
                Some(t) if t.state == "done" => Shown::Done,
                _ => Shown::Idle,
            },
        }
    }

    /// The tasks of the board view: unfinished ones first, the latest change first in each part.
    pub fn board(&self) -> Vec<&TaskRow> {
        let mut rows: Vec<&TaskRow> = self.tasks.iter().collect();
        rows.sort_by_key(|t| {
            (
                t.finished(),
                std::cmp::Reverse(t.changed_ms()),
                t.id.clone(),
            )
        });
        rows
    }

    /// Whether an unfinished task names a pull request that another worker's unfinished task
    /// also holds as its implementer.
    pub fn pr_clash(&self, task: &TaskRow) -> bool {
        let holds = |t: &TaskRow| !t.finished() && t.role.as_deref() == Some("implementer");
        let Some(pr) = task.pr.as_deref().map(str::trim).filter(|p| !p.is_empty()) else {
            return false;
        };
        holds(task)
            && self.tasks.iter().any(|o| {
                holds(o) && o.worker != task.worker && o.pr.as_deref().map(str::trim) == Some(pr)
            })
    }

    /// The newest task given to this worker process.
    fn latest_task(&self, w: &WorkerRow) -> Option<&TaskRow> {
        let since = millis(&w.started_at);
        self.tasks
            .iter()
            .filter(|t| t.worker == w.name && millis(&t.created_at) >= since)
            .max_by_key(|t| (millis(&t.created_at), t.id.clone()))
    }

    /// The task the detail card is about: the one running, else the newest.
    pub fn task_of(&self, w: &WorkerRow) -> Option<String> {
        w.current_task
            .clone()
            .or_else(|| self.latest_task(w).map(|t| t.id.clone()))
    }

    pub fn selected_task(&self) -> Option<String> {
        self.selected_worker().and_then(|w| self.task_of(w))
    }

    /// How long the current task has run, in milliseconds.
    pub fn task_age(&self, w: &WorkerRow, now: i64) -> Option<i64> {
        let current = w.current_task.as_ref()?;
        let history = self.history.get(&w.name);
        let started = history
            .filter(|h| h.current.as_ref() == Some(current))
            .and_then(|h| h.task_started)
            .or_else(|| {
                let task = self.tasks.iter().find(|t| t.id == *current)?;
                millis(&task.created_at)
            })?;
        Some((now - started).max(0))
    }

    /// How long the worker has been in the state it shows, in milliseconds: busy since its
    /// turn began, checking since the check began, waiting since it began to wait. `None` in
    /// any other state, and where the events do not say.
    pub fn state_age(&self, w: &WorkerRow, now: i64) -> Option<i64> {
        let current = w.current_task.as_ref()?;
        let history = self.history.get(&w.name)?;
        if history.current.as_ref() != Some(current) {
            return None;
        }
        let since = match self.shown(w) {
            Shown::Busy => history.task_started,
            Shown::Checking => history.check_started,
            Shown::Waiting => history
                .segments
                .last()
                .filter(|(_, phase)| *phase == Phase::Waiting)
                .map(|(at, _)| *at),
            _ => None,
        }?;
        Some((now - since).max(0))
    }

    /// The worker whose task this worker's newest handed-over task came from.
    pub fn handed_from(&self, w: &WorkerRow) -> Option<&str> {
        let since = millis(&w.started_at);
        let from = self
            .tasks
            .iter()
            .filter(|t| t.worker == w.name && millis(&t.created_at) >= since)
            .filter(|t| t.handed_from.is_some())
            .max_by_key(|t| (millis(&t.created_at), t.id.clone()))?
            .handed_from
            .as_ref()?;
        let old = self.tasks.iter().find(|t| t.id == *from)?;
        Some(&old.worker)
    }

    /// The events of `task` read so far, with what happened to the worker itself, oldest first.
    pub fn detail_events(&self, worker: &str, task: Option<&str>) -> Vec<&FeedEvent> {
        let mut events: Vec<&FeedEvent> = self
            .history
            .get(worker)
            .map(|h| h.log.iter().collect())
            .unwrap_or_default();
        if let Some((watched, log)) = &self.watched
            && Some(watched.as_str()) == task
        {
            events.extend(log.iter());
        }
        events.sort_by_key(|e| e.seq);
        events.dedup_by_key(|e| e.seq);
        events
    }

    /// Everything known of a worker for its live view: its task's events, its feed events and
    /// tool calls, in order, each once.
    pub fn inside_events(&self, worker: &str, task: Option<&str>) -> Vec<&FeedEvent> {
        let mut events = self.detail_events(worker, task);
        if let Some(feed) = self.activity.get(worker) {
            events.extend(feed.iter().filter(|e| task.is_none() || e.task.as_deref() == task));
        }
        events.sort_by_key(|e| e.seq);
        events.dedup_by_key(|e| e.seq);
        events
    }

    pub fn rollup(&self, at: usize) -> Rollup {
        let mut sum = Rollup::default();
        for node in std::iter::once(at).chain(self.tree.descendants(at)) {
            let NodeId::Worker(name) = &self.tree.nodes[node].id else {
                continue;
            };
            let Some(w) = self.worker(name) else { continue };
            sum.tokens += w.tokens();
            if node != at {
                sum.workers += 1;
                sum.waiting += usize::from(self.waits(name));
            }
        }
        sum
    }

    /// Put `event` in its worker's activity, in order and once.
    fn keep(&mut self, event: &FeedEvent) {
        let log = self.activity.entry(event.worker.clone()).or_default();
        if let Err(at) = log.binary_search_by_key(&event.seq, |e| e.seq) {
            log.insert(at, event.clone());
            if log.len() > ACTIVITY {
                log.pop_front();
            }
        }
    }

    /// The latest tool call read for `task`.
    pub fn latest_tool(&self, worker: &str, task: &str) -> Option<&FeedEvent> {
        self.activity
            .get(worker)?
            .iter()
            .rev()
            .find(|e| e.kind == "tool" && e.task.as_deref() == Some(task))
    }

    /// What the focused workers did, oldest first.
    pub fn focus_activity(&self) -> Vec<&FeedEvent> {
        let mut events: Vec<&FeedEvent> = self
            .focus_cards()
            .into_iter()
            .flat_map(|(w, _)| {
                // An earlier worker of the same name is not this one.
                let since = millis(&w.started_at);
                self.activity
                    .get(&w.name)
                    .into_iter()
                    .flatten()
                    .filter(move |e| millis(&e.at) >= since)
            })
            .collect();
        events.sort_by_key(|e| e.seq);
        events
    }

    fn focus_root(&self) -> Option<usize> {
        let supervisor = self.focus.clone()?;
        self.tree.find(&NodeId::Supervisor(supervisor))
    }

    /// The focused workers, each with the worker above it: depth first, parents before their
    /// children, siblings in spawn order with the exited ones last.
    pub fn focus_cards(&self) -> Vec<(&WorkerRow, Option<&str>)> {
        let Some(root) = self.focus_root() else {
            return Vec::new();
        };
        let exited = |at: &usize| {
            let worker = self.worker(self.tree.nodes[*at].id.name());
            worker.is_some_and(|w| w.state == "exited")
        };
        let under = |at: usize| {
            let mut children = self.tree.nodes[at].children.clone();
            children.sort_by_key(exited);
            children.into_iter().rev()
        };
        let mut stack: Vec<usize> = under(root).collect();
        let order = std::iter::from_fn(|| {
            let next = stack.pop()?;
            stack.extend(under(next));
            Some(next)
        });
        order
            .filter_map(|at| {
                let node = &self.tree.nodes[at];
                let parent = match &self.tree.nodes[node.parent?].id {
                    NodeId::Worker(name) => Some(name.as_str()),
                    NodeId::Supervisor(_) => None,
                };
                Some((self.worker(node.id.name())?, parent))
            })
            .collect()
    }

    /// The focused subtree as a tree of its own: the supervisor at the top, its workers as
    /// `focus_cards` orders them, and each agent one of them asked that is none of them.
    pub fn focus_tree(&self) -> Option<FocusTree> {
        let root = self.focus_root()?;
        let mut out = FocusTree::default();
        let mut at: HashMap<String, usize> = HashMap::new();
        let add = |tree: &mut Tree, id: NodeId, parent: Option<usize>| {
            let n = tree.nodes.len();
            tree.nodes.push(Node {
                id,
                parent,
                children: Vec::new(),
            });
            match parent {
                Some(p) => tree.nodes[p].children.push(n),
                None => tree.roots.push(n),
            }
            n
        };
        let top = add(&mut out.tree, self.tree.nodes[root].id.clone(), None);
        at.insert(self.tree.nodes[root].id.name().to_owned(), top);
        for (worker, parent) in self.focus_cards() {
            let up = parent.map_or(top, |p| at[p]);
            let n = add(&mut out.tree, NodeId::Worker(worker.name.clone()), Some(up));
            at.insert(worker.name.clone(), n);
        }
        // Oldest first, so an asked agent stays where it first showed. One card per agent,
        // under the first of them that asked it.
        for ask in self.asks.iter().rev() {
            let Some(&from) = at.get(&ask.from) else {
                continue;
            };
            if at.contains_key(&ask.to) {
                continue;
            }
            let n = add(&mut out.tree, NodeId::Supervisor(ask.to.clone()), Some(from));
            at.insert(ask.to.clone(), n);
            out.asked.insert(n);
        }
        Some(out)
    }

    /// The open asks to `name`, newest first.
    pub fn asks_to(&self, name: &str) -> Vec<&AskRow> {
        self.asks.iter().filter(|a| a.to == name).collect()
    }

    /// Which supervisor is focused, counted from 1, and how many there are.
    pub fn focus_position(&self) -> (usize, usize) {
        let root = self.focus_root();
        let at = self.tree.roots.iter().position(|r| Some(*r) == root);
        (at.map_or(0, |at| at + 1), self.tree.roots.len())
    }

    /// Focus the supervisor above node `at`, or `at` itself when it is one.
    fn focus_above(&mut self, at: usize) {
        let root = std::iter::successors(Some(at), |n| self.tree.nodes[*n].parent).last();
        if let Some(root) = root {
            self.focus = Some(self.tree.nodes[root].id.name().to_owned());
            self.focus_collapsed.clear();
            // From the supervisor itself: a worker of it, so the keys have one to act on.
            if self.selected.as_ref() == Some(&self.tree.nodes[root].id) {
                self.selected = None;
            }
            self.keep_selection();
        }
    }

    /// Focus what `--focus` names: a supervisor, a worker's supervisor, or the first
    /// supervisor with a worker of that project.
    pub fn focus_named(&mut self, name: &str) -> Result<(), String> {
        let supervisor = self.tree.find(&NodeId::Supervisor(name.to_owned()));
        let worker = NodeId::Worker(name.to_owned());
        let at = if let Some(at) = supervisor {
            self.selected = None;
            at
        } else if let Some(at) = self.tree.find(&worker) {
            self.selected = Some(worker);
            at
        } else {
            let of_project = |at: &usize| {
                let worker = self.worker(self.tree.nodes[*at].id.name());
                worker.is_some_and(|w| w.project == name)
            };
            let found = self
                .tree
                .roots
                .iter()
                .copied()
                .find(|root| self.tree.descendants(*root).iter().any(of_project));
            let at =
                found.ok_or_else(|| format!("no supervisor, worker or project named {name}"))?;
            self.selected = None;
            at
        };
        self.focus_above(at);
        Ok(())
    }

    /// The previous or next supervisor, around the ends.
    fn switch_focus(&mut self, by: isize) {
        let (at, all) = self.focus_position();
        if at == 0 {
            return;
        }
        let next = (at as isize - 1 + by).rem_euclid(all as isize) as usize;
        let root = self.tree.roots[next];
        self.focus = Some(self.tree.nodes[root].id.name().to_owned());
        // Nothing selected before is in here, so a waiting card is picked, else the first.
        self.selected = None;
        self.focus_collapsed.clear();
        self.keep_selection();
    }

    /// Workers live, workers waiting on an approval, and tokens: of all, or of the focused.
    pub fn totals(&self) -> (usize, usize, u64) {
        let shown: Vec<&WorkerRow> = match self.focus {
            Some(_) => self.focus_cards().into_iter().map(|(w, _)| w).collect(),
            None => self.workers.iter().collect(),
        };
        let live = shown.iter().filter(|w| w.state != "exited").count();
        let waiting = shown.iter().filter(|w| self.waits(&w.name)).count();
        let tokens = shown.iter().map(|w| w.tokens()).sum();
        (live, waiting, tokens)
    }

    /// The request on the approval card, which `a`, `d` and `n` answer: the selected worker's
    /// oldest, else one from under the selected node, else the oldest of all. Focused, only
    /// the selected card's. While one is read whole, that one.
    pub fn card_approval(&self) -> Option<&ApprovalRow> {
        if let Some(id) = &self.reading {
            return self.approvals.iter().find(|a| a.request_id == *id);
        }
        if self.focus.is_some() {
            let worker = self.selected_worker()?;
            return self.approvals.iter().find(|a| a.worker == worker.name);
        }
        let near = self
            .selected
            .as_ref()
            .and_then(|id| self.tree.find(id))
            .and_then(|at| {
                std::iter::once(at)
                    .chain(self.tree.descendants(at))
                    .filter_map(|n| match &self.tree.nodes[n].id {
                        NodeId::Worker(name) => self.approvals.iter().find(|a| a.worker == *name),
                        NodeId::Supervisor(_) => None,
                    })
                    .next()
            });
        near.or_else(|| self.approvals.first())
    }

    /// The nodes the current view lists, in order.
    fn listed(&self) -> Vec<NodeId> {
        if let Some(focus) = self.focus_tree() {
            return layout::visible(&focus.tree, &self.focus_collapsed)
                .into_iter()
                .map(|n| focus.tree.nodes[n].id.clone())
                .collect();
        }
        let id = |n: usize| self.tree.nodes[n].id.clone();
        match self.view {
            View::Timeline => self
                .tree
                .all()
                .into_iter()
                .map(id)
                .filter(|n| matches!(n, NodeId::Worker(_)))
                .collect(),
            View::Tree | View::Graph | View::Stats | View::Asks | View::Board => {
                layout::visible(&self.tree, &self.collapsed)
                    .into_iter()
                    .map(id)
                    .collect()
            }
        }
    }

    /// Keep the selection on a node the view shows.
    fn keep_selection(&mut self) {
        // Inside an agent, the selection is that agent, listed or not.
        if self.inside.is_some() {
            self.selected = self.inside.clone();
            return;
        }
        let listed = self.listed();
        if let Some(selected) = &self.selected
            && listed.contains(selected)
        {
            return;
        }
        let near = self.selected.as_ref().and_then(|id| self.tree.find(id));
        let near = near.and_then(|at| {
            // In a collapsed branch: the nearest ancestor that shows. A root in the timeline:
            // the first worker under it.
            std::iter::successors(Some(at), |n| self.tree.nodes[*n].parent)
                .chain(self.tree.descendants(at))
                .map(|n| self.tree.nodes[n].id.clone())
                .find(|id| listed.contains(id))
        });
        let worker = || {
            let waiting = |id: &&NodeId| self.approvals.iter().any(|a| a.worker == id.name());
            let is_worker = |id: &&NodeId| matches!(id, NodeId::Worker(_));
            listed
                .iter()
                .filter(is_worker)
                .find(waiting)
                .or_else(|| listed.iter().find(is_worker))
                .or_else(|| listed.first())
                .cloned()
        };
        self.selected = near.or_else(worker);
    }

    fn step(&mut self, by: isize) {
        let listed = self.listed();
        let at = self
            .selected
            .as_ref()
            .and_then(|s| listed.iter().position(|id| id == s))
            .unwrap_or(0);
        let next = at
            .saturating_add_signed(by)
            .min(listed.len().saturating_sub(1));
        self.selected = listed.get(next).cloned();
    }

    fn selected_node(&self) -> Option<usize> {
        self.tree.find(self.selected.as_ref()?)
    }

    fn select_node(&mut self, at: Option<usize>) {
        if let Some(at) = at {
            self.selected = Some(self.tree.nodes[at].id.clone());
        }
    }

    fn arrow(&mut self, key: KeyCode) {
        let Some(at) = self.selected_node() else {
            return;
        };
        let node = self.tree.nodes[at].clone();
        let folded = self.collapsed.contains(&node.id);
        match (self.view, key) {
            (View::Tree | View::Timeline, KeyCode::Up) => self.step(-1),
            (View::Tree | View::Timeline, KeyCode::Down) => self.step(1),
            (View::Tree, KeyCode::Left) => {
                if !folded && !node.children.is_empty() {
                    self.collapsed.insert(node.id);
                } else {
                    self.select_node(node.parent);
                }
            }
            (View::Tree, KeyCode::Right) => {
                if folded {
                    self.collapsed.remove(&node.id);
                } else {
                    self.select_node(node.children.first().copied());
                }
            }
            (View::Graph, KeyCode::Up) => self.select_node(node.parent),
            (View::Graph, KeyCode::Down) => {
                if !folded {
                    self.select_node(node.children.first().copied());
                }
            }
            // Along the layer, from card to card, across branches too.
            (View::Graph, KeyCode::Left | KeyCode::Right) => {
                let depth = |n: usize| {
                    std::iter::successors(self.tree.nodes[n].parent, |p| self.tree.nodes[*p].parent)
                        .count()
                };
                let layer: Vec<usize> = layout::visible(&self.tree, &self.collapsed)
                    .into_iter()
                    .filter(|n| depth(*n) == depth(at))
                    .collect();
                let Some(here) = layer.iter().position(|n| *n == at) else {
                    return;
                };
                let by = if key == KeyCode::Left { -1 } else { 1 };
                let next = here.checked_add_signed(by).and_then(|i| layer.get(i));
                self.select_node(next.copied());
            }
            _ => {}
        }
    }

    /// The arrows move along the focused graph's edges: up to the parent, down to the first
    /// child, left and right along the layer, across branches too.
    fn focus_arrow(&mut self, key: KeyCode) {
        let Some(focus) = self.focus_tree() else {
            return;
        };
        let tree = &focus.tree;
        let Some(at) = self.selected.as_ref().and_then(|id| tree.find(id)) else {
            return;
        };
        let node = &tree.nodes[at];
        let next = match key {
            KeyCode::Up => node.parent,
            KeyCode::Down if !self.focus_collapsed.contains(&node.id) => {
                node.children.first().copied()
            }
            KeyCode::Left | KeyCode::Right => {
                let depth = |n: usize| {
                    std::iter::successors(tree.nodes[n].parent, |p| tree.nodes[*p].parent).count()
                };
                let layer: Vec<usize> = layout::visible(tree, &self.focus_collapsed)
                    .into_iter()
                    .filter(|n| depth(*n) == depth(at))
                    .collect();
                let here = layer.iter().position(|n| *n == at);
                let by = if key == KeyCode::Left { -1 } else { 1 };
                here.and_then(|h| h.checked_add_signed(by))
                    .and_then(|i| layer.get(i).copied())
            }
            _ => None,
        };
        if let Some(n) = next {
            self.selected = Some(tree.nodes[n].id.clone());
        }
    }

    pub fn notify(&mut self, text: String, failed: bool, now: i64) {
        self.notice = Some((text, failed, now));
        self.notice_short = None;
    }

    fn refuse(&mut self, why: Refusal, now: i64) {
        let (long, short) = why.words();
        self.notify(long.into(), true, now);
        self.notice_short = Some(short);
    }

    /// What to say instead of the notice where it does not fit.
    pub fn notice_short(&self) -> Option<&'static str> {
        self.notice_short
    }

    pub fn notice(&self, now: i64) -> Option<(&str, bool)> {
        self.notice
            .as_ref()
            .filter(|(_, _, at)| now - at < NOTICE_MS)
            .map(|(text, failed, _)| (text.as_str(), *failed))
    }

    /// The request `a`, `d` or `n` would answer, unless it has only just appeared or the last
    /// frame did not show enough of it.
    fn answerable(&mut self, allow: bool, now: i64) -> Option<(String, String)> {
        let Some(card) = self.card_approval() else {
            let none = match self.focus {
                Some(_) => "no approval is open on this card",
                None => "no approval is open",
            };
            self.notify(none.into(), true, now);
            return None;
        };
        let whole = card.full.is_some();
        let card = (card.request_id.clone(), card.worker.clone());
        if self.swapped_at.is_some_and(|at| now - at < SWAP_GUARD_MS) {
            self.notify(
                "the request just changed: read it, then press again".into(),
                true,
                now,
            );
            return None;
        }
        let sight = self.seen.get(&card.0).copied().unwrap_or(Sight::Hidden);
        if let Some(why) = request::refusal(sight, allow, self.reading.is_some(), whole) {
            self.refuse(why, now);
            return None;
        }
        Some(card)
    }

    /// The request enter would show whole: the one on the card, when the selected worker asks
    /// it or the screen does not show all of it.
    fn to_read(&self) -> Option<String> {
        let card = self.card_approval()?;
        let selected = self.selected_worker();
        let asks = selected.is_some_and(|w| w.name == card.worker);
        let short = self.seen.get(&card.request_id) != Some(&Sight::Whole) || card.full.is_none();
        (asks || short).then(|| card.request_id.clone())
    }

    /// The selected worker and its running task, or a note saying there is none.
    fn running(&mut self, verb: &str, now: i64) -> Option<(String, String)> {
        let found = self
            .selected_worker()
            .and_then(|w| Some((w.current_task.clone()?, w.name.clone())));
        if found.is_none() {
            self.notify(format!("no running task to {verb} here"), true, now);
        }
        found
    }

    /// One key press.
    pub fn key(&mut self, key: KeyEvent, now: i64) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal if !ctrl => self.command(key.code, now),
            Mode::Normal => None,
            Mode::ConfirmCancel { task, .. } => {
                matches!(key.code, KeyCode::Char('y' | 'Y')).then_some(Action::Cancel { task })
            }
            Mode::Note {
                request_id,
                worker,
                mut text,
            } => match key.code {
                KeyCode::Enter => {
                    let note = Some(text.trim().to_owned()).filter(|t| !t.is_empty());
                    Some(Action::Approve {
                        request_id,
                        allow: false,
                        note,
                    })
                }
                KeyCode::Esc => None,
                code => {
                    edit(&mut text, code, ctrl);
                    self.mode = Mode::Note {
                        request_id,
                        worker,
                        text,
                    };
                    None
                }
            },
            Mode::Handover {
                task,
                worker,
                mut text,
            } => match key.code {
                KeyCode::Enter => {
                    let to = text.trim().to_owned();
                    (!to.is_empty()).then_some(Action::Handover { task, to })
                }
                KeyCode::Esc => None,
                code => {
                    edit(&mut text, code, ctrl);
                    self.mode = Mode::Handover { task, worker, text };
                    None
                }
            },
            Mode::Steer {
                task,
                worker,
                mut text,
            } => match key.code {
                KeyCode::Enter => {
                    let text = text.trim().to_owned();
                    (!text.is_empty()).then_some(Action::Steer { task, text })
                }
                KeyCode::Esc => None,
                code => {
                    edit(&mut text, code, ctrl);
                    self.mode = Mode::Steer { task, worker, text };
                    None
                }
            },
        }
    }

    fn command(&mut self, code: KeyCode, now: i64) -> Option<Action> {
        if self.reading.is_some() {
            match code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.reading = None;
                    self.notice = None;
                    return None;
                }
                KeyCode::Char('q' | 'a' | 'd' | 'n') => {}
                // The screen shows nothing else for a key to act on.
                _ => return None,
            }
        }
        if self.inside.is_some() && self.reading.is_none() {
            match code {
                KeyCode::Esc => {
                    self.inside = None;
                    self.inside_scroll = 0;
                    self.keep_selection();
                    return None;
                }
                KeyCode::Up => {
                    self.inside_scroll = self.inside_scroll.saturating_add(1);
                    return None;
                }
                KeyCode::Down => {
                    self.inside_scroll = self.inside_scroll.saturating_sub(1);
                    return None;
                }
                KeyCode::Char('s') => {
                    let (task, worker) = self.running("steer", now)?;
                    self.mode = Mode::Steer {
                        task,
                        worker,
                        text: String::new(),
                    };
                    return None;
                }
                // What acts on the agent: answering, cancelling, handing over, reading a request.
                KeyCode::Char('q' | 'a' | 'd' | 'n' | 'c' | 'h') | KeyCode::Enter => {}
                // Nothing else is on this screen.
                _ => return None,
            }
        }
        match code {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Char('e') => {
                self.show_exited = !self.show_exited;
                self.rebuild(now);
                self.keep_selection();
            }
            KeyCode::Char(view @ ('g' | 'w' | 't' | 's' | 'k' | 'b')) if self.focus.is_none() => {
                self.view = match view {
                    'g' => View::Graph,
                    't' => View::Timeline,
                    's' => View::Stats,
                    'k' => View::Asks,
                    'b' => View::Board,
                    _ => View::Tree,
                };
                self.keep_selection();
            }
            KeyCode::Up | KeyCode::Down if self.focus.is_none() && self.view == View::Asks => {
                self.step_ask(if code == KeyCode::Up { -1 } else { 1 });
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
                if self.focus.is_some() {
                    self.focus_arrow(code);
                } else {
                    self.arrow(code);
                }
            }
            KeyCode::Char('f') if self.focus.is_none() => {
                if self.view == View::Timeline {
                    let how = "focus works from the tree and the graph";
                    self.notify(how.into(), true, now);
                } else if let Some(at) = self.selected_node() {
                    self.focus_above(at);
                }
            }
            KeyCode::Char('[') if self.focus.is_some() => self.switch_focus(-1),
            KeyCode::Char(']') if self.focus.is_some() => self.switch_focus(1),
            KeyCode::Esc if self.focus.is_some() => {
                self.focus = None;
                self.keep_selection();
            }
            // The graph needs the arrows to move, so it folds with the space bar.
            KeyCode::Char(' ') if self.focus.is_some() => {
                if let Some(focus) = self.focus_tree()
                    && let Some(at) = self.selected.as_ref().and_then(|id| focus.tree.find(id))
                {
                    let node = &focus.tree.nodes[at];
                    if !self.focus_collapsed.remove(&node.id) && !node.children.is_empty() {
                        self.focus_collapsed.insert(node.id.clone());
                    }
                }
            }
            KeyCode::Char(' ')
                if self.focus.is_none() && matches!(self.view, View::Tree | View::Graph) =>
            {
                if let Some(at) = self.selected_node() {
                    let node = &self.tree.nodes[at];
                    if !self.collapsed.remove(&node.id) && !node.children.is_empty() {
                        self.collapsed.insert(node.id.clone());
                    }
                }
            }
            // Into an agent from focus and the asks view, where it shows a held command
            // whole; from there, or from the views, into a request too long for its card.
            KeyCode::Enter if self.inside.is_none() && self.focus.is_some() => {
                self.go_inside(self.selected.clone());
            }
            KeyCode::Enter if self.inside.is_none() && self.view == View::Asks => {
                let to = self.ask_index().map(|at| self.asks[at].to.clone());
                let node = to.map(|to| match self.worker(&to) {
                    Some(_) => NodeId::Worker(to),
                    None => NodeId::Supervisor(to),
                });
                self.go_inside(node);
            }
            KeyCode::Enter => {
                if let Some(id) = self.to_read() {
                    self.reading = Some(id);
                    // What the last screen refused says nothing about this one.
                    self.notice = None;
                } else if self.inside.is_none() {
                    self.detail_open = !self.detail_open;
                }
            }
            KeyCode::Char(answer @ ('a' | 'd')) => {
                let (request_id, _) = self.answerable(answer == 'a', now)?;
                return Some(Action::Approve {
                    request_id,
                    allow: answer == 'a',
                    note: None,
                });
            }
            KeyCode::Char('n') => {
                let (request_id, worker) = self.answerable(false, now)?;
                self.mode = Mode::Note {
                    request_id,
                    worker,
                    text: String::new(),
                };
            }
            KeyCode::Char('c') => {
                let (task, worker) = self.running("cancel", now)?;
                self.mode = Mode::ConfirmCancel { task, worker };
            }
            KeyCode::Char('h') => {
                let (task, worker) = self.running("hand over", now)?;
                self.mode = Mode::Handover {
                    task,
                    worker,
                    text: String::new(),
                };
            }
            _ => {}
        }
        None
    }
}

/// A key in a one-line prompt.
fn edit(text: &mut String, code: KeyCode, ctrl: bool) {
    match code {
        KeyCode::Char(c) if !ctrl => text.push(c),
        KeyCode::Backspace => {
            text.pop();
        }
        _ => {}
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// A time `seconds` after the test's start of 2026-11-28 10:00 UTC.
    pub fn at(seconds: i64) -> String {
        let start = millis("2026-11-28T10:00:00Z").expect("start") / 1000;
        OffsetDateTime::from_unix_timestamp(start + seconds)
            .expect("time")
            .format(&Rfc3339)
            .expect("format")
    }

    pub fn ms(seconds: i64) -> i64 {
        millis(&at(seconds)).expect("time")
    }

    #[test]
    fn exited_workers_hide_until_e_and_killed_ones_always() {
        let mut workers: Vec<WorkerRow> = [
            ("lead", "human"),
            ("child", "lead"),
            ("old", "human"),
            ("removed", "human"),
        ]
        .map(|(name, above)| worker(name, above, 0))
        .into();
        for at in [0, 2, 3] {
            workers[at].state = "exited".into();
        }
        workers[3].killed = true;
        let mut app = App::new("host".into(), UtcOffset::UTC);
        let update = Update {
            workers,
            ..Update::default()
        };
        app.apply(update, ms(1));
        let names = |app: &App| -> Vec<String> {
            let all = app.tree.all().into_iter();
            all.map(|n| app.tree.nodes[n].id.name().to_owned()).collect()
        };
        // An exited worker over a live one keeps its place.
        assert_eq!(names(&app), ["human", "lead", "child"]);
        assert_eq!(app.exited_count(), 1);
        let e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        app.key(e, ms(2));
        assert_eq!(names(&app), ["human", "lead", "child", "old"]);
        assert_eq!(app.exited_count(), 1);
        app.selected = Some(NodeId::Worker("old".into()));
        app.key(e, ms(3));
        assert_eq!(names(&app), ["human", "lead", "child"]);
        assert_ne!(app.selected, Some(NodeId::Worker("old".into())));
    }

    pub fn worker(name: &str, supervisor: &str, started: i64) -> WorkerRow {
        WorkerRow {
            name: name.into(),
            project: "p".into(),
            model: None,
            cwd: "/w".into(),
            branch: None,
            killed: false,
            supervisor: supervisor.into(),
            depth: 0,
            root: String::new(),
            state: "idle".into(),
            current_task: None,
            usage: None,
            context_tokens: None,
            started_at: at(started),
        }
    }

    pub fn spent(mut w: WorkerRow, tokens: u64) -> WorkerRow {
        w.usage = Some(Usage {
            input_tokens: tokens,
            ..Usage::default()
        });
        w
    }

    pub fn running(mut w: WorkerRow, task: &str, state: &str) -> WorkerRow {
        w.current_task = Some(task.into());
        w.state = state.into();
        w
    }

    pub fn approval(id: &str, worker: &str, command: &str) -> ApprovalRow {
        ApprovalRow {
            request_id: id.into(),
            worker: worker.into(),
            tool: "Bash".into(),
            detail: json!({ "command": command }).to_string(),
            full: Some(json!({ "command": command }).to_string()),
        }
    }

    /// As after a frame that showed every open request whole.
    pub fn see_all(app: &mut App) {
        app.seen = app
            .approvals
            .iter()
            .map(|a| (a.request_id.clone(), Sight::Whole))
            .collect();
    }

    pub fn event(
        seq: i64,
        secs: i64,
        worker: &str,
        task: &str,
        kind: &str,
        data: Value,
    ) -> FeedEvent {
        FeedEvent {
            seq,
            task: Some(task.to_owned()).filter(|t| !t.is_empty()),
            worker: worker.into(),
            kind: kind.into(),
            data,
            model: None,
            at: at(secs),
        }
    }

    pub fn app(workers: Vec<WorkerRow>, approvals: Vec<ApprovalRow>) -> App {
        let mut app = App::new("box".into(), UtcOffset::UTC);
        let update = Update {
            workers,
            approvals,
            ..Update::default()
        };
        // Long ago, so the approval card is settled.
        app.apply(update, 0);
        see_all(&mut app);
        app
    }

    /// human -> lead -> (a, b -> c), and an agent session -> solo.
    pub fn family() -> Vec<WorkerRow> {
        vec![
            spent(worker("claude.p.w1", "human", 0), 1000),
            spent(worker("codex.p.w1", "claude.p.w1", 1), 200),
            worker("pi.p.w1", "claude.p.w1", 2),
            spent(worker("agy.p.w1", "pi.p.w1", 3), 30),
            worker("opencode.p.w1", "claude.p.1", 4),
        ]
    }

    fn shape(tree: &Tree) -> Vec<String> {
        tree.all()
            .into_iter()
            .map(|n| {
                let depth =
                    std::iter::successors(tree.nodes[n].parent, |p| tree.nodes[*p].parent).count();
                let kind = match tree.nodes[n].id {
                    NodeId::Supervisor(_) => "+",
                    NodeId::Worker(_) => "",
                };
                format!("{}{kind}{}", "  ".repeat(depth), tree.nodes[n].id.name())
            })
            .collect()
    }

    #[test]
    fn the_tree_nests_workers_under_workers_and_others_under_roots() {
        let mut rows = family();
        rows.reverse();
        assert_eq!(
            shape(&Tree::build(&rows)),
            [
                "+human",
                "  claude.p.w1",
                "    codex.p.w1",
                "    pi.p.w1",
                "      agy.p.w1",
                "+claude.p.1",
                "  opencode.p.w1",
            ]
        );
    }

    #[test]
    fn a_supervision_loop_or_a_worker_over_itself_still_shows_every_worker() {
        let rows = [
            worker("a", "b", 0),
            worker("b", "a", 1),
            worker("c", "c", 2),
        ];
        assert_eq!(
            shape(&Tree::build(&rows)),
            ["+b", "  a", "    b", "+c", "  c"]
        );
    }

    #[test]
    fn tokens_and_waiting_approvals_roll_up() {
        let app = app(family(), vec![approval("r1", "agy.p.w1", "git push")]);
        let node = |name: &str| {
            app.tree
                .find(&NodeId::Worker(name.into()))
                .expect("worker node")
        };
        assert_eq!(
            app.rollup(node("claude.p.w1")),
            Rollup {
                workers: 3,
                waiting: 1,
                tokens: 1230
            }
        );
        assert_eq!(
            app.rollup(node("claude.p.w1")).summary(),
            "3 workers, 1 waiting · 1.2k tokens"
        );
        assert_eq!(
            app.rollup(node("pi.p.w1")).summary(),
            "1 worker, 1 waiting · 30 tokens"
        );
        // A worker's own request is its own state, not part of what is under it.
        assert_eq!(app.rollup(node("agy.p.w1")).waiting, 0);
        assert_eq!(app.totals(), (5, 1, 1230));
    }

    #[test]
    fn history_follows_phases_turns_and_new_incarnations() {
        let mut h = History::default();
        let events = [
            event(1, 0, "w", "", "spawned", json!({ "started_at": at(0) })),
            event(2, 10, "w", "t1", "started", json!({})),
            event(
                3,
                20,
                "w",
                "t1",
                "approval_needed",
                json!({ "request_id": "a" }),
            ),
            event(
                4,
                21,
                "w",
                "t1",
                "approval_needed",
                json!({ "request_id": "b" }),
            ),
            event(
                5,
                22,
                "w",
                "t1",
                "approval_answered",
                json!({ "request_id": "a" }),
            ),
            event(
                6,
                30,
                "w",
                "t1",
                "approval_answered",
                json!({ "request_id": "b" }),
            ),
            // A queued task cancelled: the running one goes on.
            event(
                7,
                31,
                "w",
                "t2",
                "turn_ended",
                json!({ "outcome": "cancelled" }),
            ),
            event(8, 35, "w", "t1", "checking", json!({})),
            event(
                9,
                40,
                "w",
                "t1",
                "turn_ended",
                json!({ "usage": { "input_tokens": 1, "output_tokens": 2, "cached_tokens": 3 } }),
            ),
        ];
        events.iter().for_each(|e| h.apply(e));
        assert_eq!(
            h.segments,
            [
                (ms(0), Phase::Idle),
                (ms(10), Phase::Busy),
                (ms(20), Phase::Waiting),
                (ms(30), Phase::Busy),
                (ms(40), Phase::Idle),
            ]
        );
        assert_eq!(h.turns, [6]);

        // Restarted by the daemon: the same worker keeps its turns.
        h.apply(&event(
            10,
            50,
            "w",
            "",
            "spawned",
            json!({ "started_at": at(0) }),
        ));
        assert_eq!((h.turns.len(), h.log.len()), (1, 2));
        h.apply(&event(11, 60, "w", "", "exited", json!({ "code": 0 })));
        h.apply(&event(
            12,
            70,
            "w",
            "",
            "spawned",
            json!({ "started_at": at(70) }),
        ));
        assert_eq!((h.turns.len(), h.log.len()), (0, 1));
        assert_eq!(h.segments[h.segments.len() - 2], (ms(60), Phase::Gone));

        // The change in force when the window opens stays.
        h.prune(ms(65));
        assert_eq!(h.segments, [(ms(60), Phase::Gone), (ms(70), Phase::Idle)]);
    }

    #[test]
    fn a_state_is_timed_from_when_the_worker_entered_it() {
        let mut app = app(
            vec![running(worker("w", "human", 0), "t1", "busy")],
            vec![],
        );
        // Without the events nothing says when the state began.
        assert_eq!(app.state_age(&app.workers[0], ms(100)), None);

        let mut history = History::default();
        let mut after = |app: &mut App, secs: i64, state: &str, kind: &str, data: Value| {
            history.apply(&event(secs, secs, "w", "t1", kind, data));
            app.history.insert("w".into(), std::mem::take(&mut history));
            app.workers[0].state = state.into();
            let age = app.state_age(&app.workers[0], ms(100));
            history = app.history.remove("w").expect("history");
            age.map(|ms| ms / 1000)
        };
        let ask = |id: &str| json!({ "request_id": id });
        let waits = "awaiting_approval";
        let mut at_step = |secs, state, kind, data| after(&mut app, secs, state, kind, data);
        assert_eq!(at_step(10, "busy", "started", json!({})), Some(90));
        assert_eq!(at_step(20, waits, "approval_needed", ask("r1")), Some(80));
        // A second request does not start the wait again, nor does one of two answers.
        assert_eq!(at_step(30, waits, "approval_needed", ask("r2")), Some(80));
        assert_eq!(at_step(40, waits, "approval_answered", ask("r1")), Some(80));
        // Busy counts from the start of the turn, not from the last answer.
        assert_eq!(at_step(50, "busy", "approval_answered", ask("r2")), Some(90));
        assert_eq!(at_step(60, waits, "approval_needed", ask("r3")), Some(40));
        assert_eq!(at_step(70, "busy", "approval_answered", ask("r3")), Some(90));
        assert_eq!(at_step(78, "checking", "checking", json!({})), Some(22));
        assert_eq!(at_step(90, "idle", "turn_ended", json!({})), None);
    }

    #[test]
    fn states_done_and_handover_come_from_the_tasks() {
        let task = |id: &str, worker: &str, state: &str, from: Option<&str>, at_s: i64| TaskRow {
            id: id.into(),
            worker: worker.into(),
            prompt: "p".into(),
            state: state.into(),
            handed_from: from.map(str::to_owned),
            check: None,
            created_at: at(at_s),
            ..TaskRow::default()
        };
        let mut app = app(
            vec![
                worker("pi.p.w1", "human", 10),
                worker("agy.p.w1", "human", 10),
            ],
            vec![],
        );
        app.tasks = vec![
            // Before this process: an earlier worker of the same name.
            task("t0", "pi.p.w1", "done", None, 5),
            task("t1", "pi.p.w1", "cancelled", None, 11),
            task("t2", "agy.p.w1", "done", Some("t1"), 12),
        ];
        let of = |name: &str| app.worker(name).expect("worker");
        assert_eq!(app.shown(of("pi.p.w1")), Shown::Idle);
        assert_eq!(app.shown(of("agy.p.w1")), Shown::Done);
        assert_eq!(app.handed_from(of("agy.p.w1")), Some("pi.p.w1"));
        assert_eq!(app.handed_from(of("pi.p.w1")), None);
        assert_eq!(app.task_of(of("pi.p.w1")).as_deref(), Some("t1"));
    }

    pub fn press(app: &mut App, code: KeyCode, now: i64) -> Option<Action> {
        app.key(KeyEvent::new(code, KeyModifiers::NONE), now)
    }

    fn type_in(app: &mut App, text: &str) {
        for c in text.chars() {
            assert_eq!(press(app, KeyCode::Char(c), 10_000), None);
        }
    }

    fn selected(app: &App) -> &str {
        app.selected.as_ref().map_or("", NodeId::name)
    }

    #[test]
    fn arrows_walk_the_tree_and_fold_it() {
        let mut app = app(family(), vec![]);
        assert_eq!(selected(&app), "claude.p.w1");
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Down, 0);
        assert_eq!(selected(&app), "pi.p.w1");
        // Left folds a branch, then climbs.
        press(&mut app, KeyCode::Left, 0);
        assert_eq!(app.collapsed.len(), 1);
        assert_eq!(selected(&app), "pi.p.w1");
        press(&mut app, KeyCode::Down, 0);
        assert_eq!(selected(&app), "claude.p.1", "the folded child is skipped");
        press(&mut app, KeyCode::Up, 0);
        press(&mut app, KeyCode::Left, 0);
        assert_eq!(selected(&app), "claude.p.w1");
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        assert!(app.collapsed.is_empty());
        press(&mut app, KeyCode::Right, 0);
        assert_eq!(selected(&app), "agy.p.w1");
        for _ in 0..20 {
            press(&mut app, KeyCode::Down, 0);
        }
        assert_eq!(selected(&app), "opencode.p.w1");
    }

    #[test]
    fn the_graph_moves_by_layer_and_the_selection_stays_visible() {
        let mut app = app(family(), vec![]);
        press(&mut app, KeyCode::Char('g'), 0);
        assert_eq!(app.view, View::Graph);
        press(&mut app, KeyCode::Right, 0);
        assert_eq!(selected(&app), "opencode.p.w1");
        press(&mut app, KeyCode::Left, 0);
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Right, 0);
        assert_eq!(selected(&app), "pi.p.w1");
        press(&mut app, KeyCode::Down, 0);
        assert_eq!(selected(&app), "agy.p.w1");
        press(&mut app, KeyCode::Up, 0);
        press(&mut app, KeyCode::Char(' '), 0);
        press(&mut app, KeyCode::Down, 0);
        assert_eq!(selected(&app), "pi.p.w1", "folded");
        press(&mut app, KeyCode::Char(' '), 0);
        press(&mut app, KeyCode::Down, 0);

        // The timeline shows every worker and no root.
        press(&mut app, KeyCode::Char('t'), 0);
        assert_eq!(selected(&app), "agy.p.w1");
        // Back in a tree where an ancestor is folded: the selection goes to that ancestor.
        app.collapsed.insert(NodeId::Worker("claude.p.w1".into()));
        press(&mut app, KeyCode::Char('w'), 0);
        assert_eq!(selected(&app), "claude.p.w1");
        app.selected = Some(NodeId::Supervisor("human".into()));
        press(&mut app, KeyCode::Char('t'), 0);
        assert_eq!(selected(&app), "claude.p.w1");
    }

    #[test]
    fn enter_toggles_the_detail_and_q_quits() {
        let mut app = app(family(), vec![]);
        press(&mut app, KeyCode::Enter, 0);
        assert!(!app.detail_open);
        press(&mut app, KeyCode::Enter, 0);
        assert!(app.detail_open);
        assert_eq!(press(&mut app, KeyCode::Char('q'), 0), Some(Action::Quit));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.mode = Mode::ConfirmCancel {
            task: "t".into(),
            worker: "w".into(),
        };
        assert_eq!(app.key(ctrl_c, 0), Some(Action::Quit));
    }

    #[test]
    fn a_d_and_n_answer_the_request_on_the_card() {
        let mut app = app(
            family(),
            vec![
                approval("r1", "codex.p.w1", "ls"),
                approval("r2", "agy.p.w1", "git push"),
            ],
        );
        // The first waiting worker is selected; the card follows the selection.
        assert_eq!(selected(&app), "codex.p.w1");
        let answer = |id: &str, allow: bool, note: Option<&str>| {
            Some(Action::Approve {
                request_id: id.into(),
                allow,
                note: note.map(str::to_owned),
            })
        };
        assert_eq!(
            press(&mut app, KeyCode::Char('a'), 10_000),
            answer("r1", true, None)
        );
        press(&mut app, KeyCode::Down, 10_000);
        assert_eq!(selected(&app), "pi.p.w1");
        // From under the selected node.
        assert_eq!(
            press(&mut app, KeyCode::Char('d'), 10_000),
            answer("r2", false, None)
        );

        assert_eq!(press(&mut app, KeyCode::Char('n'), 10_000), None);
        type_in(&mut app, "not yetq");
        press(&mut app, KeyCode::Backspace, 10_000);
        assert_eq!(
            press(&mut app, KeyCode::Enter, 10_000),
            answer("r2", false, Some("not yet"))
        );
        assert_eq!(app.mode, Mode::Normal);

        press(&mut app, KeyCode::Char('n'), 10_000);
        assert_eq!(press(&mut app, KeyCode::Esc, 10_000), None);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn a_d_and_n_need_the_request_on_the_screen() {
        let mut app = app(family(), vec![approval("r1", "codex.p.w1", "git push")]);
        let why = |app: &App| app.notice(10_000).expect("notice").0.to_owned();
        // Not drawn at all: nothing answers it.
        app.seen.clear();
        for key in ['a', 'd', 'n'] {
            assert_eq!(press(&mut app, KeyCode::Char(key), 10_000), None, "{key}");
            assert!(why(&app).contains("not on screen"), "{}", why(&app));
            assert_eq!(app.mode, Mode::Normal);
        }
        // Cut: it may be denied, not allowed.
        app.seen.insert("r1".into(), Sight::Cut);
        assert_eq!(press(&mut app, KeyCode::Char('a'), 10_000), None);
        assert_eq!(
            why(&app),
            "allow needs the whole command on screen: widen the terminal or press enter for detail"
        );
        assert_eq!(
            app.notice_short(),
            Some("allow needs the whole command: press enter")
        );
        assert!(press(&mut app, KeyCode::Char('d'), 10_000).is_some());
        press(&mut app, KeyCode::Char('n'), 10_000);
        assert!(matches!(app.mode, Mode::Note { .. }));
        press(&mut app, KeyCode::Esc, 10_000);
        // A frame of another request says nothing about this one.
        app.seen = Seen::from([("r0".to_owned(), Sight::Whole)]);
        assert_eq!(press(&mut app, KeyCode::Char('a'), 10_000), None);
        see_all(&mut app);
        assert!(press(&mut app, KeyCode::Char('a'), 10_000).is_some());
        // A daemon that sends only the shortened copy allows nothing here.
        app.approvals[0].full = None;
        assert_eq!(press(&mut app, KeyCode::Char('a'), 10_000), None);
        assert!(why(&app).contains("only part"), "{}", why(&app));
        app.notify("done".into(), false, 10_000);
        assert_eq!(app.notice_short(), None);
    }

    #[test]
    fn enter_reads_a_request_whole_until_it_is_closed_or_answered() {
        let mut app = app(family(), vec![approval("r1", "agy.p.w1", "git push")]);
        // Shown whole and asked by another worker: enter still opens the events.
        app.selected = Some(NodeId::Worker("claude.p.w1".into()));
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!((app.reading.as_deref(), app.detail_open), (None, false));
        press(&mut app, KeyCode::Enter, 0);
        // Not shown whole: enter shows it.
        app.seen.insert("r1".into(), Sight::Cut);
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.reading.as_deref(), Some("r1"));
        // Nothing else moves while it is read, and esc closes it before anything else.
        for key in [KeyCode::Down, KeyCode::Char('f'), KeyCode::Char('c'), KeyCode::Char('t')] {
            assert_eq!(press(&mut app, key, 0), None);
        }
        assert_eq!((app.focus.as_deref(), app.view), (None, View::Tree));
        press(&mut app, KeyCode::Esc, 0);
        assert_eq!((app.reading.as_deref(), app.detail_open), (None, true));

        // In focus, enter goes inside the asking worker, where its request shows whole; from
        // there enter reads it, and each esc steps back one level.
        app.selected = Some(NodeId::Worker("agy.p.w1".into()));
        see_all(&mut app);
        press(&mut app, KeyCode::Char('f'), 0);
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.inside, Some(NodeId::Worker("agy.p.w1".into())));
        assert_eq!(app.reading, None);
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.reading.as_deref(), Some("r1"));
        press(&mut app, KeyCode::Esc, 0);
        assert!(app.inside.is_some(), "the first esc closes the request");
        press(&mut app, KeyCode::Esc, 0);
        assert!(app.inside.is_none() && app.focus.is_some(), "the second leaves the agent");
        press(&mut app, KeyCode::Enter, 0);
        press(&mut app, KeyCode::Enter, 0);
        // Another request arriving does not take its place.
        let two = vec![
            approval("r0", "codex.p.w1", "ls"),
            approval("r1", "agy.p.w1", "git push"),
        ];
        let update = |approvals| Update {
            workers: family(),
            approvals,
            ..Update::default()
        };
        app.apply(update(two), 20_000);
        assert_eq!(app.card_approval().map(|a| a.request_id.as_str()), Some("r1"));
        app.apply(update(vec![]), 21_000);
        assert_eq!(app.reading, None);
    }

    #[test]
    fn a_request_that_just_appeared_is_not_answered_by_the_key_in_flight() {
        let mut app = app(family(), vec![approval("r1", "codex.p.w1", "ls")]);
        app.apply(
            Update {
                workers: family(),
                approvals: vec![approval("r2", "codex.p.w1", "git push")],
                ..Update::default()
            },
            50_000,
        );
        see_all(&mut app);
        assert_eq!(press(&mut app, KeyCode::Char('a'), 50_100), None);
        assert!(
            app.notice(50_100)
                .expect("notice")
                .0
                .contains("just changed")
        );
        assert!(press(&mut app, KeyCode::Char('a'), 51_000).is_some());
    }

    fn cards(app: &App) -> Vec<(&str, Option<&str>)> {
        app.focus_cards()
            .into_iter()
            .map(|(w, parent)| (w.name.as_str(), parent))
            .collect()
    }

    #[test]
    fn f_focuses_the_supervisor_above_the_selection_and_esc_leaves() {
        let mut app = app(family(), vec![]);
        // From a nested worker, in the graph: the whole of human's subtree.
        press(&mut app, KeyCode::Char('g'), 0);
        app.selected = Some(NodeId::Worker("agy.p.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        assert_eq!(app.focus.as_deref(), Some("human"));
        assert_eq!(selected(&app), "agy.p.w1");
        assert_eq!(app.focus_position(), (1, 2));
        assert_eq!(
            cards(&app),
            [
                ("claude.p.w1", None),
                ("codex.p.w1", Some("claude.p.w1")),
                ("pi.p.w1", Some("claude.p.w1")),
                ("agy.p.w1", Some("pi.p.w1")),
            ]
        );
        assert_eq!(app.totals(), (4, 0, 1230));
        // The views wait until focus is left, and its folding is its own.
        for key in [KeyCode::Char('t'), KeyCode::Char(' ')] {
            press(&mut app, key, 0);
        }
        assert_eq!((app.view, app.detail_open), (View::Graph, true));
        assert!(app.collapsed.is_empty());
        // Enter goes inside the selected worker; esc comes back to focus.
        press(&mut app, KeyCode::Enter, 0);
        assert_eq!(app.inside, Some(NodeId::Worker("agy.p.w1".into())));
        press(&mut app, KeyCode::Esc, 0);
        assert_eq!((app.inside.as_ref(), app.focus.as_deref()), (None, Some("human")));
        press(&mut app, KeyCode::Esc, 0);
        assert_eq!((app.focus.as_deref(), app.view), (None, View::Graph));
        assert_eq!(selected(&app), "agy.p.w1");
        assert_eq!(app.totals(), (5, 0, 1230));

        // From the supervisor itself: its first card is selected.
        app.selected = Some(NodeId::Supervisor("claude.p.1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        assert_eq!(app.focus.as_deref(), Some("claude.p.1"));
        assert_eq!(cards(&app), [("opencode.p.w1", None)]);
        assert_eq!(selected(&app), "opencode.p.w1");

        // A folded branch shows whole when focused. The timeline does not focus.
        press(&mut app, KeyCode::Esc, 0);
        app.collapsed.insert(NodeId::Worker("claude.p.w1".into()));
        app.selected = Some(NodeId::Worker("claude.p.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        assert_eq!(cards(&app).len(), 4);
        press(&mut app, KeyCode::Esc, 0);
        press(&mut app, KeyCode::Char('t'), 0);
        press(&mut app, KeyCode::Char('f'), 0);
        assert_eq!(app.focus, None);
        assert!(app.notice(0).expect("notice").0.contains("tree and the graph"));
    }

    #[test]
    fn brackets_switch_supervisors_and_pick_a_waiting_card() {
        let mut rows = family();
        rows.push(worker("pi.q.w1", "claude.p.1", 5));
        let mut app = app(rows, vec![approval("r1", "pi.q.w1", "git push")]);
        app.selected = Some(NodeId::Worker("claude.p.w1".into()));
        press(&mut app, KeyCode::Char('['), 0);
        assert_eq!(app.focus, None, "only while focused");
        press(&mut app, KeyCode::Char('f'), 0);
        assert_eq!(app.card_approval().map(|a| a.worker.as_str()), None);
        press(&mut app, KeyCode::Char(']'), 0);
        assert_eq!(app.focus.as_deref(), Some("claude.p.1"));
        assert_eq!((app.focus_position(), selected(&app)), ((2, 2), "pi.q.w1"));
        assert_eq!(app.totals(), (2, 1, 0));
        press(&mut app, KeyCode::Char(']'), 0);
        assert_eq!(app.focus.as_deref(), Some("human"), "around the end");
        assert_eq!(selected(&app), "claude.p.w1");
        press(&mut app, KeyCode::Char('['), 0);
        assert_eq!(app.focus.as_deref(), Some("claude.p.1"));
    }

    #[test]
    fn focused_arrows_move_along_the_graph_and_keys_act_on_the_selected_one() {
        let mut rows = family();
        rows[1] = running(rows[1].clone(), "task-codex", "busy");
        let mut app = app(rows, vec![approval("r1", "agy.p.w1", "git push")]);
        app.selected = Some(NodeId::Worker("claude.p.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        // human > claude > (codex, pi > agy): down to the first child, along a layer, up to
        // the parent, and the supervisor at the top is a node too.
        for (key, on) in [
            (KeyCode::Down, "codex.p.w1"),
            (KeyCode::Right, "pi.p.w1"),
            (KeyCode::Right, "pi.p.w1"),
            (KeyCode::Down, "agy.p.w1"),
            (KeyCode::Down, "agy.p.w1"),
            (KeyCode::Up, "pi.p.w1"),
            (KeyCode::Left, "codex.p.w1"),
            (KeyCode::Up, "claude.p.w1"),
            (KeyCode::Up, "human"),
            (KeyCode::Up, "human"),
            (KeyCode::Down, "claude.p.w1"),
        ] {
            press(&mut app, key, 0);
            assert_eq!(selected(&app), on, "{key:?}");
        }
        // A request under the selected worker is not this card's.
        assert_eq!(press(&mut app, KeyCode::Char('a'), 10_000), None);
        assert!(app.notice(10_000).expect("notice").0.contains("on this card"));
        assert_eq!(press(&mut app, KeyCode::Char('c'), 10_000), None);
        assert_eq!(app.mode, Mode::Normal);

        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Char('c'), 0);
        assert_eq!(
            press(&mut app, KeyCode::Char('y'), 0),
            Some(Action::Cancel {
                task: "task-codex".into()
            })
        );
        press(&mut app, KeyCode::Char('h'), 0);
        type_in(&mut app, "pi");
        assert_eq!(
            press(&mut app, KeyCode::Enter, 10_000),
            Some(Action::Handover {
                task: "task-codex".into(),
                to: "pi".into()
            })
        );
        press(&mut app, KeyCode::Right, 0);
        press(&mut app, KeyCode::Down, 0);
        assert_eq!(
            press(&mut app, KeyCode::Char('d'), 10_000),
            Some(Action::Approve {
                request_id: "r1".into(),
                allow: false,
                note: None
            })
        );
        // Esc closes a prompt before it leaves focus.
        press(&mut app, KeyCode::Char('n'), 10_000);
        press(&mut app, KeyCode::Esc, 10_000);
        assert!(app.focus.is_some());
    }

    #[test]
    fn focus_takes_a_supervisor_a_worker_or_a_project_and_ends_with_its_workers() {
        let mut rows = family();
        rows[4].project = "other".into();
        let mut app = app(rows.clone(), vec![]);
        for (name, supervisor, on) in [
            ("claude.p.1", "claude.p.1", "opencode.p.w1"),
            ("agy.p.w1", "human", "agy.p.w1"),
            ("other", "claude.p.1", "opencode.p.w1"),
            ("p", "human", "claude.p.w1"),
            ("human", "human", "claude.p.w1"),
        ] {
            app.focus_named(name).expect(name);
            assert_eq!(app.focus.as_deref(), Some(supervisor), "{name}");
            assert_eq!(selected(&app), on, "{name}");
        }
        assert_eq!(
            app.focus_named("nobody"),
            Err("no supervisor, worker or project named nobody".into())
        );
        assert_eq!(app.focus.as_deref(), Some("human"));
        assert_eq!(selected(&app), "claude.p.w1", "a failed lookup changes nothing");

        // `--focus` waits for the first read.
        let mut later = App::new("box".into(), UtcOffset::UTC);
        later.wanted_focus = Some("other".into());
        let update = |workers| Update {
            workers,
            ..Update::default()
        };
        later.apply(update(rows.clone()), 0);
        assert_eq!(later.focus.as_deref(), Some("claude.p.1"));
        rows.pop();
        later.apply(update(rows), 0);
        assert_eq!(later.focus, None);
        assert!(later.notice(0).expect("notice").0.contains("no workers any more"));
    }

    #[test]
    fn activity_is_of_the_focused_workers_in_order_and_once() {
        let mut app = app(family(), vec![]);
        let tool = |seq, worker: &str, task: &str, command: &str| {
            event(seq, 100, worker, task, "tool", json!({ "name": command }))
        };
        let update = Update {
            workers: family(),
            events: vec![
                event(1, -5, "pi.p.w1", "", "exited", json!({})),
                event(3, 100, "pi.p.w1", "t1", "approval_needed", json!({})),
                event(4, 100, "pi.p.w1", "t1", "started", json!({})),
                event(6, 100, "opencode.p.w1", "t9", "turn_ended", json!({})),
            ],
            tools: vec![tool(5, "pi.p.w1", "t1", "b"), tool(2, "pi.p.w1", "t1", "a")],
            ..Update::default()
        };
        app.apply(update, 0);
        let again = Update {
            workers: family(),
            tools: vec![tool(5, "pi.p.w1", "t1", "b")],
            ..Update::default()
        };
        app.apply(again, 0);
        app.focus_named("human").expect("focus");
        let seqs: Vec<i64> = app.focus_activity().iter().map(|e| e.seq).collect();
        // Not the earlier worker of the same name (1), not `started`, not another subtree (6).
        assert_eq!(seqs, [2, 3, 5]);
        assert_eq!(app.latest_tool("pi.p.w1", "t1").map(|e| e.seq), Some(5));
        assert_eq!(app.latest_tool("pi.p.w1", "t2").map(|e| e.seq), None);
        for seq in 10..100 {
            app.keep(&tool(seq, "pi.p.w1", "t1", "c"));
        }
        assert_eq!(app.focus_activity().len(), ACTIVITY);
    }

    #[test]
    fn cancel_asks_first_and_handover_asks_for_a_target() {
        let mut rows = family();
        rows[0] = running(rows[0].clone(), "task-1", "busy");
        let mut app = app(rows, vec![]);
        press(&mut app, KeyCode::Char('c'), 0);
        assert_eq!(press(&mut app, KeyCode::Char('n'), 0), None);
        assert_eq!(app.mode, Mode::Normal);
        press(&mut app, KeyCode::Char('c'), 0);
        assert_eq!(
            press(&mut app, KeyCode::Char('y'), 0),
            Some(Action::Cancel {
                task: "task-1".into()
            })
        );

        press(&mut app, KeyCode::Char('h'), 0);
        assert_eq!(press(&mut app, KeyCode::Enter, 0), None, "no target");
        press(&mut app, KeyCode::Char('h'), 0);
        type_in(&mut app, "codex");
        assert_eq!(
            press(&mut app, KeyCode::Enter, 0),
            Some(Action::Handover {
                task: "task-1".into(),
                to: "codex".into()
            })
        );

        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Char('c'), 0);
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.notice(0).expect("notice").0.contains("no running task"));
    }
}
