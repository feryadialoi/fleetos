//! The state of each piece of work, once, for the console (specs/web-console.md): what needs
//! the person, the agents at work, the schedules' runs, and what is finished.

use std::collections::{HashMap, HashSet};

use fleetos_daemon::{Client, Subject, is_unnamed, only_words, subject};
use fleetos_daemon::cron::Cron;
use serde_json::{Value, json};
use time::{OffsetDateTime, UtcOffset};

use crate::events::call_text;
use crate::top::view::{self, Activity, Fleet, Row, Standing, WorkerRow, asked, first_line, ms, text};

/// How far ahead the week shows due times, and how many of one schedule at most.
const AHEAD: time::Duration = time::Duration::days(4);
const DUE_SHOWN: usize = 24;

/// Finished work History lists.
const HISTORY_SHOWN: usize = 80;
/// Runs read of each schedule: two days and today, of one that runs every hour.
pub const RUNS_READ: usize = 72;

/// Tasks read for it. The person's own open work older than these is not listed.
const TASKS_READ: u32 = 300;

/// What the board is made of, as read from the daemon.
pub struct Desk<'a> {
    fleet: &'a Fleet,
    act: &'a Activity,
    hosts: &'a Value,
    handled: &'a HashSet<String>,
    host: &'a str,
    /// The time zone of each computer whose schedules are listed, by its label; "" is this one.
    zones: &'a HashMap<String, UtcOffset>,
    now: OffsetDateTime,
    plans: &'a [Value],
    /// The repositories GitHub tells this server about; none when this is no server.
    told: Option<&'a [String]>,
    /// What this page calls each computer, and the agent work starts with there.
    kept: &'a [Value],
    /// The version of FleetOS on each joined computer that answered; none where it does not say.
    versions: &'a HashMap<String, Option<String>>,
    /// The sessions of the person's own terminals that ended, as `sessions` gives them.
    ended: &'a [Value],
}

/// A command that can be answered in the list is at most this long (R-033).
const QUICK: usize = 60;

/// Whether `full`, what an agent asks to run, is one short command and nothing beside it that
/// the list would not show: the person sees all of what they allow.
fn quick(tool: &str, full: &str) -> bool {
    let Subject::Command(command) = subject(tool, full) else { return false };
    let plain = |c: char| c == ' ' || c.is_ascii_graphic() || c.is_alphanumeric();
    let known = match serde_json::from_str::<Value>(full) {
        Ok(Value::Object(o)) => o.keys().all(|k| matches!(k.as_str(), "command" | "cmd" | "description" | "title" | "timeout")),
        _ => false,
    };
    known && command.chars().count() <= QUICK && command.chars().all(plain)
}

/// Whether the FleetOS `theirs` is older than `ours`, by their release numbers. One that does not
/// say its version is from before it was told.
fn older(theirs: Option<&str>, ours: &str) -> bool {
    fn number(v: &str) -> Option<Vec<u32>> {
        let v = v.split(['-', ' ']).next()?;
        v.split('.').map(|n| n.parse().ok()).collect()
    }
    match theirs.map(number) {
        None => true,
        Some(theirs) => matches!((theirs, number(ours)), (Some(a), Some(b)) if a < b),
    }
}

fn finished(state: &str) -> bool {
    matches!(state, "done" | "failed" | "cancelled")
}

/// `claude.auth-x.w1` on this machine, or on the host after its `@`.
fn host_of(name: &str) -> Option<&str> {
    name.rsplit_once('@').map(|(_, host)| host)
}

/// The directory a person knows: a worktree's own repository, not the copy.
pub fn home_of(cwd: &str) -> &str {
    cwd.split("/.fleetos/worktrees/").next().unwrap_or(cwd)
}

/// Whether a folder is a cache or a temporary one: work was done there, but not by choice.
fn passing(cwd: &str) -> bool {
    cwd.starts_with("/tmp/") || cwd.starts_with("/private/") || cwd.starts_with("/var/folders/")
        || cwd.split('/').any(|p| matches!(p, "Library" | ".cache" | "node_modules"))
}

fn folder(cwd: &str) -> String {
    home_of(cwd)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned()
}

/// Who it is, in words: `Claude Opus 5.6`, `Codex`.
pub(crate) fn who(kind: &str, model: &str) -> String {
    let kind = kind.parse::<fleetos_proto::AgentKind>().map_or(kind, |k| k.agent().name.as_str());
    let model = model.rsplit('/').next().unwrap_or("");
    let Some(rest) = model.strip_prefix("claude-") else {
        return if model.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind}, {model}")
        };
    };
    let mut name = String::new();
    let mut version: Vec<&str> = Vec::new();
    for part in rest.split('-') {
        if part.chars().all(|c| c.is_ascii_digit()) {
            // A release date after the version is no part of it.
            if part.len() < 3 {
                version.push(part);
            }
        } else if name.is_empty() {
            name = part[..1].to_uppercase() + &part[1..];
        }
    }
    let version = version.join(".");
    let model = format!("{name} {version}").trim().to_owned();
    if kind == "Claude" {
        format!("Claude {model}").trim().to_owned()
    } else {
        format!("{kind}, Claude {model}")
    }
}

/// When a request was made: its id is a UUIDv7.
fn asked_at(id: &str) -> Option<i64> {
    let hex: String = id.chars().filter(|c| *c != '-').take(12).collect();
    i64::from_str_radix(&hex, 16).ok()
}

/// The text of `key` in a JSON object that may be cut anywhere.
fn in_json(cut: &str, key: &str) -> Option<String> {
    let from = cut.split_once(&format!("\"{key}\":\""))?.1;
    let mut end = from.len();
    let mut escaped = false;
    for (i, c) in from.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => { end = i; break; }
            _ => {}
        }
    }
    let said = &from[..end];
    let whole = serde_json::from_str::<String>(&format!("\"{said}\"")).unwrap_or_else(|_| said.to_owned());
    Some(whole.trim().to_owned()).filter(|t| !t.is_empty())
}

/// What an agent does now: "Running cargo test" for the step "Bash cargo test".
fn step(note: &str) -> String {
    let (tool, rest) = note.split_once(' ').unwrap_or((note, ""));
    // The whole call as JSON, often cut: its own words for it say more than the command.
    if rest.starts_with('{') {
        if let Some(said) = in_json(rest, "description") {
            return said;
        }
        let what = ["command", "cmd", "file_path", "path", "pattern", "query", "url"].iter().find_map(|k| in_json(rest, k));
        return match what {
            Some(what) => step(&format!("{tool} {}", first_line(&what))),
            None => format!("Using {tool}"),
        };
    }
    let does = match crate::work::verb(tool) {
        "ran" => "Running",
        "wrote" => "Writing",
        "edited" => "Editing",
        "read" => "Reading",
        "searched" => "Searching",
        "web" => "Looking up",
        _ => return note.to_owned(),
    };
    format!("{does} {rest}").trim_end().to_owned()
}

/// Why a run or a task failed, in one line.
pub(crate) fn reason(raw: &str) -> String {
    let line = first_line(raw);
    let line = line
        .trim_start_matches(['*', '`', '#', ' '])
        .trim_start_matches("NOT DONE:")
        .trim();
    if line.is_empty() {
        "It gave no reason.".into()
    } else if line == "fleetosd restarted" {
        "FleetOS restarted while it worked, so it did not finish.".into()
    } else {
        line.to_owned()
    }
}

/// A schedule's cron after its minute and hour, when it has one time of day.
fn days_part(cron: &str) -> Option<(u8, u8, String)> {
    let cron = match cron {
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        other => other,
    };
    let mut fields = cron.split_whitespace();
    let minute = fields.next()?.parse().ok()?;
    let hour = fields.next()?.parse().ok()?;
    let rest: Vec<&str> = fields.collect();
    (rest.len() == 3).then(|| (hour, minute, rest.join(" ")))
}

fn due(cron: &str, now: OffsetDateTime) -> Vec<i64> {
    let Ok(cron) = Cron::parse(cron) else {
        return Vec::new();
    };
    let mut at = now;
    let mut out = Vec::new();
    while out.len() < DUE_SHOWN {
        match cron.next_after(at) {
            Some(next) if next - now <= AHEAD => {
                out.push(next.unix_timestamp() * 1000);
                at = next;
            }
            _ => break,
        }
    }
    out
}

