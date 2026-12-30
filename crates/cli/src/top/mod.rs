//! `fleetos console`: the workers as a tree of who supervises whom, each row saying whether it is
//! working, stuck, or needs you, and the keys to act on it. Enter joins a terminal worker's
//! real screen (`fleetos attach`); Ctrl-] there comes back here.
//!
//! It redraws when fleetosd says something happened: it waits on the `events` feed, which
//! answers as soon as an event is recorded, and reads the workers again then. Paired hosts
//! have no feed here, so their workers are read again on each local change and on `r`. A clock
//! redraws the ages once a second without asking fleetosd anything.

pub(crate) mod console;
pub(crate) mod view;

use std::collections::{HashMap, VecDeque};
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use fleetos_daemon::{Client, Paths};
use ratatui::crossterm::terminal;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use tokio::sync::mpsc;

use crate::attach::{self, Keys};
use console::{Form, Input, Tab};
use view::{Activity, Fleet, Row};

pub use view::{age, tokens};

/// The event kinds that change what top shows.
pub(crate) const KINDS: [&str; 18] = [
    "spawned",
    "ready",
    "dispatched",
    "started",
    "tool",
    "approval_needed",
    "approval_answered",
    "approval_auto",
    "stalled",
    "checking",
    "check",
    "turn_ended",
    "finished",
    "exited",
    "killed",
    "cancel_requested",
    "steered",
    "note",
];

/// How long one wait on the events feed lasts before it is asked again.
const FEED_WAIT_S: u64 = 30;

const ONCE_WIDTH: usize = 100;

fn now() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// This machine's name, without the `.local` macOS adds.
pub(crate) fn hostname() -> String {
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    name.strip_suffix(".local")
        .map(str::to_owned)
        .unwrap_or(name)
}

fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        _ => Vec::new(),
    }
}

/// Read the workers, their tasks and open approvals, here and on each paired host.
pub(crate) async fn read(client: &Client) -> Result<Fleet, String> {
    read_tasks(client, 50).await
}

/// [`read`] with the last `limit` tasks.
pub(crate) async fn read_tasks(client: &Client, limit: u32) -> Result<Fleet, String> {
    let mut fleet = Fleet {
        workers: list(
            client
                .call("status", json!({}))
                .await
                .map_err(|e| e.to_string())?,
        ),
        tasks: list(
            client
                .call("tasks", json!({ "limit": limit }))
                .await
                .map_err(|e| e.to_string())?,
        ),
        approvals: list(
            client
                .call("approvals", json!({}))
                .await
                .map_err(|e| e.to_string())?,
        ),
        models: HashMap::new(),
        asks_open: 0,
        unreachable: Vec::new(),
        schedules: list(
            client
                .call(
                    "schedule",
                    json!({ "as": "human", "op": "list", "runs": crate::board::RUNS_READ }),
                )
                .await
                .unwrap_or(Value::Null),
        ),
        peers: Vec::new(),
        held: Vec::new(),
        scripts: Vec::new(),
    };
    fleet.peers = list(client.call("peers", json!({})).await.unwrap_or(Value::Null));
    // An older fleetosd has none, and tells an agent none.
    fleet.held = list(client.call("held", json!({ "as": "human" })).await.unwrap_or(Value::Null));
    let scripts = client.call("scripts", json!({ "limit": 30 })).await.unwrap_or(Value::Null);
    fleet.scripts = scripts["runs"].as_array().cloned().unwrap_or_default();
    for p in &fleet.peers {
        if let (Some(name), Some(model)) = (p["name"].as_str(), p["model"].as_str()) {
            fleet.models.insert(name.to_owned(), model.to_owned());
        }
    }
    fleet.asks_open = list(client.call("asks", json!({})).await.unwrap_or(Value::Null)).len();
    let hosts = client.call("hosts", json!({})).await.unwrap_or(Value::Null);
    for host in hosts["hosts"].as_array().into_iter().flatten() {
        let Some(label) = host["label"].as_str() else {
            continue;
        };
        if host["connected"] != Value::Bool(true) {
            fleet.unreachable.push((label.to_owned(), "offline".into()));
            continue;
        }
        // A computer that joined with `fleetos login` is read as its person (board.rs).
        if host["link"] == json!("computer") {
            continue;
        }
        match client.call("status", json!({ "host": label })).await {
            Ok(v) => fleet.workers.extend(list(v)),
            // A host that keeps its workers to itself has nothing to show here.
            Err(e) if e.to_string().contains("control") => {}
            Err(e) => fleet.unreachable.push((label.to_owned(), e.to_string())),
        }
        if let Ok(v) = client.call("tasks", json!({ "host": label })).await {
            fleet.tasks.extend(list(v));
        }
    }
    Ok(fleet)
}

