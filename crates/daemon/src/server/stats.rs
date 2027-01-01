//! Telemetry, DESIGN.md section 16.4: what the daemon measures as it works, and the `stats`
//! report made from it.
//!
//! Every measure is one row of the store's `metrics` table: a message, a wake, a task, an
//! approval or a refusal, with the time it began and, as they come, its later times. The
//! report reads the rows in its window (finished ones by their end, unfinished ones by their
//! start) and counts them here.

use std::collections::BTreeMap;

use fleetos_store::{Metric, unix_ms};

use super::*;

/// The refusals of DESIGN.md section 10 that the report counts.
const LIMITS: [&str; 5] = [
    "hop_limit",
    "depth_limit",
    "supervisor_limit",
    "machine_limit",
    "budget_exceeded",
];

/// The window of a report that names none.
const DEFAULT_SINCE: &str = "24h";

#[derive(Deserialize)]
pub(super) struct StatsParams {
    /// How far back, as `90s`, `30m`, `1h`, `24h` or `7d`.
    since: Option<String>,
}

/// The length of a window such as `1h`, in seconds.
pub(super) fn window(name: &str, since: &str) -> Result<i64, RpcError> {
    let bad = || {
        RpcError::invalid_params(format!(
            "{name} must be a number and s, m, h or d, such as 1h, 24h or 7d; got {since:?}"
        ))
    };
    let since = since.trim();
    let unit = since.chars().last().ok_or_else(bad)?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return Err(bad()),
    };
    let count: i64 = since[..since.len() - 1].parse().map_err(|_| bad())?;
    if count <= 0 {
        return Err(bad());
    }
    count.checked_mul(seconds).ok_or_else(bad)
}

/// Measures deleted under one hold of the store lock, so pruning never holds up a call for long.
const PRUNE_BATCH: u32 = 500;

/// How often the daemon looks at its clock to see whether a day has passed since it pruned.
const PRUNE_CHECK: Duration = Duration::from_secs(3600);

/// When the measures are pruned: at start, then once a day by the daemon's clock.
#[derive(Default)]
pub(super) struct Pruning {
    last: Option<OffsetDateTime>,
}

