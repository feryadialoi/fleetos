//! The state of each piece of work, once, for the console (specs/web-console.md): what needs
//! the person, the agents at work, the schedules' runs, and what is finished.

use std::collections::{HashMap, HashSet};

use fleetos_daemon::Client;
use fleetos_daemon::cron::Cron;
use serde_json::{Value, json};
use time::{OffsetDateTime, UtcOffset};

use crate::events::call_text;
use crate::top::view::{self, Activity, Fleet, Row, Standing, WorkerRow, first_line, ms, text};

/// How far ahead the week shows due times, and how many of one schedule at most.
const AHEAD: time::Duration = time::Duration::days(4);
const DUE_SHOWN: usize = 24;

/// Finished work History lists.
const HISTORY_SHOWN: usize = 80;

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

fn folder(cwd: &str) -> String {
    home_of(cwd)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned()
}

/// Who it is, in words: `Claude Opus 5.6`, `Codex`.
fn who(kind: &str, model: &str) -> String {
    let kind = match kind {
        "claude" => "Claude",
        "codex" => "Codex",
        "agy" => "Antigravity",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "agentos" => "AgentOS",
        other => other,
    };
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

/// What an agent does now: "Running cargo test" for the step "Bash cargo test".
fn step(note: &str) -> String {
    let (tool, rest) = note.split_once(' ').unwrap_or((note, ""));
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
fn reason(raw: &str) -> String {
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
        let agents = self.agents(&rows, &waiting, now_ms);
        let mut needs = self.approvals(&agents);
        needs.extend(self.schedules_needing());
        needs.extend(self.results(&waiting));
        let shown: HashSet<String> = needs
            .iter()
            .flat_map(|n| n["tasks"].as_array().into_iter().flatten())
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        json!({
            "host": self.host,
            "zone": self.now.offset().whole_minutes(),
            "now": now_ms,
            "agents": agents,
            "needs": needs,
            "automations": self.fleet.schedules.iter().map(|s| self.automation(s)).collect::<Vec<_>>(),
            "computers": self.computers(),
            "history": self.history(&shown),
            "projects": self.projects(),
            "scripts": self.fleet.scripts,
        })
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
        // A supervisor that is gone leaves its workers at the first level.
        let ids: HashSet<String> = out.iter().map(|a| text(a, "id")).collect();
        for a in &mut out {
            if !ids.contains(&text(a, "under")) {
                a["under"] = Value::Null;
            }
        }
        out
    }

    fn session(&self, name: &str, p: &Value) -> Value {
        let cwd = text(p, "cwd");
        json!({
            "id": name, "under": null, "state": "open", "word": "Open", "session": true,
            "who": format!("Your session, {}", who(&text(p, "kind"), &text(p, "model"))),
            "remote": host_of(name).is_some(),
            "doing": format!("In {}", if cwd.is_empty() { text(p, "project") } else { folder(&cwd) }),
            "project": text(p, "project"), "cwd": cwd, "host": host_of(name).unwrap_or(self.host), "since": null,
        })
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
                None => ("idle", "Idle".to_owned()),
            },
        };
        let doing = match state {
            "wait" | "asks" => ask
                .map(|a| format!("Wants to run {}", call_text(a)))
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
            "who": who(&text(info, "kind"), &text(info, "model")),
            "doing": first_line(&doing), "title": w.title,
            "project": folder(&cwd), "cwd": cwd, "branch": info["branch"],
            "host": host_of(&w.name).unwrap_or(self.host),
            "since": w.since.map(|age| now - age),
            "task": w.task.clone().or_else(|| crate::top::latest_task(&self.fleet.tasks, &w.name)),
            "running": w.task, "terminal": w.terminal && self.opens(&w.name), "remote": host_of(&w.name).is_some(),
            "ask": ask.map(|a| self.ask(a)),
        })
    }

    fn ask(&self, a: &Value) -> Value {
        json!({
            "request": a["request_id"], "tool": a["tool"], "text": call_text(a), "full": a["full"],
            // Raised with fleetos_request_approval: a question, not a tool call.
            "question": text(a, "tool") == "request_approval",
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
                // Its lead is gone, so nobody else answers.
                if lead.is_empty() {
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
            .filter(|r| !matches!(text(r, "outcome").as_str(), "running" | "missed" | "skipped"))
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
                    "goal": first_line(&text(t, "prompt")),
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
                    "running" => "working",
                    "missed" | "skipped" | "cancelled" => "missed",
                    _ if went_well(r) => "ready",
                    _ => "fail",
                };
                json!({
                    "at": ms(r["ran_at"].as_str().or(r["due_at"].as_str())), "state": kind,
                    "outcome": outcome, "task": r["task"], "took": r["took_s"],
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
        let mut out = vec![json!({ "id": self.host, "state": "here", "note": "This computer" })];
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
                "away": link == "computer" && (!connected || why.is_some()),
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
                    "goal": first_line(&text(t, "prompt")),
                    "text": first_line(&text(t, "result")),
                    "by": t["supervisor"], "at": ms(t["updated_at"].as_str()),
                })
            })
            .collect()
    }

    /// The directories work was done in, for new work.
    fn projects(&self) -> Vec<Value> {
        let mut seen = HashSet::new();
        // Where one may start work: here, and on the computers that joined.
        let place = |v: &Value, name: &str, cwd: String| match host_of(&text(v, name)) {
            None => Some((None, cwd)),
            Some(h) => self.zones.get_key_value(h).map(|(h, _)| (Some(h.as_str()), cwd)),
        };
        let mut all: Vec<(Option<&str>, String)> = Vec::new();
        for list in [&self.fleet.peers, &self.fleet.workers] {
            all.extend(list.iter().filter_map(|v| place(v, "name", text(v, "cwd"))));
        }
        all.extend(self.fleet.schedules.iter().filter_map(|s| place(s, "name", text(&s["what"], "cwd"))));
        let mut out: Vec<Value> = all
            .iter()
            .map(|(host, c)| (host, home_of(c).trim_end_matches('/').to_owned()))
            .filter(|(host, c)| !c.is_empty() && seen.insert((*host, c.clone()))
                // Whether a folder is still there is known only for this computer's.
                && (host.is_some() || std::path::Path::new(c).is_dir()))
            .map(|(host, c)| json!({ "name": folder(&c), "cwd": c, "host": host }))
            .collect();
        out.sort_by_key(|p| (text(p, "host"), text(p, "name")));
        out
    }
}