impl Desk<'_> {
    fn open(&self, task: &Value) -> bool {
        !self.handled.contains(&format!("task:{}", text(task, "id")))
    }

    pub fn json(&self) -> Value {
        let now_ms = i64::try_from(self.now.unix_timestamp_nanos() / 1_000_000).unwrap_or(0);
        let rows = view::rows(self.fleet, self.act, now_ms, None);
        // Tasks a schedule gave are the schedule's to report.
        let scheduled: HashSet<String> = self
            .fleet
            .schedules
            .iter()
            .flat_map(|s| s["runs"].as_array().into_iter().flatten())
            .map(|r| text(r, "task"))
            .collect();
        // Finished work the person gave and has not handled, by worker, newest last.
        let mut waiting: HashMap<String, Vec<&Value>> = HashMap::new();
        for t in &self.fleet.tasks {
            if text(t, "supervisor") == "human"
                && matches!(text(t, "state").as_str(), "done" | "failed")
                && !scheduled.contains(&text(t, "id"))
                && self.open(t)
            {
                waiting.entry(text(t, "worker")).or_default().push(t);
            }
        }
        let mut agents = self.agents(&rows, &waiting, now_ms);
        self.under_plans(&mut agents);
        let mut needs = self.approvals(&agents);
        needs.extend(Self::waiting_programs(&agents));
        needs.extend(self.plans_needing());
        needs.extend(self.schedules_needing());
        needs.extend(self.results(&waiting));
        let shown: HashSet<String> = needs
            .iter()
            .flat_map(|n| n["tasks"].as_array().into_iter().flatten())
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        let done = |t: &&Value| text(t, "state") == "done" && !shown.contains(&text(t, "id")) && self.today(t);
        json!({
            "talks": self.talks(&agents),
            "ended": self.ended(),
            "done_today": self.fleet.tasks.iter().filter(done).count(),
            "host": self.host,
            "zone": self.now.offset().whole_minutes(),
            "now": now_ms,
            "agents": agents,
            "needs": needs,
            "automations": self.fleet.schedules.iter().map(|s| self.automation(s)).collect::<Vec<_>>(),
            "plans": self.plans.iter().map(|p| self.plan(p)).collect::<Vec<_>>(),
            // The server this computer joined, whose page connects GitHub (specs/triggers.md).
            "server": self.hosts["hosts"].as_array().into_iter().flatten()
                .find(|h| h["link"] == json!("owner")).map(|h| h["label"].clone()),
            "connects": self.told.is_some(),
            "computers": self.computers(),
            "history": self.history(&shown),
            "projects": self.projects(),
            "scripts": self.fleet.scripts,
        })
    }

    /// Whether `task` ended on the day the person's browser has now.
    fn today(&self, task: &Value) -> bool {
        OffsetDateTime::from_unix_timestamp(ms(task["updated_at"].as_str()) / 1000)
            .is_ok_and(|t| t.to_offset(self.now.offset()).date() == self.now.date())
    }

    /// Sessions the person had in a terminal of their own that ended lately, latest first: they can go
    /// on here (specs/conversation.md R-006).
    fn ended(&self) -> Vec<Value> {
        self.ended.iter().map(|s| {
            let (name, cwd) = (text(s, "name"), text(s, "cwd"));
            let host = host_of(&name);
            json!({ "id": format!("ended:{}{}", text(s, "session"), host.map(|h| format!("@{h}")).unwrap_or_default()),
                "ended": s["used_at"].as_i64().map(|t| t * 1000), "kind": s["kind"], "session_id": s["session"],
                "title": text(s, "title"), "who": who(&text(s, "kind"), &text(s, "model")), "project": folder(&cwd), "cwd": cwd,
                "host": host.unwrap_or(self.host), "remote": host.is_some() })
        }).collect()
    }

    /// The open questions between two agents that are both shown (R-039).
    fn talks(&self, agents: &[Value]) -> Vec<Value> {
        let here = |v: &Value| agents.iter().any(|a| a["id"] == *v);
        let open = self.fleet.asks.iter().filter(|a| here(&a["from"]) && here(&a["to"]));
        open.map(|a| json!({ "from": a["from"], "to": a["to"], "text": a["text"] })).collect()
    }

    fn agents(
        &self,
        rows: &[Row],
        waiting: &HashMap<String, Vec<&Value>>,
        now: i64,
    ) -> Vec<Value> {
        let workers: HashMap<String, &Value> =
            self.fleet.workers.iter().map(|w| (text(w, "name"), w)).collect();
        let peers: HashMap<String, &Value> =
            self.fleet.peers.iter().map(|p| (text(p, "name"), p)).collect();
        let asks: HashMap<String, &Value> =
            self.fleet.approvals.iter().map(|a| (text(a, "worker"), a)).collect();
        let mut out = Vec::new();
        for row in rows {
            match row {
                // A session that gave work: the tree hangs under it.
                Row::Root(name, _) => {
                    if let Some(p) = peers.get(name) {
                        out.push(self.session(name, p));
                    }
                }
                Row::Worker(w) if w.schedule => {}
                Row::Worker(w) if w.standing == Standing::Peer => {
                    if let Some(p) = peers.get(&w.name) {
                        out.push(self.session(&w.name, p));
                    }
                }
                Row::Worker(w) => {
                    if let Some(info) = workers.get(&w.name) {
                        out.push(self.worker(w, info, asks.get(&w.name).copied(), waiting, now));
                    }
                }
            }
        }
        // Those of an agent that registered are its session above, which can now be joined.
        for v in &self.fleet.held {
            let end = text(v, "endpoint");
            match out.iter_mut().find(|a| !end.is_empty() && a["id"] == json!(end)) {
                Some(a) => (a["terminal"], a["held"]) = (json!(true), json!(format!("held:{}", text(v, "name")))),
                None => out.push(self.held(v)),
            }
        }
        // A supervisor that is gone leaves its workers at the first level.
        let ids: HashSet<String> = out.iter().map(|a| text(a, "id")).collect();
        for a in &mut out {
            if !ids.contains(&text(a, "under")) {
                a["under"] = Value::Null;
            }
        }
        out
    }

    /// The agents of a plan stand under a card of that plan (specs/plans.md R-019).
    fn under_plans(&self, agents: &mut Vec<Value>) {
        for p in self.plans {
            let state = text(p, "state");
            if !matches!(state.as_str(), "planning" | "running" | "stuck") {
                continue;
            }
            let steps = p["steps"].as_array().cloned().unwrap_or_default();
            let mut of: HashSet<String> = steps.iter().map(|s| text(s, "worker")).collect();
            of.insert(text(p, "planner"));
            let id = format!("plan:{}", text(p, "id"));
            let mut first = agents.len();
            for (i, a) in agents.iter_mut().enumerate().filter(|(_, a)| of.contains(&text(a, "id"))) {
                a["under"] = json!(id);
                first = first.min(i);
            }
            let over = steps.iter().filter(|s| matches!(text(s, "state").as_str(), "done" | "skipped")).count();
            let (look, word) = match state.as_str() {
                "planning" => ("working", "Planning".to_owned()),
                "stuck" => ("fail", "Stuck".to_owned()),
                _ => ("working", format!("{over} of {} done", steps.len())),
            };
            let cwd = text(p, "cwd");
            agents.insert(first, json!({
                "id": id, "plan": p["id"], "under": null, "state": look, "word": word, "session": false,
                "title": self.plan_name(p), "doing": first_line(&text(p, "goal")), "who": "Plan",
                "project": folder(&cwd), "cwd": cwd, "host": host_of(&text(p, "id")).unwrap_or(self.host),
                "remote": host_of(&text(p, "id")).is_some(), "since": p["started"].as_i64().or(p["created_at"].as_i64()),
                "born": p["created_at"],
            }));
        }
    }

    /// A plan has no name of its own until its steps are there.
    fn plan_name(&self, p: &Value) -> String {
        let name = text(p, "name");
        // Said in words: `voucher-codes` is only how its branch is called.
        let words = name.replace('-', " ");
        let mut chars = words.chars();
        chars.next().map_or_else(String::new, |c| c.to_uppercase().collect::<String>() + chars.as_str())
    }

    fn plan(&self, p: &Value) -> Value {
        let cwd = text(p, "cwd");
        let agent = |v: &Value| who(&text(v, "kind"), &text(v, "model"));
        let steps: Vec<Value> = p["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                let mut v = s.clone();
                v["who"] = json!(if s["kind"].is_string() { agent(s) } else { agent(p) });
                v
            })
            .collect();
        let mut out = json!({
            "name": self.plan_name(p), "cwd": cwd, "project": folder(&cwd), "host": host_of(&text(p, "id")),
            "who": agent(p), "steps": steps, "accepted": self.handled.contains(&format!("plan:{}", text(p, "id"))),
        });
        for k in ["id", "goal", "state", "note", "kind", "tier", "model", "effort", "branch", "left_out", "created_at", "started", "ended", "planner"] {
            out[k] = p[k].clone();
        }
        out
    }

    /// Plans that wait for the person: to be started, to be helped on, or to be looked at.
    fn plans_needing(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for p in self.plans {
            let id = text(p, "id");
            let steps = p["steps"].as_array().cloned().unwrap_or_default();
            let failed: Vec<&Value> = steps.iter().filter(|s| text(s, "state") == "failed").collect();
            let state = text(p, "state");
            let (kind, said) = match state.as_str() {
                "ready" => ("plan_ready", match steps.len() { 1 => "1 step".to_owned(), n => format!("{n} steps") }),
                "failed" => ("plan_failed", reason(&text(p, "note"))),
                "running" | "stuck" if !failed.is_empty() => {
                    ("plan_stuck", format!("{}: {}", text(failed[0], "title"), reason(&text(failed[0], "note"))))
                }
                "done" if !self.handled.contains(&format!("plan:{id}")) => {
                    ("plan_done", match steps.len() { 1 => "Its step is done.".to_owned(), n => format!("All {n} steps are over.") })
                }
                _ => continue,
            };
            out.push(json!({
                "type": kind, "id": format!("plan:{id}"), "agent": match host_of(&id) {
                    Some(h) => format!("{}@{h}", self.plan_name(p)),
                    None => self.plan_name(p),
                },
                "plan": id, "goal": first_line(&text(p, "goal")), "text": said, "step": failed.first().map(|s| s["id"].clone()),
                "since": p["ended"].as_i64().or(p["created_at"].as_i64()),
            }));
        }
        out
    }

    /// Whether GitHub tells this automation's computer what it waits for; none when it waits
    /// for nothing there. A server knows by its own list, a computer by having been connected.
    fn connected(&self, s: &Value) -> Option<bool> {
        let on = &s["when"]["on"];
        let repo = on["repo"].as_str()?.to_lowercase();
        Some(self.told.map_or(on["connected"] == json!(true), |t| t.contains(&repo)))
    }

    fn session(&self, name: &str, p: &Value) -> Value {
        let cwd = text(p, "cwd");
        let at = |k: &str| Some(ms(p[k].as_str())).filter(|t| *t > 0);
        let used = at("since");
        // One with an older FleetOS, or that was not asked anything yet, is only open.
        let (state, word) = match p["working"].as_bool() {
            Some(true) => ("working", "Working"),
            Some(false) if used.is_some() => ("turn", "Your turn"),
            _ => ("open", "Open"),
        };
        json!({
            "id": name, "under": null, "state": state, "word": word, "session": true,
            // Its steps show only in its own window (R-035).
            "unseen": true, "born": at("registered_at"), "kind": p["kind"], "session_id": p["session"],
            "title": text(p, "title"), "opened": at("registered_at"),
            "who": who(&text(p, "kind"), &text(p, "model")),
            "remote": host_of(name).is_some(),
            "doing": format!("In {}", if cwd.is_empty() { text(p, "project") } else { folder(&cwd) }),
            "project": text(p, "project"), "cwd": cwd, "host": host_of(name).unwrap_or(self.host), "since": used,
        })
    }

    /// A held program that is no agent FleetOS talks to (specs/own-agents.md R-009): what it said
    /// of itself with `fleetos report`, else whether it writes.
    fn held(&self, v: &Value) -> Value {
        let (name, cwd) = (text(v, "name"), text(v, "cwd"));
        let says = &v["says"];
        let answered = says["answered"] == json!(true);
        let (state, word, since) = match text(says, "state").as_str() {
            "waiting" if !answered => ("wait", "Asks you", &says["at"]),
            "working" => ("working", "Working", &says["at"]),
            "done" if !answered => ("turn", "Your turn", &says["at"]),
            _ if v["writing"] == json!(true) => ("working", "Writing", &v["at"]),
            _ => ("open", "Quiet", &v["at"]),
        };
        let program = text(v, "program");
        json!({
            "id": format!("held:{name}"), "under": null, "state": state, "word": word, "session": true,
            "held": format!("held:{name}"), "terminal": true, "program": true, "unseen": true, "born": v["since"],
            "kind": v["kind"].as_str().unwrap_or(&program), "who": v["called"].as_str().unwrap_or(&program),
            "title": text(says, "title"), "says": text(says, "message"), "resume": text(says, "resume"),
            "opened": v["since"], "since": since, "remote": host_of(&name).is_some(),
            "doing": format!("In {}", folder(&cwd)), "project": folder(&cwd), "cwd": cwd,
            "host": host_of(&name).unwrap_or(self.host),
        })
    }

    /// What a held program waits for, until the person types to it.
    fn waiting_programs(agents: &[Value]) -> Vec<Value> {
        let waits = agents.iter().filter(|a| a["program"] == json!(true) && a["state"] == json!("wait"));
        waits
            .map(|a| {
                json!({ "type": "says", "id": format!("{}:{}", text(a, "id"), a["since"]), "agent": a["id"],
                        "text": a["says"], "since": a["since"] })
            })
            .collect()
    }

    /// Whether the page can open the terminal of this worker: one here or on a joined computer,
    /// not one of a host that is only paired, from here or from there.
    fn opens(&self, worker: &str) -> bool {
        worker.rsplit_once('@').is_none_or(|(name, host)| !name.contains('@') && self.zones.contains_key(host))
    }

    fn worker(
        &self,
        w: &WorkerRow,
        info: &Value,
        ask: Option<&Value>,
        waiting: &HashMap<String, Vec<&Value>>,
        now: i64,
    ) -> Value {
        let open = waiting.get(&w.name).and_then(|t| t.last());
        let supervisor = text(info, "supervisor");
        let (state, word) = match w.standing {
            Standing::Starting => ("starting", "Starting".to_owned()),
            Standing::Working => ("working", "Working".to_owned()),
            Standing::Checking => ("checking", "Checking".to_owned()),
            Standing::Stalled => ("stuck", "Stuck".to_owned()),
            Standing::NeedsYou => match ask.map(|a| text(a, "approvals")).as_deref() {
                Some("supervisor") if supervisor != "human" => ("asks", "Asks its lead".to_owned()),
                _ => ("wait", "Needs you".to_owned()),
            },
            _ => match open {
                Some(t) if text(t, "state") == "failed" => ("fail", "Failed".to_owned()),
                Some(_) => ("ready", "To review".to_owned()),
                // Given by an agent: that agent reads it.
                None if w.standing == Standing::Failed && supervisor != "human" => {
                    ("fail", "Failed".to_owned())
                }
                None if w.title.is_empty() => ("idle", "Idle".to_owned()),
                // Given by a schedule: its own entry says that it failed.
                None if w.standing == Standing::Failed => ("idle", "Failed".to_owned()),
                None => ("idle", "Finished".to_owned()),
            },
        };
        let doing = match state {
            "wait" | "asks" => ask
                .map(|a| says(a).unwrap_or_else(|| wants(&self.placed(a))))
                .unwrap_or_else(|| "Waits for an answer".into()),
            "starting" => "Starting up".into(),
            "idle" if w.title.is_empty() => "Has no work yet".into(),
            "idle" => format!("Last: {}", w.title),
            "fail" => reason(&w.note),
            _ if w.note.is_empty() => w.title.clone(),
            _ => step(w.note.split(" · ").next().unwrap_or("")),
        };
        let cwd = text(info, "cwd");
        json!({
            "id": w.name, "under": supervisor, "state": state, "word": word, "session": false,
            "who": who(&text(info, "kind"), &text(info, "model")), "model": info["model"], "effort": info["effort"],
            "doing": first_line(&doing), "title": w.title,
            "project": folder(&cwd), "cwd": cwd, "branch": info["branch"],
            "host": host_of(&w.name).unwrap_or(self.host),
            "since": w.since.map(|age| now - age), "born": ms(info["started_at"].as_str()),
            "task": w.task.clone().or_else(|| crate::top::latest_task(&self.fleet.tasks, &w.name)),
            "running": w.task, "terminal": w.terminal && self.opens(&w.name), "remote": host_of(&w.name).is_some(),
            "ask": ask.map(|a| self.ask(a)), "back": self.back(w),
        })
    }

    /// What came back from the worker's last task; none while it still works on one.
    fn back(&self, w: &WorkerRow) -> Option<String> {
        if w.task.is_some() {
            return None;
        }
        let last = self.fleet.tasks.iter().rev().find(|t| text(t, "worker") == w.name)?;
        finished(&text(last, "state")).then(|| match text(last, "state").as_str() {
            "failed" => reason(&text(last, "result")),
            _ => first_line(&text(last, "result")),
        })
    }

    /// The request `a` with the folder its worker is in, so its paths are shown from there.
    fn placed(&self, a: &Value) -> Value {
        let mut a = a.clone();
        if let Some(w) = self.fleet.workers.iter().find(|w| w["name"] == a["worker"]) {
            a["cwd"] = w["cwd"].clone();
        }
        a
    }

    fn ask(&self, a: &Value) -> Value {
        let a = &self.placed(a);
        // All the agent sent is its own description: shown as that (specs/own-agents.md R-007).
        let words = only_words(&text(a, "detail"));
        json!({
            "kind": aim(a), "wants": wants(a), "change": change(&text(a, "tool"), &text(a, "full")),
            "words": words.is_some(), "unnamed": is_unnamed(&text(a, "tool")),
            "request": a["request_id"], "tool": a["tool"], "text": words.unwrap_or_else(|| call_text(a)), "full": a["full"],
            // Raised with fleetos_request_approval: a question, not a tool call.
            "question": text(a, "tool") == "request_approval",
            "says": says(a), "quick": quick(&text(a, "tool"), &text(a, "full")),
            "mine": text(a, "approvals") != "supervisor",
            "asked": asked_at(&text(a, "request_id")),
        })
    }

    /// Open requests. One its lead may answer says so, and the page holds it back at first.
    fn approvals(&self, agents: &[Value]) -> Vec<Value> {
        self.fleet
            .approvals
            .iter()
            .map(|a| {
                let worker = text(a, "worker");
                let lead = agents
                    .iter()
                    .find(|x| x["id"] == json!(worker))
                    .and_then(|x| x["under"].as_str())
                    .unwrap_or("");
                let mut n = self.ask(a);
                n["type"] = json!("approval");
                n["id"] = json!(format!("ask:{}", text(a, "request_id")));
                n["agent"] = json!(worker);
                n["lead"] = json!(lead);
                // Its lead is gone, or is a plan, so nobody else answers.
                if lead.is_empty() || lead.starts_with("plan:") {
                    n["mine"] = json!(true);
                }
                n
            })
            .collect()
    }

    fn schedules_needing(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for s in &self.fleet.schedules {
            let name = text(s, "name");
            if text(s, "state") == "proposed" {
                out.push(json!({
                    "type": "proposed", "id": format!("proposed:{name}"), "agent": name,
                    "schedule": name, "text": text(&s["when"], "words"), "why": s["why"],
                    "by": s["by"],
                }));
                continue;
            }
            if text(s, "state") == "on" && self.connected(s) == Some(false) {
                out.push(json!({
                    "type": "connect", "id": format!("connect:{name}"), "agent": name, "schedule": name,
                    "repo": s["when"]["on"]["repo"], "text": s["when"]["words"],
                }));
            }
            let (count, last) = self.failing(s);
            if let Some(run) = last {
                out.push(json!({
                    "type": "failing", "id": format!("failing:{name}"), "agent": name,
                    "schedule": name, "count": count, "text": run_reason(run),
                    "since": ms(run["ran_at"].as_str().or(run["due_at"].as_str())),
                    "task": run["task"],
                    "tasks": [run["task"]],
                }));
            }
        }
        out
    }

    /// How many of the last runs failed after each other, and the newest of them; none when the
    /// person dismissed it.
    fn failing<'v>(&self, s: &'v Value) -> (usize, Option<&'v Value>) {
        let ended: Vec<&Value> = s["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| !matches!(text(r, "outcome").as_str(), "running" | "starting" | "waiting" | "missed" | "skipped"))
            .collect();
        let failed: Vec<&&Value> = ended.iter().take_while(|r| !went_well(r)).collect();
        match failed.first() {
            Some(run) if !self.handled.contains(&format!("run:{}", run["id"].as_str().map_or_else(|| run["id"].to_string(), str::to_owned))) => {
                (failed.len(), Some(run))
            }
            _ => (0, None),
        }
    }

    fn results(&self, waiting: &HashMap<String, Vec<&Value>>) -> Vec<Value> {
        let mut out: Vec<Value> = waiting
            .iter()
            .filter_map(|(worker, tasks)| {
                let t = tasks.last()?;
                let failed = text(t, "state") == "failed";
                Some(json!({
                    "type": if failed { "failed" } else { "review" },
                    "id": format!("task:{}", text(t, "id")), "agent": worker, "task": t["id"],
                    "tasks": tasks.iter().map(|t| &t["id"]).collect::<Vec<_>>(),
                    "goal": asked(&text(t, "prompt")),
                    "text": if failed { reason(&text(t, "result")) } else { first_line(&text(t, "result")) },
                    "since": ms(t["updated_at"].as_str()),
                }))
            })
            .collect();
        out.sort_by_key(|n| n["since"].as_i64());
        out
    }

    fn automation(&self, s: &Value) -> Value {
        let cron = text(&s["when"], "cron");
        let on = text(s, "state") == "on";
        let at = days_part(&cron);
        let what = &s["what"];
        let runs: Vec<Value> = s["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let outcome = text(r, "outcome");
                let kind = match outcome.as_str() {
                    "running" | "starting" => "working",
                    "waiting" => "wait",
                    "missed" | "skipped" | "cancelled" => "missed",
                    _ if went_well(r) => "ready",
                    _ => "fail",
                };
                json!({
                    "at": ms(r["ran_at"].as_str().or(r["due_at"].as_str())), "state": kind,
                    "event": r["event"]["text"], "outcome": outcome, "task": r["task"], "took": r["took_s"],
                    "text": if kind == "fail" { run_reason(r) } else {
                        first_line(&[text(r, "result"), text(r, "output"), text(r, "note")]
                            .into_iter().find(|t| !t.trim().is_empty()).unwrap_or_default())
                    },
                })
            })
            .collect();
        let cwd = text(what, "cwd");
        // Its cron is in the time of the computer that runs it.
        let name = text(s, "name");
        let zone = self.zones.get(host_of(&name).unwrap_or("")).copied().unwrap_or(self.now.offset());
        json!({
            "zone": zone.whole_minutes(), "host": host_of(&name),
            "on": s["when"]["on"]["event"], "repo": s["when"]["on"]["repo"], "connected": self.connected(s),
            "name": s["name"], "state": s["state"], "words": s["when"]["words"], "cron": cron,
            "at": at.as_ref().map(|(h, m, _)| i32::from(*h) * 60 + i32::from(*m)),
            "days": at.map(|(_, _, rest)| rest),
            "due": if on { due(&cron, self.now.to_offset(zone)) } else { Vec::new() },
            "runs": runs, "failing": self.failing(s).0, "why": s["why"], "by": s["by"],
            "does": if what["script"].is_string() { "A script" }
                else if what["run"].is_string() { "A command" } else { "An agent" },
            "text": (["prompt", "run", "script"].iter().find_map(|k| what[*k].as_str()).unwrap_or("")),
            "who": what["kind"].as_str().map(|k| who(k, &text(what, "model"))),
            "project": folder(&cwd), "cwd": cwd,
            "check": s["how"]["check"], "permissions": s["how"]["permissions"],
        })
    }

    fn computers(&self) -> Vec<Value> {
        let kept = |label: &str| self.kept.iter().find(|k| k["label"] == json!(label));
        let mut out = vec![json!({ "id": self.host, "state": "here", "note": "This computer",
            "name": kept("").map(|k| &k["name"]), "agent": kept("").map(|k| &k["agent"]) })];
        for h in self.hosts["hosts"].as_array().into_iter().flatten() {
            let label = text(h, "label");
            let connected = h["connected"] == json!(true);
            let seen = self
                .fleet
                .workers
                .iter()
                .any(|w| host_of(&text(w, "name")) == Some(label.as_str()));
            let link = text(h, "link");
            let why = self.fleet.unreachable.iter().find(|(l, _)| *l == label);
            let (state, note) = match (connected, why) {
                (false, _) => ("offline", "Not connected".to_owned()),
                (true, Some((_, why))) if why.contains("standalone") => {
                    ("connected", "Connected, but standalone: nothing here controls it".to_owned())
                }
                (true, _) if link == "owner" => ("connected", "Shows this computer and may control it".to_owned()),
                (true, None) if link == "computer" => ("connected", "Connected".to_owned()),
                (true, Some((_, why))) => ("connected", format!("Connected, but: {why}")),
                (true, None) if seen => ("connected", "Connected".to_owned()),
                (true, None) => ("connected", "Connected, shows no workers here".to_owned()),
            };
            out.push(json!({ "id": label, "state": state, "note": note, "joined": link == "computer",
                "name": kept(&label).map(|k| &k["name"]), "agent": kept(&label).map(|k| &k["agent"]),
                "away": link == "computer" && (!connected || why.is_some()),
                // Its FleetOS cannot tell what its sessions are called.
                "nameless": self.fleet.peers.iter()
                    .any(|p| host_of(&text(p, "name")) == Some(label.as_str()) && p.get("working").is_none()),
                "waiting": h["queued"],
                "old": self.versions.get(&label).is_some_and(|v| older(v.as_deref(), crate::VERSION)),
                "seen": h["seen_at"].as_i64().map(|s| s * 1000) }));
        }
        out
    }

    fn history(&self, shown: &HashSet<String>) -> Vec<Value> {
        self.fleet
            .tasks
            .iter()
            .rev()
            .filter(|t| finished(&text(t, "state")) && !shown.contains(&text(t, "id")))
            .take(HISTORY_SHOWN)
            .map(|t| {
                json!({
                    "task": t["id"], "agent": t["worker"], "state": t["state"],
                    "goal": asked(&text(t, "prompt")),
                    "text": first_line(&text(t, "result")),
                    "by": t["supervisor"], "at": ms(t["updated_at"].as_str()),
                })
            })
            .collect()
    }

    /// The directories work was done in, for new work; those of a computer by their last use.
    fn projects(&self) -> Vec<Value> {
        let mut seen = HashSet::new();
        // Where one may start work: here, and on the computers that joined.
        let place = |v: &Value, name: &str, cwd: String| match host_of(&text(v, name)) {
            None => Some((None, cwd)),
            Some(h) => self.zones.get_key_value(h).map(|(h, _)| (Some(h.as_str()), cwd)),
        };
        let mut all: Vec<((Option<&str>, String), i64)> = Vec::new();
        let last = |v: &Value, keys: &[&str]| keys.iter().map(|k| ms(v[*k].as_str())).max().unwrap_or(0);
        all.extend(self.fleet.peers.iter().filter_map(|v| {
            Some((place(v, "name", text(v, "cwd"))?, last(v, &["registered_at", "since"])))
        }));
        // When each worker last had work.
        let mut worked: HashMap<String, i64> = HashMap::new();
        for t in &self.fleet.tasks {
            let at = worked.entry(text(t, "worker")).or_default();
            *at = last(t, &["created_at", "updated_at"]).max(*at);
        }
        all.extend(self.fleet.workers.iter().filter_map(|v| {
            let used = worked.get(&text(v, "name")).copied().unwrap_or(0);
            Some((place(v, "name", text(v, "cwd"))?, used.max(last(v, &["started_at"]))))
        }));
        all.extend(self.fleet.schedules.iter().filter_map(|s| Some((place(s, "name", text(&s["what"], "cwd"))?, 0))));
        // The last used first, so that a folder is kept with its latest use.
        all.sort_by_key(|(_, used)| std::cmp::Reverse(*used));
        let mut out: Vec<Value> = all
            .iter()
            .map(|((host, c), used)| (host, home_of(c).trim_end_matches('/').to_owned(), used))
            .filter(|(host, c, _)| !c.is_empty() && !passing(c) && seen.insert((*host, c.clone()))
                // Whether a folder is still there is known only for this computer's.
                && (host.is_some() || std::path::Path::new(c).is_dir()))
            .map(|(host, c, used)| json!({ "name": folder(&c), "cwd": c, "host": host, "used": used }))
            .collect();
        out.sort_by_key(|p| text(p, "host"));
        out
    }
}

