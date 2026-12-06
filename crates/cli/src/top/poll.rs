//! Reading the daemon, and doing what the keys ask. Runs beside the screen, never inside it.

use std::collections::HashMap;
use std::time::Duration;

use fleetos_daemon::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::state::{Action, FeedEvent, Update};

/// The events that change what a worker is doing; tool calls and notes come from `watch`.
const KINDS: [&str; 14] = [
    "spawned",
    "ready",
    "dispatched",
    "started",
    "checking",
    "check",
    "steered",
    "approval_needed",
    "approval_auto",
    "approval_answered",
    "turn_ended",
    "cancel_requested",
    "kill_requested",
    "exited",
];

/// The most events one `events` or `watch` call answers with.
const PAGE: usize = 200;

/// A daemon that takes longer than this counts as not answering.
const PATIENCE: Duration = Duration::from_secs(5);

async fn call(client: &Client, method: &str, params: Value) -> Result<Value, String> {
    match tokio::time::timeout(PATIENCE, client.call(method, params)).await {
        Ok(answer) => answer.map_err(|e| e.to_string()),
        Err(_) => Err(format!("fleetosd did not answer {method} in time")),
    }
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("unexpected answer from fleetosd: {e}"))
}

/// Where the reading got to. The cursors move only when a whole poll succeeded.
#[derive(Default)]
pub struct Poller {
    cursor: i64,
    /// Whether the tasks were ever read.
    tasks_read: bool,
    /// The task to watch, and the cursor in its events.
    watch: Option<(String, i64)>,
    /// The focused workers, each with the cursor in its tool calls; `None` before the first read.
    tools: HashMap<String, Option<i64>>,
    /// Whether to read the stats, which only their view shows.
    stats: bool,
}

/// The window of the stats view.
pub const STATS_SINCE: &str = "1h";

impl Poller {
    /// Watch another task from its beginning; the one already watched goes on where it was.
    pub fn watch(&mut self, task: Option<String>) {
        if self.watch.as_ref().map(|(t, _)| t) != task.as_ref() {
            self.watch = task.map(|t| (t, 0));
        }
    }

    /// Read the stats from now on, or no longer.
    pub fn stats(&mut self, wanted: bool) {
        self.stats = wanted;
    }

    /// Read the tool calls of these workers, and of no others.
    pub fn focus(&mut self, workers: Vec<String>) {
        self.tools = workers
            .into_iter()
            .map(|w| {
                let cursor = self.tools.get(&w).copied().flatten();
                (w, cursor)
            })
            .collect();
    }

    /// The focused workers' new tool calls. At first only the latest, as a long history of
    /// them is of no use. A worker that cannot be read is tried again next time.
    async fn read_tools(&mut self, client: &Client) -> Vec<FeedEvent> {
        let mut calls = Vec::new();
        for (worker, cursor) in &mut self.tools {
            loop {
                let params = json!({ "since": *cursor, "worker": worker, "kinds": ["tool"], "timeout_s": 0 });
                let Ok(mut answer) = call(client, "events", params).await else {
                    break;
                };
                let Ok(page) = parse::<Vec<FeedEvent>>(answer["events"].take()) else {
                    break;
                };
                let more = cursor.is_some() && page.len() == PAGE;
                *cursor = answer["cursor"].as_i64().or(*cursor);
                calls.extend(page);
                if !more {
                    break;
                }
            }
        }
        calls
    }

    /// The watched task's new events: its id, whether they start over, and the events.
    async fn read_watch(
        &mut self,
        client: &Client,
    ) -> Result<Option<(String, bool, Vec<FeedEvent>)>, String> {
        let Some((task, mut since)) = self.watch.clone() else {
            return Ok(None);
        };
        let start_over = since == 0;
        let mut log: Vec<FeedEvent> = Vec::new();
        loop {
            let params = json!({ "task": task, "since": since, "timeout_s": 0 });
            let mut answer = call(client, "watch", params).await?;
            since = answer["cursor"].as_i64().unwrap_or(since);
            let page: Vec<FeedEvent> = parse(answer["events"].take())?;
            let more = page.len() == PAGE;
            log.extend(page);
            if !more {
                break;
            }
        }
        self.watch = Some((task.clone(), since));
        Ok(Some((task, start_over, log)))
    }

    pub async fn poll(&mut self, client: &Client) -> Result<Update, String> {
        let workers = parse(call(client, "status", json!({})).await?)?;
        // A daemon older than `limits` still shows everything else.
        let limits = call(client, "limits", json!({})).await.ok();
        let limits = limits.and_then(|answer| parse(answer).ok());
        let peers = parse(call(client, "peers", json!({})).await?)?;
        let approvals = parse(call(client, "approvals", json!({})).await?)?;
        let mut cursor = self.cursor;
        let mut events: Vec<FeedEvent> = Vec::new();
        loop {
            let params = json!({ "since": cursor, "kinds": KINDS, "timeout_s": 0 });
            let mut answer = call(client, "events", params).await?;
            cursor = answer["cursor"].as_i64().unwrap_or(cursor);
            let page: Vec<FeedEvent> = parse(answer["events"].take())?;
            let more = page.len() == PAGE;
            events.extend(page);
            if !more {
                break;
            }
        }
        // Every change to a task comes with an event.
        let tasks = if self.tasks_read && events.is_empty() {
            None
        } else {
            Some(parse(
                call(client, "tasks", json!({ "limit": PAGE })).await?,
            )?)
        };
        // The rest of the screen does not depend on the one watched task, so a task that cannot
        // be watched only leaves its card without events.
        let watched = self.read_watch(client).await.ok().flatten();
        let tools = self.read_tools(client).await;
        // A daemon older than `stats` still shows everything else.
        let stats = match self.stats {
            true => call(client, "stats", json!({ "since": STATS_SINCE })).await.ok(),
            false => None,
        };
        // A daemon older than `asks` still shows everything else.
        let asks = match call(client, "asks", json!({})).await {
            Ok(answer) => parse(answer).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        self.cursor = cursor;
        self.tasks_read = true;
        Ok(Update {
            workers,
            limits,
            peers,
            approvals,
            tasks,
            events,
            tools,
            watched,
            stats,
            asks,
        })
    }
}

/// Do one action as the CLI's caller (the human, unless a worker runs this), and say what came
/// of it.
pub async fn act(client: &Client, action: Action) -> Result<String, String> {
    let (method, params) = match &action {
        Action::Quit => return Ok(String::new()),
        Action::Approve {
            request_id,
            allow,
            note,
        } => (
            "approve",
            json!({ "as": crate::caller(), "request_id": request_id, "allow": allow, "note": note }),
        ),
        Action::Cancel { task } => ("cancel", json!({ "as": crate::caller(), "task": task })),
        Action::Handover { task, to } => {
            ("handover", json!({ "as": crate::caller(), "task": task, "to": to }))
        }
        Action::Steer { task, text } => {
            ("steer", json!({ "as": crate::caller(), "task": task, "text": text }))
        }
    };
    let answer = call(client, method, params)
        .await
        .map_err(|e| format!("{method} failed: {e}"))?;
    Ok(match action {
        Action::Approve { allow: true, .. } => "allowed".into(),
        Action::Approve { .. } => "denied".into(),
        Action::Steer { .. } => "steered".into(),
        Action::Handover { .. } => format!(
            "handing over to {}",
            answer["worker"].as_str().unwrap_or("the new worker")
        ),
        _ => format!(
            "cancel: {}",
            answer["state"].as_str().unwrap_or("requested")
        ),
    })
}