/// What the console says when a live peer is picked: it is no worker to act on.
fn peer_note(name: &str) -> String {
    format!("{name} is an agent session FleetOS did not start: no actions here; an agent reaches it with fleetos_ask")
}

/// Run top, or with `once` print one frame without color and exit. `focus` keeps one
/// supervisor's workers: its name, one of its workers, or their project.
pub fn run(once: bool, focus: Option<String>) -> ExitCode {
    if !once && !std::io::stdout().is_terminal() {
        return crate::fail(
            "top needs a terminal; for a feed use `fleetos events` (--follow), \
             for one frame `fleetos console --once`",
        );
    }
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return crate::fail(e),
    };
    // Read before the runtime starts its threads: the offset cannot be read safely after.
    let zone = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return crate::fail(e),
    };
    if once {
        rt.block_on(print_once(paths, focus))
    } else {
        // The console is where a person starts: it starts fleetosd rather than show that it
        // is not running (DESIGN.md 16.33). One that cannot start shows why, as before.
        if let Err(e) = rt.block_on(crate::start_daemon(&paths)) {
            eprintln!("fleetos: could not start fleetosd: {e}");
        }
        rt.block_on(live(paths, focus, zone))
    }
}

async fn print_once(paths: Paths, focus: Option<String>) -> ExitCode {
    let client = Client::new(paths);
    let width = std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(ONCE_WIDTH);
    let host = hostname();
    let fleet = match read(&client).await {
        Ok(f) => f,
        Err(e) => {
            println!(
                "{}",
                view::fit(&format!("FleetOS · {host} · no daemon: {e}"), width)
            );
            println!("{}", view::fit(view::KEYS, width));
            return ExitCode::FAILURE;
        }
    };
    let mut act = Activity::default();
    let events = client
        .call("events", json!({ "kinds": KINDS, "timeout_s": 0 }))
        .await
        .unwrap_or(Value::Null);
    for e in events["events"].as_array().into_iter().flatten() {
        act.add(e);
    }
    let rows = view::rows(&fleet, &act, now(), focus.as_deref());
    if let Some(f) = &focus
        && rows.is_empty()
    {
        return crate::fail(format!("no supervisor, worker or project named {f}"));
    }
    println!("{}", view::fit(&view::header(&host, &rows, &fleet), width));
    println!();
    for line in view::lines(&rows, None, width, false) {
        println!("{line}");
    }
    println!();
    println!("{}", view::fit(view::KEYS, width));
    ExitCode::SUCCESS
}

/// What wakes the screen.
enum Wake {
    Changed,
    Key(Vec<u8>),
    Tick,
    /// fleetosd's list of one kind's models, for the new-worker form.
    Models(String, Result<serde_json::Value, String>),
}

/// The terminal in top's mode: raw, on the alternate screen, cursor hidden.
struct Screen {
    on: bool,
}

impl Screen {
    fn enter() -> Screen {
        let _ = terminal::enable_raw_mode();
        print!("\x1b[?1049h\x1b[?25l");
        let _ = std::io::stdout().flush();
        Screen { on: true }
    }