/// What an agent says its request is for, when it sends that beside the call (R-032).
fn says(request: &Value) -> Option<String> {
    let call: Value = serde_json::from_str(&text(request, "full")).ok()?;
    let words = first_line(call["description"].as_str()?);
    (!words.is_empty() && text(request, "tool") != "request_approval").then_some(words)
}

/// What a request is about: `edit` or `read` of files, else `run`.
fn aim(request: &Value) -> &'static str {
    let (tool, full) = (text(request, "tool"), text(request, "full"));
    match subject(&tool, &full) {
        Subject::Paths(_) => match crate::talk::kind_of(&tool, &full) {
            kind @ ("edit" | "read") => kind,
            _ => "run",
        },
        _ => "run",
    }
}

/// A request in words, for an agent that gave none of its own.
fn wants(request: &Value) -> String {
    let verb = match aim(request) {
        "edit" => "change",
        kind => kind,
    };
    format!("Wants to {verb} {}", call_text(request))
}

/// The lines a file edit would take out and put in, when its input says them: what the person
/// allows. Nothing when it has more in it than is shown here.
fn change(tool: &str, full: &str) -> Option<Vec<String>> {
    if !matches!(subject(tool, full), Subject::Paths(_)) {
        return None;
    }
    let input: Value = serde_json::from_str(full).ok()?;
    let lines = |sign: char, t: &str| t.lines().map(|l| format!("{sign}{l}")).collect::<Vec<_>>();
    let one = |v: &Value| match (v["old_string"].as_str(), v["new_string"].as_str()) {
        (Some(old), Some(new)) => Some([lines('-', old), lines('+', new)].concat()),
        _ => None,
    };
    match (&input["edits"], input["content"].as_str()) {
        (Value::Array(edits), _) => edits.iter().map(one).collect::<Option<Vec<_>>>().map(|e| e.concat()),
        (_, Some(new)) => Some(lines('+', new)),
        _ => one(&input),
    }
}

