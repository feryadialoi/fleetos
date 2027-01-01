//! SQLite store for fleetosd: registered endpoints and every message. DESIGN.md sections 3 and 6.
//!
//! Messages are kept in insertion order (`seq`). Reading a message through `take_unread`
//! marks it read in the same transaction, so two waiters never both receive it.

use std::path::Path;

mod pages;
pub use pages::{KEPT_VERSIONS, NewVersion, PageRow, VersionRow};

use fleetos_proto::{AgentKind, AskState, Envelope, MessageKind, Permissions};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

mod alerts;
pub use alerts::Device;
mod rewind;
mod search;
pub use rewind::{Rewind, Turn};
pub use search::Found;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored envelope is not valid json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stored value is invalid: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// One agent session known to the daemon. DESIGN.md section 4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub name: String,
    pub kind: AgentKind,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub live: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub registered_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen: OffsetDateTime,
}

/// A session the person had in a terminal of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnSession {
    pub session: String,
    pub kind: String,
    /// The endpoint it was.
    pub name: String,
    pub cwd: String,
    pub title: Option<String>,
    pub model: Option<String>,
    /// Unix seconds.
    pub used_at: i64,
}

/// What [`Store::take_unread_with`] does with one unread message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Return it and mark it read.
    Take,
    /// Mark it read without returning it.
    Drop,
    /// Keep it unread.
    Leave,
}

/// An envelope plus where the daemon routed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub to_endpoint: String,
    pub read: bool,
    /// An ask's delivery state (DESIGN.md section 5.1); none for other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<AskState>,
    /// The answerer's latest progress line on an open ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
}

/// One unit of work dispatched to a worker. DESIGN.md section 9.3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    pub worker: String,
    pub supervisor: String,
    pub prompt: String,
    /// `supervisor` or `human`: who may answer the worker's permission requests.
    pub approvals: String,
    /// Optional automatic approval policy, such as `worktree`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// The dispatch's `hold`, None when not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<bool>,
    /// queued, running, awaiting_approval, done, cancelled, failed
    pub state: String,
    pub result: Option<String>,
    pub usage: Option<serde_json::Value>,
    pub check: Option<String>,
    /// The worker's final text after a cancel with wrap-up. DESIGN.md section 9.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
    /// The task this one took over from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_from: Option<Uuid>,
    /// Paths outside the worker's directory its supervisor allowed under the worktree policy.
    #[serde(default, skip_serializing_if = "AllowPaths::is_empty")]
    pub allow: AllowPaths,
    /// The finish condition the dispatch gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<String>,
    /// "json" when the task's final text ends with a JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expects: Option<String>,
    /// The shape asked for, as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    /// Steps without a file change before the worker is steered; None = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// The JSON object parsed from the final text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_json: Option<serde_json::Value>,
    /// Which repo, branch and pull request the task is about, and whose it is (DESIGN.md 16.15).
    #[serde(flatten)]
    pub owner: Owner,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// What a task is about: the repo and branch its worker is in, the pull request it names, and
/// whether the worker implements it or reviews it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// The worker's git remote, as `origin` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// A pull request URL or number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// `implementer` or `reviewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Paths a task's worker may use outside its own directory, by what it may do there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowPaths {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write: Vec<String>,
}

impl AllowPaths {
    pub fn is_empty(&self) -> bool {
        self.read.is_empty() && self.write.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worker {
    pub name: String,
    pub kind: AgentKind,
    pub project: String,
    pub cwd: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub supervisor: String,
    /// Who is above it: the root supervisor, which is no worker, then each worker down to its
    /// own supervisor, so the length is its depth. Kept from the spawn, as a worker above it
    /// may be gone later. Empty in a row older than the column.
    #[serde(default)]
    pub lineage: Vec<String>,
    pub session: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub exited: bool,
    /// How its permission requests are answered. Ask in a row older than the column.
    #[serde(default)]
    pub permissions: Permissions,
    /// Whether `[policy] hold` rules apply to it under auto. True in a row older than the column.
    #[serde(default = "default_hold")]
    pub hold: bool,
    /// Whether it runs its real TUI in a terminal: asked at spawn (`interactive`), or `None` to
    /// follow config `[workers] terminal`.
    #[serde(default)]
    pub terminal: Option<bool>,
    /// Whether it starts every MCP server the user's own session has, claude.ai connectors
    /// included, instead of only `[workers] mcp` (spawn `mcp: "all"`, DESIGN.md 16.32).
    #[serde(default)]
    pub mcp_all: bool,
    /// The options of the agent's own program given at its spawn (specs/agent-args.md); those of
    /// config.toml are added at each start.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
}

fn default_hold() -> bool {
    true
}

impl Task {
    pub fn is_finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "cancelled" | "failed")
    }
}

/// One thing that happened to a worker or task, in order. `seq` is the watch cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvent {
    pub seq: i64,
    pub task: Option<Uuid>,
    pub worker: String,
    pub kind: String,
    pub data: serde_json::Value,
    /// The model the worker ran when this was recorded: empty when it had none to name, and
    /// `None` in a row older than the column.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

fn event_from_row(r: &Row<'_>) -> rusqlite::Result<TaskEvent> {
    let task: Option<String> = r.get(1)?;
    let data: String = r.get(4)?;
    Ok(TaskEvent {
        seq: r.get(0)?,
        task: task.and_then(|t| t.parse().ok()),
        worker: r.get(2)?,
        kind: r.get(3)?,
        data: serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
        at: parse_ts(&r.get::<_, String>(5)?)?,
        model: r.get(6)?,
    })
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<Task> {
    let id: String = row.get("id")?;
    Ok(Task {
        id: id.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        worker: row.get("worker")?,
        supervisor: row.get("supervisor")?,
        prompt: row.get("prompt")?,
        approvals: row.get("approvals")?,
        policy: row.get("policy")?,
        hold: row.get::<_, Option<i64>>("hold")?.map(|v| v != 0),
        state: row.get("state")?,
        result: row.get("result")?,
        usage: row
            .get::<_, Option<String>>("usage")?
            .map(|s| serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)),
        check: row.get("check")?,
        handoff: row.get("handoff")?,
        handed_from: row
            .get::<_, Option<String>>("handed_from")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
        allow: row
            .get::<_, Option<String>>("allow")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        done_when: row.get("done_when")?,
        expects: row.get("expects")?,
        shape: row.get("shape")?,
        max_steps: row.get("max_steps")?,
        result_json: row
            .get::<_, Option<String>>("result_json")?
            .and_then(|s| serde_json::from_str(&s).ok()),
        owner: Owner {
            repo: row.get("repo")?,
            branch: row.get("branch")?,
            pr: row.get("pr")?,
            role: row.get("role")?,
        },
        created_at: parse_ts(&row.get::<_, String>("created_at")?)?,
        updated_at: parse_ts(&row.get::<_, String>("updated_at")?)?,
    })
}

/// When a measure ended, as SQL over a `metrics` row, NULL while it has not: an ask when it was
/// answered, an approval when it was answered, a wake or task when it ended. A tell, a reply
/// and a refusal never end, so they count by their start. The same text as the expression of
/// the `metrics_end` index, so that index serves it.
const METRIC_END: &str = "CASE kind WHEN 'message' THEN json_extract(data, '$.replied') WHEN 'approval' THEN json_extract(data, '$.answered') ELSE json_extract(data, '$.ended') END";

/// One measured thing, for `fleetos stats` (DESIGN.md section 16.4): a message, a wake, a task,
/// an approval or a refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metric {
    pub kind: String,
    /// The message, ask, task or request it is of.
    pub id: String,
    /// When it began (created, queued, asked), in Unix milliseconds.
    pub at: i64,
    /// What it was and its later times, in Unix milliseconds. A time that has not come is
    /// absent.
    pub data: serde_json::Value,
}

pub struct NewEndpoint<'a> {
    pub kind: AgentKind,
    pub project: &'a str,
    pub session: Option<&'a str>,
    pub cwd: Option<&'a str>,
    /// Claim this exact name, as a woken turn does with the name fleetosd gave it.
    /// Ignored when that name is live already.
    pub name: Option<&'a str>,
}

/// Work that runs on a timetable (DESIGN.md section 16.20). `spec` holds what a run spawns
/// and dispatches: kind, tier or model, cwd, prompt, check, permissions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub name: String,
    /// Five cron fields: minute hour day-of-month month day-of-week.
    pub cron: String,
    /// Why it exists, in the words of whoever made it.
    pub why: String,
    pub spec: serde_json::Value,
    /// `proposed` (an agent made it; it never runs until approved), `on` or `off`.
    pub state: String,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub approved_at: Option<OffsetDateTime>,
    /// Due times up to and including this one have been run or recorded as missed.
    #[serde(with = "time::serde::rfc3339")]
    pub handled_until: OffsetDateTime,
}

/// One due time of a schedule: run, missed, or why it could not start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub id: i64,
    pub schedule: String,
    #[serde(with = "time::serde::rfc3339")]
    pub due_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub ran_at: Option<OffsetDateTime>,
    /// `running`, then the task's end (`done`, `failed`, `cancelled`); `missed` for a due time
    /// passed while the daemon was down, `error` for a run that could not start, `lost` for one
    /// whose daemon ended under it.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How a command schedule's command went: its pass or fail summary (DESIGN.md 16.30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// What started it, for an automation with a trigger (specs/triggers.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<serde_json::Value>,
}

/// One run of a script (DESIGN.md 16.34).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRun {
    pub id: String,
    /// Who it acts as.
    pub caller: String,
    pub code: String,
    /// `running`, then `done`, `failed`, `cancelled` or `interrupted` (its daemon ended).
    pub state: String,
    /// What the script returned, as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub calls: u32,
    pub cpu_ms: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
}

/// What a script did: a `fleetos` call and its answer, a `console.log` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStep {
    pub seq: i64,
    pub kind: String,
    pub text: String,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

/// A paired host of the mesh. DESIGN.md section 12.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    /// This machine's name for it, used in addresses: `pi@@vps`.
    pub label: String,
    /// SHA-256 of its certificate, lowercase hex.
    pub fingerprint: String,
    /// Where to dial it. `None` for a host that only dials in (behind NAT).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// Whether this host may control the workers on this machine (DESIGN.md section 9.6).
    #[serde(default)]
    pub control: bool,
    /// Set by `fleetos login` (specs/console-access.md): `owner` where this computer lets that
    /// host's signed-in owner act as its person, `computer` where that host let us.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// When it last connected or disconnected, in unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_at: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    pub paired_at: OffsetDateTime,
}