impl Pruning {
    /// Whether to prune at `now`; when so, `now` is the last time.
    fn due(&mut self, now: OffsetDateTime) -> bool {
        if self
            .last
            .is_some_and(|last| now - last < time::Duration::days(1))
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Delete the measures older than `keep_days` before `now`, `batch` at a time with the lock let
/// go between batches, and say how many went. `keep_days` 0 keeps all.
fn prune_metrics(
    store: &Mutex<Store>,
    now: OffsetDateTime,
    keep_days: u32,
    batch: u32,
) -> fleetos_store::Result<usize> {
    if keep_days == 0 {
        return Ok(0);
    }
    let before = now - time::Duration::days(i64::from(keep_days));
    let mut pruned = 0;
    loop {
        let store = store.lock().unwrap_or_else(|p| p.into_inner());
        let n = store.prune_metrics(before, batch)?;
        pruned += n;
        if n < batch as usize {
            return Ok(pruned);
        }
    }
}

/// Whether a kind's headless CLI prints as it works, so the time to its first output says how
/// long it took to start. claude and agy print one JSON document when the turn has ended.
fn streams(kind: AgentKind) -> bool {
    kind.agent().streams
}

/// The output of a woken turn's process, and how long it took to print anything.
pub(super) async fn output_timed(
    mut child: tokio::process::Child,
) -> std::io::Result<(std::process::Output, Option<Duration>)> {
    use tokio::io::AsyncReadExt;
    let began = Instant::now();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let read_stdout = async {
        let mut all = Vec::new();
        let mut first = None;
        if let Some(mut pipe) = stdout {
            let mut chunk = [0u8; 8192];
            loop {
                let n = pipe.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                first.get_or_insert_with(|| began.elapsed());
                all.extend_from_slice(&chunk[..n]);
            }
        }
        Ok::<_, std::io::Error>((all, first))
    };
    let read_stderr = async {
        let mut all = Vec::new();
        if let Some(mut pipe) = stderr {
            pipe.read_to_end(&mut all).await?;
        }
        Ok::<_, std::io::Error>(all)
    };
    let ((stdout, first), stderr, status) =
        tokio::try_join!(read_stdout, read_stderr, child.wait())?;
    let output = std::process::Output {
        status,
        stdout,
        stderr,
    };
    Ok((output, first))
}

impl Daemon {
    fn measured(what: &str, done: fleetos_store::Result<()>) {
        if let Err(e) = done {
            eprintln!("fleetosd: could not measure {what}: {e}");
        }
    }

    /// Prune the measures past `[metrics] keep_days` now and then once a day, for as long as
    /// the daemon runs (DESIGN.md section 16.6).
    pub(super) fn spawn_metrics_pruning(self: &Arc<Self>) {
        let keep_days = self.cfg.metrics.keep_days;
        if keep_days == 0 {
            return;
        }
        let d = self.clone();
        tokio::spawn(async move {
            let mut pruning = Pruning::default();
            loop {
                let now = (d.clock)();
                if pruning.due(now) {
                    match prune_metrics(&d.store, now, keep_days, PRUNE_BATCH) {
                        Ok(0) => {}
                        Ok(n) => eprintln!("fleetosd: pruned {n} measures over {keep_days} days old"),
                        Err(e) => eprintln!("fleetosd: could not prune measures: {e}"),
                    }
                    let before = now - time::Duration::days(i64::from(keep_days));
                    match d.store().forget_results(before) {
                        Ok(0) => {}
                        Ok(n) => eprintln!("fleetosd: forgot the results of {n} tool calls over {keep_days} days old"),
                        Err(e) => eprintln!("fleetosd: could not forget old results: {e}"),
                    }
                }
                tokio::time::sleep(PRUNE_CHECK).await;
            }
        });
    }

    /// Measure what a worker event says about its task or approval. Every event passes here
    /// as it is recorded.
    pub(super) fn measure_event(
        &self,
        task: Option<Uuid>,
        worker: &str,
        kind: &str,
        data: &Value,
        now: OffsetDateTime,
    ) {
        let at = unix_ms(now);
        let task_id = task.map(|t| t.to_string());
        let task_add = |more: Value| {
            if let Some(id) = &task_id {
                Self::measured(kind, self.store().metric_add("task", id, &more));
            }
        };
        match kind {
            "dispatched" => {
                let Some(id) = &task_id else { return };
                let (agent, root) = match self.measured_worker(worker) {
                    Some((agent, root, _)) => (Some(agent), root),
                    None => (None, String::new()),
                };
                let what = json!({ "worker": worker, "agent": agent, "root": root });
                Self::measured(kind, self.store().metric_start("task", id, now, &what));
            }
            "started" => {
                let model = self.measured_worker(worker).map(|(_, _, model)| model);
                task_add(json!({ "started": at, "model": model }));
            }
            "checking" => task_add(json!({ "check_started": at })),
            "check" => task_add(json!({ "check_ended": at, "check_passed": data["passed"] })),
            "turn_ended" => task_add(json!({
                "ended": at, "outcome": data["outcome"], "usage": data["usage"],
            })),
            "approval_auto" => {
                let id = Uuid::now_v7().to_string();
                let what = json!({
                    "task": task_id, "worker": worker, "by": "policy", "rule": data["rule"],
                    "allow": true, "answered": at,
                });
                Self::measured(kind, self.store().metric_start("approval", &id, now, &what));
            }
            "approval_needed" => {
                let Some(id) = data["request_id"].as_str() else {
                    return;
                };
                let what = json!({ "task": task_id, "worker": worker });
                Self::measured(kind, self.store().metric_start("approval", id, now, &what));
            }
            "approval_answered" => {
                let Some(id) = data["request_id"].as_str() else {
                    return;
                };
                let who = data["by"].as_str().unwrap_or("");
                let human = who == control::HUMAN || who == "terminal" || who.starts_with("human@");
                let by = if human { "human" } else { "supervisor" };
                let more = json!({ "answered": at, "allow": data["allow"], "by": by });
                Self::measured(kind, self.store().metric_add("approval", id, &more));
            }
            _ => {}
        }
    }

    /// Count a call refused by one of the limits of DESIGN.md section 10.
    pub(super) fn measure_refusal(&self, refusal: &RpcError) {
        let Some(limit) = refusal.reason().filter(|r| LIMITS.contains(r)) else {
            return;
        };
        let id = Uuid::now_v7().to_string();
        let what = json!({ "limit": limit });
        let now = OffsetDateTime::now_utc();
        Self::measured(limit, self.store().metric_start("refusal", &id, now, &what));
    }

    /// A wake of an agent of `kind` for the ask `ask` waits for a slot from now.
    pub(super) fn wake_queued(&self, ask: Uuid, kind: AgentKind) {
        let id = ask.to_string();
        let now = OffsetDateTime::now_utc();
        let store = self.store();
        let wake = store.metric_start("wake", &id, now, &json!({ "agent": kind }));
        Self::measured("wake", wake);
        let woken = store.metric_add("message", &id, &json!({ "woken": true }));
        Self::measured("wake", woken);
    }

    /// The wake's process starts now.
    pub(super) fn wake_started(&self, ask: Uuid) {
        self.answering.started(ask);
        let more = json!({ "started": unix_ms(OffsetDateTime::now_utc()) });
        let added = self.store().metric_add("wake", &ask.to_string(), &more);
        Self::measured("wake", added);
    }

    /// The woken CLI of `kind` printed for the first time after `first`.
    pub(super) fn wake_first_output(&self, ask: Uuid, kind: AgentKind, first: Option<Duration>) {
        let Some(first) = first.filter(|_| streams(kind)) else {
            return;
        };
        let more = json!({ "first_output_ms": first.as_millis() as u64 });
        let added = self.store().metric_add("wake", &ask.to_string(), &more);
        Self::measured("wake", added);
    }

    /// The tokens the woken turn used, as its CLI reported them, and the model: the one it was
    /// asked to use, else the one the output names.
    pub(super) fn wake_usage(
        &self,
        ask: Uuid,
        model: Option<&str>,
        usage: Option<adapters::Usage>,
    ) {
        let Some(u) = usage else { return };
        let more = json!({
            "model": model.map(str::to_owned).or(u.model),
            "usage": {
                "input_tokens": u.input_tokens, "output_tokens": u.output_tokens,
                "cached_tokens": u.cached_tokens, "cost_usd": u.cost_usd,
            },
        });
        let added = self.store().metric_add("wake", &ask.to_string(), &more);
        Self::measured("wake", added);
    }

    /// The wake ended now, with the turn's text or with `error`.
    pub(super) fn wake_ended(&self, ask: Uuid, error: Option<&str>) {
        self.answering.ended(ask);
        let outcome = match error {
            None => "ok",
            Some(e) if e.starts_with("timed out") => "timeout",
            Some(_) => "error",
        };
        let ended = unix_ms(OffsetDateTime::now_utc());
        let more = json!({ "ended": ended, "outcome": outcome });
        let added = self.store().metric_add("wake", &ask.to_string(), &more);
        Self::measured("wake", added);
    }

    /// The report of what is in the window `since`, which the CLI, `fleetos console` and the
    /// `fleetos_stats` tool all show.
    pub(super) fn stats(&self, p: StatsParams) -> RpcResult {
        let since = p.since.as_deref().unwrap_or(DEFAULT_SINCE);
        let seconds = window("since", since)?;
        let now = OffsetDateTime::now_utc();
        let from = now - time::Duration::seconds(seconds);
        let rows = self.store().metrics_since(from).map_err(store_err)?;
        let format = time::format_description::well_known::Rfc3339;
        let mut report = report(&rows);
        report["since"] = json!(since.trim());
        report["window_s"] = json!(seconds);
        report["from"] = json!(from.format(&format).ok());
        report["to"] = json!(now.format(&format).ok());
        Ok(report)
    }
}

/// The value at rank `percent` of `sorted`, by the nearest rank: the smallest value with at
/// least that share of the values at or below it. `None` of nothing.
fn percentile(sorted: &[i64], percent: usize) -> Option<i64> {
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

/// Durations in milliseconds, to take percentiles of.
#[derive(Default)]
struct Times(Vec<i64>);

impl Times {
    /// Add the time from `from` to `to`, when both are there and in order.
    fn add(&mut self, from: Option<i64>, to: Option<i64>) {
        if let (Some(from), Some(to)) = (from, to)
            && to >= from
        {
            self.0.push(to - from);
        }
    }

    fn of(&mut self, percent: usize) -> Value {
        self.0.sort_unstable();
        json!(percentile(&self.0, percent))
    }
}

fn time_of(row: &Metric, key: &str) -> Option<i64> {
    row.data.get(key).and_then(Value::as_i64)
}

fn text_of<'a>(row: &'a Metric, key: &str) -> &'a str {
    row.data.get(key).and_then(Value::as_str).unwrap_or("")
}

#[derive(Default)]
struct Asks {
    count: u64,
    answered: u64,
    errors: u64,
    reply: Times,
}

impl Asks {
    fn add(&mut self, row: &Metric) {
        self.count += 1;
        let replied = time_of(row, "replied");
        if row.data["error"] == json!(true) {
            self.errors += 1;
        } else if replied.is_some() {
            self.answered += 1;
            self.reply.add(Some(row.at), replied);
        }
    }