fn went_well(run: &Value) -> bool {
    text(run, "outcome") == "done"
}

fn run_reason(run: &Value) -> String {
    let said = ["result", "output", "note"]
        .iter()
        .map(|k| text(run, k))
        .find(|t| !t.trim().is_empty())
        .unwrap_or_default();
    reason(&said)
}

/// What the daemon stores of all this, read in one go, with the joined computers' own.
pub struct Read {
    pub fleet: Fleet,
    hosts: Value,
    handled: HashSet<String>,
    zones: HashMap<String, UtcOffset>,
    plans: Vec<Value>,
    told: Vec<String>,
    kept: Vec<Value>,
    versions: HashMap<String, Option<String>>,
    ended: Vec<Value>,
}

/// How long a joined computer has to answer. One that fell asleep must not hold up the page.
const THERE_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Tasks read of a joined computer; with their texts they must fit one mesh message.
const TASKS_THERE: u32 = 100;

/// The computers in `hosts` that joined this one with `fleetos login`.
pub fn joined(hosts: &Value) -> impl Iterator<Item = &Value> {
    hosts["hosts"].as_array().into_iter().flatten().filter(|h| h["link"] == json!("computer"))
}

/// Name the ids in `keys` after the computer they are on, as `claude.site@laptop`. The person
/// is the same one everywhere.
pub fn theirs(v: &mut Value, keys: &[&str], label: &str) {
    for k in keys {
        let id = match &v[*k] {
            Value::String(s) if !s.is_empty() && s != "human" => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        v[*k] = json!(format!("{id}@{label}"));
    }
}

/// What a joined computer has, with its ids named after it.
struct There {
    fleet: Fleet,
    handled: HashSet<String>,
    zone: UtcOffset,
    version: Option<String>,
    ended: Vec<Value>,
    plans: Vec<Value>,
}

async fn there(client: Client, label: &str) -> Result<There, String> {
    let call = |method: &'static str, params: Value| {
        let client = &client;
        async move { client.call(method, params).await.map_err(|e| e.to_string()) }
    };
    let ((zone, status, tasks, approvals), (schedules, peers, scripts, handled)) = tokio::try_join!(
        async {
            tokio::try_join!(
                call("computer", json!({})),
                call("status", json!({})),
                call("tasks", json!({ "limit": TASKS_THERE })),
                call("approvals", json!({})),
            )
        },
        async {
            tokio::try_join!(
                call("schedule", json!({ "op": "list", "runs": RUNS_READ })),
                call("peers", json!({})),
                call("scripts", json!({ "limit": 30 })),
                call("handled", json!({})),
            )
        },
    )?;
    let named = |v: &Value, keys: &[&str]| -> Vec<Value> {
        let mut list = v.as_array().cloned().unwrap_or_default();
        list.iter_mut().for_each(|x| theirs(x, keys, label));
        list
    };
    let mut schedules = named(&schedules, &["name", "by"]);
    for s in &mut schedules {
        for r in s["runs"].as_array_mut().into_iter().flatten() {
            theirs(r, &["id", "task"], label);
        }
    }
    // One with an older FleetOS has no plans, and still shows the rest.
    let mut plans = named(&call("plan", json!({ "op": "list" })).await.unwrap_or(Value::Null), &["id", "planner"]);
    for p in &mut plans {
        for s in p["steps"].as_array_mut().into_iter().flatten() {
            theirs(s, &["worker", "task"], label);
        }
    }
    let minutes = zone["zone"].as_i64().and_then(|m| i32::try_from(m * 60).ok()).unwrap_or(0);
    Ok(There {
        fleet: Fleet {
            workers: named(&status, &["name", "supervisor", "current_task"]),
            tasks: named(&tasks, &["id", "worker", "supervisor"]),
            approvals: named(&approvals, &["request_id", "worker", "task"]),
            models: HashMap::new(),
            asks: named(&call("asks", json!({})).await.unwrap_or(Value::Null), &["from", "to"]),
            unreachable: Vec::new(),
            schedules,
            // Its own view of the person's other computers is not repeated here.
            peers: named(&peers, &["name"]),
            // One with an older FleetOS holds none.
            held: named(&call("held", json!({ "as": "human" })).await.unwrap_or(Value::Null), &["name", "endpoint"]),
            scripts: named(&scripts["runs"], &["id", "caller"]),
        },
        handled: handled
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| Some(format!("{}@{label}", h.as_str()?)))
            .collect(),
        zone: UtcOffset::from_whole_seconds(minutes).unwrap_or(UtcOffset::UTC),
        version: zone["version"].as_str().map(str::to_owned),
        ended: named(&call("sessions", json!({ "as": "human" })).await.unwrap_or(Value::Null), &["name"]),
        plans,
    })
}