pub struct Store {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS endpoints (
    name          TEXT PRIMARY KEY,
    kind          TEXT NOT NULL,
    project       TEXT NOT NULL,
    session       TEXT,
    cwd           TEXT,
    model         TEXT,
    live          INTEGER NOT NULL,
    registered_at TEXT NOT NULL,
    last_seen     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread      TEXT NOT NULL,
    to_endpoint TEXT NOT NULL,
    read_at     TEXT,
    envelope    TEXT NOT NULL,
    state       TEXT,
    progress    TEXT
);
CREATE INDEX IF NOT EXISTS messages_inbox ON messages (to_endpoint, read_at);
CREATE INDEX IF NOT EXISTS messages_thread ON messages (thread);
CREATE TABLE IF NOT EXISTS tasks (
    id         TEXT PRIMARY KEY,
    worker     TEXT NOT NULL,
    supervisor TEXT NOT NULL,
    prompt     TEXT NOT NULL,
    approvals  TEXT NOT NULL,
    policy     TEXT,
    state      TEXT NOT NULL,
    result     TEXT,
    usage      TEXT,
    \"check\"    TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    handoff     TEXT,
    handed_from TEXT,
    root        TEXT,
    usage_at    INTEGER
);
CREATE TABLE IF NOT EXISTS workers (
 name TEXT PRIMARY KEY, kind TEXT NOT NULL, project TEXT NOT NULL, cwd TEXT NOT NULL,
 model TEXT, effort TEXT, supervisor TEXT NOT NULL, session TEXT, started_at TEXT NOT NULL,
 worktree TEXT, branch TEXT, exited INTEGER NOT NULL DEFAULT 0, lineage TEXT,
 permissions TEXT, hold INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS events (
    seq    INTEGER PRIMARY KEY AUTOINCREMENT,
    task   TEXT,
    worker TEXT NOT NULL,
    kind   TEXT NOT NULL,
    data   TEXT NOT NULL,
    at     TEXT NOT NULL,
    model  TEXT
);
CREATE INDEX IF NOT EXISTS events_task ON events (task, seq);
CREATE INDEX IF NOT EXISTS events_worker ON events (worker, seq);
CREATE TABLE IF NOT EXISTS pruned_usage (
    root     TEXT NOT NULL,
    usage_at INTEGER,
    tokens   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS hosts (
    label       TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL UNIQUE,
    addr        TEXT,
    paired_at   TEXT NOT NULL,
    control     INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS web_owners (
    email TEXT PRIMARY KEY,
    sub   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS own_sessions (
    session TEXT PRIMARY KEY,
    kind    TEXT NOT NULL,
    name    TEXT NOT NULL,
    cwd     TEXT NOT NULL,
    title   TEXT,
    model   TEXT,
    used_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS web_sessions (
    hash       TEXT PRIMARY KEY,
    email      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS metrics (
    seq  INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    id   TEXT NOT NULL,
    at   INTEGER NOT NULL,
    data TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS metrics_id ON metrics (kind, id);
CREATE INDEX IF NOT EXISTS metrics_at ON metrics (at);
CREATE INDEX IF NOT EXISTS metrics_end ON metrics ((CASE kind WHEN 'message' THEN json_extract(data, '$.replied') WHEN 'approval' THEN json_extract(data, '$.answered') ELSE json_extract(data, '$.ended') END));
CREATE TABLE IF NOT EXISTS outbox (
    seq      INTEGER PRIMARY KEY AUTOINCREMENT,
    id       TEXT NOT NULL UNIQUE,
    host     TEXT NOT NULL,
    envelope TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS schedules (
    name          TEXT PRIMARY KEY,
    cron          TEXT NOT NULL,
    why           TEXT NOT NULL,
    spec          TEXT NOT NULL,
    state         TEXT NOT NULL,
    created_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    approved_at   TEXT,
    handled_until TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS schedule_runs (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    schedule TEXT NOT NULL,
    due_at   TEXT NOT NULL,
    ran_at   TEXT,
    outcome  TEXT NOT NULL,
    worker   TEXT,
    task     TEXT,
    note     TEXT,
    output   TEXT
);
CREATE INDEX IF NOT EXISTS schedule_runs_of ON schedule_runs (schedule, id);
CREATE TABLE IF NOT EXISTS script_runs (
    id         TEXT PRIMARY KEY,
    caller     TEXT NOT NULL,
    code       TEXT NOT NULL,
    state      TEXT NOT NULL,
    result     TEXT,
    error      TEXT,
    calls      INTEGER NOT NULL DEFAULT 0,
    cpu_ms     INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    ended_at   TEXT
);
CREATE INDEX IF NOT EXISTS script_runs_state ON script_runs (state);
CREATE TABLE IF NOT EXISTS script_steps (
    seq  INTEGER PRIMARY KEY AUTOINCREMENT,
    run  TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS script_steps_of ON script_steps (run, seq);
CREATE TABLE IF NOT EXISTS plans (
    id         TEXT PRIMARY KEY,
    data       TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS hooks (
    repo   TEXT PRIMARY KEY,
    secret TEXT NOT NULL,
    at     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS computers (
    label TEXT PRIMARY KEY,
    name  TEXT,
    agent TEXT
);
CREATE TABLE IF NOT EXISTS hook_events (
    seq   INTEGER PRIMARY KEY AUTOINCREMENT,
    host  TEXT NOT NULL,
    event TEXT NOT NULL,
    at    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS alert_devices (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    endpoint    TEXT NOT NULL UNIQUE,
    p256dh      TEXT NOT NULL,
    auth        TEXT NOT NULL,
    added_at    TEXT NOT NULL,
    last_at     TEXT,
    front_until INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS alert_sent (key TEXT PRIMARY KEY, at TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS alert_flags (name TEXT PRIMARY KEY) WITHOUT ROWID;
";

/// What the person accepted or dismissed (specs/web-console.md R-002): `task:<id>`, `run:<id>`.
const HANDLED: &str =
    "CREATE TABLE handled (what TEXT PRIMARY KEY, at TEXT NOT NULL) WITHOUT ROWID";

/// Add the columns a table gained after it first shipped: `CREATE TABLE IF NOT EXISTS` leaves
/// an older table as it is.
fn migrate(conn: &Connection) -> Result<()> {
    let add = |table: &str, column: &str, ty: &str| -> Result<()> {
        let present: bool = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |r| r.get(0),
        )?;
        if !present {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN \"{column}\" {ty}"),
                [],
            )?;
        }
        Ok(())
    };
    add("hosts", "control", "INTEGER NOT NULL DEFAULT 0")?;
    add("hosts", "link", "TEXT")?;
    add("hosts", "seen_at", "INTEGER")?;
    add("workers", "worktree", "TEXT")?;
    add("workers", "branch", "TEXT")?;
    add("workers", "exited", "INTEGER NOT NULL DEFAULT 0")?;
    for column in ["policy", "usage", "check", "handoff", "handed_from"] {
        add("tasks", column, "TEXT")?;
    }
    add("events", "model", "TEXT")?;
    add("workers", "lineage", "TEXT")?;
    add("tasks", "root", "TEXT")?;
    add("endpoints", "model", "TEXT")?;
    add("tasks", "usage_at", "INTEGER")?;
    add("messages", "state", "TEXT")?;
    add("messages", "progress", "TEXT")?;
    add("tasks", "allow", "TEXT")?;
    add("workers", "permissions", "TEXT")?;
    add("workers", "hold", "INTEGER NOT NULL DEFAULT 1")?;
    add("workers", "terminal", "INTEGER")?;
    add("workers", "mcp_all", "INTEGER")?;
    add("workers", "args", "TEXT")?;
    add("tasks", "hold", "INTEGER")?;
    for column in ["done_when", "expects", "shape", "result_json"] {
        add("tasks", column, "TEXT")?;
    }
    add("tasks", "max_steps", "INTEGER")?;
    add("schedule_runs", "output", "TEXT")?;
    add("schedule_runs", "event", "TEXT")?;
    for column in ["repo", "branch", "pr", "role"] {
        add("tasks", column, "TEXT")?;
    }
    let tracked: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'handled'",
        [],
        |r| r.get(0),
    )?;
    if !tracked {
        // Work that ended before it could be marked counts as handled (R-004). One transaction:
        // a table made without its rows would list all of it as new.
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE; {HANDLED};
             INSERT INTO handled SELECT 'task:' || id, updated_at FROM tasks
                WHERE state IN ('done', 'cancelled', 'failed');
             COMMIT;"
        ))?;
    }
    Ok(())
}

/// Every token of one `tasks` row, as SQL, the cached ones too.
const TASK_TOKENS: &str = "COALESCE(json_extract(usage, '$.input_tokens'), 0) + COALESCE(json_extract(usage, '$.output_tokens'), 0) + COALESCE(json_extract(usage, '$.cached_tokens'), 0)";

fn ts(t: OffsetDateTime) -> Result<String> {
    t.format(&Rfc3339)
        .map_err(|e| StoreError::Invalid(e.to_string()))
}

/// A time as the integer columns keep it: milliseconds since the Unix epoch.
pub fn unix_ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}

fn parse_ts(s: &str) -> rusqlite::Result<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn endpoint_from_row(row: &Row<'_>) -> rusqlite::Result<Endpoint> {
    let kind: String = row.get("kind")?;
    Ok(Endpoint {
        name: row.get("name")?,
        kind: AgentKind::stored(&kind).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        project: row.get("project")?,
        session: row.get("session")?,
        cwd: row.get("cwd")?,
        model: row.get("model")?,
        live: row.get::<_, i64>("live")? != 0,
        registered_at: parse_ts(&row.get::<_, String>("registered_at")?)?,
        last_seen: parse_ts(&row.get::<_, String>("last_seen")?)?,
    })
}

/// Endpoint names are `kind.project.n`; keep the project part free of address separators.
pub fn clean_project(project: &str) -> String {
    let cleaned: String = project
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-']).to_owned();
    if cleaned.is_empty() {
        "default".to_owned()
    } else {
        cleaned
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(pages::SCHEMA)?;
        migrate(&conn)?;
        search::prepare(&conn)?;
        rewind::prepare(&conn)?;
        Ok(Store { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(pages::SCHEMA)?;
        migrate(&conn)?;
        search::prepare(&conn)?;
        rewind::prepare(&conn)?;
        Ok(Store { conn })
    }

    pub fn insert_worker(&self, w: &Worker) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO workers (name,kind,project,cwd,model,effort,supervisor,session,started_at,worktree,branch,exited,lineage,permissions,hold,terminal,mcp_all,args) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)", params![w.name,w.kind.as_str(),w.project,w.cwd,w.model,w.effort,w.supervisor,w.session,ts(w.started_at)?,w.worktree,w.branch,w.exited as i64,serde_json::json!(w.lineage).to_string(),w.permissions.as_str(),w.hold as i64,w.terminal.map(i64::from),w.mcp_all as i64,serde_json::json!(w.args).to_string()])?;
        Ok(())
    }
    pub fn set_worker_lineage(&self, name: &str, lineage: &[String]) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET lineage = ?2 WHERE name = ?1",
            params![name, serde_json::json!(lineage).to_string()],
        )?;
        Ok(())
    }
    /// Move a worker under `supervisor`, with `lineage` above it (`fleetos adopt`).
    pub fn set_worker_supervisor(
        &self,
        name: &str,
        supervisor: &str,
        lineage: &[String],
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET supervisor = ?2, lineage = ?3 WHERE name = ?1",
            params![name, supervisor, serde_json::json!(lineage).to_string()],
        )?;
        Ok(())
    }

    /// The unfinished tasks of `worker` now go to `supervisor` (`fleetos adopt`), under the
    /// root supervisor `root`. Returns their ids.
    pub fn set_open_tasks_supervisor(
        &self,
        worker: &str,
        supervisor: &str,
        root: &str,
    ) -> Result<Vec<Uuid>> {
        let mut stmt = self.conn.prepare(
            "UPDATE tasks SET supervisor = ?2, root = ?3 WHERE worker = ?1
             AND state IN ('queued', 'running', 'awaiting_approval', 'checking') RETURNING id",
        )?;
        let ids = stmt
            .query_map(params![worker, supervisor, root], |r| r.get::<_, String>(0))?
            .filter_map(|id| id.ok()?.parse().ok())
            .collect();
        Ok(ids)
    }

    /// The unfinished tasks of `worker` now count under the root supervisor `root`.
    pub fn set_open_tasks_root(&self, worker: &str, root: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET root = ?2 WHERE worker = ?1
             AND state IN ('queued', 'running', 'awaiting_approval', 'checking')",
            params![worker, root],
        )?;
        Ok(())
    }

    pub fn worker_session(&self, name: &str, session: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET session=COALESCE(?2, session) WHERE name=?1",
            params![name, session],
        )?;
        Ok(())
    }
    /// Keep the model the worker's CLI says it runs, so a restart asks for it again.
    pub fn worker_model(&self, name: &str, model: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET model = ?2 WHERE name = ?1",
            params![name, model],
        )?;
        Ok(())
    }
    pub fn set_worker_exited(&self, name: &str, exited: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET exited = ?2 WHERE name = ?1",
            params![name, exited as i64],
        )?;
        Ok(())
    }
    pub fn delete_worker(&self, name: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM workers WHERE name=?1", params![name])?;
        Ok(())
    }
    pub fn workers(&self) -> Result<Vec<Worker>> {
        let mut stmt = self.conn.prepare("SELECT * FROM workers ORDER BY name")?;
        let rows = stmt
            .query_map([], |r| {
                let kind: String = r.get("kind")?;
                Ok(Worker {
                    name: r.get("name")?,
                    kind: AgentKind::stored(&kind).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    project: r.get("project")?,
                    cwd: r.get("cwd")?,
                    model: r.get("model")?,
                    effort: r.get("effort")?,
                    supervisor: r.get("supervisor")?,
                    lineage: r
                        .get::<_, Option<String>>("lineage")?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default(),
                    session: r.get("session")?,
                    started_at: parse_ts(&r.get::<_, String>("started_at")?)?,
                    worktree: r.get("worktree")?,
                    branch: r.get("branch")?,
                    exited: r.get::<_, i64>("exited")? != 0,
                    permissions: r
                        .get::<_, Option<String>>("permissions")?
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_default(),
                    hold: r.get::<_, i64>("hold")? != 0,
                    terminal: r.get::<_, Option<i64>>("terminal")?.map(|v| v != 0),
                    mcp_all: r.get::<_, Option<i64>>("mcp_all")?.unwrap_or(0) != 0,
                    args: r
                        .get::<_, Option<String>>("args")?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// On daemon start no connection is open yet, so no endpoint can be live.
    pub fn mark_all_idle(&self) -> Result<usize> {
        Ok(self
            .conn
            .execute("UPDATE endpoints SET live = 0 WHERE live = 1", [])?)
    }

    /// Register a live endpoint. It claims `new.name` when that is given and not live; otherwise
    /// it takes the lowest `kind.project.n` that is neither live nor holding a resumable session
    /// (a woken endpoint keeps its session so a later ask can resume it).
    pub fn register(&mut self, new: NewEndpoint<'_>, now: OffsetDateTime) -> Result<Endpoint> {
        let project = clean_project(new.project);
        let tx = self.conn.transaction()?;
        let claimed = match new.name {
            Some(n) => tx
                .query_row(
                    "SELECT live FROM endpoints WHERE name = ?1",
                    params![n],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_none_or(|live| live == 0)
                .then(|| n.to_owned()),
            None => None,
        };
        let name = match claimed {
            Some(n) => n,
            None => {
                let taken: Vec<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT name FROM endpoints
                         WHERE kind = ?1 AND project = ?2 AND (live = 1 OR session IS NOT NULL)",
                    )?;
                    stmt.query_map(params![new.kind.as_str(), project], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                lowest_free(new.kind, &project, &taken)?
            }
        };
        let now_s = ts(now)?;
        tx.execute(
            "INSERT INTO endpoints (name, kind, project, session, cwd, live, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6)
             ON CONFLICT (name) DO UPDATE SET
                session = COALESCE(excluded.session, endpoints.session),
                cwd = COALESCE(excluded.cwd, endpoints.cwd), live = 1,
                registered_at = excluded.registered_at, last_seen = excluded.last_seen",
            params![name, new.kind.as_str(), project, new.session, new.cwd, now_s],
        )?;
        tx.commit()?;
        self.endpoint(&name)?
            .ok_or_else(|| StoreError::Invalid(format!("endpoint {name} vanished")))
    }

    /// Create an idle endpoint for a woken turn, under a name no endpoint has used.
    pub fn create_idle(
        &mut self,
        kind: AgentKind,
        project: &str,
        cwd: &str,
        session: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Endpoint> {
        let project = clean_project(project);
        let tx = self.conn.transaction()?;
        let taken: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT name FROM endpoints WHERE kind = ?1 AND project = ?2")?;
            stmt.query_map(params![kind.as_str(), project], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let name = lowest_free(kind, &project, &taken)?;
        let now_s = ts(now)?;
        tx.execute(
            "INSERT INTO endpoints (name, kind, project, session, cwd, live, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
            params![name, kind.as_str(), project, session, cwd, now_s],
        )?;
        tx.commit()?;
        self.endpoint(&name)?
            .ok_or_else(|| StoreError::Invalid(format!("endpoint {name} vanished")))
    }

    pub fn set_session(&self, name: &str, session: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE endpoints SET session = ?2 WHERE name = ?1",
            params![name, session],
        )?;
        Ok(())
    }

    /// Remember the session the endpoint `name` has in the person's own terminal, used `now`: it can
    /// go on in FleetOS after it ended there. The endpoint's name may be another session's by then.
    pub fn own_session_used(&self, name: &str, session: &str, title: Option<&str>, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT INTO own_sessions (session, kind, name, cwd, title, model, used_at)
             SELECT ?2, kind, name, cwd, ?3, model, ?4 FROM endpoints WHERE name = ?1 AND cwd IS NOT NULL
             ON CONFLICT (session) DO UPDATE SET name = excluded.name, cwd = excluded.cwd,
                title = COALESCE(excluded.title, title), model = COALESCE(excluded.model, model), used_at = excluded.used_at",
            params![name, session, title, now.unix_timestamp()],
        )?;
        Ok(())
    }

    /// The last session the endpoint `name` was seen to have in the person's own terminal.
    pub fn last_own_session(&self, name: &str) -> Result<Option<String>> {
        let sql = "SELECT session FROM own_sessions WHERE name = ?1 ORDER BY used_at DESC LIMIT 1";
        Ok(self.conn.query_row(sql, params![name], |r| r.get(0)).optional()?)
    }

    /// The sessions of the person's own terminals used after `since`, the latest first.
    pub fn own_sessions(&self, since: OffsetDateTime, limit: u32) -> Result<Vec<OwnSession>> {
        let mut stmt = self.conn.prepare(
            "SELECT session, kind, name, cwd, title, model, used_at FROM own_sessions
             WHERE used_at > ?1 ORDER BY used_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since.unix_timestamp(), limit], |r| {
            Ok(OwnSession {
                session: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                cwd: r.get(3)?,
                title: r.get(4)?,
                model: r.get(5)?,
                used_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record the model an endpoint's hooks last saw it run.
    pub fn set_endpoint_model(&self, name: &str, model: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE endpoints SET model = ?2 WHERE name = ?1",
            params![name, model],
        )?;
        Ok(())
    }

    /// The most recent cwd any endpoint of `project` reported.
    pub fn project_cwd(&self, project: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT cwd FROM endpoints WHERE project = ?1 AND cwd IS NOT NULL
                 ORDER BY last_seen DESC LIMIT 1",
                params![clean_project(project)],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn insert_task(&self, t: &Task) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tasks (id, worker, supervisor, prompt, approvals, policy, state, result, usage, \"check\", created_at, updated_at, handoff, handed_from, allow, done_when, expects, shape, max_steps, result_json, repo, branch, pr, role, hold)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
            params![
                t.id.to_string(),
                t.worker,
                t.supervisor,
                t.prompt,
                t.approvals,
                t.policy,
                t.state,
                t.result,
                t.usage.as_ref().map(serde_json::Value::to_string),
                t.check,
                ts(t.created_at)?,
                ts(t.updated_at)?,
                t.handoff,
                t.handed_from.map(|id| id.to_string()),
                (!t.allow.is_empty())
                    .then(|| serde_json::to_string(&t.allow).unwrap_or_default()),
                t.done_when,
                t.expects,
                t.shape,
                t.max_steps,
                t.result_json.as_ref().map(serde_json::Value::to_string),
                t.owner.repo,
                t.owner.branch,
                t.owner.pr,
                t.owner.role,
                t.hold.map(|h| h as i64)
            ],
        )?;
        Ok(())
    }

    /// Record the JSON object parsed from a task's final text.
    pub fn set_task_result_json(&self, id: Uuid, value: &serde_json::Value) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET result_json = ?2 WHERE id = ?1",
            params![id.to_string(), value.to_string()],
        )?;
        Ok(())
    }

    pub fn set_task_handoff(&self, id: Uuid, handoff: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET handoff = ?2 WHERE id = ?1",
            params![id.to_string(), handoff],
        )?;
        Ok(())
    }

    /// Whether an unfinished task is taking over from `id`.
    pub fn has_successor(&self, id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM tasks
             WHERE handed_from = ?1 AND state NOT IN ('done', 'cancelled', 'failed')",
            params![id.to_string()],
            |r| r.get(0),
        )?)
    }

    /// Replace the prompt of an unfinished task; returns whether it did.
    pub fn set_task_prompt(&self, id: Uuid, prompt: &str, now: OffsetDateTime) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE tasks SET prompt = ?2, updated_at = ?3
             WHERE id = ?1 AND state NOT IN ('done', 'cancelled', 'failed')",
            params![id.to_string(), prompt, ts(now)?],
        )?;
        Ok(n == 1)
    }

    /// Move a task to `state`. A finished task never moves again; returns whether it moved.
    pub fn set_task_state(
        &self,
        id: Uuid,
        state: &str,
        result: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE tasks SET state = ?2, result = COALESCE(?3, result), updated_at = ?4
             WHERE id = ?1 AND state NOT IN ('done', 'cancelled', 'failed')",
            params![id.to_string(), state, result, ts(now)?],
        )?;
        Ok(n == 1)
    }

    /// Store the usage of a task's turn, which ended at `at`.
    pub fn set_task_usage(
        &self,
        id: Uuid,
        usage: &serde_json::Value,
        at: OffsetDateTime,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET usage = ?2, usage_at = ?3 WHERE id = ?1",
            params![id.to_string(), usage.to_string(), unix_ms(at)],
        )?;
        Ok(())
    }

    /// Record the root supervisor of the worker a task was given to. It stays with the task,
    /// so its usage still counts when the worker is gone and its name is another's.
    pub fn set_task_root(&self, id: Uuid, root: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET root = ?2 WHERE id = ?1",
            params![id.to_string(), root],
        )?;
        Ok(())
    }

    /// The root recorded by [`Store::set_task_root`], if the task has one.
    pub fn task_root(&self, id: Uuid) -> Result<Option<String>> {
        let root = self.conn.query_row(
            "SELECT root FROM tasks WHERE id = ?1",
            params![id.to_string()],
            |r| r.get(0),
        );
        Ok(root.optional()?.flatten())
    }

    /// Every token of the tasks under the root supervisor `root`, the cached ones too: of the
    /// turns that ended at `since` or later, or of all with no `since`. A turn stored before
    /// usage kept its end time counts only with no `since`.
    pub fn root_tokens(&self, root: &str, since: Option<OffsetDateTime>) -> Result<u64> {
        let total: i64 = self.conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(tokens), 0) FROM (
                    SELECT {TASK_TOKENS} AS tokens FROM tasks
                    WHERE root = ?1 AND usage IS NOT NULL AND (?2 IS NULL OR usage_at >= ?2)
                    UNION ALL
                    SELECT tokens FROM pruned_usage
                    WHERE root = ?1 AND (?2 IS NULL OR usage_at >= ?2))"
            ),
            params![root, since.map(unix_ms)],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(total).unwrap_or(0))
    }

    pub fn task(&self, id: Uuid) -> Result<Option<Task>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM tasks WHERE id = ?1",
                params![id.to_string()],
                task_from_row,
            )
            .optional()?)
    }

    /// The most recent `limit` tasks, oldest first.
    pub fn tasks(&self, limit: u32) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM (SELECT * FROM tasks ORDER BY created_at DESC, id DESC LIMIT ?1)
             ORDER BY created_at, id",
        )?;
        let rows = stmt
            .query_map(params![limit], task_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The unfinished tasks that name the pull request `pr`, oldest first.
    pub fn open_tasks_for_pr(&self, pr: &str) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM tasks WHERE pr = ?1 AND state NOT IN ('done', 'cancelled', 'failed')
             ORDER BY created_at, id",
        )?;
        let rows = stmt
            .query_map(params![pr], task_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The tasks given to a worker named `worker` that have usage stored, oldest first.
    pub fn tasks_with_usage(&self, worker: &str) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM tasks WHERE worker = ?1 AND usage IS NOT NULL ORDER BY created_at, id",
        )?;
        let rows = stmt
            .query_map(params![worker], task_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Fail interrupted tasks on restart while leaving queued tasks eligible for requeueing.
    pub fn fail_unfinished_tasks(&self, now: OffsetDateTime) -> Result<usize> {
        let why = "fleetosd restarted";
        // In the conversation too, or its last call would stand there without an end.
        let cut: Vec<(String, String, Option<String>)> = self
            .conn
            .prepare(
                "SELECT id, worker, (SELECT model FROM events WHERE task = tasks.id ORDER BY seq DESC LIMIT 1)
                 FROM tasks WHERE state IN ('running', 'awaiting_approval') ORDER BY created_at, id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, worker, model) in cut {
            let data = serde_json::json!({ "outcome": "failed", "text": why });
            self.add_event(Uuid::parse_str(&id).ok(), &worker, "turn_ended", &data, model.as_deref(), now)?;
        }
        // These events pass no daemon that measures, so their measures are ended here.
        self.conn.execute(
            "UPDATE metrics SET data = json_patch(?1, data) WHERE kind = 'task' AND id IN
                (SELECT id FROM tasks WHERE state IN ('running', 'awaiting_approval'))",
            params![serde_json::json!({ "ended": unix_ms(now), "outcome": "failed" }).to_string()],
        )?;
        Ok(self.conn.execute(
            "UPDATE tasks SET state = 'failed', result = ?2, updated_at = ?1
             WHERE state IN ('running', 'awaiting_approval')",
            params![ts(now)?, why],
        )?)
    }

    /// When the worker named `worker` that started at `since` last exited, if it is recorded.
    pub fn exited_at(&self, worker: &str, since: OffsetDateTime) -> Result<Option<OffsetDateTime>> {
        let at: Option<OffsetDateTime> = self
            .conn
            .query_row(
                "SELECT at FROM events WHERE worker = ?1 AND kind = 'exited'
                 ORDER BY seq DESC LIMIT 1",
                params![worker],
                |r| parse_ts(&r.get::<_, String>(0)?),
            )
            .optional()?;
        Ok(at.filter(|at| *at >= since))
    }

    /// Whether an unfinished task is taking over from one given to `worker`.
    pub fn worker_has_successor(&self, worker: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM tasks AS next JOIN tasks AS old ON next.handed_from = old.id
             WHERE old.worker = ?1 AND next.state NOT IN ('done', 'cancelled', 'failed')",
            params![worker],
            |r| r.get(0),
        )?)
    }

    /// Forget the worker named `worker` that started at `since`: its stored row, its finished
    /// tasks, and the events of those and of the worker itself. What the tasks used stays in
    /// the token total of their root, and measures are not touched, so neither a budget nor
    /// `stats` changes. An earlier worker of the same name keeps its own. Returns how many
    /// tasks and events went.
    pub fn prune_worker(&mut self, worker: &str, since: OffsetDateTime) -> Result<(usize, usize)> {
        const GONE: &str = "worker = ?1 AND state IN ('done', 'cancelled', 'failed') \
                            AND julianday(created_at) >= julianday(?2)";
        let since = ts(since)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            &format!(
                "INSERT INTO pruned_usage (root, usage_at, tokens)
                 SELECT root, usage_at, {TASK_TOKENS} FROM tasks
                 WHERE {GONE} AND root IS NOT NULL AND usage IS NOT NULL"
            ),
            params![worker, since],
        )?;
        let events = tx.execute(
            &format!(
                "DELETE FROM events WHERE task IN (SELECT id FROM tasks WHERE {GONE})
                    OR (task IS NULL AND worker = ?1 AND julianday(at) >= julianday(?2))"
            ),
            params![worker, since],
        )?;
        let tasks = tx.execute(&format!("DELETE FROM tasks WHERE {GONE}"), params![worker, since])?;
        tx.execute("DELETE FROM workers WHERE name = ?1", params![worker])?;
        tx.commit()?;
        Ok((tasks, events))
    }

    pub fn add_event(
        &self,
        task: Option<Uuid>,
        worker: &str,
        kind: &str,
        data: &serde_json::Value,
        model: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<i64> {
        // One transaction with its words in the index (specs/search.md).
        let tx = self.conn.unchecked_transaction()?;
        let task = task.map(|t| t.to_string());
        tx.execute(
            "INSERT INTO events (task, worker, kind, data, at, model)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                task,
                worker,
                kind,
                data.to_string(),
                ts(now)?,
                model
            ],
        )?;
        let seq = tx.last_insert_rowid();
        search::index(&tx, seq, task.as_deref(), worker, kind, data)?;
        tx.commit()?;
        Ok(seq)
    }

    /// Events of one task after cursor `since`, oldest first.
    pub fn events(&self, task: Uuid, since: i64, limit: u32) -> Result<Vec<TaskEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, task, worker, kind, data, at, model FROM events
             WHERE task = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![task.to_string(), since, limit], event_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The latest `limit` events of `worker` from cursor `from` on and before cursor `before`,
    /// oldest first.
    pub fn worker_events(&self, worker: &str, from: i64, before: i64, limit: u32) -> Result<Vec<TaskEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, task, worker, kind, data, at, model FROM events
             WHERE worker = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq DESC LIMIT ?4",
        )?;
        let mut rows: Vec<TaskEvent> =
            stmt.query_map(params![worker, from, before, limit], event_from_row)?.collect::<rusqlite::Result<_>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// Drop what tool calls that ended before `before` gave; that they ran stays.
    pub fn forget_results(&self, before: OffsetDateTime) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE events SET data = json_remove(data, '$.text', '$.diff')
             WHERE kind = 'tool_end' AND julianday(at) < julianday(?1) AND json_extract(data, '$.text') IS NOT NULL",
            params![ts(before)?],
        )?)
    }

    /// Events of all workers and tasks whose kind is in `kinds` (and of `worker` only, if
    /// given), oldest first: the first `limit` after cursor `since`, or with no cursor the
    /// latest `limit`.
    pub fn all_events(
        &self,
        since: Option<i64>,
        worker: Option<&str>,
        kinds: &[String],
        limit: u32,
    ) -> Result<Vec<TaskEvent>> {
        let order = if since.is_some() { "ASC" } else { "DESC" };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq, task, worker, kind, data, at, model FROM events
             WHERE seq > ?1 AND (?2 IS NULL OR worker = ?2)
               AND kind IN (SELECT value FROM json_each(?3))
             ORDER BY seq {order} LIMIT ?4"
        ))?;
        let kinds = serde_json::Value::from(kinds.to_vec()).to_string();
        let mut rows: Vec<TaskEvent> = stmt
            .query_map(
                params![since.unwrap_or(0), worker, kinds, limit],
                event_from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        if since.is_none() {
            rows.reverse();
        }
        Ok(rows)
    }

    /// Begin measuring `id` of `kind` at `at`. Does nothing when it is measured already.
    pub fn metric_start(
        &self,
        kind: &str,
        id: &str,
        at: OffsetDateTime,
        data: &serde_json::Value,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO metrics (kind, id, at, data) VALUES (?1, ?2, ?3, ?4)",
            params![kind, id, unix_ms(at), data.to_string()],
        )?;
        Ok(())
    }

    /// Add the fields of `more` to what is measured of `id`. A field that is there stays, so
    /// the first of two times is kept. Does nothing when `id` is not measured.
    pub fn metric_add(&self, kind: &str, id: &str, more: &serde_json::Value) -> Result<()> {
        self.conn.execute(
            "UPDATE metrics SET data = json_patch(?3, data) WHERE kind = ?1 AND id = ?2",
            params![kind, id, more.to_string()],
        )?;
        Ok(())
    }

    /// What is in the window from `since` on, oldest first: what ended at `since` or later
    /// (see [`METRIC_END`]), and what has not ended and began at `since` or later.
    pub fn metrics_since(&self, since: OffsetDateTime) -> Result<Vec<Metric>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT kind, id, at, data, seq FROM metrics WHERE at >= ?1 AND ({METRIC_END}) IS NULL
             UNION ALL
             SELECT kind, id, at, data, seq FROM metrics WHERE ({METRIC_END}) >= ?1
             ORDER BY at, seq"
        ))?;
        let rows = stmt
            .query_map(params![unix_ms(since)], |r| {
                let data: String = r.get(3)?;
                Ok(Metric {
                    kind: r.get(0)?,
                    id: r.get(1)?,
                    at: r.get(2)?,
                    data: serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Delete at most `batch` of the measures that began before `before`, oldest first, and
    /// say how many went. Nothing else is touched: task events are kept.
    pub fn prune_metrics(&self, before: OffsetDateTime, batch: u32) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM metrics WHERE seq IN
                (SELECT seq FROM metrics WHERE at < ?1 ORDER BY at, seq LIMIT ?2)",
            params![unix_ms(before), batch],
        )?)
    }

    pub fn mark_read(&self, id: Uuid, now: OffsetDateTime) -> Result<()> {
        self.metric_add(
            "message",
            &id.to_string(),
            &serde_json::json!({ "read": unix_ms(now) }),
        )?;
        self.conn.execute(
            &format!(
                "UPDATE messages SET read_at = ?2, {READ_STATE} WHERE id = ?1 AND read_at IS NULL"
            ),
            params![id.to_string(), ts(now)?],
        )?;
        Ok(())
    }

    /// Move an ask to `next` if that is a step forward (DESIGN.md section 5.1). Returns whether
    /// it moved: false for an unknown id, a message that is no ask, or a step back.
    pub fn set_state(&self, id: Uuid, next: AskState) -> Result<bool> {
        let current: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT state FROM messages WHERE id = ?1",
                params![id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(Some(current)) = current else {
            return Ok(false);
        };
        let current: AskState = current
            .parse()
            .map_err(|e: fleetos_proto::ProtoError| StoreError::Invalid(e.to_string()))?;
        if !current.advances_to(next) {
            return Ok(false);
        }
        self.conn.execute(
            "UPDATE messages SET state = ?2 WHERE id = ?1",
            params![id.to_string(), next.as_str()],
        )?;
        Ok(true)
    }

    /// Set the progress line of an open ask. Returns false for an unknown id, a message that
    /// is no ask, or an ask that has ended.
    pub fn set_progress(&self, id: Uuid, text: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE messages SET progress = ?2
             WHERE id = ?1 AND state IN ('queued', 'delivered', 'read')",
            params![id.to_string(), text],
        )?;
        Ok(n == 1)
    }

    /// End an open ask at its deadline: `failed`, and its unread copy withdrawn (marked read,
    /// so no inbox, wait or nudge hands it over). Returns false if it had ended already.
    pub fn withdraw(&self, id: Uuid, now: OffsetDateTime) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE messages SET state = 'failed', read_at = COALESCE(read_at, ?2)
             WHERE id = ?1 AND state IN ('queued', 'delivered', 'read')",
            params![id.to_string(), ts(now)?],
        )?;
        Ok(n == 1)
    }

    /// Every ask still open, oldest first: their deadlines are armed again at start.
    pub fn open_asks(&self) -> Result<Vec<StoredMessage>> {
        self.query_messages(
            &format!(
                "SELECT {COLUMNS} FROM messages
                 WHERE state IN ('queued', 'delivered', 'read') ORDER BY seq"
            ),
            [],
        )
    }

    /// The ask `to` is answering: the latest one sent to it that it has read and not answered.
    pub fn answering(&self, to: &str) -> Result<Option<Uuid>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM messages WHERE to_endpoint = ?1 AND state = 'read'
                 ORDER BY seq DESC LIMIT 1",
                params![to],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|s| {
            s.parse()
                .map_err(|e: uuid::Error| StoreError::Invalid(e.to_string()))
        })
        .transpose()
    }

    /// The asks `from` sent on `thread`, oldest first.
    pub fn asks_from(&self, thread: Uuid, from: &str) -> Result<Vec<StoredMessage>> {
        Ok(self
            .log(Some(thread), u32::MAX)?
            .into_iter()
            .filter(|m| {
                m.envelope.kind == MessageKind::Ask
                    && matches!(&m.envelope.from,
                        fleetos_proto::Address::Endpoint { name, host: None } if name == from)
            })
            .collect())
    }

    pub fn set_live(&self, name: &str, live: bool, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "UPDATE endpoints SET live = ?2, last_seen = ?3 WHERE name = ?1",
            params![name, live as i64, ts(now)?],
        )?;
        Ok(())
    }

    pub fn endpoint(&self, name: &str) -> Result<Option<Endpoint>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM endpoints WHERE name = ?1",
                params![name],
                endpoint_from_row,
            )
            .optional()?)
    }

    pub fn endpoints(
        &self,
        kind: Option<AgentKind>,
        project: Option<&str>,
    ) -> Result<Vec<Endpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM endpoints
             WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR project = ?2)
             ORDER BY live DESC, name",
        )?;
        let rows = stmt
            .query_map(
                params![kind.map(AgentKind::as_str), project],
                endpoint_from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The most recently registered live endpoint of `kind` (in `project` if given), never `exclude`.
    pub fn resolve_live(
        &self,
        kind: AgentKind,
        project: Option<&str>,
        exclude: &str,
    ) -> Result<Option<Endpoint>> {
        let project = project.map(clean_project);
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM endpoints
                 WHERE live = 1 AND kind = ?1 AND (?2 IS NULL OR project = ?2) AND name != ?3
                 ORDER BY registered_at DESC, name DESC LIMIT 1",
                params![kind.as_str(), project, exclude],
                endpoint_from_row,
            )
            .optional()?)
    }

    /// Pair a host, or update its fingerprint, address and control flag. A fingerprint names one
    /// host only.
    pub fn pair_host(
        &self,
        label: &str,
        fingerprint: &str,
        addr: Option<&str>,
        control: bool,
        now: OffsetDateTime,
    ) -> Result<Host> {
        let other: Option<String> = self
            .conn
            .query_row(
                "SELECT label FROM hosts WHERE fingerprint = ?1 AND label != ?2",
                params![fingerprint, label],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(other) = other {
            return Err(StoreError::Invalid(format!(
                "fingerprint is already paired as {other}"
            )));
        }
        self.conn.execute(
            "INSERT INTO hosts (label, fingerprint, addr, paired_at, control)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(label) DO UPDATE SET
                fingerprint = ?2, addr = ?3, paired_at = ?4, control = ?5, link = NULL",
            params![label, fingerprint, addr, ts(now)?, control],
        )?;
        self.host(label)?
            .ok_or_else(|| StoreError::Invalid(format!("host {label} vanished")))
    }

    /// Whether `sub` is the person who signs in as `email`: the first one who does.
    pub fn web_owner(&self, email: &str, sub: &str) -> Result<bool> {
        self.conn.execute(
            "INSERT OR IGNORE INTO web_owners (email, sub) VALUES (?1, ?2)",
            params![email, sub],
        )?;
        let kept: String = self.conn.query_row(
            "SELECT sub FROM web_owners WHERE email = ?1",
            params![email],
            |r| r.get(0),
        )?;
        Ok(kept == sub)
    }

    /// Keep a browser's session by the hash of its token, and forget those that ran out.
    pub fn web_session_add(
        &self,
        hash: &str,
        email: &str,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM web_sessions WHERE expires_at <= ?1",
            params![now.unix_timestamp()],
        )?;
        self.conn.execute(
            "INSERT INTO web_sessions (hash, email, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![hash, email, now.unix_timestamp(), until.unix_timestamp()],
        )?;
        Ok(())
    }

    /// Whose session it is and until when; none when it ended or ran out.
    pub fn web_session(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> Result<Option<(String, OffsetDateTime)>> {
        let got: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT email, expires_at FROM web_sessions WHERE hash = ?1 AND expires_at > ?2",
                params![hash, now.unix_timestamp()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(got.and_then(|(email, at)| {
            Some((email, OffsetDateTime::from_unix_timestamp(at).ok()?))
        }))
    }

    /// End one session, or every one.
    pub fn web_session_end(&self, hash: Option<&str>) -> Result<usize> {
        Ok(match hash {
            Some(h) => self.conn.execute("DELETE FROM web_sessions WHERE hash = ?1", params![h])?,
            None => self.conn.execute("DELETE FROM web_sessions", [])?,
        })
    }

    pub fn host_seen(&self, label: &str, now: OffsetDateTime) -> Result<()> {
        let set = "UPDATE hosts SET seen_at = ?2 WHERE label = ?1";
        self.conn.execute(set, params![label, now.unix_timestamp()])?;
        Ok(())
    }

    /// Set what `fleetos login` made of a paired host. Pairing it again by hand clears it.
    pub fn link_host(&self, label: &str, link: &str) -> Result<bool> {
        let set = "UPDATE hosts SET link = ?2 WHERE label = ?1";
        Ok(self.conn.execute(set, params![label, link])? == 1)
    }

    /// Forget a host and drop what was waiting to go to it. Returns false if it was not paired.
    pub fn unpair_host(&self, label: &str) -> Result<bool> {
        self.conn
            .execute("DELETE FROM outbox WHERE host = ?1", params![label])?;
        self.conn
            .execute("DELETE FROM computers WHERE label = ?1", params![label])?;
        Ok(self
            .conn
            .execute("DELETE FROM hosts WHERE label = ?1", params![label])?
            == 1)
    }

    pub fn host(&self, label: &str) -> Result<Option<Host>> {
        Ok(self.hosts()?.into_iter().find(|h| h.label == label))
    }

    pub fn hosts(&self) -> Result<Vec<Host>> {
        let mut st = self.conn.prepare(
            "SELECT label, fingerprint, addr, paired_at, control, link, seen_at FROM hosts ORDER BY label",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Host {
                label: r.get(0)?,
                fingerprint: r.get(1)?,
                addr: r.get(2)?,
                paired_at: parse_ts(&r.get::<_, String>(3)?)?,
                control: r.get(4)?,
                link: r.get(5)?,
                seen_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Queue an envelope for a paired host. Returns false when it is queued already.
    pub fn outbox_push(&self, host: &str, env: &Envelope) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO outbox (id, host, envelope) VALUES (?1, ?2, ?3)",
            params![env.id.to_string(), host, serde_json::to_string(env)?],
        )?;
        Ok(n == 1)
    }

    /// What is waiting for `host`, oldest first.
    pub fn outbox(&self, host: &str) -> Result<Vec<Envelope>> {
        let mut st = self
            .conn
            .prepare("SELECT envelope FROM outbox WHERE host = ?1 ORDER BY seq")?;
        let rows = st.query_map(params![host], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for json in rows {
            out.push(serde_json::from_str(&json?)?);
        }
        Ok(out)
    }

    pub fn outbox_remove(&self, id: Uuid) -> Result<()> {
        self.conn
            .execute("DELETE FROM outbox WHERE id = ?1", params![id.to_string()])?;
        Ok(())
    }

    /// Store a routed message. Returns false when this id was already stored (dedupe). An ask
    /// starts `queued`; a reply or error to an ask ends it, `answered` or `failed`.
    pub fn insert(&self, env: &Envelope, to_endpoint: &str) -> Result<bool> {
        let state = (env.kind == MessageKind::Ask).then_some(AskState::Queued.as_str());
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO messages (id, thread, to_endpoint, envelope, state)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                env.id.to_string(),
                env.thread.to_string(),
                to_endpoint,
                serde_json::to_string(env)?,
                state,
            ],
        )?;
        if n == 1 {
            self.measure_message(env, to_endpoint)?;
        }
        let ends = match env.kind {
            MessageKind::Reply => Some(AskState::Answered),
            MessageKind::Error => Some(AskState::Failed),
            _ => None,
        };
        if n == 1
            && let (Some(next), Some(ask)) = (ends, env.reply_to)
        {
            self.set_state(ask, next)?;
        }
        Ok(n == 1)
    }

    /// Measure a message that has just reached an inbox: when it was created and delivered,
    /// and for a reply or an error, when the ask it answers got it.
    fn measure_message(&self, env: &Envelope, to_endpoint: &str) -> Result<()> {
        let now = unix_ms(OffsetDateTime::now_utc());
        let mut data = serde_json::json!({ "kind": env.kind, "delivered": now });
        // Kept for the log only: the inbox is on the paired host.
        if to_endpoint.contains('@') {
            data["remote"] = true.into();
        }
        self.metric_start("message", &env.id.to_string(), env.created_at, &data)?;
        let answer = matches!(env.kind, MessageKind::Reply | MessageKind::Error);
        if let (true, Some(ask)) = (answer, env.reply_to) {
            let error = env.kind == MessageKind::Error;
            let replied = serde_json::json!({ "replied": now, "error": error });
            self.metric_add("message", &ask.to_string(), &replied)?;
        }
        Ok(())
    }

    pub fn message(&self, id: Uuid) -> Result<Option<StoredMessage>> {
        self.query_messages(
            &format!("SELECT {COLUMNS} FROM messages WHERE id = ?1"),
            params![id.to_string()],
        )
        .map(|mut v| v.pop())
    }

    /// Unread messages for `to` (only on `thread` if given), marked read before returning. An
    /// ask taken this way is `read`.
    pub fn take_unread(
        &mut self,
        to: &str,
        thread: Option<Uuid>,
        now: OffsetDateTime,
    ) -> Result<Vec<StoredMessage>> {
        self.take_unread_with(to, thread, now, |_| Verdict::Take)
    }

    /// Like [`Store::take_unread`], but `decide` sees each unread message first, in one
    /// transaction: [`Verdict::Take`] returns it and marks it read, [`Verdict::Drop`] marks it
    /// read without returning it, [`Verdict::Leave`] keeps it unread. `decide` must be pure and
    /// quick: it runs while the store is locked.
    pub fn take_unread_with(
        &mut self,
        to: &str,
        thread: Option<Uuid>,
        now: OffsetDateTime,
        mut decide: impl FnMut(&StoredMessage) -> Verdict,
    ) -> Result<Vec<StoredMessage>> {
        let thread = thread.map(|t| t.to_string());
        let tx = self.conn.transaction()?;
        let ids = {
            let mut stmt = tx.prepare(
                "SELECT id FROM messages
                 WHERE to_endpoint = ?1 AND read_at IS NULL AND (?2 IS NULL OR thread = ?2)
                 ORDER BY seq",
            )?;
            stmt.query_map(params![to, thread], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::with_capacity(ids.len());
        let read = serde_json::json!({ "read": unix_ms(now) }).to_string();
        let select = format!("SELECT {COLUMNS} FROM messages WHERE id = ?1");
        for id in ids {
            let verdict = decide(&decode(tx.query_row(&select, params![id], message_row)?)?);
            if verdict == Verdict::Leave {
                continue;
            }
            // The first read is the one measured (json_patch keeps what data already has).
            tx.execute(
                "UPDATE metrics SET data = json_patch(?2, data) WHERE kind = 'message' AND id = ?1",
                params![id, read],
            )?;
            tx.execute(
                &format!("UPDATE messages SET read_at = ?2, {READ_STATE} WHERE id = ?1"),
                params![id, ts(now)?],
            )?;
            if verdict == Verdict::Take {
                out.push(tx.query_row(&select, params![id], message_row)?);
            }
        }
        tx.commit()?;
        out.into_iter().map(decode).collect()
    }

    /// The oldest unread message for `to` on any thread, marked read; the rest stay unread.
    pub fn take_first_unread(
        &mut self,
        to: &str,
        now: OffsetDateTime,
    ) -> Result<Option<StoredMessage>> {
        let tx = self.conn.transaction()?;
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM messages WHERE to_endpoint = ?1 AND read_at IS NULL
                 ORDER BY seq LIMIT 1",
                params![to],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        let read = serde_json::json!({ "read": unix_ms(now) }).to_string();
        tx.execute(
            "UPDATE metrics SET data = json_patch(?2, data) WHERE kind = 'message' AND id = ?1",
            params![id, read],
        )?;
        tx.execute(
            &format!("UPDATE messages SET read_at = ?2, {READ_STATE} WHERE id = ?1"),
            params![id, ts(now)?],
        )?;
        let row = tx.query_row(
            &format!("SELECT {COLUMNS} FROM messages WHERE id = ?1"),
            params![id],
            message_row,
        )?;
        tx.commit()?;
        decode(row).map(Some)
    }

    /// How many messages for `to` are unread.
    pub fn count_unread(&self, to: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE to_endpoint = ?1 AND read_at IS NULL",
            params![to],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// All messages on a thread, or the most recent `limit` messages overall, oldest first.
    pub fn log(&self, thread: Option<Uuid>, limit: u32) -> Result<Vec<StoredMessage>> {
        self.query_messages(
            &format!(
                "SELECT {COLUMNS} FROM (
                    SELECT * FROM messages
                    WHERE (?1 IS NULL OR thread = ?1) ORDER BY seq DESC LIMIT ?2
                 ) ORDER BY seq"
            ),
            params![thread.map(|t| t.to_string()), limit],
        )
    }

    fn query_messages(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(args, message_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode).collect()
    }
}

fn lowest_free(kind: AgentKind, project: &str, taken: &[String]) -> Result<String> {
    (1u32..)
        .map(|n| format!("{kind}.{project}.{n}"))
        .find(|n| !taken.contains(n))
        .ok_or_else(|| StoreError::Invalid("no free endpoint name".into()))
}

/// The columns [`message_row`] reads, in its order.
const COLUMNS: &str = "envelope, to_endpoint, read_at, state, progress";

/// The SET clause that moves an ask still before `read` to `read` (DESIGN.md section 5.1).
const READ_STATE: &str =
    "state = CASE WHEN state IN ('queued', 'delivered') THEN 'read' ELSE state END";

struct MessageRow {
    envelope: String,
    to_endpoint: String,
    read_at: Option<String>,
    state: Option<String>,
    progress: Option<String>,
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        envelope: row.get(0)?,
        to_endpoint: row.get(1)?,
        read_at: row.get(2)?,
        state: row.get(3)?,
        progress: row.get(4)?,
    })
}

fn decode(r: MessageRow) -> Result<StoredMessage> {
    Ok(StoredMessage {
        envelope: serde_json::from_str(&r.envelope)?,
        to_endpoint: r.to_endpoint,
        read: r.read_at.is_some(),
        state: r
            .state
            .map(|s| s.parse())
            .transpose()
            .map_err(|e: fleetos_proto::ProtoError| StoreError::Invalid(e.to_string()))?,
        progress: r.progress,
    })
}

const SCHEDULE_COLUMNS: &str =
    "name, cron, why, spec, state, created_by, created_at, approved_at, handled_until";

fn schedule_from_row(r: &Row<'_>) -> rusqlite::Result<Schedule> {
    let spec: String = r.get(3)?;
    Ok(Schedule {
        name: r.get(0)?,
        cron: r.get(1)?,
        why: r.get(2)?,
        spec: serde_json::from_str(&spec).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
        })?,
        state: r.get(4)?,
        created_by: r.get(5)?,
        created_at: parse_ts(&r.get::<_, String>(6)?)?,
        approved_at: r
            .get::<_, Option<String>>(7)?
            .map(|s| parse_ts(&s))
            .transpose()?,
        handled_until: parse_ts(&r.get::<_, String>(8)?)?,
    })
}