    fn report(&mut self) -> Value {
        json!({
            "count": self.count, "answered": self.answered, "errors": self.errors,
            "p50_ms": self.reply.of(50), "p95_ms": self.reply.of(95),
        })
    }
}

#[derive(Default)]
struct Wakes {
    count: u64,
    failures: u64,
    duration: Times,
}

impl Wakes {
    fn add(&mut self, row: &Metric) {
        self.count += 1;
        if matches!(text_of(row, "outcome"), "error" | "timeout") {
            self.failures += 1;
        }
        self.duration
            .add(time_of(row, "started"), time_of(row, "ended"));
    }

    fn report(&mut self) -> Value {
        json!({
            "count": self.count, "failures": self.failures,
            "p50_ms": self.duration.of(50), "p95_ms": self.duration.of(95),
        })
    }
}

#[derive(Default)]
struct Tokens {
    tasks: u64,
    wakes: u64,
    input: u64,
    output: u64,
    cached: u64,
    cost: Option<f64>,
}

impl Tokens {
    /// Add the usage of a task, or of a woken turn when `wake`.
    fn add(&mut self, usage: &Value, wake: bool) {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        if wake {
            self.wakes += 1;
        } else {
            self.tasks += 1;
        }
        self.input += count("input_tokens");
        self.output += count("output_tokens");
        self.cached += count("cached_tokens");
        if let Some(cost) = usage.get("cost_usd").and_then(Value::as_f64) {
            self.cost = Some(self.cost.unwrap_or(0.0) + cost);
        }
    }