    fn leave(&mut self) {
        if self.on {
            print!("\x1b[0m\x1b[?25h\x1b[?1049l");
            let _ = std::io::stdout().flush();
            let _ = terminal::disable_raw_mode();
            self.on = false;
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Wait on fleetosd's events feed and pass on what it records. While fleetosd cannot be
/// reached, try again every two seconds.
fn follow(
    paths: Paths,
    since: Option<i64>,
    kinds: Vec<&'static str>,
    wake: mpsc::UnboundedSender<Wake>,
    events: mpsc::UnboundedSender<Vec<Value>>,
) {
    tokio::spawn(async move {
        let client = Client::new(paths);
        let mut cursor = since;
        loop {
            let params = json!({ "since": cursor, "kinds": kinds, "timeout_s": FEED_WAIT_S });
            match client.call("events", params).await {
                Ok(v) => {
                    cursor = v["cursor"].as_i64().or(cursor);
                    let got = list(v["events"].clone());
                    if !got.is_empty() {
                        let _ = events.send(got);
                        if wake.send(Wake::Changed).is_err() {
                            return;
                        }
                    }
                }
                Err(_) => {
                    if wake.send(Wake::Changed).is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    });
}

/// The keys' effect on the selected worker, said on the message line.
async fn act_on(client: &Client, key: char, w: &view::WorkerRow) -> String {
    match key {
        'a' | 'd' => {
            let Some(request) = &w.approval else {
                return "nothing waits on you there".into();
            };
            let allow = key == 'a';
            let done = client
                .call(
                    "approve",
                    json!({ "as": "human", "request_id": request, "allow": allow }),
                )
                .await;
            match done {
                Ok(_) => format!("{}: {}", if allow { "allowed" } else { "denied" }, w.note),
                Err(e) => format!("could not answer: {e}"),
            }
        }
        'c' => {
            let Some(task) = &w.task else {
                return "no task running there".into();
            };
            match client
                .call("cancel", json!({ "as": "human", "task": task }))
                .await
            {
                Ok(_) => format!("cancelling \"{}\"", w.title),
                Err(e) => format!("could not cancel: {e}"),
            }
        }
        _ => String::new(),
    }
}

/// A key on the Schedules tab, for the schedule `s`: a approves, d removes (a proposed one
/// is rejected), o turns it off or on, x starts a run now.
async fn act_on_schedule(client: &Client, key: char, s: &Value) -> String {
    let name = s["name"].as_str().unwrap_or("");
    let state = s["state"].as_str().unwrap_or("");
    let (op, said) = match (key, state) {
        ('a', "proposed") => (
            "approve",
            format!("approved {name}: it runs on its timetable"),
        ),
        ('a', _) => return format!("{name} is not waiting on you"),
        ('d', "proposed") => ("remove", format!("rejected {name}: removed")),
        ('d', _) => (
            "remove",
            format!("removed {name}; its runs stay in the history"),
        ),
        ('o' | 'x', "proposed") => return format!("{name} is proposed: a approves it first"),
        ('o', "on") => ("off", format!("{name} is off: it runs only when turned on")),
        ('o', _) => ("on", format!("{name} is on")),
        ('x', _) => ("run", format!("started a run of {name} now")),
        _ => return String::new(),
    };
    match client
        .call("schedule", json!({ "as": "human", "op": op, "name": name }))
        .await
    {
        Ok(_) => said,
        Err(e) => format!("could not {op} {name}: {e}"),
    }
}

/// Keep `selected` on a row that is still there, else the first.
fn keep(selected: &mut Option<String>, names: &[String]) {
    if selected.as_ref().is_none_or(|s| !names.contains(s)) {
        *selected = names.first().cloned();
    }
}

/// How many events the Events tab keeps.
const FEED_KEPT: usize = 500;

/// An event's time as `HH:MM:SS` in `zone`.
fn clock(e: &Value, zone: UtcOffset) -> String {
    e["at"]
        .as_str()
        .and_then(|a| OffsetDateTime::parse(a, &Rfc3339).ok())
        .map(|t| {
            let t = t.to_offset(zone);
            format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
        })
        .unwrap_or_else(|| "--:--:--".into())
}

/// Read what the Hosts and Stats tabs show, when one of them is open.
async fn load(client: &Client, tab: Tab, hosts: &mut Value, stats: &mut Value) {
    match tab {
        Tab::Hosts => *hosts = client.call("hosts", json!({})).await.unwrap_or(Value::Null),
        Tab::Stats => *stats = client.call("stats", json!({})).await.unwrap_or(Value::Null),
        _ => {}
    }
}

async fn live(paths: Paths, focus: Option<String>, zone: UtcOffset) -> ExitCode {
    let client = Client::new(paths.clone());
    let host = hostname();
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    // What top needs to draw the tree, and what the Events tab shows.
    let mut kinds: Vec<&str> = KINDS.to_vec();
    kinds.extend(crate::events::KINDS.iter().filter(|k| !KINDS.contains(k)));
    let mut act = Activity::default();
    let mut feed: VecDeque<Value> = VecDeque::new();
    // The latest events, then everything after them.
    let first = client
        .call("events", json!({ "kinds": kinds, "timeout_s": 0 }))
        .await
        .unwrap_or(Value::Null);
    for e in first["events"].as_array().into_iter().flatten() {
        act.add(e);
        if !crate::events::quiet(e) {
            feed.push_back(e.clone());
        }
    }
    let (wake_tx, mut wake) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    follow(
        paths.clone(),
        first["cursor"].as_i64(),
        kinds,
        wake_tx.clone(),
        ev_tx,
    );
    let tick = wake_tx.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            every.tick().await;
            if tick.send(Wake::Tick).is_err() {
                return;
            }
        }
    });

    let mut screen = Screen::enter();
    let (mut keys, mut keys_rx) = Keys::start();
    let mut fleet = read(&client).await;
    let mut tab = Tab::Workers;
    let mut form: Option<Form> = None;
    // A task's work, open full screen over the tab (DESIGN.md 16.31), and how far it is scrolled.
    let mut work: Option<(String, crate::work::Work)> = None;
    let mut work_scroll = 0usize;
    let mut sel_worker: Option<String> = None;
    let mut sel_schedule: Option<String> = None;
    let mut sel_approval: Option<String> = None;
    let mut sel_script: Option<String> = None;
    // A script run open full screen (DESIGN.md 16.34), and how far it is scrolled.
    let mut script_open: Option<Value> = None;
    let mut script_scroll = 0usize;
    // A destructive key pressed once, on what: pressing it again does it.
    let mut confirm: Option<(char, String)> = None;
    // How many events back from the newest the Events tab is scrolled.
    let mut scroll = 0usize;
    let mut hosts = Value::Null;
    let mut stats = Value::Null;
    let mut message = String::new();
    let mut drawn = String::new();
    let empty = Fleet::default();
    loop {
        let all = match &fleet {
            Ok(f) => view::rows(f, &act, now(), focus.as_deref()),
            Err(_) => Vec::new(),
        };
        let rows = console::worker_rows(all.clone());
        let workers: Vec<view::WorkerRow> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Worker(w) => Some(w.clone()),
                Row::Root(..) => None,
            })
            .collect();
        let f = fleet.as_ref().unwrap_or(&empty);
        let schedules = f.schedules.clone();
        let tasks = f.tasks.clone();
        let approvals = f.approvals.clone();
        let scripts = f.scripts.clone();
        let names = |v: &[Value], key: &str| -> Vec<String> {
            v.iter()
                .filter_map(|x| x[key].as_str().map(str::to_owned))
                .collect()
        };
        let worker_names: Vec<String> = workers.iter().map(|w| w.name.clone()).collect();
        let schedule_names = names(&schedules, "name");
        let request_ids = names(&approvals, "request_id");
        let script_ids = names(&scripts, "run");
        keep(&mut sel_worker, &worker_names);
        keep(&mut sel_schedule, &schedule_names);
        keep(&mut sel_approval, &request_ids);
        keep(&mut sel_script, &script_ids);

        let (cols, height) = terminal::size().unwrap_or((100, 30));
        let width = usize::from(cols);
        // Header, tab bar, a blank line, then message and two lines of keys below.
        let room = usize::from(height).saturating_sub(7);
        let mut frame = Vec::new();
        match &fleet {
            Ok(f) => frame.push(view::fit(&view::header(&host, &all, f), width)),
            Err(e) => frame.push(view::fit(
                &format!("FleetOS · {host} · no daemon: {e}"),
                width,
            )),
        }
        frame.push(console::tab_bar(tab, fleet.as_ref().ok()));
        frame.push(String::new());
        let body: Vec<String> = match (&form, tab) {
            (Some(form), _) => form.lines(width),
            (None, _) if script_open.is_some() => {
                let lines = script_open.as_ref().map(|r| console::script_view(r, width)).unwrap_or_default();
                script_scroll = script_scroll.min(lines.len().saturating_sub(room));
                lines.into_iter().skip(script_scroll).collect()
            }
            (None, _) if work.is_some() => {
                let lines = work.as_ref().map(|(_, w)| w.lines(width)).unwrap_or_default();
                work_scroll = work_scroll.min(lines.len().saturating_sub(room));
                lines.into_iter().skip(work_scroll).collect()
            }
            (None, Tab::Workers) => {
                let lines = view::lines(&rows, sel_worker.as_deref(), width, true);
                if lines.is_empty() && fleet.is_ok() {
                    vec!["no workers: n starts one".into()]
                } else {
                    lines
                }
            }
            (None, Tab::Schedules) => console::schedule_lines(
                f,
                sel_schedule.as_deref(),
                OffsetDateTime::now_utc().to_offset(zone),
                width,
            ),
            (None, Tab::Approvals) => console::approval_lines(f, sel_approval.as_deref(), width),
            (None, Tab::Events) => {
                let end = feed.len().saturating_sub(scroll);
                let start = end.saturating_sub(room);
                feed.range(start..end)
                    .map(|e| console::event_line(e, &clock(e, zone), width))
                    .collect()
            }
            (None, Tab::Hosts) => console::host_lines(&hosts, width),
            (None, Tab::Scripts) => console::script_lines(f, sel_script.as_deref(), zone, width),
            (None, Tab::Stats) if stats.is_null() => vec!["no stats from fleetosd".into()],
            (None, Tab::Stats) => crate::stats::text(&stats)
                .lines()
                .map(|l| view::fit(l, width))
                .collect(),
        };
        // Keep the selected line in view.
        let at = body
            .iter()
            .position(|l| l.starts_with("\x1b[7m"))
            .unwrap_or(0);
        let skip = (at + 2).saturating_sub(room);
        frame.extend(body.into_iter().skip(skip).take(room));
        let pad = usize::from(height).saturating_sub(frame.len() + 3);
        frame.extend(std::iter::repeat_n(String::new(), pad));
        frame.push(view::fit(&message, width));
        let (tab_keys, all_keys) = if form.is_some() {
            ("", "")
        } else if script_open.is_some() {
            ("esc back · ↑↓ scroll · c cancel", "it follows the script as it goes")
        } else if work.is_some() {
            ("esc back · ↑↓ scroll · A attach", "it follows the task as it goes")
        } else {
            (
                tab.keys(),
                "1-7 or Tab: tabs · ↑↓ select · r reload · q quit",
            )
        };
        for keys in [tab_keys, all_keys] {
            frame.push(format!("\x1b[2m{}\x1b[0m", view::fit(keys, width)));
        }
        let text = frame.join("\x1b[K\r\n");
        if text != drawn {
            print!("\x1b[H{text}\x1b[K\x1b[J");
            let _ = std::io::stdout().flush();
            drawn = text;
        }

        let woke = tokio::select! {
            Some(w) = wake.recv() => w,
            Some(k) = keys_rx.recv() => Wake::Key(k),
        };
        match woke {
            Wake::Tick => {}
            Wake::Models(kind, answer) => {
                if let Some(open) = &mut form {
                    open.fill_models(&kind, answer);
                }
            }
            Wake::Changed => {
                while let Ok(batch) = ev_rx.try_recv() {
                    for e in batch {
                        act.add(&e);
                        if crate::events::quiet(&e) {
                            continue;
                        }
                        feed.push_back(e);
                        if scroll > 0 {
                            scroll += 1;
                        }
                    }
                }
                while feed.len() > FEED_KEPT {
                    feed.pop_front();
                }
                fleet = read(&client).await;
                if let Some(run) = script_open.as_ref().and_then(|r| r["run"].as_str()).map(str::to_owned)
                    && let Ok(v) = client.call("scripts", json!({ "run": run })).await
                {
                    script_open = Some(v);
                }
                if let Some((task, _)) = &work
                    && let Ok((row, events)) = crate::work::load(&client, task).await
                {
                    let task = task.clone();
                    work = Some((task, crate::work::Work::from(&row, &events, zone)));
                }
            }
            Wake::Key(bytes) => {
                // Set by A: joined once the keys are read, after the borrows of this frame.
                let mut attach_now: Option<String> = None;
                for input in console::inputs(&bytes) {
                    if let Some(open) = &mut form {
                        match open.key(&input) {
                            Some(false) => {
                                form = None;
                                message = "cancelled".into();
                            }
                            Some(true) => {
                                let (method, params) = open.call();
                                match client.call(method, params).await {
                                    Ok(v) => {
                                        message = open.done(&v);
                                        form = None;
                                        fleet = read(&client).await;
                                    }
                                    Err(e) => open.error = Some(e.to_string()),
                                }
                            }
                            None => {}
                        }
                        continue;
                    }
                    message.clear();
                    if let Some(run) = &script_open {
                        let id = run["run"].as_str().unwrap_or("").to_owned();
                        let pending = confirm.take();
                        match input {
                            Input::Esc | Input::Char('q') | Input::Enter => script_open = None,
                            Input::Interrupt => return ExitCode::SUCCESS,
                            Input::Up | Input::Char('k') => script_scroll = script_scroll.saturating_sub(1),
                            Input::Down | Input::Char('j') => script_scroll += 1,
                            Input::Char('c') if run["state"] != "running" => {
                                message = "it has ended".into();
                            }
                            Input::Char('c') if pending == Some(('c', id.clone())) => {
                                message = cancel_script(&client, &id).await;
                            }
                            Input::Char('c') => {
                                message = "press c again to cancel the script; its workers keep running".into();
                                confirm = Some(('c', id));
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if let Some((_, w)) = &work {
                        match input {
                            Input::Esc | Input::Char('q') | Input::Enter => work = None,
                            Input::Interrupt => return ExitCode::SUCCESS,
                            Input::Up | Input::Char('k') => work_scroll = work_scroll.saturating_sub(1),
                            Input::Down | Input::Char('j') => work_scroll += 1,
                            Input::Char('A') => {
                                let name = w.worker.clone();
                                attach_now = Some(name);
                            }
                            _ => {}
                        }
                        continue;
                    }
                    let pending = confirm.take();
                    match input {
                        Input::Interrupt | Input::Char('q') => return ExitCode::SUCCESS,
                        Input::Tab | Input::Right | Input::BackTab | Input::Left => {
                            let by = if matches!(input, Input::Tab | Input::Right) {
                                1
                            } else {
                                -1
                            };
                            tab = tab.step(by);
                            load(&client, tab, &mut hosts, &mut stats).await;
                        }
                        Input::Char(c @ '1'..='7') => {
                            if let Some(t) = Tab::by_digit(c) {
                                tab = t;
                                load(&client, tab, &mut hosts, &mut stats).await;
                            }
                        }
                        Input::Up | Input::Down | Input::Char('j' | 'k') => {
                            let by = if matches!(input, Input::Up | Input::Char('k')) {
                                -1
                            } else {
                                1
                            };
                            match tab {
                                Tab::Workers => {
                                    sel_worker =
                                        console::moved(&worker_names, sel_worker.as_deref(), by);
                                }
                                Tab::Schedules => {
                                    sel_schedule = console::moved(
                                        &schedule_names,
                                        sel_schedule.as_deref(),
                                        by,
                                    );
                                }
                                Tab::Approvals => {
                                    sel_approval =
                                        console::moved(&request_ids, sel_approval.as_deref(), by);
                                }
                                Tab::Scripts => {
                                    sel_script = console::moved(&script_ids, sel_script.as_deref(), by);
                                }
                                Tab::Events if by < 0 => scroll = (scroll + 1).min(feed.len()),
                                Tab::Events => scroll = scroll.saturating_sub(1),
                                Tab::Hosts | Tab::Stats => {}
                            }
                        }
                        Input::Char('r') => {
                            fleet = read(&client).await;
                            load(&client, tab, &mut hosts, &mut stats).await;
                        }
                        Input::Char('G') if tab == Tab::Events => scroll = 0,
                        Input::Enter if tab == Tab::Workers => {
                            let Some(name) = sel_worker.clone() else { continue };
                            match last_task(&tasks, &workers, &name) {
                                Some(task) => {
                                    message = open_work(&client, &task, zone, &mut work).await;
                                    work_scroll = 0;
                                }
                                None => message = format!("{name} has had no task: t gives one"),
                            }
                        }
                        Input::Enter if tab == Tab::Schedules => {
                            let run = schedules
                                .iter()
                                .find(|s| s["name"].as_str() == sel_schedule.as_deref())
                                .and_then(|s| s["runs"].as_array().and_then(|r| r.first()).cloned());
                            match run.as_ref().and_then(|r| r["task"].as_str()) {
                                Some(task) => {
                                    message = open_work(&client, task, zone, &mut work).await;
                                    work_scroll = 0;
                                }
                                None if run.is_some() => {
                                    message = "its last run ran a command: what it printed is below".into()
                                }
                                None => message = "no runs yet: x runs it now".into(),
                            }
                        }
                        Input::Enter if tab == Tab::Scripts => {
                            let Some(run) = sel_script.clone() else { continue };
                            match client.call("scripts", json!({ "run": run })).await {
                                Ok(v) => {
                                    script_open = Some(v);
                                    script_scroll = 0;
                                }
                                Err(e) => message = format!("could not read script {run}: {e}"),
                            }
                        }
                        Input::Char('A') if tab == Tab::Workers => {
                            let Some(name) = sel_worker.clone() else { continue };
                            attach_now = Some(name);
                        }
                        Input::Char(c) => match tab {
                            Tab::Workers => {
                                let current = workers
                                    .iter()
                                    .find(|w| Some(&w.name) == sel_worker.as_ref())
                                    .cloned();
                                match (c, current) {
                                    ('n', _) => form = Some(Form::spawn(&cwd)),
                                    (_, None) => message = "no worker here: n starts one".into(),
                                    (_, Some(w)) if w.standing == view::Standing::Peer => {
                                        message = peer_note(&w.name)
                                    }
                                    ('t', Some(w)) => form = Some(Form::dispatch(&w.name)),
                                    ('s', Some(w)) => match &w.task {
                                        Some(task) => form = Some(Form::steer(&w.name, task)),
                                        None => message = "no task running there".into(),
                                    },
                                    ('D', Some(w)) => match &w.approval {
                                        Some(r) => form = Some(Form::deny(r, &w.note)),
                                        None => message = "nothing waits on you there".into(),
                                    },
                                    ('K', Some(w)) if pending == Some(('K', w.name.clone())) => {
                                        message = match client
                                            .call(
                                                "kill",
                                                json!({ "as": "human", "worker": w.name }),
                                            )
                                            .await
                                        {
                                            Ok(_) => format!("killed {}", w.name),
                                            Err(e) => format!("could not kill {}: {e}", w.name),
                                        };
                                        fleet = read(&client).await;
                                    }
                                    ('K', Some(w)) => {
                                        let task = if w.task.is_some() {
                                            ": its task ends unfinished"
                                        } else {
                                            ""
                                        };
                                        message = format!("press K again to kill {}{task}", w.name);
                                        confirm = Some(('K', w.name));
                                    }
                                    (c, Some(w)) => {
                                        message = act_on(&client, c, &w).await;
                                        fleet = read(&client).await;
                                    }
                                }
                            }
                            Tab::Schedules => {
                                let current = schedules
                                    .iter()
                                    .find(|s| s["name"].as_str() == sel_schedule.as_deref())
                                    .cloned();
                                match (c, current) {
                                    ('n', _) => form = Some(Form::schedule(&cwd)),
                                    (_, None) => message = "no schedules: n adds one".into(),
                                    ('d', Some(s))
                                        if s["state"] != "proposed"
                                            && pending
                                                != Some((
                                                    'd',
                                                    s["name"].as_str().unwrap_or("").into(),
                                                )) =>
                                    {
                                        let name = s["name"].as_str().unwrap_or("").to_owned();
                                        message = format!("press d again to remove {name}");
                                        confirm = Some(('d', name));
                                    }
                                    (c, Some(s)) => {
                                        message = act_on_schedule(&client, c, &s).await;
                                        fleet = read(&client).await;
                                    }
                                }
                            }
                            Tab::Approvals => {
                                let current = approvals
                                    .iter()
                                    .find(|a| a["request_id"].as_str() == sel_approval.as_deref())
                                    .cloned();
                                let Some(a) = current else { continue };
                                let request = a["request_id"].as_str().unwrap_or("").to_owned();
                                let what = format!(
                                    "{} {}",
                                    a["worker"].as_str().unwrap_or("?"),
                                    a["tool"].as_str().unwrap_or("?")
                                );
                                match c {
                                    'a' | 'd' | 'A' => {
                                        let allow = c != 'd';
                                        // A: this call and the rest of this task's calls of
                                        // the same tool (DESIGN.md 16.33).
                                        let for_task = c == 'A';
                                        message = match client
                                            .call(
                                                "approve",
                                                json!({ "as": "human", "request_id": request, "allow": allow, "for_task": for_task }),
                                            )
                                            .await
                                        {
                                            Ok(_) if for_task => format!(
                                                "allowed {what} for the rest of this task"
                                            ),
                                            Ok(_) => format!(
                                                "{} {what}",
                                                if allow { "allowed" } else { "denied" }
                                            ),
                                            Err(e) => format!("could not answer: {e}"),
                                        };
                                        fleet = read(&client).await;
                                    }
                                    'D' => form = Some(Form::deny(&request, &what)),
                                    _ => {}
                                }
                            }
                            Tab::Scripts => {
                                let current = scripts
                                    .iter()
                                    .find(|r| r["run"].as_str() == sel_script.as_deref())
                                    .cloned();
                                let Some(r) = current else { continue };
                                let id = r["run"].as_str().unwrap_or("").to_owned();
                                match c {
                                    'c' if r["state"] != "running" => message = "it has ended".into(),
                                    'c' if pending == Some(('c', id.clone())) => {
                                        message = cancel_script(&client, &id).await;
                                        fleet = read(&client).await;
                                    }
                                    'c' => {
                                        message = "press c again to cancel the script; its workers keep running".into();
                                        confirm = Some(('c', id));
                                    }
                                    _ => {}
                                }
                            }
                            Tab::Events | Tab::Hosts | Tab::Stats => {}
                        },
                        _ => {}
                    }
                }
                // A new-worker form whose kind changed asks for that kind's models; the answer
                // comes back as a wake, so the screen never waits on the CLI's list.
                if let Some(kind) = form.as_mut().and_then(Form::wants_models) {
                    let (client, tx) = (client.clone(), wake_tx.clone());
                    tokio::spawn(async move {
                        let answer = client
                            .call("models", json!({ "kind": kind }))
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(Wake::Models(kind, answer));
                    });
                }
                if let Some(name) = attach_now {
                    if let Some(why) = cannot_attach(&workers, &name) {
                        message = why;
                        continue;
                    }
                    keys.stop();
                    screen.leave();
                    let ended = attach::attach(&paths, &name).await;
                    screen = Screen::enter();
                    (keys, keys_rx) = Keys::start();
                    drawn.clear();
                    message = match ended {
                        Ok(attach::Ended::Detached) => {
                            format!("detached from {name}; it keeps running")
                        }
                        Ok(attach::Ended::WorkerGone) => format!("{name} ended"),
                        Err(e) => format!("attach {name}: {e}"),
                    };
                    fleet = read(&client).await;
                }
            }
        }
    }
}

/// Cancel script `run` as the person; what to say about it.
async fn cancel_script(client: &Client, run: &str) -> String {
    match client.call("cancel", json!({ "as": "human", "task": run })).await {
        Ok(_) => format!("cancelled script {run}"),
        Err(e) => format!("could not cancel script {run}: {e}"),
    }
}

/// The task to show for worker `name`: the one it runs, else its latest.
fn last_task(tasks: &[Value], workers: &[view::WorkerRow], name: &str) -> Option<String> {
    workers
        .iter()
        .find(|w| w.name == name)
        .and_then(|w| w.task.clone())
        .or_else(|| latest_task(tasks, name))
}

/// Worker `name`'s latest task in `tasks`, as `tasks` gives them.
pub(crate) fn latest_task(tasks: &[Value], name: &str) -> Option<String> {
    tasks
        .iter()
        .filter(|t| t["worker"].as_str() == Some(name))
        .max_by(|a, b| {
            let at = |t: &Value| t["created_at"].as_str().unwrap_or("").to_owned();
            at(a).cmp(&at(b))
        })
        .and_then(|t| t["id"].as_str().map(str::to_owned))
}

/// Open `task`'s work; what to say about it.
async fn open_work(
    client: &Client,
    task: &str,
    zone: time::UtcOffset,
    work: &mut Option<(String, crate::work::Work)>,
) -> String {
    match crate::work::load(client, task).await {
        Ok((row, events)) => {
            *work = Some((task.to_owned(), crate::work::Work::from(&row, &events, zone)));
            String::new()
        }
        Err(e) => format!("could not read task {task}: {e}"),
    }
}

/// Why worker `name`'s terminal cannot be joined from here, or `None` when it can.
fn cannot_attach(workers: &[view::WorkerRow], name: &str) -> Option<String> {
    let Some(w) = workers.iter().find(|w| w.name == name) else {
        return Some(format!("{name} is gone"));
    };
    if w.standing == view::Standing::Peer {
        return Some(peer_note(&w.name));
    }
    if w.name.contains('@') {
        return Some(format!("{} is on another host: attach there", w.name));
    }
    if !w.terminal {
        let kind = w.what.split(' ').next().unwrap_or("claude");
        return Some(format!(
            "{} runs headless, so there is no terminal to join; [workers] terminal = [\"{kind}\"] starts new ones in one",
            w.name
        ));
    }
    None
}