/// Read it all; `zone` is this computer's.
pub async fn read(client: &Client, zone: UtcOffset) -> Result<Read, String> {
    let mut fleet = crate::top::read_tasks(client, TASKS_READ).await?;
    let hosts = client.call("hosts", json!({})).await.unwrap_or(Value::Null);
    let handled = client.call("handled", json!({})).await.map_err(|e| {
        format!("this page is newer than fleetosd (fleetos restart loads the new one): {e}")
    })?;
    let mut handled: HashSet<String> = serde_json::from_value(handled).map_err(|e| e.to_string())?;
    let own = |method: &'static str, params: Value| async move {
        let v = client.call(method, params).await.map_err(|e| e.to_string())?;
        Ok::<Vec<Value>, String>(v.as_array().cloned().unwrap_or_default())
    };
    let mut plans = own("plan", json!({ "as": "human", "op": "list" })).await?;
    let told = own("hook", json!({ "as": "human", "op": "list" })).await?;
    let told = told.iter().filter_map(|r| r.as_str().map(str::to_owned)).collect();
    let mut zones = HashMap::from([(String::new(), zone)]);
    let mut versions = HashMap::new();
    let mut ended = own("sessions", json!({ "as": "human" })).await?;
    let mut reads = tokio::task::JoinSet::new();
    for h in joined(&hosts).filter(|h| h["connected"] == json!(true)) {
        let label = text(h, "label");
        let client = client.on(&label);
        reads.spawn(async move {
            let got = tokio::time::timeout(THERE_WITHIN, there(client, &label)).await;
            (label, got.unwrap_or_else(|_| Err("it does not answer".into())))
        });
    }
    let any = !reads.is_empty();
    while let Some(done) = reads.join_next().await {
        let (label, got) = done.map_err(|e| e.to_string())?;
        match got {
            Ok(t) => {
                fleet.workers.extend(t.fleet.workers);
                fleet.tasks.extend(t.fleet.tasks);
                fleet.approvals.extend(t.fleet.approvals);
                fleet.schedules.extend(t.fleet.schedules);
                fleet.peers.extend(t.fleet.peers);
                fleet.held.extend(t.fleet.held);
                fleet.scripts.extend(t.fleet.scripts);
                fleet.asks.extend(t.fleet.asks);
                plans.extend(t.plans);
                handled.extend(t.handled);
                versions.insert(label.clone(), t.version);
                ended.extend(t.ended);
                zones.insert(label, t.zone);
            }
            Err(why) => fleet.unreachable.push((label, why)),
        }
    }
    if any {
        // Their answers come in any order; the page keeps one.
        for list in [&mut fleet.workers, &mut fleet.schedules, &mut fleet.peers, &mut fleet.held] {
            list.sort_by_key(|v| host_of(&text(v, "name")).unwrap_or("").to_owned());
        }
        plans.sort_by_key(|p| p["created_at"].as_i64());
        fleet.approvals.sort_by_key(|a| text(a, "request_id"));
        fleet.tasks.sort_by_key(|t| ms(t["created_at"].as_str()));
        fleet.scripts.sort_by_key(|s| std::cmp::Reverse(ms(s["created_at"].as_str())));
    }
    let kept = own("settings", json!({ "as": "human", "op": "computers" })).await?;
    ended.sort_by_key(|s| std::cmp::Reverse(s["used_at"].as_i64()));
    Ok(Read { fleet, hosts, handled, zones, plans, told, kept, versions, ended })
}

