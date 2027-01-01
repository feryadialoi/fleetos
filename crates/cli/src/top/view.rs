//! What `fleetos console` shows, from what fleetosd answers: one row per worker in a tree of who
//! supervises whom, each saying whether it works, is stuck, or needs the person. Pure, so a
//! test can draw it without a terminal.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use time::OffsetDateTime;

/// What fleetosd said, local and from paired hosts.
#[derive(Default)]
pub struct Fleet {
    pub workers: Vec<Value>,
    pub tasks: Vec<Value>,
    pub approvals: Vec<Value>,
    /// The model each live agent session runs, by endpoint name: a supervisor's.
    pub models: HashMap<String, String>,
    /// Asks between agents not yet answered, as `asks` gives them.
    pub asks: Vec<Value>,
    /// Hosts that could not be read, and why.
    pub unreachable: Vec<(String, String)>,
    /// Schedules as `schedule list` gives them, each with its last run.
    pub schedules: Vec<Value>,
    /// This machine's endpoints as `peers` gives them: agent sessions, workers and `human`.
    pub peers: Vec<Value>,
    /// The sessions the person opened and the holder keeps, as `held` gives them.
    pub held: Vec<Value>,
    /// The last script runs, newest first (DESIGN.md 16.34).
    pub scripts: Vec<Value>,
}

/// What the event stream told about each worker and task, beyond the snapshot.
#[derive(Default)]
pub struct Activity {
    /// Worker -> its last tool call: (tool, detail, when, in ms).
    pub last_tool: HashMap<String, (String, String, i64)>,
    /// Task -> the stall note.
    pub stalled: HashMap<String, String>,
    /// Task -> the check command.
    pub check: HashMap<String, String>,
    /// Task -> whether its check passed.
    pub checked: HashMap<String, bool>,
}

impl Activity {
    /// Take in one event of the `events` feed.
    pub fn add(&mut self, e: &Value) {
        let worker = text(e, "worker");
        let task = text(e, "task");
        let data = &e["data"];
        match text(e, "kind").as_str() {
            "tool" => {
                let at = ms(e["at"].as_str());
                self.last_tool
                    .insert(worker, (text(data, "name"), text(data, "detail"), at));
            }
            "stalled" => {
                self.stalled.insert(task, text(data, "note"));
            }
            "checking" => {
                self.check.insert(task, text(data, "command"));
            }
            "check" => {
                self.checked
                    .insert(task, data["passed"].as_bool().unwrap_or(false));
            }
            "started" => {
                self.stalled.remove(&task);
            }
            _ => {}
        }
    }
}

/// How a worker stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Starting,
    Working,
    NeedsYou,
    Stalled,
    Checking,
    Done,
    Failed,
    Cancelled,
    Idle,
    /// A schedule an agent proposed: it runs only once the person approves it.
    Proposed,
    /// A schedule that runs on its timetable.
    ScheduleOn,
    ScheduleOff,
    /// A live agent session FleetOS did not start and supervises no worker: reached by ask.
    Peer,
}

impl Standing {
    pub fn label(self) -> &'static str {
        match self {
            Standing::Starting => "… starting",
            Standing::Working => "● working",
            Standing::NeedsYou => "⏸ needs you",
            Standing::Stalled => "⚠ stalled",
            Standing::Checking => "◌ checking",
            Standing::Done => "✓ done",
            Standing::Failed => "✗ failed",
            Standing::Cancelled => "◼ cancelled",
            Standing::Idle => "○ idle",
            Standing::Proposed => "⏸ proposed",
            Standing::ScheduleOn => "⏱ on",
            Standing::ScheduleOff => "○ off",
            Standing::Peer => "◇ live",
        }
    }

    /// The ANSI color of its label.
    pub fn color(self) -> &'static str {
        match self {
            Standing::Working => "\x1b[32m",
            Standing::NeedsYou | Standing::Proposed => "\x1b[1;33m",
            Standing::ScheduleOn => "\x1b[36m",
            Standing::Stalled | Standing::Failed => "\x1b[1;31m",
            Standing::Checking => "\x1b[36m",
            Standing::Done => "\x1b[2;32m",
            _ => "\x1b[2m",
        }
    }
}