/// What a task's events say it was at each time from `from` on, in ms, up to `now`: working,
/// waiting for the person, checking, and how it ended.
pub fn spans(events: &[Value], from: i64, now: i64) -> Vec<Value> {
    let mut out: Vec<(&str, i64, i64)> = Vec::new();
    let mut current: Option<(&str, i64)> = None;
    for e in events {
        let at = ms(e["at"].as_str());
        let next = match e["kind"].as_str().unwrap_or("") {
            "started" | "approval_answered" => Some("working"),
            "approval_needed" => Some("wait"),
            "checking" => Some("checking"),
            // A failed check goes back to the worker; a passed one ends the task.
            "check" => Some("working"),
            "turn_ended" => {
                if let Some((state, since)) = current.take() {
                    out.push((state, since, at));
                }
                let end = match e["data"]["outcome"].as_str() {
                    Some("done") => "ready",
                    Some("cancelled") => "stopped",
                    _ => "fail",
                };
                out.push((end, at, at));
                continue;
            }
            _ => continue,
        };
        if let Some(next) = next
            && current.is_none_or(|(state, _)| state != next)
        {
            if let Some((state, since)) = current {
                out.push((state, since, at));
            }
            current = Some((next, at));
        }
    }
    if let Some((state, since)) = current {
        out.push((state, since, now));
    }
    out.into_iter()
        .filter(|(_, _, to)| *to >= from)
        .map(|(state, since, to)| json!({ "state": state, "from": since.max(from), "to": to }))
        .collect()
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
                call("schedule", json!({ "op": "list", "runs": 10 })),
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
    let minutes = zone["zone"].as_i64().and_then(|m| i32::try_from(m * 60).ok()).unwrap_or(0);
    Ok(There {
        fleet: Fleet {
            workers: named(&status, &["name", "supervisor", "current_task"]),
            tasks: named(&tasks, &["id", "worker", "supervisor"]),
            approvals: named(&approvals, &["request_id", "worker", "task"]),
            models: HashMap::new(),
            asks_open: 0,
            unreachable: Vec::new(),
            schedules,
            // Its own view of the person's other computers is not repeated here.
            peers: named(&peers, &["name"]),
            scripts: named(&scripts["runs"], &["id", "caller"]),
        },
        handled: handled
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| Some(format!("{}@{label}", h.as_str()?)))
            .collect(),
        zone: UtcOffset::from_whole_seconds(minutes).unwrap_or(UtcOffset::UTC),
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
    let mut zones = HashMap::from([(String::new(), zone)]);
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
                fleet.scripts.extend(t.fleet.scripts);
                handled.extend(t.handled);
                zones.insert(label, t.zone);
            }
            Err(why) => fleet.unreachable.push((label, why)),
        }
    }
    if any {
        // Their answers come in any order; the page keeps one.
        for list in [&mut fleet.workers, &mut fleet.schedules, &mut fleet.peers] {
            list.sort_by_key(|v| host_of(&text(v, "name")).unwrap_or("").to_owned());
        }
        fleet.approvals.sort_by_key(|a| text(a, "request_id"));
        fleet.tasks.sort_by_key(|t| ms(t["created_at"].as_str()));
        fleet.scripts.sort_by_key(|s| std::cmp::Reverse(ms(s["created_at"].as_str())));
    }
    Ok(Read { fleet, hosts, handled, zones })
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
    pub fn board(&self, act: &Activity, host: &str, zone: UtcOffset) -> Value {
        Desk {
            fleet: &self.fleet,
            act,
            hosts: &self.hosts,
            handled: &self.handled,
            host,
            zones: &self.zones,
            now: OffsetDateTime::now_utc().to_offset(zone),
        }
        .json()
    }

    /// The daemon to read `task` from, its id there, and its worker as the board names it.
    pub fn at(&self, client: &Client, task: &str, worker: &str) -> (Client, String, String) {
        match task.rsplit_once('@') {
            Some((id, label)) if self.zones.contains_key(label) => {
                (client.on(label), id.to_owned(), worker.to_owned())
            }
            _ => (client.clone(), task.to_owned(), worker.to_owned()),
        }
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
            asks_open: 0,
            unreachable: Vec::new(),
            schedules: list("schedules"),
            peers: list("peers"),
            scripts: Vec::new(),
        }
    }

    fn board(v: Value, handled: &[&str]) -> Value {
        let f = fleet(v);
        Desk {
            fleet: &f,
            act: &Activity::default(),
            hosts: &json!({ "hosts": [] }),
            handled: &handled.iter().map(|s| (*s).to_owned()).collect(),
            zones: &HashMap::new(),
            host: "mac",
            now: OffsetDateTime::from_unix_timestamp(1_798_500_000).expect("time"),
        }
        .json()
    }

    fn task(id: &str, by: &str, state: &str) -> Value {
        json!({ "id": id, "worker": "claude.x", "supervisor": by, "state": state,
                "prompt": "Do it", "result": "It works.",
                "created_at": "2026-12-29T01:00:00Z", "updated_at": "2026-12-29T02:00:00Z" })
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

    #[test]
    fn the_last_hour_says_when_it_worked_and_waited() {
        let e = |min: u32, kind: &str, data: Value| {
            json!({ "kind": kind, "at": format!("2026-12-29T10:{min:02}:00Z"), "data": data })
        };
        let events = [
            e(1, "dispatched", json!({})),
            e(2, "started", json!({})),
            e(3, "tool", json!({})),
            e(10, "approval_needed", json!({})),
            e(14, "approval_answered", json!({ "allow": true })),
            e(20, "checking", json!({})),
            e(21, "check", json!({ "passed": true })),
            e(21, "turn_ended", json!({ "outcome": "done" })),
        ];
        let at = |min: i64| ms(Some("2026-12-29T10:00:00Z")) + min * 60_000;
        let got: Vec<(String, i64, i64)> = spans(&events, at(5), at(30))
            .iter()
            .map(|s| {
                let m = |k: &str| (s[k].as_i64().expect("ms") - at(0)) / 60_000;
                (text(s, "state"), m("from"), m("to"))
            })
            .collect();
        let want = [("working", 5, 10), ("wait", 10, 14), ("working", 14, 20), ("checking", 20, 21), ("working", 21, 21), ("ready", 21, 21)];
        assert_eq!(got, want.map(|(s, a, b)| (s.to_owned(), a, b)));
        // Still going: up to now.
        assert_eq!(spans(&events[..3], at(5), at(30))[0]["to"], json!(at(30)));
    }

    fn run(id: u32, outcome: &str) -> Value {
        json!({ "id": id, "outcome": outcome, "task": format!("t{id}"), "result": "Not logged in",
                "due_at": "2026-12-29T07:49:00Z" })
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