/// Tokens of the last 24 hours by worker, most first, here and on the joined computers.
pub async fn usage(client: &Client) -> Result<Value, String> {
    let own = client.call("usage", json!({})).await.map_err(|e| e.to_string())?;
    let mut workers = own["workers"].as_array().cloned().unwrap_or_default();
    let hosts = client.call("hosts", json!({})).await.unwrap_or(Value::Null);
    let mut reads = tokio::task::JoinSet::new();
    for h in joined(&hosts).filter(|h| h["connected"] == json!(true)) {
        let label = text(h, "label");
        let client = client.on(&label);
        reads.spawn(async move {
            let got = tokio::time::timeout(THERE_WITHIN, client.call("usage", json!({}))).await;
            (label, got)
        });
    }
    while let Some(done) = reads.join_next().await {
        // One that does not answer says so under Computers.
        if let Ok((label, Ok(Ok(v)))) = done {
            for mut w in v["workers"].as_array().cloned().unwrap_or_default() {
                theirs(&mut w, &["worker"], &label);
                workers.push(w);
            }
        }
    }
    workers.sort_by_key(|w| std::cmp::Reverse(w["tokens"].as_u64()));
    let tokens: u64 = workers.iter().filter_map(|w| w["tokens"].as_u64()).sum();
    Ok(json!({ "tokens": tokens, "workers": workers }))
}

