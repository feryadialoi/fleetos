//! The control side of `fleetos console`: tabs for every part of FleetOS, forms that type a
//! worker, a task, a steer, a note or a schedule, and the calls they make. The drawing is
//! pure, as in `view`, so a test reads a frame without a terminal.

use fleetos_proto::AgentKind;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::view::{self, Activity, Fleet, Row};
use crate::events;

/// The parts of FleetOS, one tab each, picked with 1 to 7 or Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Workers,
    Schedules,
    Approvals,
    Events,
    Hosts,
    Stats,
    Scripts,
}

pub const TABS: [Tab; 7] = [
    Tab::Workers,
    Tab::Schedules,
    Tab::Approvals,
    Tab::Events,
    Tab::Hosts,
    Tab::Stats,
    Tab::Scripts,
];

impl Tab {
    pub fn title(self) -> &'static str {
        match self {
            Tab::Workers => "Workers",
            Tab::Schedules => "Schedules",
            Tab::Approvals => "Approvals",
            Tab::Events => "Events",
            Tab::Hosts => "Hosts",
            Tab::Stats => "Stats",
            Tab::Scripts => "Scripts",
        }
    }

    /// The keys of this tab, for the bottom line.
    pub fn keys(self) -> &'static str {
        match self {
            Tab::Workers => {
                "enter its work · n new · t task · s steer · A attach · a allow · d deny · D deny+note · c cancel · K kill"
            }
            Tab::Schedules => "enter last run's work · n new · a approve · d remove · o on/off · x run now",
            Tab::Approvals => "a allow · A allow for this task · d deny · D deny+note",
            Tab::Events => "↑↓ scroll · G newest",
            Tab::Hosts | Tab::Stats => "",
            Tab::Scripts => "enter its steps · c cancel",
        }
    }

    /// The tab `by` places on, wrapping around.
    pub fn step(self, by: isize) -> Tab {
        let i = TABS.iter().position(|t| *t == self).unwrap_or(0) as isize;
        TABS[(i + by).rem_euclid(TABS.len() as isize) as usize]
    }
}

/// One key, read for both browsing and typing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Up,
    Down,
    Left,
    Right,
    Tab,
    BackTab,
    Enter,
    Esc,
    Backspace,
    /// Ctrl-U: clear the field.
    Clear,
    /// Ctrl-C.
    Interrupt,
    Char(char),
}

/// The keys in what the terminal sent. A lone Esc is Esc; an escape sequence is an arrow.
pub fn inputs(bytes: &[u8]) -> Vec<Input> {
    let text = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\x1b' if matches!(chars.get(i + 1), Some('[' | 'O')) => {
                match chars.get(i + 2) {
                    Some('A') => out.push(Input::Up),
                    Some('B') => out.push(Input::Down),
                    Some('C') => out.push(Input::Right),
                    Some('D') => out.push(Input::Left),
                    Some('Z') => out.push(Input::BackTab),
                    _ => {}
                }
                // Skip the rest of a longer sequence, up to its final letter or ~.
                i += 2;
                while i < chars.len() && !(chars[i].is_ascii_alphabetic() || chars[i] == '~') {
                    i += 1;
                }
            }
            '\x1b' => out.push(Input::Esc),
            '\r' | '\n' => out.push(Input::Enter),
            '\t' => out.push(Input::Tab),
            '\x7f' | '\x08' => out.push(Input::Backspace),
            '\x15' => out.push(Input::Clear),
            '\x03' => out.push(Input::Interrupt),
            c if !c.is_control() => out.push(Input::Char(c)),
            _ => {}
        }
        i += 1;
    }
    out
}

/// One field of a form: typed text, or one of a few choices picked with ← →.
#[derive(Debug, Clone)]
pub struct Field {
    pub label: &'static str,
    pub value: String,
    pub hint: &'static str,
    pub choices: Vec<String>,
    pub required: bool,
    /// Typed text is taken too: the choices are suggestions, and what was typed narrows the
    /// ones ← → step through.
    pub free: bool,
    filter: String,
}

fn typed(label: &'static str, value: &str, hint: &'static str, required: bool) -> Field {
    Field {
        label,
        value: value.to_owned(),
        hint,
        choices: Vec::new(),
        required,
        free: false,
        filter: String::new(),
    }
}

fn pick(label: &'static str, choices: &[&str], value: &str) -> Field {
    Field {
        label,
        value: value.to_owned(),
        hint: "← → to change",
        choices: choices.iter().map(|c| (*c).to_owned()).collect(),
        required: true,
        free: false,
        filter: String::new(),
    }
}

/// A model or effort left to the tier: not sent, so the tier decides.
pub const TIERS_OWN: &str = "tier's";

/// The model field: an id typed, or one of the kind's list stepped through.
fn model_field() -> Field {
    Field {
        hint: "← → through the list · type an id, or part of one to narrow ← →",
        free: true,
        required: false,
        ..pick("model", &[TIERS_OWN], TIERS_OWN)
    }
}