/// One line of the tree.
#[derive(Debug, Clone)]
pub enum Row {
    /// A supervisor that is no worker shown here: `human`, or an agent session, with the
    /// model it runs when known.
    Root(String, Option<String>),
    Worker(WorkerRow),
}

#[derive(Debug, Clone)]
pub struct WorkerRow {
    pub name: String,
    /// Input, output and cached tokens of its turns so far.
    pub tokens: u64,
    /// The tree lines before the name.
    pub prefix: String,
    pub what: String,
    pub standing: Standing,
    /// How long it has stood so, when that is known.
    pub since: Option<i64>,
    pub title: String,
    /// The last thing worth knowing: what it does, wants, or how it ended.
    pub note: String,
    /// It runs in a terminal fleetosd holds: A attaches.
    pub terminal: bool,
    /// Its current task, to cancel.
    pub task: Option<String>,
    /// Its oldest open approval, to answer.
    pub approval: Option<String>,
    /// The row is a schedule, not a worker: a and d approve or reject a proposed one.
    pub schedule: bool,
}

pub(crate) fn text(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// An RFC 3339 time in ms since the epoch, 0 when there is none.
pub fn ms(at: Option<&str>) -> i64 {
    at.and_then(|s| OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok())
        .map(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap_or(0))
        .unwrap_or(0)
}

/// `950`, `1.2k`, `3.4M`.
pub fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..999_950 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// `42s`, `5m07s`, `1h04m`.
pub fn age(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// A duration to the minute, for one that is only background: `42s`, `56m`, `1h04m`.
pub fn rough_age(ms: i64) -> String {
    match ms.max(0) / 1000 {
        s @ 60..3600 => format!("{}m", s / 60),
        _ => age(ms),
    }
}

/// What a tool call is about, short: a command, a file name, a pattern.
fn gist(tool: &str, detail: &str) -> String {
    let what = serde_json::from_str::<Value>(detail)
        .ok()
        .and_then(|v| {
            for key in [
                "command",
                "file_path",
                "notebook_path",
                "path",
                "pattern",
                "url",
                "query",
            ] {
                if let Some(s) = v[key].as_str() {
                    return Some(if key.ends_with("path") {
                        s.rsplit('/').next().unwrap_or(s).to_owned()
                    } else {
                        s.to_owned()
                    });
                }
            }
            None
        })
        .unwrap_or_else(|| detail.to_owned());
    let what: String = what.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{tool} {what}").trim().to_owned()
}

pub(crate) fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned()
}

/// What a task asks, in one line. Mail that became a task starts with who sent it and how to
/// answer (`fleetos_daemon::mailtext`), which says nothing of the work.
pub(crate) fn asked(prompt: &str) -> String {
    let header = |l: &str| {
        l.starts_with("FleetOS mail.")
            || (l.contains(" from ") && (l.ends_with("No answer needed.") || l.contains("fleetos_reply message_id")))
    };
    let rest: Vec<&str> = prompt.lines().map(str::trim).skip_while(|l| l.is_empty() || header(l)).collect();
    first_line(if rest.is_empty() { prompt } else { rest[0] })
}

/// The rows to show at `now` (ms), workers under their supervisors. `focus` keeps only what
/// is under one supervisor, worker or project.
pub fn rows(fleet: &Fleet, act: &Activity, now: i64, focus: Option<&str>) -> Vec<Row> {
    let live: Vec<&Value> = fleet
        .workers
        .iter()
        .filter(|w| w["state"] != "exited" && w["killed"] != Value::Bool(true))
        .collect();
    let names: HashSet<String> = live.iter().map(|w| text(w, "name")).collect();
    let tasks: HashMap<String, &Value> = fleet.tasks.iter().map(|t| (text(t, "id"), t)).collect();
    // A worker's newest task, for one that has none running.
    let mut latest: HashMap<String, &Value> = HashMap::new();
    for t in &fleet.tasks {
        let w = text(t, "worker");
        if latest
            .get(&w)
            .is_none_or(|l| text(l, "created_at") < text(t, "created_at"))
        {
            latest.insert(w, t);
        }
    }
    let mut asks: HashMap<String, &Value> = HashMap::new();
    for a in &fleet.approvals {
        asks.entry(text(a, "worker")).or_insert(a);
    }

    let mut under: HashMap<String, Vec<&Value>> = HashMap::new();
    for w in &live {
        under.entry(text(w, "supervisor")).or_default().push(w);
    }
    for list in under.values_mut() {
        list.sort_by_key(|w| text(w, "started_at"));
    }
    let mut roots: Vec<String> = under
        .keys()
        .filter(|s| !names.contains(*s))
        .cloned()
        .collect();
    roots.sort_by_key(|r| (r != "human", r.clone()));

    let wanted = |root: &str| -> bool {
        let Some(f) = focus else { return true };
        if root == f {
            return true;
        }
        // A worker under it, or its project.
        let mut stack = vec![root.to_owned()];
        while let Some(s) = stack.pop() {
            for w in under.get(&s).into_iter().flatten() {
                let name = text(w, "name");
                if name == f || text(w, "project") == f {
                    return true;
                }
                stack.push(name);
            }
        }
        false
    };

    let mut out = Vec::new();
    for root in roots.iter().filter(|r| wanted(r)) {
        out.push(Row::Root(root.clone(), fleet.models.get(root).cloned()));
        let mut stack: Vec<(&Value, String, bool)> = under
            .get(root)
            .map(|list| {
                list.iter()
                    .enumerate()
                    .rev()
                    .map(|(i, w)| (*w, String::new(), i + 1 == list.len()))
                    .collect()
            })
            .unwrap_or_default();
        while let Some((w, indent, last)) = stack.pop() {
            let name = text(w, "name");
            let prefix = format!("{indent}{}", if last { "└─ " } else { "├─ " });
            out.push(Row::Worker(worker_row(
                w, &prefix, &tasks, &latest, &asks, act, now,
            )));
            let child_indent = format!("{indent}{}", if last { "   " } else { "│  " });
            if let Some(kids) = under.get(&name) {
                for (i, k) in kids.iter().enumerate().rev() {
                    stack.push((*k, child_indent.clone(), i + 1 == kids.len()));
                }
            }
        }
    }
    // Live sessions not in the tree above: no worker of FleetOS's, and none supervised.
    let known: HashSet<String> = fleet.workers.iter().map(|w| text(w, "name")).collect();
    let peers: Vec<&Value> = fleet
        .peers
        .iter()
        .filter(|p| p["live"] == Value::Bool(true))
        .filter(|p| {
            let name = text(p, "name");
            name != "human" && !known.contains(&name) && !roots.contains(&name)
        })
        .collect();
    if focus.is_none() && !peers.is_empty() {
        out.push(Row::Root("peers".into(), None));
        for (i, p) in peers.iter().enumerate() {
            let prefix = if i + 1 == peers.len() { "└─ " } else { "├─ " };
            out.push(Row::Worker(peer_row(p, prefix, now)));
        }
    }
    if focus.is_none() && !fleet.schedules.is_empty() {
        out.push(Row::Root("schedules".into(), None));
        let n = fleet.schedules.len();
        for (i, s) in fleet.schedules.iter().enumerate() {
            let prefix = if i + 1 == n { "└─ " } else { "├─ " };
            out.push(Row::Worker(schedule_row(s, prefix, now)));
        }
    }
    out
}

fn worker_row(
    w: &Value,
    prefix: &str,
    tasks: &HashMap<String, &Value>,
    latest: &HashMap<String, &Value>,
    asks: &HashMap<String, &Value>,
    act: &Activity,
    now: i64,
) -> WorkerRow {
    let name = text(w, "name");
    let model = text(w, "model");
    let what = if model.is_empty() {
        text(w, "kind")
    } else {
        // Without its provider, as `opencode-go/claude-haiku-5-5` is `haiku-5-5`.
        let model = model.rsplit('/').next().unwrap_or(&model);
        format!(
            "{} {}",
            text(w, "kind"),
            model.trim_start_matches("claude-")
        )
    };
    let current = w["current_task"].as_str().map(str::to_owned);
    let task = current
        .as_ref()
        .and_then(|id| tasks.get(id).copied())
        .or_else(|| latest.get(&name).copied());
    let task_id = task.map(|t| text(t, "id"));
    let title = task
        .map(|t| asked(&text(t, "prompt")))
        .unwrap_or_default();
    let since_task = task.map(|t| ms(t["updated_at"].as_str().or(t["created_at"].as_str())));
    let tool = act.last_tool.get(&name);
    let doing = tool
        .map(|(t, d, at)| format!("{} · {} ago", gist(t, d), rough_age(now - at)))
        .unwrap_or_default();
    let ask = asks.get(&name);
    let state = text(w, "state");
    let stalled = task_id.as_ref().and_then(|id| act.stalled.get(id));
    let (standing, since, note) = match state.as_str() {
        "starting" => (
            Standing::Starting,
            Some(ms(w["started_at"].as_str())),
            String::new(),
        ),
        "awaiting_approval" => {
            let wants = ask
                .map(|a| gist(&text(a, "tool"), &text(a, "detail")))
                .unwrap_or_default();
            (Standing::NeedsYou, since_task, format!("wants: {wants}"))
        }
        "checking" => {
            let cmd = task_id.as_ref().and_then(|id| act.check.get(id)).cloned();
            let cmd = cmd
                .or_else(|| task.map(|t| text(t, "check")))
                .unwrap_or_default();
            (Standing::Checking, since_task, cmd)
        }
        "busy" if stalled.is_some() => (
            Standing::Stalled,
            since_task,
            stalled.cloned().unwrap_or_default(),
        ),
        "busy" => (
            Standing::Working,
            task.map(|t| ms(t["created_at"].as_str())),
            doing,
        ),
        _ => match task.map(|t| text(t, "state")).as_deref() {
            Some("done") => {
                let id = task_id.clone().unwrap_or_default();
                let note = match (act.checked.get(&id), task.map(|t| text(t, "check"))) {
                    (Some(true), Some(c)) if !c.is_empty() => format!("check passed · {c}"),
                    _ => first_line(&task.map(|t| text(t, "result")).unwrap_or_default()),
                };
                (Standing::Done, since_task, note)
            }
            Some("failed") => (
                Standing::Failed,
                since_task,
                first_line(&task.map(|t| text(t, "result")).unwrap_or_default()),
            ),
            Some("cancelled") => (Standing::Cancelled, since_task, String::new()),
            _ => (Standing::Idle, None, String::new()),
        },
    };
    let usage = &w["usage"];
    let tokens = ["input_tokens", "output_tokens", "cached_tokens"]
        .iter()
        .map(|k| usage[*k].as_u64().unwrap_or(0))
        .sum();
    WorkerRow {
        name,
        tokens,
        prefix: prefix.to_owned(),
        what,
        standing,
        since: since.filter(|s| *s > 0).map(|s| now - s),
        title,
        note,
        terminal: w["terminal"] == Value::Bool(true),
        task: current,
        approval: ask.map(|a| text(a, "request_id")),
        schedule: false,
    }
}

/// One schedule as a row: what it runs, when next, how its last run went, and for a
/// proposed one who proposed it and why.
/// A live agent session FleetOS did not start: what it is and where, and how to reach it.
fn peer_row(p: &Value, prefix: &str, now: i64) -> WorkerRow {
    let model = text(p, "model");
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(&model)
        .trim_start_matches("claude-");
    let place = match text(p, "cwd") {
        cwd if cwd.is_empty() => text(p, "project"),
        cwd => cwd,
    };
    WorkerRow {
        name: text(p, "name"),
        tokens: 0,
        prefix: prefix.to_owned(),
        what: format!("{} {model}", text(p, "kind")).trim_end().to_owned(),
        standing: Standing::Peer,
        since: Some(ms(p["last_seen"].as_str()))
            .filter(|t| *t > 0)
            .map(|t| now - t),
        title: String::new(),
        note: format!("{place} · not a worker: fleetos_ask reaches it"),
        terminal: false,
        task: None,
        approval: None,
        schedule: false,
    }
}

fn schedule_row(s: &Value, prefix: &str, now: i64) -> WorkerRow {
    let what = &s["what"];
    let model = text(what, "model");
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(&model)
        .trim_start_matches("claude-");
    let standing = match text(s, "state").as_str() {
        "proposed" => Standing::Proposed,
        "on" => Standing::ScheduleOn,
        _ => Standing::ScheduleOff,
    };
    let when = text(&s["when"], "words");
    let next = s["when"]["next"]
        .as_array()
        .and_then(|n| n.first())
        .map(|t| ms(t.as_str()))
        .filter(|t| *t > 0)
        .map(|t| format!(" · next in {}", rough_age(t - now)))
        .unwrap_or_default();
    let last = s["runs"]
        .as_array()
        .and_then(|r| r.first())
        .map(|r| {
            let outcome = match (text(r, "outcome").as_str(), text(r, "task_state").as_str()) {
                ("running", "awaiting_approval") => "waiting on you".to_owned(),
                (o, _) => o.to_owned(),
            };
            format!(" · last: {outcome}")
        })
        .unwrap_or_default();
    let note = match standing {
        Standing::Proposed => format!("by {} · why: {}", text(s, "by"), text(s, "why")),
        _ => format!("{when}{next}{last}"),
    };
    WorkerRow {
        name: text(s, "name"),
        tokens: 0,
        prefix: prefix.to_owned(),
        what: match what["run"].as_str() {
            Some(_) => "command".to_owned(),
            None => format!("{} {model}", text(what, "kind")).trim_end().to_owned(),
        },
        standing,
        since: None,
        title: match what["run"].as_str() {
            Some(command) => format!("$ {}", first_line(command)),
            None => first_line(&text(what, "prompt")),
        },
        note,
        terminal: false,
        task: None,
        approval: None,
        schedule: true,
    }
}

/// Cut `s` to `width` columns, with `…` when cut.
pub fn fit(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    let mut used = 0;
    let total: usize = s.chars().map(|c| c.width().unwrap_or(0)).sum();
    if total <= width {
        return s.to_owned();
    }
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

fn pad(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let s = fit(s, width);
    let w = s.width();
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

/// The header: where, how many, and what needs the person.
pub fn header(host: &str, rows: &[Row], fleet: &Fleet) -> String {
    let workers: Vec<&WorkerRow> = rows
        .iter()
        .filter_map(|r| match r {
            Row::Worker(w) if !w.schedule && w.standing != Standing::Peer => Some(w),
            _ => None,
        })
        .collect();
    let proposed = rows
        .iter()
        .filter(|r| matches!(r, Row::Worker(w) if w.standing == Standing::Proposed))
        .count();
    let count = |s: Standing| workers.iter().filter(|w| w.standing == s).count();
    let mut parts = vec![
        format!("FleetOS · {host}"),
        format!("{} workers", workers.len()),
    ];
    let working = count(Standing::Working);
    if working > 0 {
        parts.push(format!("{working} working"));
    }
    let needs = count(Standing::NeedsYou);
    if needs > 0 {
        parts.push(format!("{needs} needs you"));
    }
    let stalled = count(Standing::Stalled);
    if stalled > 0 {
        parts.push(format!("{stalled} stalled"));
    }
    if proposed > 0 {
        parts.push(format!("{proposed} schedule proposed"));
    }
    if !fleet.asks.is_empty() {
        parts.push(format!("{} asks open", fleet.asks.len()));
    }
    let used: u64 = workers.iter().map(|w| w.tokens).sum();
    if used > 0 {
        parts.push(format!("{} tokens", tokens(used)));
    }
    for (host, why) in &fleet.unreachable {
        parts.push(format!("{host}: {why}"));
    }
    parts.join(" · ")
}

/// The columns a row keeps for what its worker does or wants before its title gets any.
const NOTE_MIN: usize = 34;
const TITLE_MAX: usize = 26;

pub const KEYS: &str = "↑↓ select · enter its work · A attach · a allow · d deny · c cancel · r reload · q quit";

/// The rows as lines of at most `width` columns, the `selected` worker marked. With `color`,
/// states are colored and the selection is shown reversed.
pub fn lines(rows: &[Row], selected: Option<&str>, width: usize, color: bool) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let workers = rows.iter().filter_map(|r| match r {
        Row::Worker(w) => Some(w),
        Row::Root(..) => None,
    });
    let name_w = workers
        .clone()
        .map(|w| w.prefix.width() + w.name.width() + 4)
        .max()
        .unwrap_or(0)
        .min(width / 3);
    let what_w = workers.map(|w| w.what.width()).max().unwrap_or(0).min(18);
    let state_w = 18;
    let mut out = Vec::new();
    for row in rows {
        match row {
            Row::Root(name, model) => {
                let model = model
                    .as_ref()
                    .map(|m| format!(" · {m}"))
                    .unwrap_or_default();
                out.push(fit(&format!("▾ {name}{model}"), width));
            }
            Row::Worker(w) => {
                let mark = if selected == Some(w.name.as_str()) {
                    "›"
                } else {
                    " "
                };
                let tty = if w.terminal { "▣ " } else { "  " };
                let since = w.since.map(rough_age).unwrap_or_default();
                let state = format!("{} {since}", w.standing.label());
                let left = format!(
                    "{mark} {}{}  {}",
                    pad(&format!("{}{tty}{}", w.prefix, w.name), name_w),
                    pad(&w.what, what_w),
                    pad(&state, state_w),
                );
                let rest = width.saturating_sub(left.width());
                // What it does or wants comes first: the title gets what is left beyond it.
                let title_w = rest.saturating_sub(NOTE_MIN).min(TITLE_MAX);
                let tail = if w.title.is_empty() || title_w < 8 {
                    fit(&w.note, rest)
                } else {
                    let title = format!("\"{}\"", fit(&w.title, title_w - 2));
                    fit(&format!("{}  {}", pad(&title, title_w), w.note), rest)
                };
                let line = fit(format!("{left}{tail}").trim_end(), width);
                if color {
                    let line = line.replacen(
                        w.standing.label(),
                        &format!("{}{}\x1b[0m", w.standing.color(), w.standing.label()),
                        1,
                    );
                    if mark == "›" {
                        out.push(format!("\x1b[7m{line}\x1b[0m"));
                    } else {
                        out.push(line);
                    }
                } else {
                    out.push(line);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn at(ms_ago: i64) -> String {
        let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(NOW - ms_ago) * 1_000_000)
            .expect("time");
        t.format(&time::format_description::well_known::Rfc3339)
            .expect("format")
    }

    fn fleet() -> Fleet {
        Fleet {
            workers: vec![
                json!({ "name": "claude.app.w1", "kind": "claude", "model": "claude-sonnet-5-5",
                    "state": "busy", "supervisor": "human", "current_task": "t1",
                    "started_at": at(600_000), "terminal": true, "project": "app" }),
                json!({ "name": "claude.app.w3", "kind": "claude", "model": "haiku",
                    "state": "awaiting_approval", "supervisor": "claude.app.w1",
                    "current_task": "t3", "started_at": at(300_000), "project": "app" }),
                json!({ "name": "pi.app.w4", "kind": "pi", "model": null, "state": "busy",
                    "supervisor": "human", "current_task": "t4", "started_at": at(200_000),
                    "project": "app" }),
                json!({ "name": "codex.app.w5", "kind": "codex", "state": "idle",
                    "supervisor": "human", "current_task": null, "started_at": at(100_000),
                    "project": "app" }),
                json!({ "name": "pi.site.w9", "kind": "pi", "state": "idle",
                    "supervisor": "claude.site", "started_at": at(100_000), "project": "site" }),
                json!({ "name": "pi.old.w2", "kind": "pi", "state": "exited",
                    "supervisor": "human", "started_at": at(900_000) }),
            ],
            tasks: vec![
                json!({ "id": "t1", "worker": "claude.app.w1", "prompt": "Add NMS retry\nmore",
                    "state": "running", "created_at": at(240_000) }),
                json!({ "id": "t3", "worker": "claude.app.w3", "prompt": "Run e2e",
                    "state": "awaiting_approval", "created_at": at(60_000), "updated_at": at(30_000) }),
                json!({ "id": "t4", "worker": "pi.app.w4", "prompt": "Port bridge",
                    "state": "running", "created_at": at(360_000) }),
                json!({ "id": "t5", "worker": "codex.app.w5", "prompt": "Fix lint",
                    "state": "done", "check": "cargo clippy", "result": "Clean now.",
                    "created_at": at(90_000), "updated_at": at(20_000) }),
            ],
            approvals: vec![json!({ "request_id": "r1", "worker": "claude.app.w3",
                "tool": "Bash", "detail": "{\"command\":\"git push origin dev\"}" })],
            models: HashMap::from([("claude.site".into(), "claude-opus-5-5".into())]),
            asks: Vec::new(),
            unreachable: Vec::new(),
            schedules: vec![
                json!({ "name": "nightly-build", "state": "on",
                    "what": { "kind": "claude", "model": "claude-haiku-5-5", "prompt": "Run the build" },
                    "when": { "words": "at 02:00 on Mon-Fri", "next": [at(-3_600_000)] },
                    "runs": [{ "outcome": "done" }] }),
                json!({ "name": "tidy-logs", "state": "proposed", "by": "claude.app.w1",
                    "why": "logs fill the disk",
                    "what": { "kind": "pi", "model": "opencode-go/claude-haiku-5-5", "prompt": "Delete old logs" },
                    "when": { "words": "every day at 00:00", "next": [] }, "runs": [] }),
            ],
            peers: Vec::new(),
            held: Vec::new(),
            scripts: Vec::new(),
        }
    }

    fn activity() -> Activity {
        let mut act = Activity::default();
        for e in [
            json!({ "kind": "tool", "worker": "claude.app.w1", "task": "t1", "at": at(12_000),
                "data": { "name": "Edit", "detail": "{\"file_path\":\"/src/api.ts\"}" } }),
            json!({ "kind": "stalled", "worker": "pi.app.w4", "task": "t4", "at": at(5_000),
                "data": { "note": "14 calls, no file changed" } }),
            json!({ "kind": "checking", "worker": "codex.app.w5", "task": "t5", "at": at(21_000),
                "data": { "command": "cargo clippy" } }),
            json!({ "kind": "check", "worker": "codex.app.w5", "task": "t5", "at": at(20_000),
                "data": { "passed": true } }),
        ] {
            act.add(&e);
        }
        act
    }

    #[test]
    fn draws_the_tree_with_what_each_worker_is_at() {
        let fleet = fleet();
        let rows = rows(&fleet, &activity(), NOW, None);
        let lines = lines(&rows, Some("claude.app.w1"), 140, false);
        let frame = lines.join("\n");
        println!("{frame}");
        assert_eq!(lines[0], "▾ human");
        let w1 = &lines[1];
        assert!(w1.starts_with("› ├─ ▣ claude.app.w1"), "{w1}");
        assert!(w1.contains(" claude sonnet-5-5 "), "{w1}");
        assert!(w1.contains("● working 4m"), "{w1}");
        assert!(w1.contains("\"Add NMS retry\""), "{w1}");
        assert!(w1.contains("Edit api.ts · 12s ago"), "{w1}");
        let w3 = &lines[2];
        assert!(w3.contains("│  └─   claude.app.w3"), "{w3}");
        assert!(
            w3.contains("⏸ needs you 30s") && w3.contains("wants: Bash git push origin dev"),
            "{w3}"
        );
        assert!(
            lines[3].contains("├─   pi.app.w4") && lines[3].contains("⚠ stalled"),
            "{}",
            lines[3]
        );
        assert!(
            lines[3].contains("14 calls, no file changed"),
            "{}",
            lines[3]
        );
        assert!(
            lines[4].contains("└─   codex.app.w5") && lines[4].contains("✓ done 20s"),
            "{}",
            lines[4]
        );
        assert!(
            lines[4].contains("check passed · cargo clippy"),
            "{}",
            lines[4]
        );
        assert_eq!(lines[5], "▾ claude.site · claude-opus-5-5");
        assert!(
            lines[6].contains("└─   pi.site.w9") && lines[6].contains("○ idle"),
            "{}",
            lines[6]
        );
        assert!(!frame.contains("pi.old.w2"), "exited workers are not shown");
        assert_eq!(
            header("mac", &rows, &fleet),
            "FleetOS · mac · 5 workers · 1 working · 1 needs you · 1 stalled · 1 schedule proposed"
        );
        let Row::Worker(w3) = &rows[2] else { panic!() };
        assert_eq!(w3.approval.as_deref(), Some("r1"));
        assert_eq!(w3.task.as_deref(), Some("t3"));
        // Schedules come last, under their own heading.
        assert_eq!(lines[7], "▾ schedules");
        assert!(
            lines[8].contains("├─   nightly-build")
                && lines[8].contains("⏱ on")
                && lines[8].contains("at 02:00 on Mon-Fri · next in 1h00m · last: done"),
            "{}",
            lines[8]
        );
        assert!(
            lines[9].contains("└─   tidy-logs")
                && lines[9].contains("⏸ proposed")
                && lines[9].contains("by claude.app.w1 · why: logs fill the disk"),
            "{}",
            lines[9]
        );
    }

    /// A live session FleetOS did not start, with no worker under it, shows under peers; a
    /// supervisor, a worker, `human` and a gone session do not (DESIGN.md section 16.27).
    #[test]
    fn shows_live_sessions_that_are_not_workers_as_peers() {
        let fleet = Fleet {
            peers: vec![
                json!({ "name": "human", "kind": "claude", "project": "-", "live": true }),
                json!({ "name": "claude.site", "kind": "claude", "project": "site", "live": true }),
                json!({ "name": "claude.app.w1", "kind": "claude", "project": "app", "live": true }),
                json!({ "name": "claude.notes", "kind": "claude", "project": "notes",
                    "cwd": "/home/me/notes", "model": "claude-opus-5-5", "live": true,
                    "last_seen": at(40_000) }),
                json!({ "name": "codex.gone", "kind": "codex", "project": "x", "live": false }),
            ],
            ..fleet()
        };
        let rows = rows(&fleet, &activity(), NOW, None);
        let at = rows
            .iter()
            .position(|r| matches!(r, Row::Root(name, _) if name == "peers"))
            .expect("a peers group");
        let peers: Vec<&WorkerRow> = rows[at + 1..]
            .iter()
            .map_while(|r| match r {
                Row::Worker(w) if w.standing == Standing::Peer => Some(w),
                _ => None,
            })
            .collect();
        assert_eq!(peers.len(), 1, "{peers:?}");
        assert_eq!(peers[0].name, "claude.notes");
        assert_eq!(peers[0].what, "claude opus-5-5");
        assert!(peers[0].note.starts_with("/home/me/notes · not a worker"), "{}", peers[0].note);
        assert_eq!(peers[0].since, Some(40_000), "last seen 40 s ago");
        // Peers are not counted as workers.
        assert!(header("mac", &rows, &fleet).contains("5 workers"), "{}", header("mac", &rows, &fleet));
        // A focus shows one supervisor's tree, without peers.
        let focused = super::rows(&fleet, &activity(), NOW, Some("claude.site"));
        assert!(!focused.iter().any(|r| matches!(r, Row::Root(n, _) if n == "peers")));
    }

    #[test]
    fn keeps_to_the_width() {
        let rows = rows(&fleet(), &activity(), NOW, None);
        for width in [60, 80, 100] {
            for line in lines(&rows, None, width, false) {
                use unicode_width::UnicodeWidthStr;
                assert!(line.width() <= width, "{width}: {line}");
            }
        }
    }

    #[test]
    fn focus_keeps_one_supervisor() {
        let fleet = fleet();
        for f in ["claude.site", "pi.site.w9", "site"] {
            let rows = rows(&fleet, &activity(), NOW, Some(f));
            let frame = lines(&rows, None, 120, false).join("\n");
            assert!(
                frame.contains("pi.site.w9") && !frame.contains("claude.app.w1"),
                "{f}: {frame}"
            );
        }
        let rows = rows(&fleet, &activity(), NOW, Some("claude.app.w3"));
        let frame = lines(&rows, None, 120, false).join("\n");
        assert!(
            frame.contains("claude.app.w1") && !frame.contains("pi.site.w9"),
            "{frame}"
        );
    }

    #[test]
    fn colors_only_when_asked() {
        let rows = rows(&fleet(), &activity(), NOW, None);
        assert!(!lines(&rows, None, 120, false).join("").contains('\x1b'));
        let colored = lines(&rows, Some("claude.app.w1"), 120, true).join("\n");
        assert!(
            colored.contains("\x1b[1;33m⏸ needs you\x1b[0m"),
            "{colored}"
        );
        assert!(colored.contains("\x1b[7m"), "the selection is reversed");
    }
}