const RUN_COLUMNS: &str = "id, schedule, due_at, ran_at, outcome, worker, task, note, output, event";

fn run_from_row(r: &Row<'_>) -> rusqlite::Result<ScheduleRun> {
    Ok(ScheduleRun {
        id: r.get(0)?,
        schedule: r.get(1)?,
        due_at: parse_ts(&r.get::<_, String>(2)?)?,
        ran_at: r
            .get::<_, Option<String>>(3)?
            .map(|s| parse_ts(&s))
            .transpose()?,
        outcome: r.get(4)?,
        worker: r.get(5)?,
        task: r.get(6)?,
        note: r.get(7)?,
        output: r.get(8)?,
        event: r.get::<_, Option<String>>(9)?.and_then(|e| serde_json::from_str(&e).ok()),
    })
}

/// What the person has handled, and what turns used (specs/web-console.md).
impl Store {
    /// Record that `what` (`task:<id>` or `run:<id>`) is handled; false when it already was.
    pub fn mark_handled(&self, what: &str, now: OffsetDateTime) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO handled (what, at) VALUES (?1, ?2)",
            params![what, ts(now)?],
        )? == 1)
    }

    /// Mark the work of `worker` from the event `seq` on as handled: the person went back to
    /// before it, so nothing of it waits for them.
    pub fn mark_handled_from(&self, worker: &str, seq: i64, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO handled (what, at)
             SELECT DISTINCT 'task:' || task, ?3 FROM events WHERE worker = ?1 AND seq >= ?2 AND task IS NOT NULL",
            params![worker, seq, ts(now)?],
        )?;
        Ok(())
    }

    /// The last `limit` things handled, newest first.
    pub fn handled(&self, limit: u32) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT what FROM handled ORDER BY at DESC, what DESC LIMIT ?1")?;
        let rows = st.query_map(params![limit], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Tokens of the turns that ended at `since` or later, by worker, most first.
    pub fn tokens_by_worker(&self, since: OffsetDateTime) -> Result<Vec<(String, u64)>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT worker, SUM({TASK_TOKENS}) AS n FROM tasks
             WHERE usage IS NOT NULL AND usage_at >= ?1 GROUP BY worker HAVING n > 0
             ORDER BY n DESC, worker"
        ))?;
        let rows = st.query_map(params![unix_ms(since)], |r| {
            Ok((r.get(0)?, u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Change when a schedule runs. Its earlier due times stay as they were recorded.
    pub fn set_schedule_cron(&self, name: &str, cron: &str, now: OffsetDateTime) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE schedules SET cron = ?2, handled_until = ?3 WHERE name = ?1",
            params![name, cron, ts(now)?],
        )? == 1)
    }
}