fn effort_field() -> Field {
    Field {
        required: false,
        ..pick("effort", &[TIERS_OWN], TIERS_OWN)
    }
}

/// What a form does when sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Send {
    Spawn,
    Dispatch { worker: String },
    Steer { worker: String, task: String },
    Deny { request: String, what: String },
    AddSchedule,
}

#[derive(Debug, Clone)]
pub struct Form {
    pub title: String,
    pub fields: Vec<Field>,
    pub at: usize,
    pub send: Send,
    pub error: Option<String>,
    /// For a new worker: the kind whose models were asked for, and fleetosd's `models`
    /// answer for it once it came (specs/model-choice.md R-003).
    models_for: Option<String>,
    models: Option<Value>,
}

fn kinds() -> Vec<&'static str> {
    AgentKind::workers().into_iter().map(AgentKind::as_str).collect()
}

const TIERS: &[&str] = &["standard", "fast", "deep"];
/// How often a schedule runs, as fleetosd reads plain words (`cron::to_cron`).
const REPEATS: &[&str] = &[
    "every day",
    "weekdays",
    "weekends",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "1st of the month",
    "every hour",
    "every 15 minutes",
    "custom cron",
];
const MODES: &[&str] = &["default", "ask", "auto", "worktree", "bypass"];
/// A schedule's permissions: nobody answers a run, so ask comes last (DESIGN.md 16.30).
const RUN_MODES: &[&str] = &["worktree", "auto", "bypass", "ask"];
/// What a schedule's run does: an agent with a prompt, or a command with no agent.
const DOES: &[&str] = &["agent", "command"];

impl Form {
    pub fn spawn(cwd: &str) -> Form {
        Form {
            title: "New worker".into(),
            fields: vec![
                pick("kind", &kinds(), "claude"),
                pick("tier", TIERS, "standard"),
                model_field(),
                effort_field(),
                typed("name", "", "its job, at most 4 words (optional)", false),
                typed("cwd", cwd, "where it works", true),
                pick("permissions", MODES, "default"),
            ],
            at: 0,
            send: Send::Spawn,
            error: None,
            models_for: None,
            models: None,
        }
    }

    pub fn dispatch(worker: &str) -> Form {
        Form {
            title: format!("Task for {worker}"),
            fields: vec![
                typed("prompt", "", "what to do", true),
                typed(
                    "check",
                    "",
                    "a shell command that must pass (optional)",
                    false,
                ),
            ],
            at: 0,
            send: Send::Dispatch {
                worker: worker.to_owned(),
            },
            error: None,
            models_for: None,
            models: None,
        }
    }

    pub fn steer(worker: &str, task: &str) -> Form {
        Form {
            title: format!("Steer {worker}"),
            fields: vec![typed("text", "", "what to change in what it does", true)],
            at: 0,
            send: Send::Steer {
                worker: worker.to_owned(),
                task: task.to_owned(),
            },
            error: None,
            models_for: None,
            models: None,
        }
    }

    pub fn deny(request: &str, what: &str) -> Form {
        Form {
            title: format!("Deny {what}"),
            fields: vec![typed(
                "note",
                "",
                "told to the worker: what to do instead",
                true,
            )],
            at: 0,
            send: Send::Deny {
                request: request.to_owned(),
                what: what.to_owned(),
            },
            error: None,
            models_for: None,
            models: None,
        }
    }

    pub fn schedule(cwd: &str) -> Form {
        Form {
            title: "New schedule".into(),
            fields: vec![
                typed("name", "", "what it is for, at most 4 words", true),
                pick("repeat", REPEATS, "weekdays"),
                typed("at", "09:00", "time of day, 24h or 9am (not for every hour)", false),
                typed(
                    "cron",
                    "",
                    "only for custom cron: minute hour day month weekday",
                    false,
                ),
                typed("why", "", "why it exists: shown with every run", true),
                pick("does", DOES, "agent"),
                typed("prompt", "", "agent: the task each run gets", false),
                typed("run", "", "command: what each run runs, no agent, no tokens", false),
                typed(
                    "on_fail",
                    "",
                    "command: an agent's prompt when it fails (optional)",
                    false,
                ),
                pick("kind", &kinds(), "claude"),
                pick("tier", TIERS, "fast"),
                model_field(),
                effort_field(),
                typed("cwd", cwd, "where it runs", true),
                typed(
                    "check",
                    "",
                    "agent: a shell command that must pass (optional)",
                    false,
                ),
                Field {
                    hint: "nobody answers a run: worktree allows edits and commands in cwd, auto all but hold rules, ask denies all",
                    ..pick("permissions", RUN_MODES, "worktree")
                },
            ],
            at: 0,
            send: Send::AddSchedule,
            error: None,
            models_for: None,
            models: None,
        }
    }