impl Read {
    /// The board at this moment, with times in `zone`.
    /// `server`: GitHub can reach this one.
    pub fn board(&self, act: &Activity, host: &str, zone: UtcOffset, server: bool) -> Value {
        Desk {
            fleet: &self.fleet,
            act,
            hosts: &self.hosts,
            handled: &self.handled,
            host,
            zones: &self.zones,
            now: OffsetDateTime::now_utc().to_offset(zone),
            plans: &self.plans,
            told: server.then_some(&self.told[..]),
            kept: &self.kept,
            versions: &self.versions,
            ended: &self.ended,
        }
        .json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(v: Value) -> Fleet {
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        Fleet {
            workers: list("workers"),
            tasks: list("tasks"),
            approvals: list("approvals"),
            models: HashMap::new(),
            asks: list("asks"),
            unreachable: Vec::new(),
            schedules: list("schedules"),
            peers: list("peers"),
            held: list("held"),
            scripts: Vec::new(),
        }
    }

    fn board(v: Value, handled: &[&str]) -> Value {
        let plans = v["plans"].as_array().cloned().unwrap_or_default();
        let v_kept = v["computers"].clone();
        let v_hosts = v["hosts"].as_array().cloned().unwrap_or_default();
        let f = fleet(v);
        Desk {
            fleet: &f,
            act: &Activity::default(),
            hosts: &json!({ "hosts": v_hosts }),
            versions: &HashMap::from([("new".to_owned(), Some(crate::VERSION.to_owned())), ("old".to_owned(), None)]),
            handled: &handled.iter().map(|s| (*s).to_owned()).collect(),
            zones: &HashMap::new(),
            host: "mac",
            now: OffsetDateTime::from_unix_timestamp(1_798_500_000).expect("time"),
            plans: &plans,
            told: None,
            ended: &[],
            kept: v_kept.as_array().map_or(&[], Vec::as_slice),
        }
        .json()
    }

    fn task(id: &str, by: &str, state: &str) -> Value {
        json!({ "id": id, "worker": "claude.x", "supervisor": by, "state": state,
                "prompt": "Do it", "result": "It works.",
                "created_at": "2026-12-29T01:00:00Z", "updated_at": "2026-12-29T02:00:00Z" })
    }

    // spec: web-console.AC-031 web-console.AC-033
    #[test]
    fn sessions_and_steps_are_said_in_words() {
        let peer = |name: &str, more: Value| {
            let mut p = json!({ "name": name, "kind": "claude", "project": "home", "cwd": "/Users/x", "live": true,
                "registered_at": "2026-12-28T10:00:00Z", "working": null });
            p.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
            p
        };
        let b = board(json!({ "peers": [
            peer("claude.home.1", json!({ "title": "Alibaba migration", "working": true, "since": "2026-12-29T01:00:00Z" })),
            peer("claude.home.2", json!({ "title": "Rex plugin", "working": false, "since": "2026-12-29T01:00:00Z" })),
            peer("claude.home.3", json!({ "working": false })),
        ] }), &[]);
        let of = |id: &str| b["agents"].as_array().expect("agents").iter().find(|a| a["id"] == json!(id)).expect(id).clone();
        assert_eq!((&of("claude.home.1")["title"], &of("claude.home.1")["state"]), (&json!("Alibaba migration"), &json!("working")));
        assert_eq!(of("claude.home.2")["word"], json!("Your turn"));
        // Only opened: nobody waits for anything.
        assert_eq!((&of("claude.home.3")["state"], &of("claude.home.3")["since"]), (&json!("open"), &json!(null)));
        assert!(of("claude.home.3")["opened"].as_i64().is_some_and(|t| t > 0));

        assert_eq!(step(r#"Bash {"timeout":120000,"description":"Run validate.sh offline","command":"A=/priv..."#), "Run validate.sh offline");
        assert_eq!(step(r#"Bash {"command":"cargo test \"a b\"\nls"#), "Running cargo test \"a b\"");
        assert_eq!(step(r#"mcp__x__y {"n":1}"#), "Using mcp__x__y");
        assert_eq!(step("Bash cargo test"), "Running cargo test");
        assert_eq!(asked("FleetOS mail. A message from another agent is ...\n\nMessage from claude.a.1. No answer needed.\nFix the build"), "Fix the build");
    }

    // spec: web-console.AC-035 web-console.AC-036
    #[test]
    fn a_request_has_its_own_words_and_is_answered_in_the_list_only_when_it_is_short() {
        let ask = |id: &str, call: Value| json!({ "request_id": id, "worker": "claude.x", "tool": "Bash", "detail": call.to_string(), "full": call.to_string() });
        let long = "x".repeat(QUICK);
        let b = board(json!({ "approvals": [
            ask("a", json!({ "command": long, "description": "Run the checkout tests" })),
            ask("b", json!({ "command": format!("{long}x") })),
            ask("c", json!({ "command": "ls\nrm -r x" })),
            // What the list would not show beside the command.
            ask("d", json!({ "command": "ls", "dangerouslyDisableSandbox": true })),
            ask("e", json!({ "command": "ls \u{202e}x" })),
        ] }), &[]);
        let n = b["needs"].as_array().expect("needs");
        assert_eq!((&n[0]["says"], &n[0]["text"]), (&json!("Run the checkout tests"), &json!(long)));
        assert_eq!(n[1]["says"], Value::Null);
        let quick: Vec<bool> = n.iter().map(|n| n["quick"] == json!(true)).collect();
        assert_eq!(quick, [true, false, false, false, false]);
    }

    // spec: web-console.AC-035
    #[test]
    fn a_request_to_change_a_file_says_so_and_shows_the_change() {
        let ask = |tool: &str, call: Value| json!({ "request_id": tool, "worker": "claude.x", "tool": tool, "detail": call.to_string(), "full": call.to_string() });
        let b = board(json!({ "approvals": [
            ask("Write", json!({ "file_path": "/w/a.js", "content": "one\ntwo\n" })),
            ask("Edit", json!({ "file_path": "/w/a.js", "old_string": "one", "new_string": "1" })),
            ask("Bash", json!({ "command": "ls" })),
        ] }), &[]);
        let n = b["needs"].as_array().expect("needs");
        assert_eq!((&n[0]["wants"], &n[0]["change"]), (&json!("Wants to change /w/a.js"), &json!(["+one", "+two"])));
        assert_eq!((&n[1]["kind"], &n[1]["change"]), (&json!("edit"), &json!(["-one", "+1"])));
        assert_eq!((&n[2]["wants"], &n[2]["change"]), (&json!("Wants to run ls"), &Value::Null));
    }

    // spec: web-console.AC-037
    #[test]
    fn all_work_done_today_is_counted_and_what_waits_is_not() {
        let at = |id: String, by: &str, day: &str| {
            let mut t = task(&id, by, "done");
            t["updated_at"] = json!(format!("{day}T20:00:00Z"));
            t
        };
        let today = OffsetDateTime::from_unix_timestamp(1_798_500_000).expect("time").date().to_string();
        let mut tasks: Vec<Value> = (0..90).map(|i| at(format!("t{i}"), "claude.app.1", &today)).collect();
        tasks.push(at("mine".into(), "human", &today));
        tasks.push(at("before".into(), "claude.app.1", "2026-12-01"));
        let b = board(json!({ "tasks": tasks }), &[]);
        assert_eq!((&b["done_today"], b["history"].as_array().map(Vec::len)), (&json!(90), Some(HISTORY_SHOWN)));
    }

    // spec: web-console.AC-038 web-console.AC-040
    #[test]
    fn sessions_without_steps_say_so_and_open_questions_are_told() {
        let worker = |name: &str, lead: &str| json!({ "name": name, "supervisor": lead, "state": "busy", "cwd": "/w/shop", "started_at": "2026-12-28T10:00:00Z" });
        let b = board(json!({
            "peers": [{ "name": "claude.shop.1", "kind": "claude", "cwd": "/w/shop", "live": true, "registered_at": "2026-12-28T10:00:00Z" }],
            "workers": [worker("claude.a", "human"), worker("claude.a.w1", "claude.a"), worker("claude.a.w2", "claude.a")],
            "asks": [{ "from": "claude.a.w1", "to": "claude.a.w2", "text": "Is it released?" }, { "from": "codex.gone", "to": "claude.a", "text": "?" }],
        }), &[]);
        let of = |id: &str| b["agents"].as_array().expect("agents").iter().find(|a| a["id"] == json!(id)).expect(id).clone();
        assert_eq!((&of("claude.shop.1")["unseen"], &of("claude.a")["unseen"]), (&json!(true), &Value::Null));
        assert_eq!((&of("claude.a")["under"], &of("claude.a.w1")["under"], &of("claude.a.w2")["under"]), (&Value::Null, &json!("claude.a"), &json!("claude.a")));
        assert_eq!(b["talks"], json!([{ "from": "claude.a.w1", "to": "claude.a.w2", "text": "Is it released?" }]));
    }

    // spec: web-console.AC-044
    #[test]
    fn a_computer_says_what_is_wrong_there() {
        let host = |label: &str, on: bool| json!({ "label": label, "link": "computer", "connected": on, "queued": 2, "seen_at": 5 });
        let b = board(json!({ "hosts": [host("gone", false), host("new", true), host("old", true)] }), &[]);
        let of = |id: &str| b["computers"].as_array().expect("computers").iter().find(|c| c["id"] == json!(id)).expect(id).clone();
        assert_eq!((&of("gone")["state"], &of("gone")["waiting"], &of("gone")["seen"]), (&json!("offline"), &json!(2), &json!(5000)));
        assert_eq!((&of("new")["old"], &of("old")["old"]), (&json!(false), &json!(true)));
        assert!(older(Some("0.1.52"), "0.2.0 (local build)") && !older(Some("0.1.52-3-gabc (local build)"), "0.1.52"));
        assert!(!older(Some("unknown"), "0.1.52"), "nothing is claimed of a version that cannot be read");
    }

    // spec: held-sessions.AC-008
    // spec: own-agents.AC-010
    #[test]
    fn held_sessions_can_be_joined_and_say_how_they_stand() {
        let held = |name: &str, more: Value| {
            let mut p = json!({ "name": name, "program": "gemini", "kind": "gemini", "called": "Gemini CLI", "cwd": "/w/shop",
                "since": 1, "writing": false, "at": 5, "endpoint": null, "says": null });
            p.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
            p
        };
        let says = |state: &str, answered: bool| json!({ "says": { "state": state, "message": "May I?", "at": 7, "answered": answered } });
        let b = board(json!({
            "peers": [{ "name": "claude.shop.1", "kind": "claude", "cwd": "/w/shop", "live": true, "registered_at": "2026-12-28T10:00:00Z" },
                      { "name": "claude.shop.2", "kind": "claude", "cwd": "/w/shop", "live": true, "registered_at": "2026-12-28T10:00:00Z" }],
            "held": [held("shop", json!({ "endpoint": "claude.shop.1" })), held("a", json!({})), held("b", json!({ "writing": true })),
                     held("c", says("waiting", false)), held("d", says("waiting", true)), held("e", says("done", false))],
        }), &[]);
        let of = |id: &str| b["agents"].as_array().expect("agents").iter().find(|a| a["id"] == json!(id)).cloned();
        let one = |id: &str| of(id).unwrap_or_else(|| panic!("no {id}"));
        assert_eq!(one("claude.shop.1")["terminal"], json!(true));
        assert_eq!(one("claude.shop.2")["terminal"], Value::Null);
        assert_eq!(of("held:shop"), None, "it is one session, not two");
        let words: Vec<Value> = ["a", "b", "c", "d", "e"].iter().map(|n| one(&format!("held:{n}"))["word"].clone()).collect();
        assert_eq!(json!(words), json!(["Quiet", "Writing", "Asks you", "Quiet", "Your turn"]));
        let needs = b["needs"].as_array().expect("needs");
        assert_eq!((needs.len(), &needs[0]["agent"], &needs[0]["text"]), (1, &json!("held:c"), &json!("May I?")));
    }

    // spec: web-console.AC-032
    #[test]
    fn folders_come_by_their_last_use() {
        let peer = |name: &str, cwd: &str, at: &str| json!({ "name": name, "kind": "claude", "cwd": cwd, "live": true, "registered_at": at });
        let b = board(json!({ "peers": [
            peer("claude.a.1", "/bin", "2026-12-20T10:00:00Z"), peer("claude.b.1", "/usr", "2026-12-28T10:00:00Z"),
            peer("claude.c.1", "/etc", "2026-12-24T10:00:00Z"),
        ] }), &[]);
        let names: Vec<&str> = b["projects"].as_array().expect("projects").iter().filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, ["usr", "etc", "bin"]);
    }

    // spec: plans.AC-017
    #[test]
    fn a_done_plan_needs_the_person_once_and_its_agents_stand_under_it() {
        let plan = |state: &str| {
            json!({ "id": "p1", "name": "new-shop", "goal": "A shop", "cwd": "/w/shop", "kind": "claude", "state": state,
                "created_at": 1, "steps": [{ "id": "1", "title": "One", "state": "done", "worker": "claude.x", "after": [] }] })
        };
        // Its steps' tasks are marked as handled when they are given.
        let b = board(json!({ "tasks": [task("a", "human", "done")], "plans": [plan("done")] }), &["task:a"]);
        let needs = b["needs"].as_array().expect("needs");
        assert_eq!(needs.len(), 1, "{needs:?}");
        assert_eq!((&needs[0]["type"], &needs[0]["agent"]), (&json!("plan_done"), &json!("New shop")));
        let b = board(json!({ "plans": [plan("done")] }), &["plan:p1"]);
        assert_eq!(b["needs"], json!([]));

        let worker = json!({ "name": "claude.x", "kind": "claude", "state": "busy", "cwd": "/w/shop", "supervisor": "human" });
        let b = board(json!({ "workers": [worker], "plans": [plan("running")] }), &[]);
        let under: Vec<_> = b["agents"].as_array().into_iter().flatten().map(|a| (a["id"].clone(), a["under"].clone())).collect();
        assert_eq!(under, [(json!("plan:p1"), Value::Null), (json!("claude.x"), json!("plan:p1"))]);
    }

    // spec: web-console.AC-001
    #[test]
    fn only_work_the_person_gave_waits_for_the_person() {
        let b = board(json!({ "tasks": [task("a", "claude.lead.1", "done"), task("b", "human", "done")] }), &[]);
        let needs = b["needs"].as_array().expect("needs");
        assert_eq!(needs.len(), 1, "{needs:?}");
        assert_eq!(needs[0]["task"], json!("b"));
        assert_eq!(needs[0]["type"], json!("review"));
        let history = b["history"].as_array().expect("history");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["task"], json!("a"));
        // Handled: it moves to History.
        let b = board(json!({ "tasks": [task("b", "human", "done")] }), &["task:b"]);
        assert_eq!(b["needs"], json!([]));
        assert_eq!(b["history"][0]["task"], json!("b"));
    }

    fn run(id: u32, outcome: &str) -> Value {
        json!({ "id": id, "outcome": outcome, "task": format!("t{id}"), "result": "Not logged in",
                "due_at": "2026-12-29T07:49:00Z" })
    }

    // spec: web-console.AC-022
    // spec: web-console.AC-023
    #[test]
    fn a_lead_sees_what_came_back() {
        let worker = |name: &str, state: &str, task: Option<&str>| {
            json!({ "name": name, "kind": "claude", "state": state, "cwd": "/w/shop", "supervisor": "claude.lead.1", "current_task": task })
        };
        let of = |v: Value| board(v, &[])["agents"][0].clone();
        let mut done = task("a", "claude.lead.1", "done");
        done["result"] = json!("Merged it.\nAll tests pass.");
        let a = of(json!({ "workers": [worker("claude.x", "idle", None)], "tasks": [done.clone()] }));
        assert_eq!((&a["word"], &a["back"], &a["title"]), (&json!("Finished"), &json!("Merged it."), &json!("Do it")));
        let a = of(json!({ "workers": [worker("claude.x", "busy", Some("b"))], "tasks": [done, task("b", "claude.lead.1", "running")] }));
        assert_eq!((&a["word"], &a["back"]), (&json!("Working"), &Value::Null));
        let a = of(json!({ "workers": [worker("claude.new", "idle", None)] }));
        assert_eq!((&a["word"], &a["back"]), (&json!("Idle"), &Value::Null));
    }

    // spec: web-console.AC-030
    #[test]
    fn folders_in_caches_are_not_offered() {
        assert!(passing("/Users/me/Library/Caches/JetBrains/air/acp"));
        assert!(passing("/private/tmp/x") && passing("/home/me/.cache/x"));
        assert!(!passing("/Users/me/Project/library") && !passing("/Users/me/tmp/x"));
    }

    // spec: web-console.AC-003
    #[test]
    fn failed_runs_after_each_other_are_one_entry() {
        let schedule = |runs: Value| {
            json!({ "schedules": [{ "name": "shop", "state": "on", "what": {}, "how": {},
                "when": { "cron": "49 14 * * *", "words": "every day at 14:49" }, "runs": runs }] })
        };
        let three = json!([run(9, "running"), run(8, "failed"), run(7, "failed"), run(6, "error"), run(5, "done"), run(4, "failed")]);
        let b = board(schedule(three.clone()), &[]);
        assert_eq!(b["needs"].as_array().map(Vec::len), Some(1));
        assert_eq!(b["needs"][0]["count"], json!(3));
        assert_eq!(b["needs"][0]["text"], json!("Not logged in"));
        assert_eq!(b["automations"][0]["at"], json!(14 * 60 + 49));
        assert_eq!(board(schedule(three), &["run:8"])["needs"], json!([]), "dismissed");
        let well = json!([run(9, "done"), run(8, "failed")]);
        assert_eq!(board(schedule(well), &[])["needs"], json!([]), "it goes well again");
    }

    #[test]
    fn agents_are_named_in_words() {
        assert_eq!(who("claude", "claude-opus-5-6"), "Claude Opus 5.6");
        assert_eq!(who("claude", "claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
        assert_eq!(who("claude", ""), "Claude");
        assert_eq!(who("opencode", "opencode-go/claude-haiku-5-5"), "OpenCode, Claude Haiku 5.5");
        assert_eq!(who("codex", "gpt-6-codex"), "Codex, gpt-6-codex");
    }

    #[test]
    fn a_worktree_is_its_repository() {
        assert_eq!(home_of("/p/shop/.fleetos/worktrees/claude.x"), "/p/shop");
        assert_eq!(folder("/p/shop/.fleetos/worktrees/claude.x"), "shop");
    }

    #[test]
    fn only_a_schedule_with_one_time_a_day_can_be_moved() {
        assert_eq!(days_part("0 9 * * 1-5"), Some((9, 0, "* * 1-5".into())));
        assert_eq!(days_part("@weekly"), Some((0, 0, "* * 0".into())));
        assert_eq!(days_part("*/15 * * * *"), None);
        assert_eq!(days_part("0 9,17 * * *"), None);
    }
}