/// Schedules and their runs (DESIGN.md section 16.20).
impl Store {
    /// Add a schedule. Refused when the name is taken.
    pub fn add_schedule(&self, s: &Schedule) -> Result<()> {
        let taken: bool = self.conn.query_row(
            "SELECT COUNT(*) FROM schedules WHERE name = ?1",
            params![s.name],
            |r| r.get(0),
        )?;
        if taken {
            return Err(StoreError::Invalid(format!(
                "a schedule named {} exists",
                s.name
            )));
        }
        self.conn.execute(
            &format!(
                "INSERT INTO schedules ({SCHEDULE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
            ),
            params![
                s.name,
                s.cron,
                s.why,
                serde_json::to_string(&s.spec)?,
                s.state,
                s.created_by,
                ts(s.created_at)?,
                s.approved_at.map(ts).transpose()?,
                ts(s.handled_until)?
            ],
        )?;
        Ok(())
    }

    pub fn schedule(&self, name: &str) -> Result<Option<Schedule>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE name = ?1"),
                params![name],
                schedule_from_row,
            )
            .optional()?)
    }

    pub fn schedules(&self) -> Result<Vec<Schedule>> {
        let mut st = self
            .conn
            .prepare(&format!("SELECT {SCHEDULE_COLUMNS} FROM schedules ORDER BY name"))?;
        let rows = st.query_map([], schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replace what a schedule's runs are (its `spec` JSON).
    pub fn set_schedule_spec(&self, name: &str, spec: &serde_json::Value) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE schedules SET spec = ?2 WHERE name = ?1",
            params![name, spec.to_string()],
        )? > 0)
    }

    /// Set a schedule's state; `approved_at` is set when it is given. `handled_until` moves
    /// with it, so turning a schedule on never counts the time it was off as missed.
    pub fn set_schedule_state(
        &self,
        name: &str,
        state: &str,
        approved_at: Option<OffsetDateTime>,
        handled_until: OffsetDateTime,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE schedules SET state = ?2, approved_at = COALESCE(?3, approved_at),
             handled_until = ?4 WHERE name = ?1",
            params![name, state, approved_at.map(ts).transpose()?, ts(handled_until)?],
        )? == 1)
    }

    pub fn set_handled_until(&self, name: &str, until: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "UPDATE schedules SET handled_until = ?2 WHERE name = ?1",
            params![name, ts(until)?],
        )?;
        Ok(())
    }

    /// Delete a schedule. Its runs stay, as history.
    pub fn remove_schedule(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM schedules WHERE name = ?1", params![name])?
            == 1)
    }

    /// Record a due time. Returns the run's id.
    pub fn add_run(
        &self,
        schedule: &str,
        due_at: OffsetDateTime,
        ran_at: Option<OffsetDateTime>,
        outcome: &str,
        note: Option<&str>,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO schedule_runs (schedule, due_at, ran_at, outcome, note)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![schedule, ts(due_at)?, ran_at.map(ts).transpose()?, outcome, note],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Set what a run became; `worker` and `task` are kept when not given.
    /// Keep how a command run's command went.
    pub fn set_run_output(&self, id: i64, output: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_runs SET output = ?2 WHERE id = ?1",
            params![id, output],
        )?;
        Ok(())
    }

    pub fn set_run(
        &self,
        id: i64,
        outcome: &str,
        worker: Option<&str>,
        task: Option<&str>,
        note: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_runs SET outcome = ?2, worker = COALESCE(?3, worker),
             task = COALESCE(?4, task), note = COALESCE(?5, note) WHERE id = ?1",
            params![id, outcome, worker, task, note],
        )?;
        Ok(())
    }

    /// A run's work began, on `worker` as `task`. Work given out can end before this is called:
    /// a run that ended keeps how it ended.
    pub fn run_began(&self, id: i64, worker: Option<&str>, task: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_runs SET worker = COALESCE(?2, worker), task = ?3,
             outcome = CASE outcome WHEN 'starting' THEN 'running' ELSE outcome END WHERE id = ?1",
            params![id, worker, task],
        )?;
        Ok(())
    }

    /// How many runs of a schedule started at `since` or later.
    pub fn runs_since(&self, schedule: &str, since: OffsetDateTime) -> Result<u32> {
        let mut n = 0;
        // Compared as times: stored ones carry the zone they were made in.
        for r in self.runs(schedule, 50)? {
            n += u32::from(r.ran_at.is_some_and(|at| at >= since));
        }
        Ok(n)
    }

    /// The last `limit` runs of a schedule, newest first.
    pub fn runs(&self, schedule: &str, limit: u32) -> Result<Vec<ScheduleRun>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM schedule_runs WHERE schedule = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![schedule, limit], run_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Runs still `running`: on a daemon's start, those of the daemon that ended.
    pub fn running_runs(&self) -> Result<Vec<ScheduleRun>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM schedule_runs WHERE outcome = 'running' ORDER BY id"
        ))?;
        let rows = st.query_map([], run_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Runs an event starts (specs/triggers.md), and what GitHub sent for whom.
impl Store {
    /// Record an event a run has to start for. One about the same thing (`key`) that still
    /// waits is replaced.
    pub fn add_waiting_run(
        &self,
        schedule: &str,
        at: OffsetDateTime,
        event: &serde_json::Value,
    ) -> Result<i64> {
        self.conn.execute(
            "DELETE FROM schedule_runs WHERE schedule = ?1 AND outcome = 'waiting'
             AND json_extract(event, '$.key') = json_extract(?2, '$.key')",
            params![schedule, event.to_string()],
        )?;
        self.conn.execute(
            "INSERT INTO schedule_runs (schedule, due_at, outcome, event) VALUES (?1, ?2, 'waiting', ?3)",
            params![schedule, ts(at)?, event.to_string()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The oldest event of a schedule that still waits for its run.
    pub fn waiting_run(&self, schedule: &str) -> Result<Option<ScheduleRun>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {RUN_COLUMNS} FROM schedule_runs
                     WHERE schedule = ?1 AND outcome = 'waiting' ORDER BY id LIMIT 1"
                ),
                params![schedule],
                run_from_row,
            )
            .optional()?)
    }

    /// A waiting run starts now.
    pub fn start_waiting_run(&self, id: i64, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_runs SET outcome = 'starting', ran_at = ?2 WHERE id = ?1",
            params![id, ts(now)?],
        )?;
        Ok(())
    }

    pub fn set_hook(&self, repo: &str, secret: &str, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO hooks (repo, secret, at) VALUES (?1, ?2, ?3)",
            params![repo, secret, ts(now)?],
        )?;
        Ok(())
    }

    /// The secret GitHub signs a repository's events with.
    pub fn hook(&self, repo: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT secret FROM hooks WHERE repo = ?1", params![repo], |r| r.get(0))
            .optional()?)
    }

    /// The repositories whose events this computer can check.
    pub fn hooks(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT repo FROM hooks WHERE secret <> '' ORDER BY repo")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What the page calls the computer `label`; none takes the name away.
    pub fn set_computer_name(&self, label: &str, name: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO computers (label, name) VALUES (?1, ?2) ON CONFLICT (label) DO UPDATE SET name = ?2",
            params![label, name],
        )?;
        Ok(())
    }

    /// The agent new work starts with on `label`, as JSON.
    pub fn set_computer_agent(&self, label: &str, agent: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO computers (label, agent) VALUES (?1, ?2) ON CONFLICT (label) DO UPDATE SET agent = ?2",
            params![label, agent],
        )?;
        Ok(())
    }

    /// Each computer's label with its name and agent.
    #[allow(clippy::type_complexity)]
    pub fn computers(&self) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        let mut st = self.conn.prepare("SELECT label, name, agent FROM computers ORDER BY label")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keep an event for a computer that is not connected.
    pub fn keep_event(&self, host: &str, event: &serde_json::Value, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT INTO hook_events (host, event, at) VALUES (?1, ?2, ?3)",
            params![host, event.to_string(), unix_ms(now)],
        )?;
        Ok(())
    }

    /// The events kept for `host` since `since`, oldest first, each with its number. Older ones,
    /// of any computer, are dropped.
    pub fn kept_events(&self, host: &str, since: OffsetDateTime) -> Result<Vec<(i64, serde_json::Value)>> {
        self.conn.execute("DELETE FROM hook_events WHERE at < ?1", params![unix_ms(since)])?;
        let mut st = self
            .conn
            .prepare("SELECT seq, event FROM hook_events WHERE host = ?1 ORDER BY seq")?;
        let rows = st.query_map(params![host], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, event) = row?;
            out.push((seq, serde_json::from_str(&event)?));
        }
        Ok(out)
    }

    pub fn drop_kept_event(&self, seq: i64) -> Result<()> {
        self.conn.execute("DELETE FROM hook_events WHERE seq = ?1", params![seq])?;
        Ok(())
    }
}