    fn value(&self, label: &str) -> Option<String> {
        self.fields
            .iter()
            .find(|f| f.label == label)
            .map(|f| f.value.trim().to_owned())
            .filter(|v| !v.is_empty() && v != "default" && v != TIERS_OWN)
    }

    /// For a new worker or schedule whose kind changed: that kind, whose models to ask fleetosd for. The
    /// model and effort go back to the tier's, and opencode, which takes its variant in the
    /// model id, gets no effort field.
    pub fn wants_models(&mut self) -> Option<String> {
        if !matches!(self.send, Send::Spawn | Send::AddSchedule) {
            return None;
        }
        let kind = self.fields.iter().find(|f| f.label == "kind")?.value.clone();
        if self.models_for.as_deref() == Some(kind.as_str()) {
            return None;
        }
        self.models_for = Some(kind.clone());
        self.models = None;
        let effort_at = self.fields.iter().position(|f| f.label == "effort");
        match (kind.parse::<AgentKind>().is_ok_and(|k| k.agent().efforts.is_empty()), effort_at) {
            (true, Some(i)) => {
                self.fields.remove(i);
                if self.at > i {
                    self.at -= 1;
                }
            }
            (false, None) => {
                let after = self.fields.iter().position(|f| f.label == "model").map_or(0, |i| i + 1);
                self.fields.insert(after, effort_field());
                if self.at >= after {
                    self.at += 1;
                }
            }
            _ => {}
        }
        for f in &mut self.fields {
            if f.label == "model" {
                *f = model_field();
            } else if f.label == "effort" {
                *f = effort_field();
            }
        }
        Some(kind)
    }