    fn report(&self) -> Value {
        json!({
            "tasks": self.tasks, "wakes": self.wakes, "input": self.input, "output": self.output,
            "cached": self.cached, "cost_usd": self.cost,
        })
    }
}

/// Count `rows` into the report. A row whose later time is absent, as one from before that
/// time was measured or one still under way, is counted but adds to no percentile.
fn report(rows: &[Metric]) -> Value {
    let mut asks = Asks::default();
    let (mut live, mut woken, mut remote) = (Asks::default(), Asks::default(), Asks::default());
    let mut wakes = Wakes::default();
    let mut wakes_by_kind: BTreeMap<String, Wakes> = BTreeMap::new();
    let mut cold_start = Times::default();
    let mut outcomes: BTreeMap<&str, u64> = ["done", "failed", "cancelled", "open"]
        .map(|o| (o, 0))
        .into();
    let mut tasks = 0u64;
    let (mut task_time, mut queue_time, mut check_time) =
        (Times::default(), Times::default(), Times::default());
    let (mut checks, mut checks_passed) = (0u64, 0u64);
    let (mut automatic, mut asked, mut allowed, mut denied, mut open) = (0u64, 0, 0, 0, 0);
    let (mut by_supervisor, mut by_human) = (0u64, 0u64);
    let mut answer_time = Times::default();
    let mut tokens = Tokens::default();
    let mut by_model: BTreeMap<(String, String), Tokens> = BTreeMap::new();
    let mut by_root: BTreeMap<String, Tokens> = BTreeMap::new();
    let mut woken_tokens = Tokens::default();
    let mut refusals: BTreeMap<&str, u64> = LIMITS.map(|l| (l, 0)).into();

    for row in rows {
        match row.kind.as_str() {
            "message" if text_of(row, "kind") == "ask" => {
                asks.add(row);
                let how = if row.data["woken"] == json!(true) {
                    &mut woken
                } else if row.data["remote"] == json!(true) {
                    &mut remote
                } else {
                    &mut live
                };
                how.add(row);
            }
            "wake" => {
                wakes.add(row);
                let kind = text_of(row, "agent").to_owned();
                let kind_of_wake = kind.clone();
                wakes_by_kind.entry(kind).or_default().add(row);
                if let Some(first) = time_of(row, "first_output_ms") {
                    cold_start.0.push(first);
                }
                // A woken turn is under no supervisor: its tokens are in all, by model and
                // woken.
                let usage = &row.data["usage"];
                if usage.is_object() {
                    tokens.add(usage, true);
                    woken_tokens.add(usage, true);
                    let model = (kind_of_wake, text_of(row, "model").to_owned());
                    by_model.entry(model).or_default().add(usage, true);
                }
            }
            "task" => {
                tasks += 1;
                let outcome = text_of(row, "outcome");
                let (started, ended) = (time_of(row, "started"), time_of(row, "ended"));
                match outcomes.get_mut(outcome) {
                    Some(n) => *n += 1,
                    None => *outcomes.entry("open").or_default() += 1,
                }
                queue_time.add(Some(row.at), started);
                task_time.add(started, ended);
                // A check that was cancelled neither passed nor failed.
                let passed = row.data["check_passed"].as_bool();
                if let Some(passed) = passed.filter(|_| outcome != "cancelled") {
                    checks += 1;
                    checks_passed += u64::from(passed);
                    check_time.add(time_of(row, "check_started"), time_of(row, "check_ended"));
                }
                let usage = &row.data["usage"];
                if usage.is_object() {
                    tokens.add(usage, false);
                    let model = (
                        text_of(row, "agent").to_owned(),
                        text_of(row, "model").to_owned(),
                    );
                    by_model.entry(model).or_default().add(usage, false);
                    let root = text_of(row, "root").to_owned();
                    by_root.entry(root).or_default().add(usage, false);
                }
            }
            "approval" => {
                if text_of(row, "by") == "policy" {
                    automatic += 1;
                    continue;
                }
                asked += 1;
                match row.data["allow"].as_bool() {
                    Some(true) => allowed += 1,
                    Some(false) => denied += 1,
                    None => open += 1,
                }
                match text_of(row, "by") {
                    "human" => by_human += 1,
                    "supervisor" => by_supervisor += 1,
                    _ => {}
                }
                answer_time.add(Some(row.at), time_of(row, "answered"));
            }
            "refusal" => {
                if let Some(n) = refusals.get_mut(text_of(row, "limit")) {
                    *n += 1;
                }
            }
            _ => {}
        }
    }

    let mut asks_report = asks.report();
    asks_report["live"] = live.report();
    asks_report["woken"] = woken.report();
    asks_report["remote"] = remote.report();
    let mut wakes_report = wakes.report();
    wakes_report["cold_start_p50_ms"] = cold_start.of(50);
    wakes_report["by_kind"] = wakes_by_kind
        .iter_mut()
        .map(|(kind, wakes)| (kind.clone(), wakes.report()))
        .collect::<serde_json::Map<_, _>>()
        .into();
    let pass_rate = (checks > 0).then(|| checks_passed as f64 / checks as f64);
    let mut tokens_report = tokens.report();
    tokens_report["by_model"] = by_model
        .iter()
        .map(|((kind, model), tokens)| {
            let mut row = tokens.report();
            row["kind"] = json!(kind);
            row["model"] = json!(model);
            row
        })
        .collect();
    tokens_report["by_supervisor"] = by_root
        .iter()
        .map(|(root, tokens)| {
            let mut row = tokens.report();
            row["supervisor"] = json!(root);
            row
        })
        .collect();
    tokens_report["woken"] = woken_tokens.report();
    json!({
        "asks": asks_report,
        "wakes": wakes_report,
        "tasks": {
            "count": tasks,
            "by_outcome": outcomes,
            "p50_ms": task_time.of(50), "p95_ms": task_time.of(95),
            "queue_p50_ms": queue_time.of(50),
            "checks": checks, "checks_passed": checks_passed, "check_pass_rate": pass_rate,
            "check_p50_ms": check_time.of(50),
        },
        "approvals": {
            "automatic": automatic, "asked": asked, "allowed": allowed, "denied": denied,
            "open": open, "by_supervisor": by_supervisor, "by_human": by_human,
            "p50_ms": answer_time.of(50),
        },
        "tokens": tokens_report,
        "refusals": refusals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, at: i64, data: Value) -> Metric {
        Metric {
            kind: kind.into(),
            id: Uuid::now_v7().to_string(),
            at,
            data,
        }
    }

    #[test]
    fn measures_past_keep_days_are_pruned_at_start_and_once_a_day() {
        let start = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1000);
        let hours = |n: i64| start + time::Duration::hours(n);
        // The clock, set by hand: at start, and as the hourly checks see it.
        let mut pruning = Pruning::default();
        let due: Vec<bool> = [0, 1, 23, 24, 25, 47, 48]
            .map(|h| pruning.due(hours(h)))
            .into();
        assert_eq!(due, [true, false, false, true, false, false, true]);

        let store = Mutex::new(Store::open_in_memory().expect("store"));
        let measure = |id: &str, days_ago: i64| {
            let at = start - time::Duration::days(days_ago);
            let s = store.lock().expect("store");
            s.metric_start("task", id, at, &json!({})).expect("measure");
        };
        for n in 0..5 {
            measure(&format!("old{n}"), 31 + n);
        }
        measure("kept", 29);
        let task = Uuid::now_v7();
        let long_ago = start - time::Duration::days(90);
        let s = store.lock().expect("store");
        s.add_event(Some(task), "w", "note", &json!({}), None, long_ago)
            .expect("event");
        drop(s);
        let left = || -> Vec<String> {
            let s = store.lock().expect("store");
            let all = s
                .metrics_since(OffsetDateTime::UNIX_EPOCH)
                .expect("metrics");
            all.into_iter().map(|m| m.id).collect()
        };

        // 0 keeps everything.
        assert_eq!(prune_metrics(&store, start, 0, 2).expect("prune"), 0);
        assert_eq!(left().len(), 6);
        // 30 days: the five older ones go, two at a time, and the task event stays.
        assert_eq!(prune_metrics(&store, start, 30, 2).expect("prune"), 5);
        assert_eq!(left(), ["kept"]);
        let s = store.lock().expect("store");
        assert_eq!(s.events(task, 0, 10).expect("events").len(), 1);
        drop(s);
        // A day later by the clock, the one kept is 30 days old: not yet older than that.
        assert_eq!(prune_metrics(&store, hours(24), 30, 2).expect("prune"), 0);
        assert_eq!(prune_metrics(&store, hours(25), 30, 2).expect("prune"), 1);
        assert!(left().is_empty());
    }

    #[test]
    fn percentiles_are_by_nearest_rank() {
        assert_eq!(percentile(&[], 50), None);
        assert_eq!(percentile(&[7], 50), Some(7));
        assert_eq!(percentile(&[7], 95), Some(7));
        let ten: Vec<i64> = (1..=10).collect();
        assert_eq!(percentile(&ten, 50), Some(5));
        assert_eq!(percentile(&ten, 95), Some(10));
        let hundred: Vec<i64> = (1..=100).collect();
        assert_eq!(percentile(&hundred, 50), Some(50));
        assert_eq!(percentile(&hundred, 95), Some(95));
    }

    #[test]
    fn a_window_is_a_count_and_a_unit() {
        for (since, seconds) in [("90s", 90), ("30m", 1800), ("1h", 3600), ("24h", 86400)] {
            assert_eq!(window("since", since).expect("a window"), seconds, "{since}");
        }
        assert_eq!(window("since", " 7d ").expect("a window"), 604_800);
        for bad in [
            "",
            "h",
            "1",
            "1w",
            "-1h",
            "0h",
            "1.5h",
            "99999999999999999999d",
        ] {
            assert!(window("since", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_report_counts_each_kind_and_leaves_empty_times_out_of_percentiles() {
        let ask = |at, more: Value| {
            let mut data = json!({ "kind": "ask", "delivered": at });
            for (key, value) in more.as_object().into_iter().flatten() {
                data[key] = value.clone();
            }
            row("message", at, data)
        };
        let usage = |input: u64, cost: Option<f64>| json!({ "input_tokens": input, "output_tokens": 10, "cached_tokens": 1, "cost_usd": cost });
        let rows = vec![
            // Asks: two answered by a live session, one by a wake, one error, one still open.
            ask(1000, json!({ "replied": 1100 })),
            ask(1000, json!({ "replied": 1900 })),
            ask(1000, json!({ "replied": 4000, "woken": true })),
            ask(
                1000,
                json!({ "replied": 1500, "error": true, "woken": true }),
            ),
            ask(1000, json!({})),
            // A tell and a reply are messages, but no asks.
            row(
                "message",
                1000,
                json!({ "kind": "tell", "delivered": 1000 }),
            ),
            row(
                "message",
                1100,
                json!({ "kind": "reply", "delivered": 1100 }),
            ),
            row(
                "wake",
                1000,
                json!({ "agent": "codex", "started": 1200, "ended": 3200, "outcome": "ok", "first_output_ms": 300, "model": "gpt-x", "usage": usage(7, None) }),
            ),
            row(
                "wake",
                1000,
                json!({ "agent": "codex", "started": 1000, "ended": 1400, "outcome": "error" }),
            ),
            row("wake", 1000, json!({ "agent": "pi" })),
            row(
                "task",
                1000,
                json!({
                    "agent": "pi", "model": "m1", "root": "human", "started": 1500, "ended": 2500,
                    "outcome": "done", "check_started": 2000, "check_ended": 2400,
                    "check_passed": true, "usage": usage(100, Some(0.5)),
                }),
            ),
            row(
                "task",
                1000,
                json!({
                    "agent": "pi", "model": "m1", "root": "claude.x.1", "started": 1000,
                    "ended": 4000, "outcome": "failed", "check_started": 3000,
                    "check_ended": 4000, "check_passed": false, "usage": usage(200, None),
                }),
            ),
            row(
                "task",
                1000,
                json!({ "agent": "claude", "model": "m2", "root": "human", "started": 1100 }),
            ),
            // From before timings were measured: counted, in no percentile.
            row("task", 1000, json!({ "outcome": "cancelled" })),
            row(
                "approval",
                1000,
                json!({ "by": "policy", "allow": true, "answered": 1000 }),
            ),
            row(
                "approval",
                1000,
                json!({ "by": "supervisor", "allow": true, "answered": 1600 }),
            ),
            row(
                "approval",
                1000,
                json!({ "by": "human", "allow": false, "answered": 3000 }),
            ),
            row("approval", 1000, json!({})),
            row("refusal", 1000, json!({ "limit": "budget_exceeded" })),
            row("refusal", 1000, json!({ "limit": "budget_exceeded" })),
            row("refusal", 1000, json!({ "limit": "depth_limit" })),
            row("refusal", 1000, json!({ "limit": "other" })),
        ];
        let got = report(&rows);
        assert_eq!(
            got["asks"],
            json!({
                "count": 5, "answered": 3, "errors": 1, "p50_ms": 900, "p95_ms": 3000,
                "live": { "count": 3, "answered": 2, "errors": 0, "p50_ms": 100, "p95_ms": 900 },
                "woken": { "count": 2, "answered": 1, "errors": 1, "p50_ms": 3000, "p95_ms": 3000 },
                "remote": { "count": 0, "answered": 0, "errors": 0, "p50_ms": null, "p95_ms": null },
            })
        );
        assert_eq!(
            got["wakes"],
            json!({
                "count": 3, "failures": 1, "p50_ms": 400, "p95_ms": 2000,
                "cold_start_p50_ms": 300,
                "by_kind": {
                    "codex": { "count": 2, "failures": 1, "p50_ms": 400, "p95_ms": 2000 },
                    "pi": { "count": 1, "failures": 0, "p50_ms": null, "p95_ms": null },
                },
            })
        );
        assert_eq!(
            got["tasks"],
            json!({
                "count": 4,
                "by_outcome": { "done": 1, "failed": 1, "cancelled": 1, "open": 1 },
                "p50_ms": 1000, "p95_ms": 3000, "queue_p50_ms": 100,
                "checks": 2, "checks_passed": 1, "check_pass_rate": 0.5, "check_p50_ms": 400,
            })
        );
        assert_eq!(
            got["approvals"],
            json!({
                "automatic": 1, "asked": 3, "allowed": 1, "denied": 1, "open": 1,
                "by_supervisor": 1, "by_human": 1, "p50_ms": 600,
            })
        );
        assert_eq!(
            got["tokens"],
            json!({
                "tasks": 2, "wakes": 1, "input": 307, "output": 30, "cached": 3, "cost_usd": 0.5,
                "by_model": [
                    { "kind": "codex", "model": "gpt-x", "tasks": 0, "wakes": 1, "input": 7, "output": 10, "cached": 1, "cost_usd": null },
                    { "kind": "pi", "model": "m1", "tasks": 2, "wakes": 0, "input": 300, "output": 20, "cached": 2, "cost_usd": 0.5 },
                ],
                "by_supervisor": [
                    { "supervisor": "claude.x.1", "tasks": 1, "wakes": 0, "input": 200, "output": 10, "cached": 1, "cost_usd": null },
                    { "supervisor": "human", "tasks": 1, "wakes": 0, "input": 100, "output": 10, "cached": 1, "cost_usd": 0.5 },
                ],
                "woken": { "tasks": 0, "wakes": 1, "input": 7, "output": 10, "cached": 1, "cost_usd": null },
            })
        );
        assert_eq!(
            got["refusals"],
            json!({
                "hop_limit": 0, "depth_limit": 1, "supervisor_limit": 0, "machine_limit": 0,
                "budget_exceeded": 2,
            })
        );
        // Nothing measured: every count is zero and every percentile empty.
        let empty = report(&[]);
        assert_eq!(empty["asks"]["count"], json!(0));
        assert_eq!(empty["asks"]["p50_ms"], json!(null));
        assert_eq!(empty["tasks"]["check_pass_rate"], json!(null));
    }
}