/// Plans (specs/plans.md), each kept whole as fleetosd has it.
impl Store {
    pub fn put_plan(&self, id: &str, data: &serde_json::Value, created_at: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT INTO plans (id, data, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET data = ?2",
            params![id, data.to_string(), ts(created_at)?],
        )?;
        Ok(())
    }

    /// Every plan, oldest first.
    pub fn plans(&self) -> Result<Vec<serde_json::Value>> {
        let mut st = self.conn.prepare("SELECT data FROM plans ORDER BY created_at, id")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    pub fn remove_plan(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM plans WHERE id = ?1", params![id])? == 1)
    }
}

impl Store {
    pub fn add_script(&self, id: &str, caller: &str, code: &str, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT INTO script_runs (id, caller, code, state, created_at)
             VALUES (?1, ?2, ?3, 'running', ?4)",
            params![id, caller, code, ts(now)?],
        )?;
        Ok(())
    }

    /// Record how a run ended. A run that already ended keeps its end.
    #[allow(clippy::too_many_arguments)]
    pub fn end_script(
        &self,
        id: &str,
        state: &str,
        result: Option<&str>,
        error: Option<&str>,
        calls: u32,
        cpu_ms: u64,
        now: OffsetDateTime,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE script_runs SET state = ?2, result = ?3, error = ?4, calls = ?5, cpu_ms = ?6,
             ended_at = ?7 WHERE id = ?1 AND state = 'running'",
            params![id, state, result, error, calls, cpu_ms as i64, ts(now)?],
        )? == 1)
    }

    pub fn add_script_step(&self, run: &str, kind: &str, text: &str, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "INSERT INTO script_steps (run, kind, text, at) VALUES (?1, ?2, ?3, ?4)",
            params![run, kind, text, ts(now)?],
        )?;
        Ok(())
    }

    pub fn script(&self, id: &str) -> Result<Option<ScriptRun>> {
        let mut st = self.conn.prepare(&format!("SELECT {SCRIPT_COLUMNS} FROM script_runs WHERE id = ?1"))?;
        Ok(st.query_row(params![id], script_from_row).optional()?)
    }

    /// The last `limit` runs, newest first; of one caller when given.
    pub fn scripts(&self, caller: Option<&str>, limit: u32) -> Result<Vec<ScriptRun>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SCRIPT_COLUMNS} FROM script_runs WHERE ?1 IS NULL OR caller = ?1
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![caller, limit], script_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Runs still `running`: on a daemon's start, those of the daemon that ended.
    pub fn running_scripts(&self) -> Result<Vec<ScriptRun>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SCRIPT_COLUMNS} FROM script_runs WHERE state = 'running' ORDER BY id"
        ))?;
        let rows = st.query_map([], script_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn script_steps(&self, run: &str) -> Result<Vec<ScriptStep>> {
        let mut st = self
            .conn
            .prepare("SELECT seq, kind, text, at FROM script_steps WHERE run = ?1 ORDER BY seq")?;
        let rows = st.query_map(params![run], |r| {
            Ok(ScriptStep {
                seq: r.get(0)?,
                kind: r.get(1)?,
                text: r.get(2)?,
                at: parse_ts(&r.get::<_, String>(3)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

const SCRIPT_COLUMNS: &str =
    "id, caller, code, state, result, error, calls, cpu_ms, created_at, ended_at";

fn script_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScriptRun> {
    Ok(ScriptRun {
        id: r.get(0)?,
        caller: r.get(1)?,
        code: r.get(2)?,
        state: r.get(3)?,
        result: r.get(4)?,
        error: r.get(5)?,
        calls: r.get(6)?,
        cpu_ms: r.get::<_, i64>(7)?.max(0) as u64,
        created_at: parse_ts(&r.get::<_, String>(8)?)?,
        ended_at: r.get::<_, Option<String>>(9)?.map(|s| parse_ts(&s)).transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_run_ends_once_and_keeps_its_steps() {
        let s = Store::open_in_memory().expect("open");
        let now = OffsetDateTime::now_utc();
        s.add_script("r1", "claude.home.1", "return 1", now).expect("ok");
        s.add_script_step("r1", "log", "hello", now).expect("ok");
        assert_eq!(s.running_scripts().expect("ok").len(), 1);
        assert!(s.end_script("r1", "done", Some("1"), None, 2, 5, now).expect("ok"));
        assert!(!s.end_script("r1", "failed", None, Some("late"), 3, 6, now).expect("ok"));
        let r = s.script("r1").expect("ok").expect("ok");
        assert_eq!((r.state.as_str(), r.result.as_deref(), r.calls), ("done", Some("1"), 2));
        assert_eq!(s.script_steps("r1").expect("ok")[0].text, "hello");
        assert!(s.running_scripts().expect("ok").is_empty());
        assert_eq!(s.scripts(Some("claude.home.1"), 10).expect("ok").len(), 1);
        assert!(s.scripts(Some("other"), 10).expect("ok").is_empty());
    }

    // spec: schedule-keep.AC-005
    #[test]
    fn a_run_that_ended_at_once_keeps_its_end() {
        let s = Store::open_in_memory().expect("open");
        let now = OffsetDateTime::now_utc();
        let run = |ended: Option<&str>| {
            let id = s.add_run("check", now, Some(now), "starting", None).expect("ok");
            if let Some(end) = ended {
                s.set_run(id, end, None, None, None).expect("ok");
            }
            s.run_began(id, Some("claude.check"), "t1").expect("ok");
            let r = s.runs("check", 1).expect("ok").remove(0);
            (r.outcome, r.worker, r.task)
        };
        let as_run = |outcome: &str| (outcome.to_owned(), Some("claude.check".to_owned()), Some("t1".to_owned()));
        assert_eq!(run(Some("done")), as_run("done"));
        assert_eq!(run(Some("failed")), as_run("failed"));
        assert_eq!(run(None), as_run("running"));
    }

    #[test]
    fn worker_rows_persist_session_and_delete_on_kill() {
        let s = Store::open_in_memory().expect("open");
        let worker = Worker {
            name: "claude.project.w1".into(),
            kind: AgentKind::Claude,
            project: "project".into(),
            cwd: "/tmp/project".into(),
            model: Some("haiku".into()),
            effort: None,
            supervisor: "human".into(),
            lineage: vec!["human".into()],
            session: None,
            worktree: None,
            branch: None,
            exited: false,
            permissions: Permissions::Ask,
            hold: true,
            terminal: None,
            mcp_all: false,
            args: vec!["--nickname".into(), "Long Wei".into(), String::new()],
            started_at: now(),
        };
        s.insert_worker(&worker).expect("insert worker");
        s.worker_session(&worker.name, Some("session-1"))
            .expect("set session");
        assert_eq!(
            s.workers().expect("workers")[0].session.as_deref(),
            Some("session-1")
        );
        s.worker_session(&worker.name, None)
            .expect("retain session");
        assert_eq!(
            s.workers().expect("workers")[0].session.as_deref(),
            Some("session-1")
        );
        s.worker_model(&worker.name, "claude-haiku-5-5")
            .expect("set model");
        assert_eq!(
            s.workers().expect("workers")[0].model.as_deref(),
            Some("claude-haiku-5-5")
        );
        s.set_worker_exited(&worker.name, true)
            .expect("mark exited");
        assert!(s.workers().expect("workers")[0].exited);
        s.insert_worker(&worker).expect("respawn clears exited");
        assert!(!s.workers().expect("workers")[0].exited);
        s.delete_worker(&worker.name).expect("delete worker");
        assert!(s.workers().expect("workers").is_empty());
    }

    #[test]
    fn migrates_task_table_without_result_columns() {
        let path = std::env::temp_dir().join(format!("fleetos-store-migrate-{}.db", Uuid::now_v7()));
        {
            let conn = Connection::open(&path).expect("open raw sqlite");
            conn.execute_batch(
                "CREATE TABLE tasks (
                    id TEXT PRIMARY KEY,
                    worker TEXT NOT NULL,
                    supervisor TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    approvals TEXT NOT NULL,
                    state TEXT NOT NULL,
                    result TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .expect("create legacy tasks table");
            conn.execute(
                "INSERT INTO tasks (id,worker,supervisor,prompt,approvals,state,created_at,updated_at)
                 VALUES (?1,'w','s','p','supervisor','done',?2,?2)",
                params![Uuid::now_v7().to_string(), ts(now()).expect("ts")],
            )
            .expect("insert legacy task");
        }
        let store = Store::open(&path).expect("open and migrate");
        let tasks = store.tasks(10).expect("read migrated tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].done_when, None);
        assert_eq!(tasks[0].expects, None);
        assert_eq!(tasks[0].shape, None);
        assert_eq!(tasks[0].max_steps, None);
        assert_eq!(tasks[0].result_json, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn task_result_fields_round_trip() {
        let s = Store::open_in_memory().expect("open");
        let t = Task {
            id: Uuid::now_v7(),
            worker: "w".into(),
            supervisor: "s".into(),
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
            done_when: Some("tests pass".into()),
            expects: Some("json".into()),
            shape: Some("{\"ok\": bool}".into()),
            max_steps: Some(12),
            result_json: None,
            owner: Default::default(),
            hold: Some(true),
            created_at: now(),
            updated_at: now(),
        };
        s.insert_task(&t).expect("insert");
        let got = s.task(t.id).expect("get").expect("exists");
        assert_eq!(got.done_when.as_deref(), Some("tests pass"));
        assert_eq!(got.expects.as_deref(), Some("json"));
        assert_eq!(got.shape.as_deref(), Some("{\"ok\": bool}"));
        assert_eq!(got.max_steps, Some(12));
        assert_eq!(got.result_json, None);
        let v = serde_json::json!({"ok": true, "n": [1, 2]});
        s.set_task_result_json(t.id, &v).expect("set");
        let got = s.task(t.id).expect("get").expect("exists");
        assert_eq!(got.result_json, Some(v));
    }

    #[test]
    fn migrates_worker_table_without_worktree_columns() {
        let path = std::env::temp_dir().join(format!("fleetos-store-migrate-{}.db", Uuid::now_v7()));
        {
            let conn = Connection::open(&path).expect("open raw sqlite");
            conn.execute_batch(
                "CREATE TABLE workers (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    project TEXT NOT NULL,
                    cwd TEXT NOT NULL,
                    model TEXT,
                    effort TEXT,
                    supervisor TEXT NOT NULL,
                    session TEXT,
                    started_at TEXT NOT NULL
                );",
            )
            .expect("create legacy workers table");
            conn.execute(
                "INSERT INTO workers (name,kind,project,cwd,model,effort,supervisor,session,started_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    "claude.project.w1",
                    "claude",
                    "project",
                    "/tmp/project",
                    "claude-haiku-5-5",
                    Option::<String>::None,
                    "human",
                    Some("sess-old"),
                    ts(now()).expect("ts"),
                ],
            )
            .expect("insert legacy worker");
        }

        let store = Store::open(&path).expect("open and migrate");
        let existing = store.workers().expect("read migrated workers");
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].name, "claude.project.w1");
        assert_eq!(existing[0].worktree, None);
        assert_eq!(existing[0].branch, None);
        assert!(!existing[0].exited);
        assert_eq!(existing[0].permissions, Permissions::Ask);
        assert!(existing[0].hold);

        let wt_worker = Worker {
            name: "claude.project.w2".into(),
            kind: AgentKind::Claude,
            project: "project".into(),
            cwd: "/tmp/project/.fleetos/worktrees/claude.project.w2".into(),
            model: Some("claude-haiku-5-5".into()),
            effort: None,
            supervisor: "human".into(),
            lineage: vec!["human".into()],
            session: None,
            worktree: Some("/tmp/project/.fleetos/worktrees/claude.project.w2".into()),
            branch: Some("fleetos/claude.project.w2".into()),
            exited: false,
            permissions: Permissions::Auto,
            hold: false,
            terminal: None,
            mcp_all: false,
            args: Vec::new(),
            started_at: now(),
        };
        store.insert_worker(&wt_worker).expect("insert wt worker");
        store
            .set_worker_exited(&wt_worker.name, true)
            .expect("mark wt worker exited");
        drop(store);

        let reopened = Store::open(&path).expect("reopen migrated store");
        let all = reopened.workers().expect("read all workers");
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[1].worktree.as_deref(),
            Some("/tmp/project/.fleetos/worktrees/claude.project.w2")
        );
        assert_eq!(all[1].branch.as_deref(), Some("fleetos/claude.project.w2"));
        assert!(all[1].exited);
        assert_eq!(all[1].permissions, Permissions::Auto);
        assert!(!all[1].hold);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
    use fleetos_proto::Address;

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn reg(s: &mut Store, kind: AgentKind, project: &str) -> Endpoint {
        s.register(
            NewEndpoint {
                kind,
                project,
                session: None,
                cwd: None,
                name: None,
            },
            now(),
        )
        .expect("register")
    }

    fn ep(name: &str) -> Address {
        Address::Endpoint {
            name: name.into(),
            host: None,
        }
    }

    #[test]
    fn names_take_the_lowest_free_slot() {
        let mut s = Store::open_in_memory().expect("open");
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "fleetos").name,
            "claude.fleetos.1"
        );
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "fleetos").name,
            "claude.fleetos.2"
        );
        s.set_live("claude.fleetos.1", false, now()).expect("idle");
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "fleetos").name,
            "claude.fleetos.1"
        );
        assert_eq!(
            reg(&mut s, AgentKind::Pi, "my project@x").name,
            "pi.my-project-x.1"
        );
    }

    #[test]
    fn resolve_skips_sender_and_idle_endpoints() {
        let mut s = Store::open_in_memory().expect("open");
        let a = reg(&mut s, AgentKind::Claude, "fleetos");
        assert!(
            s.resolve_live(AgentKind::Claude, Some("fleetos"), &a.name)
                .expect("q")
                .is_none()
        );
        let b = reg(&mut s, AgentKind::Claude, "fleetos");
        let got = s
            .resolve_live(AgentKind::Claude, Some("fleetos"), &a.name)
            .expect("q");
        assert_eq!(got.map(|e| e.name), Some(b.name.clone()));
        s.set_live(&b.name, false, now()).expect("idle");
        assert!(
            s.resolve_live(AgentKind::Claude, None, &a.name)
                .expect("q")
                .is_none()
        );
    }

    #[test]
    fn take_unread_marks_read_once_and_dedupes() {
        let mut s = Store::open_in_memory().expect("open");
        let ask = Envelope::new(
            ep("claude.fleetos.1"),
            ep("pi.fleetos.1"),
            MessageKind::Ask,
            "q",
        );
        assert!(s.insert(&ask, "pi.fleetos.1").expect("insert"));
        assert!(!s.insert(&ask, "pi.fleetos.1").expect("dedupe"));
        let first = s.take_unread("pi.fleetos.1", None, now()).expect("take");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].envelope, ask);
        assert!(
            s.take_unread("pi.fleetos.1", None, now())
                .expect("take")
                .is_empty()
        );
        let log = s.log(Some(ask.thread), 10).expect("log");
        assert_eq!(log.len(), 1);
        assert!(log[0].read);
    }

    #[test]
    fn take_unread_filters_by_thread() {
        let mut s = Store::open_in_memory().expect("open");
        let a = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "a");
        let b = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "b");
        s.insert(&a, "y.p.1").expect("insert");
        s.insert(&b, "y.p.1").expect("insert");
        let got = s.take_unread("y.p.1", Some(b.thread), now()).expect("take");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].envelope.body.text, "b");
        assert_eq!(s.take_unread("y.p.1", None, now()).expect("take").len(), 1);
    }

    #[test]
    fn an_ask_moves_from_queued_to_read_to_answered_and_never_back() {
        let mut s = Store::open_in_memory().expect("open");
        let ask = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q");
        let tell = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "t");
        s.insert(&ask, "y.p.1").expect("insert");
        s.insert(&tell, "y.p.1").expect("insert");
        let state = |s: &Store, id| s.message(id).expect("q").expect("stored").state;
        assert_eq!(state(&s, ask.id), Some(AskState::Queued));
        assert_eq!(state(&s, tell.id), None, "only an ask has a state");
        assert!(!s.set_state(tell.id, AskState::Read).expect("set"));

        assert!(s.set_state(ask.id, AskState::Delivered).expect("set"));
        assert!(!s.set_state(ask.id, AskState::Queued).expect("back"));
        let taken = s.take_unread("y.p.1", None, now()).expect("take");
        assert_eq!(taken[0].state, Some(AskState::Read));
        assert_eq!(taken[1].state, None);
        assert_eq!(state(&s, ask.id), Some(AskState::Read));

        s.insert(&ask.reply(ep("y.p.1"), "a"), "x.p.1")
            .expect("reply");
        assert_eq!(state(&s, ask.id), Some(AskState::Answered));
        // An error after the answer does not turn it into a failure.
        s.insert(&ask.error(ep("y.p.1"), "timeout", "late"), "x.p.1")
            .expect("error");
        assert_eq!(state(&s, ask.id), Some(AskState::Answered));

        let other = Envelope::new(ep("x.p.1"), ep("z.p.1"), MessageKind::Ask, "q2");
        s.insert(&other, "z.p.1").expect("insert");
        s.mark_read(other.id, now()).expect("read");
        assert_eq!(state(&s, other.id), Some(AskState::Read));
        s.insert(&other.error(ep("z.p.1"), "wake_failed", "no"), "x.p.1")
            .expect("error");
        assert_eq!(state(&s, other.id), Some(AskState::Failed));
    }

    #[test]
    fn progress_is_kept_on_an_open_ask_and_answering_finds_the_ask_being_worked_on() {
        let mut s = Store::open_in_memory().expect("open");
        let older = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q1");
        let newer = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q2");
        let tell = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "t");
        for e in [&older, &newer, &tell] {
            s.insert(e, "y.p.1").expect("insert");
        }
        assert_eq!(s.answering("y.p.1").expect("q"), None, "nothing read yet");
        s.take_unread("y.p.1", None, now()).expect("take");
        assert_eq!(s.answering("y.p.1").expect("q"), Some(newer.id));

        assert!(s.set_progress(newer.id, "half way").expect("set"));
        assert!(!s.set_progress(tell.id, "x").expect("a tell has none"));
        let m = s.message(newer.id).expect("q").expect("stored");
        assert_eq!(m.progress.as_deref(), Some("half way"));

        s.insert(&newer.reply(ep("y.p.1"), "a"), "x.p.1")
            .expect("reply");
        assert!(!s.set_progress(newer.id, "late").expect("ended"));
        assert_eq!(s.answering("y.p.1").expect("q"), Some(older.id));
    }

    #[test]
    fn a_withdrawn_ask_has_failed_and_no_longer_reaches_its_target() {
        let mut s = Store::open_in_memory().expect("open");
        let ask = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q");
        let answered = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q2");
        s.insert(&ask, "y.p.1").expect("insert");
        s.insert(&answered, "y.p.1").expect("insert");
        s.insert(&answered.reply(ep("y.p.1"), "a"), "x.p.1")
            .expect("reply");
        assert_eq!(
            s.open_asks()
                .expect("open")
                .iter()
                .map(|m| m.envelope.id)
                .collect::<Vec<_>>(),
            [ask.id]
        );
        assert!(s.withdraw(ask.id, now()).expect("withdraw"));
        assert!(!s.withdraw(ask.id, now()).expect("once"));
        assert!(!s.withdraw(answered.id, now()).expect("ended"));
        let m = s.message(ask.id).expect("q").expect("stored");
        assert_eq!(m.state, Some(AskState::Failed));
        let taken = s.take_unread("y.p.1", None, now()).expect("take");
        assert!(taken.iter().all(|m| m.envelope.id != ask.id), "withdrawn");
        assert!(s.open_asks().expect("open").is_empty());
    }

    #[test]
    fn asks_from_lists_one_senders_asks_on_a_thread() {
        let s = Store::open_in_memory().expect("open");
        let first = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q");
        let mut second = Envelope::new(ep("x.p.1"), ep("z.p.1"), MessageKind::Ask, "q");
        second.thread = first.thread;
        let mut theirs = Envelope::new(ep("w.p.1"), ep("y.p.1"), MessageKind::Ask, "q");
        theirs.thread = first.thread;
        for (e, to) in [(&first, "y.p.1"), (&second, "z.p.1"), (&theirs, "y.p.1")] {
            s.insert(e, to).expect("insert");
        }
        s.insert(&first.reply(ep("y.p.1"), "a"), "x.p.1")
            .expect("reply");
        let asks = s.asks_from(first.thread, "x.p.1").expect("asks");
        let ids: Vec<Uuid> = asks.iter().map(|m| m.envelope.id).collect();
        assert_eq!(ids, [first.id, second.id]);
    }

    #[test]
    fn migrates_messages_without_a_state_column() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(
            "CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
             thread TEXT NOT NULL, to_endpoint TEXT NOT NULL, read_at TEXT, envelope TEXT NOT NULL);",
        )
        .expect("old table");
        conn.execute_batch(SCHEMA).expect("schema");
        migrate(&conn).expect("migrate");
        let s = Store { conn };
        let ask = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Ask, "q");
        s.insert(&ask, "y.p.1").expect("insert");
        assert_eq!(
            s.message(ask.id).expect("q").expect("stored").state,
            Some(AskState::Queued)
        );
    }

    #[test]
    fn woken_endpoints_keep_their_name_and_session() {
        let mut s = Store::open_in_memory().expect("open");
        let live = reg(&mut s, AgentKind::Codex, "fleetos");
        let woken = s
            .create_idle(AgentKind::Codex, "fleetos", "/w", Some("S1"), now())
            .expect("create");
        assert_eq!(woken.name, "codex.fleetos.2");
        assert!(!woken.live);
        // A plain registration after the live one leaves must not take the woken name.
        s.set_live(&live.name, false, now()).expect("idle");
        assert_eq!(reg(&mut s, AgentKind::Codex, "fleetos").name, "codex.fleetos.1");
        assert_eq!(reg(&mut s, AgentKind::Codex, "fleetos").name, "codex.fleetos.3");
        // The woken turn's MCP server claims its name and keeps the session.
        let claimed = s
            .register(
                NewEndpoint {
                    kind: AgentKind::Codex,
                    project: "fleetos",
                    session: None,
                    cwd: None,
                    name: Some("codex.fleetos.2"),
                },
                now(),
            )
            .expect("claim");
        assert_eq!(claimed.name, "codex.fleetos.2");
        assert_eq!(claimed.session.as_deref(), Some("S1"));
        assert!(claimed.live);
        assert_eq!(s.project_cwd("fleetos").expect("cwd").as_deref(), Some("/w"));
    }

    #[test]
    fn tasks_finish_once_and_events_page_by_cursor() {
        let s = Store::open_in_memory().expect("open");
        let t = Task {
            id: Uuid::now_v7(),
            worker: "pi.x.w1".into(),
            supervisor: "claude.x.1".into(),
            prompt: "p".into(),
            approvals: "supervisor".into(),
            policy: Some("worktree".into()),
            hold: Some(false),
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
            created_at: now(),
            updated_at: now(),
        };
        s.insert_task(&t).expect("insert");
        assert!(s.set_task_state(t.id, "running", None, now()).expect("run"));
        assert!(
            s.set_task_state(t.id, "done", Some("ok"), now())
                .expect("done")
        );
        assert!(
            !s.set_task_state(t.id, "failed", Some("late"), now())
                .expect("finished stays")
        );
        let got = s.task(t.id).expect("q").expect("task");
        assert_eq!(
            (
                got.state.as_str(),
                got.result.as_deref(),
                got.policy.as_deref()
            ),
            ("done", Some("ok"), Some("worktree"))
        );
        assert_eq!(got.hold, Some(false));

        let a = s
            .add_event(
                Some(t.id),
                "pi.x.w1",
                "tool",
                &serde_json::json!({ "n": 1 }),
                Some("m1"),
                now(),
            )
            .expect("ev");
        s.add_event(
            Some(t.id),
            "pi.x.w1",
            "turn_ended",
            &serde_json::json!({ "n": 2 }),
            None,
            now(),
        )
        .expect("ev");
        s.add_event(
            None,
            "pi.x.w1",
            "ready",
            &serde_json::json!({}),
            None,
            now(),
        )
        .expect("ev");
        let all = s.events(t.id, 0, 10).expect("events");
        assert_eq!(all.len(), 2);
        let after = s.events(t.id, a, 10).expect("events");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].kind, "turn_ended");

        s.add_event(
            None,
            "pi.x.w2",
            "ready",
            &serde_json::json!({}),
            None,
            now(),
        )
        .expect("ev");
        let kinds = ["tool".to_owned(), "ready".to_owned()];
        let seqs = |since, worker, limit| -> Vec<i64> {
            let found = s.all_events(since, worker, &kinds, limit).expect("events");
            found.iter().map(|e| e.seq - a).collect()
        };
        // No cursor: the latest ones, still oldest first. With one: the next ones.
        assert_eq!(seqs(None, None, 2), [2, 3]);
        assert_eq!(seqs(Some(0), None, 2), [0, 2]);
        assert_eq!(seqs(Some(a), None, 10), [2, 3]);
        assert_eq!(seqs(None, Some("pi.x.w1"), 10), [0, 2]);
    }

    #[test]
    fn an_old_database_gains_the_task_columns_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fleetos.db");
        let id = Uuid::now_v7();
        {
            // The tasks table as fleetosd made it before usage and the done check.
            let old = Connection::open(&path).expect("open");
            old.execute_batch(
                "CREATE TABLE tasks (id TEXT PRIMARY KEY, worker TEXT NOT NULL,
                 supervisor TEXT NOT NULL, prompt TEXT NOT NULL, approvals TEXT NOT NULL,
                 state TEXT NOT NULL, result TEXT, created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL);",
            )
            .expect("old schema");
            old.execute(
                "INSERT INTO tasks VALUES (?1, 'w', 's', 'p', 'human', 'done', 'r', ?2, ?2)",
                params![id.to_string(), ts(now()).expect("ts")],
            )
            .expect("old row");
        }
        for _ in 0..2 {
            let s = Store::open(&path).expect("migrate");
            let t = s.task(id).expect("task").expect("row");
            assert_eq!((t.result.as_deref(), t.check), (Some("r"), None));
        }
        let s = Store::open(&path).expect("open");
        let usage = serde_json::json!({ "input_tokens": 1 });
        s.set_task_usage(id, &usage, now()).expect("usage");
        assert_eq!(s.task(id).expect("task").expect("row").usage, Some(usage));
        let mut t = s.task(id).expect("task").expect("row");
        t.id = Uuid::now_v7();
        t.check = Some("true".into());
        s.insert_task(&t).expect("insert");
        assert_eq!(
            s.task(t.id).expect("task").expect("row").check.as_deref(),
            Some("true")
        );
    }

    #[test]
    fn a_roots_tokens_count_from_a_time_on_and_old_usage_has_no_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fleetos.db");
        let old_id = Uuid::now_v7();
        {
            // A task as fleetosd stored it before usage kept the time its turn ended.
            let old = Connection::open(&path).expect("open");
            old.execute_batch(
                "CREATE TABLE tasks (id TEXT PRIMARY KEY, worker TEXT NOT NULL,
                 supervisor TEXT NOT NULL, prompt TEXT NOT NULL, approvals TEXT NOT NULL,
                 policy TEXT, state TEXT NOT NULL, result TEXT, usage TEXT, \"check\" TEXT,
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL, handoff TEXT,
                 handed_from TEXT, root TEXT);",
            )
            .expect("old schema");
            old.execute(
                "INSERT INTO tasks (id, worker, supervisor, prompt, approvals, state, usage,
                    created_at, updated_at, root)
                 VALUES (?1, 'w', 's', 'p', 'human', 'done', '{\"input_tokens\":7}', ?2, ?2, 'r')",
                params![old_id.to_string(), ts(now()).expect("ts")],
            )
            .expect("old row");
        }
        let s = Store::open(&path).expect("migrate");
        let noon = OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time");
        let second = time::Duration::seconds(1);
        let mut t = s.task(old_id).expect("task").expect("row");
        for (ended, tokens) in [(noon - second, 100), (noon, 20), (noon + second, 3)] {
            t.id = Uuid::now_v7();
            s.insert_task(&t).expect("insert");
            s.set_task_root(t.id, "r").expect("root");
            let usage = serde_json::json!({ "input_tokens": tokens });
            s.set_task_usage(t.id, &usage, ended).expect("usage");
        }
        let tokens = |since| s.root_tokens("r", since).expect("tokens");
        assert_eq!(tokens(None), 130);
        // From a time on: the turn that ended at it counts, and the old row never does.
        assert_eq!(tokens(Some(noon)), 23);
        assert_eq!(tokens(Some(noon + second + second)), 0);
        let of_worker = s.tasks_with_usage("w").expect("tasks");
        assert_eq!(of_worker.len(), 4);
        assert!(s.tasks_with_usage("other").expect("tasks").is_empty());
        assert_eq!(s.root_tokens("other", None).expect("tokens"), 0);
    }

    #[test]
    fn an_old_database_gains_the_metrics_in_place_and_its_rows_stay_unmeasured() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fleetos.db");
        let old_ask = Envelope::new(ep("a.p.1"), ep("b.p.1"), MessageKind::Ask, "old");
        let old_task = Uuid::now_v7();
        {
            // The messages and tasks as fleetosd made them before it measured anything.
            let old = Connection::open(&path).expect("open");
            old.execute_batch(
                "CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 id TEXT NOT NULL UNIQUE, thread TEXT NOT NULL, to_endpoint TEXT NOT NULL,
                 read_at TEXT, envelope TEXT NOT NULL);
                 CREATE TABLE tasks (id TEXT PRIMARY KEY, worker TEXT NOT NULL,
                 supervisor TEXT NOT NULL, prompt TEXT NOT NULL, approvals TEXT NOT NULL,
                 policy TEXT, state TEXT NOT NULL, result TEXT, usage TEXT, \"check\" TEXT,
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL, handoff TEXT,
                 handed_from TEXT, root TEXT);",
            )
            .expect("old schema");
            old.execute(
                "INSERT INTO messages (id, thread, to_endpoint, envelope) VALUES (?1, ?2, ?3, ?4)",
                params![
                    old_ask.id.to_string(),
                    old_ask.thread.to_string(),
                    "b.p.1",
                    serde_json::to_string(&old_ask).expect("json")
                ],
            )
            .expect("old message");
            old.execute(
                "INSERT INTO tasks (id, worker, supervisor, prompt, approvals, state,
                    created_at, updated_at)
                 VALUES (?1, 'w', 's', 'p', 'human', 'running', ?2, ?2)",
                params![old_task.to_string(), ts(now()).expect("ts")],
            )
            .expect("old task");
        }
        let epoch = OffsetDateTime::UNIX_EPOCH;
        // Opening twice migrates once. What was there is kept and has no measures.
        for _ in 0..2 {
            let s = Store::open(&path).expect("migrate");
            assert!(s.metrics_since(epoch).expect("metrics").is_empty());
            assert!(s.message(old_ask.id).expect("q").is_some());
            assert!(s.task(old_task).expect("q").is_some());
        }
        let mut s = Store::open(&path).expect("open");
        // Reading, answering and ending what is unmeasured measures nothing, and fails nothing.
        assert_eq!(s.take_unread("b.p.1", None, now()).expect("take").len(), 1);
        let reply = old_ask.reply(ep("b.p.1"), "late");
        s.insert(&reply, "a.p.1").expect("reply");
        assert_eq!(s.fail_unfinished_tasks(now()).expect("fail"), 1);
        let measured = s.metrics_since(epoch).expect("metrics");
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0].id, reply.id.to_string());
    }

    #[test]
    fn a_message_is_measured_from_created_to_replied() {
        let mut s = Store::open_in_memory().expect("open");
        let ask = Envelope::new(ep("a.p.1"), ep("b.p.1"), MessageKind::Ask, "q");
        s.insert(&ask, "b.p.1").expect("insert");
        let of = |s: &Store, id: Uuid| -> Metric {
            let all = s
                .metrics_since(OffsetDateTime::UNIX_EPOCH)
                .expect("metrics");
            let found = all.into_iter().find(|m| m.id == id.to_string());
            found.expect("measured")
        };
        let m = of(&s, ask.id);
        assert_eq!(
            (m.kind.as_str(), m.at),
            ("message", unix_ms(ask.created_at))
        );
        assert_eq!(m.data["kind"], "ask");
        assert!(m.data["delivered"].is_i64());
        assert!(m.data.get("read").is_none() && m.data.get("replied").is_none());

        let read_at = ask.created_at + time::Duration::seconds(2);
        s.take_unread("b.p.1", None, read_at).expect("take");
        assert_eq!(of(&s, ask.id).data["read"], unix_ms(read_at));
        // The first time stays: a second read or reply changes nothing.
        s.mark_read(ask.id, read_at + time::Duration::seconds(5))
            .expect("read again");
        assert_eq!(of(&s, ask.id).data["read"], unix_ms(read_at));

        let reply = ask.reply(ep("b.p.1"), "a");
        s.insert(&reply, "a.p.1").expect("reply");
        let m = of(&s, ask.id);
        let replied = m.data["replied"].as_i64().expect("replied");
        assert_eq!(m.data["error"], false);
        let mut error = ask.reply(ep("b.p.1"), "late failure");
        error.kind = MessageKind::Error;
        s.insert(&error, "a.p.1").expect("error");
        let m = of(&s, ask.id);
        assert_eq!(
            (m.data["replied"].as_i64(), &m.data["error"]),
            (Some(replied), &false.into())
        );
        assert_eq!(of(&s, reply.id).data["kind"], "reply");

        // A message kept only for the log of one sent to a paired host is marked so.
        let far = Envelope::new(ep("a.p.1"), ep("b.p.1"), MessageKind::Ask, "far");
        s.insert(&far, "b.p.1@vps").expect("insert");
        assert_eq!(of(&s, far.id).data["remote"], true);

        // Measures begin once and take what is added.
        s.metric_start(
            "task",
            "t1",
            ask.created_at,
            &serde_json::json!({ "worker": "w" }),
        )
        .expect("start");
        s.metric_start(
            "task",
            "t1",
            read_at,
            &serde_json::json!({ "worker": "other" }),
        )
        .expect("start again");
        s.metric_add(
            "task",
            "t1",
            &serde_json::json!({ "started": 5, "worker": "x" }),
        )
        .expect("add");
        s.metric_add("task", "none", &serde_json::json!({ "started": 5 }))
            .expect("add to none");
        let all = s
            .metrics_since(OffsetDateTime::UNIX_EPOCH)
            .expect("metrics");
        let task = all.iter().find(|m| m.kind == "task").expect("task");
        assert_eq!(
            task.data,
            serde_json::json!({ "worker": "w", "started": 5 })
        );
    }

    #[test]
    fn a_finished_measure_is_in_the_window_of_its_end_and_an_open_one_of_its_start() {
        let s = Store::open_in_memory().expect("open");
        let from = OffsetDateTime::UNIX_EPOCH + time::Duration::days(10);
        let (before, after) = (
            from - time::Duration::hours(1),
            from + time::Duration::hours(1),
        );
        let (ms_before, ms_after) = (unix_ms(before), unix_ms(after));
        let rows = [
            // Began before the window and ended in it: in.
            (
                "task",
                "ended_in",
                before,
                serde_json::json!({ "ended": ms_after }),
            ),
            (
                "wake",
                "woke_in",
                before,
                serde_json::json!({ "ended": ms_after }),
            ),
            (
                "message",
                "replied_in",
                before,
                serde_json::json!({ "kind": "ask", "replied": ms_after }),
            ),
            (
                "approval",
                "answered_in",
                before,
                serde_json::json!({ "answered": ms_after }),
            ),
            // Ended at the window's first moment: in. Ended before it: out.
            (
                "task",
                "ended_at_from",
                before,
                serde_json::json!({ "ended": unix_ms(from) }),
            ),
            (
                "task",
                "ended_before",
                before,
                serde_json::json!({ "ended": ms_before }),
            ),
            // Open: by its start.
            (
                "task",
                "open_before",
                before,
                serde_json::json!({ "started": ms_before }),
            ),
            ("task", "open_in", after, serde_json::json!({})),
            ("approval", "asked_before", before, serde_json::json!({})),
            // These never end: by their start.
            (
                "message",
                "tell_before",
                before,
                serde_json::json!({ "kind": "tell" }),
            ),
            (
                "message",
                "tell_in",
                after,
                serde_json::json!({ "kind": "tell" }),
            ),
            ("refusal", "refused_in", after, serde_json::json!({})),
            // A message's end is its reply, not an `ended` field.
            (
                "message",
                "ask_open",
                before,
                serde_json::json!({ "kind": "ask", "ended": ms_after }),
            ),
        ];
        for (kind, id, at, data) in &rows {
            s.metric_start(kind, id, *at, data).expect("measure");
        }
        let mut ids: Vec<String> = s
            .metrics_since(from)
            .expect("metrics")
            .into_iter()
            .map(|m| m.id)
            .collect();
        ids.sort();
        let want = [
            "answered_in",
            "ended_at_from",
            "ended_in",
            "open_in",
            "refused_in",
            "replied_in",
            "tell_in",
            "woke_in",
        ];
        assert_eq!(ids, want);

        // Both halves are served by an index, the ended ones by the end's.
        let plan: Vec<String> = s
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT seq FROM metrics WHERE ({METRIC_END}) >= 0"
            ))
            .expect("plan")
            .query_map([], |r| r.get::<_, String>(3))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("plan rows");
        assert!(plan.iter().any(|p| p.contains("metrics_end")), "{plan:?}");
    }

    #[test]
    fn old_measures_are_pruned_in_batches_and_events_are_kept() {
        let s = Store::open_in_memory().expect("open");
        let day = OffsetDateTime::UNIX_EPOCH + time::Duration::days(100);
        for n in 0..5 {
            let at = day - time::Duration::days(10 - n);
            let id = format!("old{n}");
            s.metric_start("task", &id, at, &serde_json::json!({}))
                .expect("old");
        }
        s.metric_start("task", "new", day, &serde_json::json!({}))
            .expect("new");
        let task = Uuid::now_v7();
        let old = day - time::Duration::days(50);
        s.add_event(Some(task), "w", "note", &serde_json::json!({}), None, old)
            .expect("event");

        // Two at a time, the oldest first; what began at `before` stays.
        assert_eq!(s.prune_metrics(day, 2).expect("prune"), 2);
        let left = |s: &Store| -> Vec<String> {
            let all = s
                .metrics_since(OffsetDateTime::UNIX_EPOCH)
                .expect("metrics");
            all.into_iter().map(|m| m.id).collect()
        };
        assert_eq!(left(&s), ["old2", "old3", "old4", "new"]);
        assert_eq!(s.prune_metrics(day, 2).expect("prune"), 2);
        assert_eq!(s.prune_metrics(day, 2).expect("prune"), 1);
        assert_eq!(s.prune_metrics(day, 2).expect("prune"), 0);
        assert_eq!(left(&s), ["new"]);
        assert_eq!(s.events(task, 0, 10).expect("events").len(), 1);
    }

    #[test]
    fn an_old_events_table_gains_the_model_column_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fleetos.db");
        {
            // The events table as fleetosd made it before events kept a model.
            let old = Connection::open(&path).expect("open");
            old.execute_batch(
                "CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, task TEXT,
                 worker TEXT NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL,
                 at TEXT NOT NULL);",
            )
            .expect("old schema");
            old.execute(
                "INSERT INTO events (worker, kind, data, at) VALUES ('w', 'spawned', '{}', ?1)",
                params![ts(now()).expect("ts")],
            )
            .expect("old row");
        }
        // Opening twice migrates once.
        for _ in 0..2 {
            Store::open(&path).expect("migrate");
        }
        let s = Store::open(&path).expect("open");
        for (kind, model) in [("ready", Some("m1")), ("exited", Some(""))] {
            s.add_event(None, "w", kind, &serde_json::json!({}), model, now())
                .expect("add");
        }
        let kinds: Vec<String> = ["spawned", "ready", "exited"].map(String::from).into();
        let models: Vec<Option<String>> = s
            .all_events(None, None, &kinds, 10)
            .expect("events")
            .into_iter()
            .map(|e| e.model)
            .collect();
        assert_eq!(models, [None, Some("m1".into()), Some(String::new())]);
    }

    #[test]
    fn an_old_endpoints_table_gains_the_model_column_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fleetos.db");
        {
            let old = Connection::open(&path).expect("open");
            old.execute_batch(
                "CREATE TABLE endpoints (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    project TEXT NOT NULL,
                    session TEXT,
                    cwd TEXT,
                    live INTEGER NOT NULL,
                    registered_at TEXT NOT NULL,
                    last_seen TEXT NOT NULL
                );",
            )
            .expect("old schema");
            old.execute(
                "INSERT INTO endpoints (name, kind, project, session, cwd, live, registered_at, last_seen)
                 VALUES ('claude.home.1', 'claude', 'home', NULL, '/tmp', 1, ?1, ?1)",
                params![ts(now()).expect("ts")],
            )
            .expect("old row");
        }
        // Opening twice migrates once and leaves the existing row with no model.
        for _ in 0..2 {
            let s = Store::open(&path).expect("migrate");
            let ep = s.endpoint("claude.home.1").expect("q").expect("row");
            assert_eq!(ep.model, None);
        }
        let s = Store::open(&path).expect("open");
        s.set_endpoint_model("claude.home.1", "claude-opus-5-5")
            .expect("set model");
        drop(s);

        let reopened = Store::open(&path).expect("reopen");
        let ep = reopened.endpoint("claude.home.1").expect("q").expect("row");
        assert_eq!(ep.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn unfinished_tasks_fail_on_restart() {
        let s = Store::open_in_memory().expect("open");
        let mut t = Task {
            id: Uuid::now_v7(),
            worker: "w".into(),
            supervisor: "s".into(),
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
            created_at: now(),
            updated_at: now(),
        };
        s.insert_task(&t).expect("insert");
        t.id = Uuid::now_v7();
        t.state = "done".into();
        s.insert_task(&t).expect("insert");
        t.id = Uuid::now_v7();
        t.state = "queued".into();
        s.insert_task(&t).expect("queued");
        assert_eq!(s.fail_unfinished_tasks(now()).expect("fail"), 1);
        // spec: conversation.AC-015
        let ends = s.all_events(None, Some(&t.worker), &["turn_ended".into()], 9).expect("events");
        assert_eq!(ends.len(), 1, "only the one that ran was cut off");
        assert_eq!(ends[0].data["text"], "fleetosd restarted");
        assert_eq!(
            s.task(t.id).expect("queued row").expect("queued").state,
            "queued"
        );
    }

    #[test]
    fn mark_all_idle_on_restart() {
        let mut s = Store::open_in_memory().expect("open");
        reg(&mut s, AgentKind::Codex, "fleetos");
        assert_eq!(s.mark_all_idle().expect("idle"), 1);
        assert!(!s.endpoints(None, None).expect("list")[0].live);
    }

    // spec: web-console.AC-004
    #[test]
    fn work_that_ended_before_handling_was_kept_counts_as_handled() {
        let (done, open) = (Uuid::now_v7(), Uuid::now_v7());
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(SCHEMA).expect("schema");
        for (id, state) in [(done, "done"), (open, "running")] {
            conn.execute(
                "INSERT INTO tasks (id, worker, supervisor, prompt, approvals, state, created_at, updated_at)
                 VALUES (?1, 'w', 'human', 'p', 'human', ?2, '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z')",
                params![id.to_string(), state],
            )
            .expect("old task");
        }
        migrate(&conn).expect("migrate");
        let s = Store { conn };
        assert_eq!(s.handled(10).expect("q"), [format!("task:{done}")]);
        // A task that ends later is new, also after the next start.
        s.set_task_state(open, "done", None, OffsetDateTime::now_utc())
            .expect("end");
        migrate(&s.conn).expect("a second run changes nothing");
        assert_eq!(s.handled(10).expect("q").len(), 1);
        let now = OffsetDateTime::now_utc();
        assert!(s.mark_handled(&format!("task:{open}"), now).expect("mark"));
        assert!(!s.mark_handled(&format!("task:{open}"), now).expect("again"));
        assert_eq!(s.handled(10).expect("q")[0], format!("task:{open}"));
    }

    #[test]
    fn old_hosts_table_gains_the_control_column() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(
            "CREATE TABLE hosts (label TEXT PRIMARY KEY, fingerprint TEXT NOT NULL UNIQUE,
                addr TEXT, paired_at TEXT NOT NULL);
             INSERT INTO hosts VALUES ('vps', 'ff', NULL, '2026-11-27T00:00:00Z');",
        )
        .expect("old schema");
        conn.execute_batch(SCHEMA).expect("schema");
        migrate(&conn).expect("migrate");
        migrate(&conn).expect("a second run changes nothing");
        let s = Store { conn };
        let h = s.host("vps").expect("q").expect("kept");
        assert!(!h.control, "an old pairing gets no control");
    }

    #[test]
    fn old_tasks_table_gains_the_handover_columns() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, worker TEXT NOT NULL,
                supervisor TEXT NOT NULL, prompt TEXT NOT NULL, approvals TEXT NOT NULL,
                state TEXT NOT NULL, result TEXT, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL);
             INSERT INTO tasks VALUES ('01a21b40-a065-74c0-a26c-2d66e70b43b2', 'w', 's', 'p',
                'supervisor', 'done', 'ok', '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z');",
        )
        .expect("old schema");
        conn.execute_batch(SCHEMA).expect("schema");
        migrate(&conn).expect("migrate");
        migrate(&conn).expect("a second run changes nothing");
        let s = Store { conn };
        let mut t = s.tasks(1).expect("q").remove(0);
        assert_eq!((&t.handoff, t.handed_from), (&None, None));
        let old = t.id;
        s.set_task_handoff(old, "note").expect("handoff");
        let got = s.task(old).expect("q").expect("task");
        assert_eq!(got.handoff.as_deref(), Some("note"));
        assert!(!s.set_task_prompt(old, "late", now()).expect("finished"));
        t.id = Uuid::now_v7();
        t.state = "queued".into();
        t.handed_from = Some(old);
        s.insert_task(&t).expect("insert");
        assert!(s.set_task_prompt(t.id, "full", now()).expect("prompt"));
        let got = s.task(t.id).expect("q").expect("task");
        assert_eq!((got.prompt.as_str(), got.handed_from), ("full", Some(old)));
        assert!(s.has_successor(old).expect("pending"));
        s.set_task_state(t.id, "done", None, now()).expect("done");
        assert!(!s.has_successor(old).expect("finished"));
    }

    #[test]
    fn old_tasks_table_gains_the_policy_column() {
        let conn = Connection::open_in_memory().expect("open");
        let id = Uuid::now_v7();
        conn.execute_batch(&format!(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY, worker TEXT NOT NULL, supervisor TEXT NOT NULL,
                prompt TEXT NOT NULL, approvals TEXT NOT NULL, state TEXT NOT NULL,
                result TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO tasks VALUES ('{id}', 'w', 's', 'p', 'supervisor', 'done', NULL,
                '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z');"
        ))
        .expect("old schema");
        conn.execute_batch(SCHEMA).expect("schema");
        migrate(&conn).expect("migrate");
        migrate(&conn).expect("a second run changes nothing");
        let s = Store { conn };
        let got = s.task(id).expect("q").expect("kept");
        assert_eq!(got.policy, None);
    }

    #[test]
    fn old_tasks_table_gains_the_owner_columns() {
        let conn = Connection::open_in_memory().expect("open");
        let id = Uuid::now_v7();
        conn.execute_batch(&format!(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY, worker TEXT NOT NULL, supervisor TEXT NOT NULL,
                prompt TEXT NOT NULL, approvals TEXT NOT NULL, state TEXT NOT NULL,
                result TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO tasks VALUES ('{id}', 'w', 's', 'p', 'supervisor', 'done', NULL,
                '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z');"
        ))
        .expect("old schema");
        conn.execute_batch(SCHEMA).expect("schema");
        migrate(&conn).expect("migrate");
        migrate(&conn).expect("a second run changes nothing");
        let s = Store { conn };
        let mut t = s.task(id).expect("q").expect("kept");
        assert_eq!(t.owner, Owner::default());
        t.id = Uuid::now_v7();
        t.state = "running".into();
        t.owner = Owner {
            repo: Some("https://github.com/a/b.git".into()),
            branch: Some("feat".into()),
            pr: Some("12".into()),
            role: Some("implementer".into()),
        };
        s.insert_task(&t).expect("insert");
        let got = s.task(t.id).expect("q").expect("task");
        assert_eq!(got.owner, t.owner);
        let open = s.open_tasks_for_pr("12").expect("q");
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, t.id);
    }

    #[test]
    fn hosts_pair_unpair_and_outbox_order() {
        let s = Store::open_in_memory().expect("open");
        let now = OffsetDateTime::now_utc();
        let fp = "a".repeat(64);
        let h = s
            .pair_host("vps", &fp, Some("1.2.3.4:7443"), true, now)
            .expect("pair");
        assert!(h.control);
        assert!(s.pair_host("other", &fp, None, false, now).is_err());
        let h = s.pair_host("vps", &fp, None, false, now).expect("re-pair");
        assert_eq!((h.addr, h.control), (None, false));
        let a = Envelope::new(
            "claude.x.1".parse().expect("a"),
            "pi@@vps".parse().expect("a"),
            fleetos_proto::MessageKind::Ask,
            "one",
        );
        let b = a.reply("claude.x.1".parse().expect("a"), "two");
        assert!(s.outbox_push("vps", &a).expect("push"));
        assert!(!s.outbox_push("vps", &a).expect("dup"));
        s.outbox_push("vps", &b).expect("push");
        let ids: Vec<_> = s
            .outbox("vps")
            .expect("outbox")
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec![a.id, b.id]);
        s.outbox_remove(a.id).expect("remove");
        assert_eq!(s.outbox("vps").expect("outbox").len(), 1);
        assert!(s.unpair_host("vps").expect("unpair"));
        assert!(s.outbox("vps").expect("outbox").is_empty());
        assert!(s.hosts().expect("hosts").is_empty());
    }
}