    /// fleetosd's `models` answer for `kind`: the model and effort fields step through it.
    pub fn fill_models(&mut self, kind: &str, answer: Result<Value, String>) {
        if self.models_for.as_deref() != Some(kind) {
            return; // the kind changed again meanwhile
        }
        let v = match answer {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(format!("{kind}'s models: {e}; a model id can still be typed"));
                return;
            }
        };
        let list = |key: &str, id: &dyn Fn(&Value) -> Option<String>| -> Vec<String> {
            std::iter::once(TIERS_OWN.to_owned())
                .chain(v[key].as_array().into_iter().flatten().filter_map(id))
                .collect()
        };
        let models = list("models", &|m| m["id"].as_str().map(str::to_owned));
        let efforts = list("efforts", &|e| e.as_str().map(str::to_owned));
        for f in &mut self.fields {
            match f.label {
                "model" => f.choices = models.clone(),
                "effort" => f.choices = efforts.clone(),
                _ => {}
            }
        }
        self.models = Some(v);
    }

    /// What the tier would run for `label` (model or effort), shown while it is left to it.
    fn tiers(&self, label: &str) -> Option<String> {
        let tier = self.fields.iter().find(|f| f.label == "tier")?.value.clone();
        let Some(v) = &self.models else {
            return Some("loading…".into());
        };
        Some(v["tiers"][tier][label].as_str().unwrap_or("its CLI's default").to_owned())
    }

    /// The first required field left empty.
    pub fn missing(&self) -> Option<usize> {
        let empty = |label: &str| self.value(label).is_none();
        let at = |label: &str| self.fields.iter().position(|f| f.label == label);
        self.fields
            .iter()
            .position(|f| f.required && f.value.trim().is_empty())
            .or_else(|| match self.value("does").as_deref() {
                Some("agent") if empty("prompt") => at("prompt"),
                Some("command") if empty("run") => at("run"),
                _ => None,
            })
    }

    /// An agent of another computer, which this one may not have.
    pub fn offer_kind(&mut self, kind: &str) {
        if let Some(f) = self.fields.iter_mut().find(|f| f.label == "kind")
            && !f.choices.iter().any(|c| c == kind)
        {
            f.choices.push(kind.to_owned());
        }
    }

    /// Fill the field `label`; a choice takes only one of its choices.
    pub fn set(&mut self, label: &str, value: &str) -> Result<(), String> {
        let field = self
            .fields
            .iter_mut()
            .find(|f| f.label == label)
            .ok_or_else(|| format!("no field {label}"))?;
        if !field.free && !field.choices.is_empty() && !field.choices.iter().any(|c| c == value) {
            return Err(format!("{label} is one of {}", field.choices.join(", ")));
        }
        field.value = if field.free && value.trim().is_empty() { TIERS_OWN.to_owned() } else { value.to_owned() };
        Ok(())
    }

    /// The form as the web console draws it: title and fields.
    pub fn json(&self) -> Value {
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|f| {
                let tiers = if f.choices.first().map(String::as_str) == Some(TIERS_OWN) {
                    self.tiers(f.label).map(|t| format!("{TIERS_OWN}: {t}"))
                } else {
                    None
                };
                json!({ "label": f.label, "value": f.value, "hint": f.hint,
                        "choices": f.choices, "required": f.required, "free": f.free,
                        "tiers": tiers })
            })
            .collect();
        json!({ "title": self.title, "fields": fields, "error": self.error })
    }

    /// Take one key. `Some(true)` sends the form, `Some(false)` drops it.
    pub fn key(&mut self, input: &Input) -> Option<bool> {
        let last = self.fields.len().saturating_sub(1);
        let field = &mut self.fields[self.at];
        match input {
            Input::Esc | Input::Interrupt => return Some(false),
            Input::Enter if self.at < last => self.at += 1,
            Input::Enter => match self.missing() {
                Some(i) => {
                    self.error = Some(format!("{} is required", self.fields[i].label));
                    self.at = i;
                }
                None => return Some(true),
            },
            Input::Tab | Input::Down => self.at = (self.at + 1).min(last),
            Input::BackTab | Input::Up => self.at = self.at.saturating_sub(1),
            Input::Left | Input::Right if !field.choices.is_empty() => {
                // A free field steps only through the choices holding what was typed.
                let filter = field.filter.to_lowercase();
                let choices: Vec<&String> = field
                    .choices
                    .iter()
                    .filter(|c| filter.is_empty() || c.to_lowercase().contains(&filter))
                    .collect();
                let left = *input == Input::Left;
                let n = choices.len() as isize;
                if n > 0 {
                    let next = match choices.iter().position(|c| **c == field.value) {
                        Some(i) => (i as isize + if left { -1 } else { 1 }).rem_euclid(n),
                        None if left => n - 1,
                        None => 0,
                    };
                    field.value = choices[next as usize].clone();
                }
            }
            Input::Backspace if field.free => {
                field.value.pop();
                if field.value.is_empty() {
                    field.value = TIERS_OWN.to_owned();
                }
                field.filter = if field.value == TIERS_OWN { String::new() } else { field.value.clone() };
            }
            Input::Clear if field.free => {
                field.value = TIERS_OWN.to_owned();
                field.filter.clear();
            }
            Input::Char(c) if field.free => {
                if field.value == TIERS_OWN {
                    field.value.clear();
                }
                field.value.push(*c);
                field.filter = field.value.clone();
            }
            Input::Backspace if field.choices.is_empty() => {
                field.value.pop();
            }
            Input::Clear if field.choices.is_empty() => field.value.clear(),
            Input::Char(c) if field.choices.is_empty() => field.value.push(*c),
            _ => {}
        }
        None
    }

    /// The daemon call this form makes: method and params.
    pub fn call(&self) -> (&'static str, Value) {
        let v = |l: &str| self.value(l);
        let command = v("does").as_deref() == Some("command");
        match &self.send {
            Send::Spawn => (
                "spawn",
                json!({ "as": "human", "kind": v("kind"), "tier": v("tier"), "model": v("model"),
                        "effort": v("effort"), "name": v("name"),
                        "cwd": v("cwd"), "permissions": v("permissions") }),
            ),
            Send::Dispatch { worker } => (
                "dispatch",
                json!({ "as": "human", "worker": worker, "prompt": v("prompt"), "check": v("check") }),
            ),
            Send::Steer { task, .. } => (
                "steer",
                json!({ "as": "human", "task": task, "text": v("text") }),
            ),
            Send::Deny { request, .. } => (
                "approve",
                json!({ "as": "human", "request_id": request, "allow": false, "note": v("note") }),
            ),
            Send::AddSchedule => (
                "schedule",
                json!({ "as": "human", "op": "add", "name": v("name"), "cron": self.when(),
                        "why": v("why"), "kind": v("kind"), "tier": v("tier"),
                        "model": v("model"), "effort": v("effort"),
                        "prompt": if command { None } else { v("prompt") },
                        "run": if command { v("run") } else { None },
                        "on_fail": if command { v("on_fail") } else { None },
                        "cwd": v("cwd"),
                        "check": if command { None } else { v("check") },
                        "permissions": v("permissions") }),
            ),
        }
    }

    /// A schedule's when as fleetosd reads it: the repeat and time in words, or the custom cron.
    fn when(&self) -> String {
        let at = self.value("at").unwrap_or_default();
        match self.value("repeat").as_deref() {
            Some("custom cron") => self.value("cron").unwrap_or_default(),
            Some(every @ ("every hour" | "every 15 minutes")) => every.to_owned(),
            repeat => format!("{} {at}", repeat.unwrap_or("")).trim().to_owned(),
        }
    }

    /// What to say once the call answered `v`.
    pub fn done(&self, v: &Value) -> String {
        match &self.send {
            Send::Spawn => format!("started {}", v["name"].as_str().unwrap_or("a worker")),
            Send::Dispatch { worker } => format!("task given to {worker}"),
            Send::Steer { worker, .. } => format!("steered {worker}"),
            Send::Deny { what, .. } => format!("denied {what}, with your note"),
            Send::AddSchedule => format!(
                "schedule {} added: {}",
                v["name"].as_str().unwrap_or("?"),
                v["when"]["words"].as_str().unwrap_or("")
            ),
        }
    }

    /// The form as lines, the field being typed marked.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut out = vec![format!("\x1b[1m{}\x1b[0m", self.title), String::new()];
        for (i, f) in self.fields.iter().enumerate() {
            let here = i == self.at;
            let value = if f.choices.is_empty() {
                let cursor = if here { "▏" } else { "" };
                format!("{}{cursor}", f.value)
            } else if f.value == TIERS_OWN
                && let Some(t) = self.tiers(f.label)
            {
                format!("‹ {TIERS_OWN}: {t} ›")
            } else if f.free && here && !f.choices.contains(&f.value) {
                format!("‹ {}▏ ›", f.value)
            } else {
                format!("‹ {} ›", f.value)
            };
            let line = format!("{} {:<12} {}", if here { "›" } else { " " }, f.label, value);
            let line = view::fit(&line, width);
            out.push(if here {
                format!("\x1b[7m{line}\x1b[0m")
            } else {
                line
            });
            if here {
                out.push(format!("\x1b[2m               {}\x1b[0m", f.hint));
            }
        }
        out.push(String::new());
        if let Some(e) = &self.error {
            out.push(format!("\x1b[1;31m{e}\x1b[0m"));
        }
        out.push("\x1b[2mTab/↓ next · ↑ back · Enter next or send · Esc cancel\x1b[0m".into());
        out
    }
}

