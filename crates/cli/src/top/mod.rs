//! `fleetos top`: the workers as a tree of who supervises whom, each row saying whether it is
//! working, stuck, or needs you, and the keys to act on it. Enter joins a terminal worker's
//! real screen (`fleetos attach`); Ctrl-] there comes back here.
//!
//! It redraws when fleetosd says something happened: it waits on the `events` feed, which
//! answers as soon as an event is recorded, and reads the workers again then. Paired hosts
//! have no feed here, so their workers are read again on each local change and on `r`. A clock
//! redraws the ages once a second without asking fleetosd anything.

pub(crate) mod view;

use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use fleetos_daemon::{Client, Paths};
use ratatui::crossterm::terminal;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;

use crate::attach::{self, Keys};
use view::{Activity, Fleet, Row};

pub use view::{age, tokens};

/// The event kinds that change what top shows.
const KINDS: [&str; 18] = [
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
fn hostname() -> String {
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
async fn read(client: &Client) -> Result<Fleet, String> {
    let mut fleet = Fleet {
        workers: list(
            client
                .call("status", json!({}))
                .await
                .map_err(|e| e.to_string())?,
        ),
        tasks: list(
            client
                .call("tasks", json!({}))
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
                .call("schedule", json!({ "as": "human", "op": "list", "runs": 1 }))
                .await
                .unwrap_or(Value::Null),
        ),
    };
    let peers = client.call("peers", json!({})).await.unwrap_or(Value::Null);
    for p in peers.as_array().into_iter().flatten() {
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

/// Run top, or with `once` print one frame without color and exit. `focus` keeps one
/// supervisor's workers: its name, one of its workers, or their project.
pub fn run(once: bool, focus: Option<String>) -> ExitCode {
    if !once && !std::io::stdout().is_terminal() {
        return crate::fail(
            "top needs a terminal; for a feed use `fleetos events` (--follow), \
             for one frame `fleetos top --once`",
        );
    }
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => return crate::fail(e),
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return crate::fail(e),
    };
    if once {
        rt.block_on(print_once(paths, focus))
    } else {
        rt.block_on(live(paths, focus))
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
}

/// One key, as top reads them.
#[derive(Debug, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    Enter,
    Char(char),
    Quit,
}

fn keys_of(bytes: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b if matches!(bytes.get(i + 1), Some(b'[' | b'O')) => {
                match bytes.get(i + 2) {
                    Some(b'A') => out.push(Key::Up),
                    Some(b'B') => out.push(Key::Down),
                    _ => {}
                }
                i += 3;
                continue;
            }
            b'\r' | b'\n' => out.push(Key::Enter),
            0x03 | b'q' => out.push(Key::Quit),
            b'k' => out.push(Key::Up),
            b'j' => out.push(Key::Down),
            c if c.is_ascii_graphic() => out.push(Key::Char(c as char)),
            _ => {}
        }
        i += 1;
    }
    out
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
    wake: mpsc::UnboundedSender<Wake>,
    events: mpsc::UnboundedSender<Vec<Value>>,
) {
    tokio::spawn(async move {
        let client = Client::new(paths);
        let mut cursor = since;
        loop {
            let params = json!({ "since": cursor, "kinds": KINDS, "timeout_s": FEED_WAIT_S });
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

/// The keys' effect on a schedule's row: a approves a proposed one, d rejects it.
async fn act_on_schedule(client: &Client, key: char, w: &view::WorkerRow) -> String {
    let proposed = w.standing == view::Standing::Proposed;
    let op = match key {
        'a' if proposed => "approve",
        'd' if proposed => "remove",
        'a' | 'd' | 'c' => {
            return format!(
                "{} is a schedule: fleetos schedule off|on|remove {} changes it",
                w.name, w.name
            );
        }
        _ => return String::new(),
    };
    match client
        .call("schedule", json!({ "as": "human", "op": op, "name": w.name }))
        .await
    {
        Ok(_) if op == "approve" => format!("approved {}: it runs on its timetable now", w.name),
        Ok(_) => format!("rejected {}: removed", w.name),
        Err(e) => format!("could not {op} {}: {e}", w.name),
    }
}

/// The keys' effect on the selected worker, said on the message line.
async fn act_on(client: &Client, key: char, w: &view::WorkerRow) -> String {
    if w.schedule {
        return act_on_schedule(client, key, w).await;
    }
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

async fn live(paths: Paths, focus: Option<String>) -> ExitCode {
    let client = Client::new(paths.clone());
    let host = hostname();
    let mut act = Activity::default();
    // The latest events, then everything after them.
    let first = client
        .call("events", json!({ "kinds": KINDS, "timeout_s": 0 }))
        .await
        .unwrap_or(Value::Null);
    for e in first["events"].as_array().into_iter().flatten() {
        act.add(e);
    }
    let (wake_tx, mut wake) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    follow(
        paths.clone(),
        first["cursor"].as_i64(),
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
    let mut selected: Option<String> = None;
    let mut message = String::new();
    let mut drawn = String::new();
    loop {
        let rows = match &fleet {
            Ok(f) => view::rows(f, &act, now(), focus.as_deref()),
            Err(_) => Vec::new(),
        };
        let workers: Vec<view::WorkerRow> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Worker(w) => Some(w.clone()),
                Row::Root(..) => None,
            })
            .collect();
        if selected
            .as_ref()
            .is_none_or(|s| !workers.iter().any(|w| &w.name == s))
        {
            selected = workers.first().map(|w| w.name.clone());
        }
        let (cols, height) = terminal::size().unwrap_or((100, 30));
        let width = usize::from(cols);
        let mut frame = Vec::new();
        match &fleet {
            Ok(f) => frame.push(view::fit(&view::header(&host, &rows, f), width)),
            Err(e) => frame.push(view::fit(
                &format!("FleetOS · {host} · no daemon: {e}"),
                width,
            )),
        }
        frame.push(String::new());
        let body = view::lines(&rows, selected.as_deref(), width, true);
        if body.is_empty() && fleet.is_ok() {
            frame.push("no workers: `fleetos spawn --kind claude` starts one".into());
        }
        let room = usize::from(height).saturating_sub(5);
        let at = body
            .iter()
            .position(|l| l.starts_with("\x1b[7m"))
            .unwrap_or(0);
        let skip = (at + 2).saturating_sub(room);
        frame.extend(body.into_iter().skip(skip).take(room));
        let pad = usize::from(height).saturating_sub(frame.len() + 2);
        frame.extend(std::iter::repeat_n(String::new(), pad));
        frame.push(view::fit(&message, width));
        frame.push(format!("\x1b[2m{}\x1b[0m", view::fit(view::KEYS, width)));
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
            Wake::Changed => {
                while let Ok(batch) = ev_rx.try_recv() {
                    for e in &batch {
                        act.add(e);
                    }
                }
                fleet = read(&client).await;
            }
            Wake::Key(bytes) => {
                let current = workers
                    .iter()
                    .find(|w| Some(&w.name) == selected.as_ref())
                    .cloned();
                for key in keys_of(&bytes) {
                    message.clear();
                    match key {
                        Key::Quit => return ExitCode::SUCCESS,
                        Key::Up | Key::Down => {
                            let i = workers
                                .iter()
                                .position(|w| Some(&w.name) == selected.as_ref())
                                .unwrap_or(0);
                            let j = if key == Key::Up {
                                i.saturating_sub(1)
                            } else {
                                (i + 1).min(workers.len().saturating_sub(1))
                            };
                            selected = workers.get(j).map(|w| w.name.clone());
                        }
                        Key::Char('r') => fleet = read(&client).await,
                        Key::Enter => {
                            let Some(w) = &current else { continue };
                            if w.schedule {
                                message = format!(
                                    "{}: fleetos schedule list shows what, how, when, why and its runs",
                                    w.name
                                );
                            } else if w.name.contains('@') {
                                message = format!("{} is on another host: attach there", w.name);
                            } else if !w.terminal {
                                let kind = w.what.split(' ').next().unwrap_or("claude");
                                message = format!(
                                    "{} runs headless; [workers] terminal = [\"{kind}\"] starts new ones in a terminal",
                                    w.name
                                );
                            } else {
                                keys.stop();
                                screen.leave();
                                let ended = attach::attach(&paths, &w.name).await;
                                screen = Screen::enter();
                                (keys, keys_rx) = Keys::start();
                                drawn.clear();
                                message = match ended {
                                    Ok(attach::Ended::Detached) => {
                                        format!("detached from {}; it keeps running", w.name)
                                    }
                                    Ok(attach::Ended::WorkerGone) => format!("{} ended", w.name),
                                    Err(e) => format!("attach {}: {e}", w.name),
                                };
                                fleet = read(&client).await;
                            }
                        }
                        Key::Char(c) => {
                            if let Some(w) = &current {
                                message = act_on(&client, c, w).await;
                                fleet = read(&client).await;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_keys() {
        assert_eq!(
            keys_of(b"\x1b[A\x1b[Bjk\rad\x03"),
            [
                Key::Up,
                Key::Down,
                Key::Down,
                Key::Up,
                Key::Enter,
                Key::Char('a'),
                Key::Char('d'),
                Key::Quit
            ]
        );
    }
}