/// The tab bar: `[1 Workers]  2 Schedules (1)  3 Approvals (2) ...`, counts where they wait on
/// the person.
pub fn tab_bar(tab: Tab, fleet: Option<&Fleet>) -> String {
    let waiting = |t: Tab| -> usize {
        let Some(f) = fleet else { return 0 };
        match t {
            Tab::Approvals => f.approvals.len(),
            Tab::Schedules => f
                .schedules
                .iter()
                .filter(|s| s["state"] == "proposed")
                .count(),
            Tab::Scripts => f.scripts.iter().filter(|s| s["state"] == "running").count(),
            _ => 0,
        }
    };
    TABS.iter()
        .enumerate()
        .map(|(i, t)| {
            let count = match waiting(*t) {
                0 => String::new(),
                n => format!(" ({n})"),
            };
            let label = format!("{} {}{count}", i + 1, t.title());
            if *t == tab {
                format!("\x1b[7m {label} \x1b[0m")
            } else {
                format!(" {label} ")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Workers tab: the supervision tree, without the schedules, which have their own tab.
pub fn worker_rows(rows: Vec<Row>) -> Vec<Row> {
    let mut out = Vec::new();
    let mut in_schedules = false;
    for r in rows {
        match &r {
            Row::Root(name, _) => in_schedules = name == "schedules",
            Row::Worker(w) if w.schedule => continue,
            _ => {}
        }
        if !in_schedules {
            out.push(r);
        }
    }
    out
}

/// The Schedules tab: one line each, then everything about the selected one.
pub fn schedule_lines(
    fleet: &Fleet,
    selected: Option<&str>,
    now: OffsetDateTime,
    width: usize,
) -> Vec<String> {
    if fleet.schedules.is_empty() {
        return vec!["no schedules: n adds one".into()];
    }
    let rows: Vec<Row> = view::rows(fleet, &Activity::default(), unix_ms(now), None)
        .into_iter()
        .filter(|r| matches!(r, Row::Worker(w) if w.schedule))
        .collect();
    let mut out = view::lines(&rows, selected, width, true);
    if let Some(s) = fleet
        .schedules
        .iter()
        .find(|s| s["name"].as_str() == selected)
    {
        out.push(String::new());
        out.extend(
            crate::schedule::render(s, now)
                .lines()
                .map(|l| view::fit(l, width)),
        );
    }
    out
}

/// The Scripts tab (DESIGN.md 16.34): one line a run, newest first, with when, how it went,
/// whose it is, its calls and its first line.
pub fn script_lines(fleet: &Fleet, selected: Option<&str>, zone: time::UtcOffset, width: usize) -> Vec<String> {
    if fleet.scripts.is_empty() {
        return vec!["no scripts yet: an agent runs one with fleetos_run, you with fleetos run-script <file>".into()];
    }
    fleet
        .scripts
        .iter()
        .map(|r| {
            let id = r["run"].as_str().unwrap_or("");
            let when = r["created_at"]
                .as_str()
                .and_then(|t| OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok())
                .map(|t| {
                    let t = t.to_offset(zone);
                    format!("{:02}:{:02}", t.hour(), t.minute())
                })
                .unwrap_or_else(|| "--:--".into());
            let line = format!(
                "{when}  {:<11} {:<22} {:>3} calls  {}",
                r["state"].as_str().unwrap_or("?"),
                r["caller"].as_str().unwrap_or("?"),
                r["calls"].as_u64().unwrap_or(0),
                r["code_head"].as_str().unwrap_or(""),
            );
            let line = view::fit(&line, width.saturating_sub(2));
            if Some(id) == selected {
                format!("\x1b[7m› {line}\x1b[0m")
            } else {
                format!("  {line}")
            }
        })
        .collect()
}

/// One run full screen: its state, code, every step and what it returned.
pub fn script_view(run: &Value, width: usize) -> Vec<String> {
    let mut out = vec![
        view::fit(
            &format!(
                "script {} · {} · by {} · {} calls · {} ms CPU",
                run["run"].as_str().unwrap_or("?"),
                run["state"].as_str().unwrap_or("?"),
                run["caller"].as_str().unwrap_or("?"),
                run["calls"].as_u64().unwrap_or(0),
                run["cpu_ms"].as_u64().unwrap_or(0)
            ),
            width,
        ),
        String::new(),
        "CODE".into(),
    ];
    for l in run["code"].as_str().unwrap_or("").lines() {
        out.push(view::fit(&format!("  {l}"), width));
    }
    out.push(String::new());
    out.push("STEPS".into());
    for step in run["steps"].as_array().into_iter().flatten() {
        let kind = step["kind"].as_str().unwrap_or("");
        let text = step["text"].as_str().unwrap_or("");
        out.push(view::fit(&format!("  {kind:<4}  {text}"), width));
    }
    if let Some(e) = run["error"].as_str() {
        out.push(String::new());
        out.push("ERROR".into());
        for l in e.lines() {
            out.push(view::fit(&format!("  {l}"), width));
        }
    }
    if let Some(r) = run.get("result").filter(|r| !r.is_null()) {
        out.push(String::new());
        out.push("RETURNED".into());
        for l in serde_json::to_string_pretty(r).unwrap_or_default().lines() {
            out.push(view::fit(&format!("  {l}"), width));
        }
    }
    out
}

/// The Approvals tab: each open request with the whole of what it would do.
pub fn approval_lines(fleet: &Fleet, selected: Option<&str>, width: usize) -> Vec<String> {
    if fleet.approvals.is_empty() {
        return vec!["nothing waits on you".into()];
    }
    let mut out = Vec::new();
    for a in &fleet.approvals {
        let id = a["request_id"].as_str().unwrap_or("");
        let here = Some(id) == selected;
        let head = format!(
            "{} {}  {}  {}",
            if here { "›" } else { " " },
            a["worker"].as_str().unwrap_or("?"),
            a["tool"].as_str().unwrap_or("?"),
            events::call_text(a),
        );
        let head = view::fit(&head, width);
        out.push(if here {
            format!("\x1b[7m{head}\x1b[0m")
        } else {
            head
        });
        if here {
            let full = a["full"].as_str().or(a["detail"].as_str()).unwrap_or("");
            let pretty = serde_json::from_str::<Value>(full)
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
                .unwrap_or_else(|| full.to_owned());
            for line in pretty.lines().take(20) {
                out.push(view::fit(&format!("     {line}"), width));
            }
        }
    }
    out
}

/// One event as the feed draws it, colored.
pub fn event_line(e: &Value, time: &str, width: usize) -> String {
    let mut left = width;
    let mut line = String::new();
    let pieces = events::line_pieces(
        time,
        e["kind"].as_str().unwrap_or(""),
        &e["data"],
        e["worker"].as_str().unwrap_or(""),
        e["model"].as_str(),
    );
    for (text, color) in pieces {
        let (text, used, whole) = events::fit(&text, left);
        line.push_str(&color.paint(&text, true));
        if !whole {
            break;
        }
        left -= used;
    }
    line.trim_end().to_owned()
}

/// The Hosts tab, from `hosts`.
pub fn host_lines(hosts: &Value, width: usize) -> Vec<String> {
    let mut out = vec![view::fit(
        &format!(
            "this machine · fingerprint {}",
            hosts["fingerprint"].as_str().unwrap_or("?")
        ),
        width,
    )];
    let list = hosts["hosts"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        out.push("no paired hosts: fleetos pair <label> <fingerprint> --addr ip:port".into());
    }
    for h in list {
        let up = if h["connected"] == json!(true) {
            "\x1b[32m● connected\x1b[0m"
        } else {
            "\x1b[2m○ offline\x1b[0m"
        };
        let control = if h["control"] == json!(true) {
            "may control workers here"
        } else {
            "may not control workers here"
        };
        out.push(view::fit(
            &format!(
                "  {:<10} {up}  {}  {control}",
                h["label"].as_str().unwrap_or("?"),
                h["addr"].as_str().unwrap_or("dials in"),
            ),
            width + 9,
        ));
    }
    out
}

pub fn unix_ms(t: OffsetDateTime) -> i64 {
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// The selected row's name after a move of `by` among `names`.
pub fn moved(names: &[String], selected: Option<&str>, by: isize) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let i = names
        .iter()
        .position(|n| Some(n.as_str()) == selected)
        .unwrap_or(0) as isize;
    let j = (i + by).clamp(0, names.len() as isize - 1) as usize;
    Some(names[j].clone())
}

impl Tab {
    pub fn by_digit(c: char) -> Option<Tab> {
        c.to_digit(10)
            .and_then(|d| TABS.get((d as usize).checked_sub(1)?))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: web-console.AC-018
    #[test]
    fn a_schedule_takes_a_model_and_an_effort() {
        let mut f = Form::schedule("/srv/app");
        assert_eq!(f.wants_models().as_deref(), Some("claude"));
        f.fill_models("claude", Ok(json!({ "models": [{ "id": "opus" }], "efforts": ["max"] })));
        f.set("model", "opus").expect("model");
        f.set("effort", "max").expect("effort");
        let (method, params) = f.call();
        assert_eq!((method, &params["model"], &params["effort"]), ("schedule", &json!("opus"), &json!("max")));
    }

    #[test]
    fn reads_typing_and_browsing_keys() {
        assert_eq!(
            inputs("ab\x7f\t\x1b[Z\x1b[A\x1b[C\r\x1b\x15é".as_bytes()),
            [
                Input::Char('a'),
                Input::Char('b'),
                Input::Backspace,
                Input::Tab,
                Input::BackTab,
                Input::Up,
                Input::Right,
                Input::Enter,
                Input::Esc,
                Input::Clear,
                Input::Char('é'),
            ]
        );
        // A longer sequence, such as a function key, is skipped whole.
        assert_eq!(inputs(b"\x1b[15~x"), [Input::Char('x')]);
    }

    #[test]
    fn a_form_is_typed_picked_and_sent() {
        let mut f = Form::spawn("/srv/app");
        // kind: claude -> codex -> claude
        f.key(&Input::Right);
        assert_eq!(f.fields[0].value, "codex");
        f.key(&Input::Left);
        f.key(&Input::Tab);
        f.key(&Input::Left); // tier: standard -> deep
        f.key(&Input::Enter);
        f.key(&Input::Enter); // model: the tier's
        f.key(&Input::Enter); // effort: the tier's
        for c in "fix login".chars() {
            f.key(&Input::Char(c));
        }
        f.key(&Input::Enter);
        f.key(&Input::Enter); // cwd kept
        assert_eq!(f.key(&Input::Enter), Some(true));
        let (method, p) = f.call();
        assert_eq!(method, "spawn");
        assert_eq!(p["kind"], "claude");
        assert_eq!(p["tier"], "deep");
        assert_eq!(p["name"], "fix login");
        assert_eq!(p["model"], Value::Null, "left to the tier");
        assert_eq!(p["effort"], Value::Null, "left to the tier");
        assert_eq!(p["cwd"], "/srv/app");
        assert_eq!(
            p["permissions"],
            Value::Null,
            "default leaves it to the config"
        );
    }

    fn agy_models() -> Value {
        json!({
            "kind": "agy",
            "efforts": ["none", "low", "high"],
            "tiers": { "standard": { "model": "gemini-4-carbon-medium", "effort": null } },
            "models": [
                { "id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)", "efforts": [] },
                { "id": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)", "efforts": [] },
            ],
        })
    }

    fn at(f: &mut Form, label: &str) {
        f.at = f.fields.iter().position(|x| x.label == label).expect(label);
    }

    // spec: model-choice.AC-006
    #[test]
    fn a_new_worker_picks_a_model_from_its_kinds_list() {
        let mut f = Form::spawn("/srv/app");
        assert_eq!(f.wants_models().as_deref(), Some("claude"));
        assert_eq!(f.wants_models(), None, "asked once per kind");
        at(&mut f, "kind");
        f.key(&Input::Right);
        f.key(&Input::Right); // claude -> codex -> agy
        assert_eq!(f.wants_models().as_deref(), Some("agy"));
        // The claude answer comes late: it no longer fills the form.
        f.fill_models("claude", Ok(json!({ "models": [{ "id": "opus" }], "efforts": [] })));
        assert_eq!(f.fields[2].choices, [TIERS_OWN]);
        f.fill_models("agy", Ok(agy_models()));
        at(&mut f, "model");
        assert!(
            f.lines(80).iter().any(|l| l.contains("‹ tier's: gemini-4-carbon-medium ›")),
            "the tier's own model is shown"
        );
        f.key(&Input::Right);
        assert_eq!(f.value("model").as_deref(), Some("gemini-4-neon-high"));
        let p = f.call().1;
        assert_eq!(p["kind"], "agy");
        assert_eq!(p["model"], "gemini-4-neon-high");
        assert_eq!(p["effort"], Value::Null);

        // Typing narrows the list ← → steps through, and an id not listed is taken as typed.
        f.key(&Input::Clear);
        for c in "opus".chars() {
            f.key(&Input::Char(c));
        }
        assert_eq!(f.value("model").as_deref(), Some("opus"));
        f.key(&Input::Right);
        assert_eq!(f.value("model").as_deref(), Some("claude-opus-5-5-high"));
        f.key(&Input::Right);
        assert_eq!(f.value("model").as_deref(), Some("claude-opus-5-5-high"), "one match");
        at(&mut f, "effort");
        f.key(&Input::Right);
        f.key(&Input::Right);
        assert_eq!(f.call().1["effort"], "low");
        // The web console sets what was picked by label; an effort not offered is refused.
        assert!(f.set("effort", "max").is_err());
        f.set("model", "").expect("blank model");
        assert_eq!(f.call().1["model"], Value::Null, "blank is the tier's");
    }

    // spec: model-choice.AC-007
    #[test]
    fn opencode_gets_no_effort_field() {
        let mut f = Form::spawn("/srv/app");
        let has_effort = |f: &Form| f.fields.iter().any(|x| x.label == "effort");
        f.wants_models();
        assert!(has_effort(&f));
        f.set("kind", "opencode").expect("kind");
        assert_eq!(f.wants_models().as_deref(), Some("opencode"));
        assert!(!has_effort(&f), "opencode's variant is part of the model id");
        assert!(f.set("effort", "high").is_err());
        f.set("kind", "pi").expect("kind");
        f.wants_models();
        assert!(has_effort(&f), "back for another kind");
        let failed = Err("`pi --list-models` failed".to_owned());
        f.fill_models("pi", failed);
        assert!(f.error.as_deref().is_some_and(|e| e.contains("can still be typed")));
    }

    /// The schedule form says when in words: a repeat and a time, or a custom cron.
    #[test]
    fn a_schedule_form_says_when_in_words() {
        let mut f = Form::schedule("/srv/app");
        let when = |f: &Form| f.call().1["cron"].as_str().unwrap_or("").to_owned();
        assert_eq!(when(&f), "weekdays 09:00");
        f.set("repeat", "monday").expect("repeat");
        f.set("at", "6:30pm").expect("at");
        assert_eq!(when(&f), "monday 6:30pm");
        f.set("repeat", "every hour").expect("repeat");
        assert_eq!(when(&f), "every hour");
        f.set("repeat", "custom cron").expect("repeat");
        f.set("cron", "*/10 8-18 * * 1-5").expect("cron");
        assert_eq!(when(&f), "*/10 8-18 * * 1-5");
        assert!(f.set("repeat", "fortnightly").is_err());
    }

    #[test]
    fn a_schedule_runs_an_agent_or_a_command_and_never_asks_by_default() {
        let mut f = Form::schedule("/srv/app");
        for (label, value) in [("name", "tests"), ("why", "catch breaks")] {
            f.set(label, value).expect(label);
        }
        assert_eq!(f.call().1["permissions"], "worktree");
        // An agent needs its prompt.
        assert_eq!(f.missing().map(|i| f.fields[i].label), Some("prompt"));
        f.set("does", "command").expect("does");
        assert_eq!(f.missing().map(|i| f.fields[i].label), Some("run"));
        f.set("run", "cargo test -q").expect("run");
        f.set("prompt", "left over").expect("prompt");
        f.set("on_fail", "Fix what broke.").expect("on_fail");
        assert_eq!(f.missing(), None);
        let p = f.call().1;
        assert_eq!(p["run"], "cargo test -q");
        assert_eq!(p["on_fail"], "Fix what broke.");
        assert!(p["prompt"].is_null(), "a command run sends no prompt: {p}");
        f.set("repeat", "every 15 minutes").expect("repeat");
        assert_eq!(p["cron"], "weekdays 09:00");
        assert_eq!(f.call().1["cron"], "every 15 minutes");
    }

    #[test]
    fn a_form_will_not_send_without_what_it_needs() {
        let mut f = Form::schedule("/srv/app");
        f.at = f.fields.len() - 1;
        assert_eq!(f.key(&Input::Enter), None);
        assert_eq!(f.error.as_deref(), Some("name is required"));
        assert_eq!(f.at, 0, "it goes to the missing field");
        assert_eq!(f.key(&Input::Esc), Some(false));
    }

    #[test]
    fn tabs_say_what_waits_on_you() {
        let fleet = Fleet {
            approvals: vec![json!({}), json!({})],
            schedules: vec![json!({ "state": "proposed" }), json!({ "state": "on" })],
            ..Fleet::default()
        };
        let bar = tab_bar(Tab::Workers, Some(&fleet));
        assert!(bar.starts_with("\x1b[7m 1 Workers \x1b[0m"), "{bar}");
        assert!(bar.contains(" 2 Schedules (1) "), "{bar}");
        assert!(bar.contains(" 3 Approvals (2) "), "{bar}");
        assert_eq!(Tab::by_digit('4'), Some(Tab::Events));
        assert_eq!(Tab::Stats.step(1), Tab::Scripts);
        assert_eq!(Tab::Scripts.step(1), Tab::Workers);
    }
}
