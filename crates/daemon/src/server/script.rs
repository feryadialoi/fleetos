//! Scripts (DESIGN.md 16.34): a supervisor sends a plan as one JavaScript program, and
//! fleetosd runs it. The script calls `fleetos.<tool>(args)`, each the same request the MCP
//! tool makes (`crate::tools`), as its caller, and only what it returns comes back.
//!
//! Each run has its own thread with a current-thread tokio runtime and a QuickJS runtime,
//! which is not `Send`. A `fleetos` call goes to the daemon's runtime over a channel and comes
//! back as a resolved promise, so a script that awaits a worker for hours uses no CPU and no
//! thread of the daemon's. The interrupt handler counts the thread's CPU time only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleetos_proto::{Address, Envelope, Limits, MessageKind};
use rquickjs::prelude::Promised;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function, Promise};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::control::HUMAN;
use super::{Daemon, MAX_WAIT_S, RpcResult, store_err};
use crate::rpc::{Request, RpcError};
use crate::tools::{self, SCRIPT_TOOLS};

pub(super) const MAX_CODE_BYTES: usize = 64 * 1024;
const MAX_HEAP_BYTES: usize = 64 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 1024 * 1024;
const MAX_RESULT_BYTES: usize = 100 * 1024;
/// A step's text is cut to this many characters: the work view is for reading, not replay.
const MAX_STEP_CHARS: usize = 400;
const MAX_LOG_STEPS: u32 = 500;
/// What an error keeps of a stack.
const MAX_ERROR_CHARS: usize = 2000;

/// Why a run was stopped from outside its JavaScript: its end state and the reason.
type Stop = Option<(&'static str, String)>;

/// The runs going now.
#[derive(Default)]
pub(super) struct ScriptState {
    live: Mutex<HashMap<String, LiveRun>>,
}

struct LiveRun {
    caller: String,
    stop: watch::Sender<Stop>,
    /// The schedule run this script is (DESIGN.md 16.30): nobody attends it.
    scheduled: Option<Scheduled>,
}

#[derive(Clone)]
struct Scheduled {
    schedule: String,
    id: i64,
    /// What its workers run with: the schedule's permissions.
    permissions: String,
    /// The workers it spawned: denied every approval, stopped when it ends.
    workers: Vec<String>,
}

impl ScriptState {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LiveRun>> {
        self.live.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether any script is running: the daemon stays up for it.
    pub(super) fn any(&self) -> bool {
        !self.lock().is_empty()
    }

    /// The schedule whose scripted run spawned `worker`, if one did.
    pub(super) fn scheduled_run_of(&self, worker: &str) -> Option<String> {
        self.lock().values().find_map(|r| {
            let s = r.scheduled.as_ref()?;
            s.workers.iter().any(|w| w == worker).then(|| s.schedule.clone())
        })
    }
}

enum HostCall {
    Tool {
        name: String,
        args: Value,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Log(String),
}

/// How a run ended.
struct Outcome {
    state: &'static str,
    result: Option<String>,
    error: Option<String>,
    cpu_ms: u64,
}

#[derive(Deserialize)]
pub(super) struct RunParams {
    #[serde(rename = "as")]
    caller: String,
    code: String,
    #[serde(default)]
    wait_s: u64,
}

#[derive(Deserialize)]
pub(super) struct ScriptsParams {
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    /// With `run`: wait up to this long (at most 50 s) for it to end, or with `after` for a
    /// step past that one.
    #[serde(default)]
    wait_s: u64,
    #[serde(default)]
    after: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct CancelParams {
    #[serde(rename = "as")]
    caller: String,
    task: String,
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut s: String = text.chars().take(max).collect();
    s.push_str("...");
    s
}

/// A refusal as the MCP tool shows it: its stable code first.
fn refusal_text(e: &RpcError) -> String {
    match e.reason() {
        Some(code) if !e.message.starts_with(&format!("{code}:")) => format!("{code}: {}", e.message),
        _ => e.message.clone(),
    }
}

fn thread_cpu() -> Duration {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    Duration::new(t.tv_sec.max(0) as u64, t.tv_nsec.clamp(0, 999_999_999) as u32)
}

/// What a script sees before its own code: `fleetos.<tool>`, `fleetos.done` and `console`.
fn prelude() -> String {
    format!(
        r#"
const __unwrap = (s) => {{ const r = JSON.parse(s); if ("error" in r) throw new Error(r.error); return r.ok; }};
const fleetos = {{}};
for (const t of {tools}) fleetos[t] = (args) => __call(t, JSON.stringify(args ?? {{}})).then(__unwrap);
fleetos.done = (task) => __call("done", JSON.stringify({{ task: typeof task === "string" ? task : task?.task }})).then(__unwrap);
const console = {{ log: (...a) => __log(a.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ")) }};
console.error = console.log; console.warn = console.log; console.info = console.log;
"#,
        tools = serde_json::to_string(SCRIPT_TOOLS).expect("names are strings")
    )
}

/// Run `code` on this thread until it ends or `stop` says so.
fn run_js(code: &str, tx: mpsc::UnboundedSender<HostCall>, stop: watch::Receiver<Stop>, cpu_limit: Duration) -> Outcome {
    let failed = |error: String| Outcome {
        state: "failed",
        result: None,
        error: Some(error),
        cpu_ms: 0,
    };
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return failed(format!("could not start the script's runtime: {e}")),
    };
    rt.block_on(async move {
        let jsrt = match AsyncRuntime::new() {
            Ok(r) => r,
            Err(e) => return failed(format!("could not start QuickJS: {e}")),
        };
        jsrt.set_memory_limit(MAX_HEAP_BYTES).await;
        jsrt.set_max_stack_size(MAX_STACK_BYTES).await;
        let start = thread_cpu();
        let over_cpu = Arc::new(AtomicBool::new(false));
        let (flag, watched) = (over_cpu.clone(), stop.clone());
        jsrt.set_interrupt_handler(Some(Box::new(move || {
            if thread_cpu().saturating_sub(start) > cpu_limit {
                flag.store(true, Ordering::SeqCst);
                return true;
            }
            watched.borrow().is_some()
        })))
        .await;
        let ctx = match AsyncContext::full(&jsrt).await {
            Ok(c) => c,
            Err(e) => return failed(format!("could not start QuickJS: {e}")),
        };
        // The wrapper opens on the script's first line, so an error's line is the script's own.
        let program = format!("(async () => {{ {code}\n}})().then(v => v === undefined ? \"null\" : JSON.stringify(v))");
        let js = ctx.async_with(async |ctx| {
            let call_tx = tx.clone();
            let call = Function::new(ctx.clone(), move |name: String, args: String| {
                let tx = call_tx.clone();
                Promised(async move {
                    let args = serde_json::from_str(&args).unwrap_or_else(|_| json!({}));
                    let (reply, answer) = oneshot::channel();
                    if tx.send(HostCall::Tool { name, args, reply }).is_err() {
                        return json!({ "error": "fleetosd is stopping" }).to_string();
                    }
                    match answer.await {
                        Ok(Ok(v)) => json!({ "ok": v }).to_string(),
                        Ok(Err(e)) => json!({ "error": e }).to_string(),
                        Err(_) => json!({ "error": "the script was stopped" }).to_string(),
                    }
                })
            })
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
            let log_tx = tx.clone();
            let log = Function::new(ctx.clone(), move |text: String| {
                let _ = log_tx.send(HostCall::Log(text));
            })
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
            ctx.globals().set("__call", call).catch(&ctx).map_err(|e| e.to_string())?;
            ctx.globals().set("__log", log).catch(&ctx).map_err(|e| e.to_string())?;
            ctx.eval::<(), _>(prelude()).catch(&ctx).map_err(|e| e.to_string())?;
            let promise: Promise = ctx.eval(program).catch(&ctx).map_err(|e| e.to_string())?;
            let out: String = promise.into_future().await.catch(&ctx).map_err(|e| e.to_string())?;
            Ok::<String, String>(out)
        });
        let mut stopped = stop.clone();
        let ended = tokio::select! {
            r = js => Some(r),
            _ = stopped.wait_for(Option::is_some) => None,
        };
        let cpu_ms = u64::try_from(thread_cpu().saturating_sub(start).as_millis()).unwrap_or(u64::MAX);
        let from_stop = || {
            let (state, why) = stop.borrow().clone().unwrap_or(("failed", "stopped".into()));
            Outcome { state, result: None, error: Some(why), cpu_ms }
        };
        match ended {
            None => from_stop(),
            Some(Ok(Ok(out))) if out.len() > MAX_RESULT_BYTES => Outcome {
                state: "failed",
                result: None,
                error: Some(format!(
                    "the return value is {} bytes, over the {MAX_RESULT_BYTES} a script may return",
                    out.len()
                )),
                cpu_ms,
            },
            Some(Ok(Ok(out))) => Outcome { state: "done", result: Some(out), error: None, cpu_ms },
            Some(_) if over_cpu.load(Ordering::SeqCst) => Outcome {
                state: "failed",
                result: None,
                error: Some(format!(
                    "script_cpu_ms: the script used over {} ms of CPU; waiting on workers does not count, so this is code that computes or loops",
                    cpu_limit.as_millis()
                )),
                cpu_ms,
            },
            Some(_) if stop.borrow().is_some() => from_stop(),
            Some(r) => {
                let e = match r {
                    Ok(Err(e)) => e,
                    Err(e) => e.to_string(),
                    Ok(Ok(out)) => out,
                };
                Outcome { state: "failed", result: None, error: Some(cut(e.trim(), MAX_ERROR_CHARS)), cpu_ms }
            }
        }
    })
}

impl Daemon {
    /// `script_run`: start a script as its caller. Answers at once with the run, or with
    /// `wait_s` once it ends within that time.
    pub(super) async fn script_run(self: &Arc<Self>, p: RunParams) -> RpcResult {
        if p.code.len() > MAX_CODE_BYTES {
            return Err(RpcError::app(
                "code_too_long",
                format!("the code is {} bytes, over the {MAX_CODE_BYTES} a script may have", p.code.len()),
            ));
        }
        if p.code.trim().is_empty() {
            return Err(RpcError::app("no_code", "the script is empty".to_owned()));
        }
        self.actor(&p.caller)?;
        let id = self.begin_script(&p.caller, &p.code, None)?;
        if p.wait_s > 0 {
            self.until_script_ends(&id, p.wait_s).await;
        }
        self.script_view(&id, false)
    }

    /// A schedule's run of a script, as the human (DESIGN.md 16.34). Returns the run id.
    pub(super) fn start_scheduled_script(self: &Arc<Self>, schedule: &str, id: i64, code: &str, permissions: String) -> Result<String, RpcError> {
        let scheduled = Scheduled { schedule: schedule.to_owned(), id, permissions, workers: Vec::new() };
        self.begin_script(HUMAN, code, Some(scheduled))
    }

    fn begin_script(self: &Arc<Self>, caller: &str, code: &str, scheduled: Option<Scheduled>) -> Result<String, RpcError> {
        let limits = self.live.get().limits;
        let id = Uuid::now_v7().to_string();
        let (stop, stopped) = watch::channel(None);
        {
            let mut live = self.scripts.lock();
            let mine = live.values().filter(|r| r.caller == caller && r.scheduled.is_none()).count();
            if scheduled.is_none() && mine >= usize::from(limits.script_runs) {
                return Err(RpcError::app(
                    "script_limit",
                    format!(
                        "{caller} has {mine} scripts running, and script_runs is {}; wait for one or cancel it",
                        limits.script_runs
                    ),
                ));
            }
            self.store()
                .add_script(&id, caller, code, OffsetDateTime::now_utc())
                .map_err(store_err)?;
            let schedule = scheduled.as_ref().map(|s| s.schedule.clone());
            live.insert(id.clone(), LiveRun { caller: caller.to_owned(), stop, scheduled });
            drop(live);
            // An event, so the consoles and `fleetos events` see it (DESIGN.md 16.34).
            let head = cut(code.trim().lines().next().unwrap_or(""), 80);
            self.script_event(&id, "script_started", json!({ "run": id, "caller": caller, "code_head": head, "schedule": schedule }));
        }
        self.note_activity();
        self.clone().start_script(id.clone(), caller.to_owned(), code.to_owned(), limits, stopped);
        Ok(id)
    }

    fn start_script(self: Arc<Self>, id: String, caller: String, code: String, limits: Limits, stopped: watch::Receiver<Stop>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<HostCall>();
        let (done, outcome) = oneshot::channel::<Outcome>();
        let cpu_limit = Duration::from_millis(limits.script_cpu_ms.into());
        let js_stop = stopped.clone();
        let started = std::thread::Builder::new()
            .name(format!("fleetos-script-{}", &id[id.len().saturating_sub(8)..]))
            .spawn(move || {
                let _ = done.send(run_js(&code, tx, js_stop, cpu_limit));
            });
        let calls = Arc::new(AtomicU32::new(0));
        if let Err(e) = started {
            self.end_script(&id, &caller, Outcome {
                state: "failed",
                result: None,
                error: Some(format!("could not start the script's thread: {e}")),
                cpu_ms: 0,
            }, 0);
            return;
        }
        // Answer the script's calls, each on its own task, until its thread lets go of them.
        let d = self.clone();
        let (serve_id, serve_caller, serve_calls) = (id.clone(), caller.clone(), calls.clone());
        let serve_stop = stopped.clone();
        tokio::spawn(async move {
            let mut logs = 0u32;
            while let Some(call) = rx.recv().await {
                match call {
                    HostCall::Log(text) => {
                        logs += 1;
                        if logs <= MAX_LOG_STEPS {
                            d.script_step(&serve_id, "log", &text);
                        } else if logs == MAX_LOG_STEPS + 1 {
                            d.script_step(&serve_id, "log", "(more console.log lines were left out)");
                        }
                    }
                    HostCall::Tool { name, args, reply } => {
                        let n = serve_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if n > limits.script_calls {
                            let why = format!("script_calls: the script made more than {} fleetos calls", limits.script_calls);
                            d.stop_script(&serve_id, "failed", why.clone());
                            let _ = reply.send(Err(why));
                            continue;
                        }
                        let (d, id, caller) = (d.clone(), serve_id.clone(), serve_caller.clone());
                        let mut stop = serve_stop.clone();
                        tokio::spawn(async move {
                            let answer = tokio::select! {
                                a = d.script_call(&id, &caller, &name, args) => a,
                                _ = stop.wait_for(Option::is_some) => Err("the script was stopped".into()),
                            };
                            let _ = reply.send(answer);
                        });
                    }
                }
            }
        });
        // Wait for its end, and stop it at its wall time.
        tokio::spawn(async move {
            let wall = Duration::from_secs(limits.script_wall_s.into());
            let mut outcome = outcome;
            let ended = match tokio::time::timeout(wall, &mut outcome).await {
                Ok(o) => o,
                Err(_) => {
                    self.stop_script(&id, "failed", format!("script_wall_s: the script ran over {} s", limits.script_wall_s));
                    outcome.await
                }
            };
            let ended = ended.unwrap_or(Outcome {
                state: "failed",
                result: None,
                error: Some("the script's thread ended without an outcome".into()),
                cpu_ms: 0,
            });
            self.end_script(&id, &caller, ended, calls.load(Ordering::SeqCst));
        });
    }

    /// One `fleetos` call of a script, as its caller.
    async fn script_call(self: &Arc<Self>, id: &str, caller: &str, name: &str, args: Value) -> Result<Value, String> {
        let shown = cut(&args.to_string(), MAX_STEP_CHARS);
        let answer = if name == "done" {
            self.script_done(caller, &args).await
        } else if !SCRIPT_TOOLS.contains(&name) {
            Err(format!("fleetos.{name} is not available in a script"))
        } else {
            let scheduled = self.scripts.lock().get(id).and_then(|r| r.scheduled.clone());
            match tools::request_of(name, args, 0) {
                Ok(req) => {
                    let mut params = req.params;
                    if req.as_caller {
                        params["as"] = json!(caller);
                    }
                    // A scheduled run's worker is headless (its TUI could wait on a dialog
                    // nobody sees) and runs with the schedule's permissions (DESIGN.md 16.30).
                    if let Some(s) = scheduled.as_ref().filter(|_| req.method == "spawn") {
                        params["interactive"] = json!(false);
                        if params.get("permissions").is_none_or(Value::is_null) {
                            params["permissions"] = json!(s.permissions);
                        }
                    }
                    let method = req.method;
                    let req = Request { id: Value::Null, method: method.to_owned(), params };
                    let answer = Box::pin(self.dispatch(req, &mut None)).await.map_err(|e| refusal_text(&e));
                    if method == "spawn"
                        && let Ok(v) = &answer
                        && let Some(worker) = v["name"].as_str()
                        && let Some(run) = self.scripts.lock().get_mut(id)
                        && let Some(s) = run.scheduled.as_mut()
                    {
                        s.workers.push(worker.to_owned());
                    }
                    answer
                }
                Err(e) => Err(e),
            }
        };
        let said = match &answer {
            Ok(v) => cut(&v.to_string(), MAX_STEP_CHARS),
            Err(e) => format!("error: {}", cut(e, MAX_STEP_CHARS)),
        };
        self.script_step(id, "call", &format!("{name}({shown}) -> {said}"));
        answer
    }

    /// `fleetos.done(task)`: the task's result once it has ended, woken by its events.
    async fn script_done(self: &Arc<Self>, caller: &str, args: &Value) -> Result<Value, String> {
        let task = args
            .get("task")
            .and_then(Value::as_str)
            .ok_or("fleetos.done needs a task id, or what fleetos.dispatch returned")?;
        loop {
            let changed = self.notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let req = Request {
                id: Value::Null,
                method: "result".into(),
                params: json!({ "as": caller, "task": task }),
            };
            let r = Box::pin(self.dispatch(req, &mut None)).await.map_err(|e| refusal_text(&e))?;
            if matches!(r["state"].as_str(), Some("done" | "failed" | "cancelled")) {
                return Ok(r);
            }
            changed.await;
        }
    }

    fn script_step(self: &Arc<Self>, id: &str, kind: &str, text: &str) {
        let text = cut(text, MAX_STEP_CHARS * 2);
        if let Err(e) = self.store().add_script_step(id, kind, &text, OffsetDateTime::now_utc()) {
            eprintln!("fleetosd: could not record a step of script {id}: {e}");
        }
        // Wakes a console that shows this run; `script_ended` says the end.
        if kind != "end" {
            self.script_event(id, "script_step", json!({ "run": id, "step": kind }));
        }
        self.notify.notify_waiters();
    }

    /// An event of a run, under the name `script`, its task the run id.
    fn script_event(self: &Arc<Self>, id: &str, kind: &str, data: Value) {
        self.event_of(Uuid::parse_str(id).ok(), "script", None, kind, data);
    }

    /// Stop a running script from outside its JavaScript; the first reason given stands.
    fn stop_script(&self, id: &str, state: &'static str, why: String) {
        if let Some(run) = self.scripts.lock().get(id) {
            run.stop.send_if_modified(|s| {
                if s.is_some() {
                    return false;
                }
                *s = Some((state, why));
                true
            });
        }
    }

    fn end_script(self: &Arc<Self>, id: &str, caller: &str, o: Outcome, calls: u32) {
        let said = match (&o.result, &o.error) {
            (_, Some(e)) => e.clone(),
            (Some(r), None) => r.clone(),
            (None, None) => String::new(),
        };
        // Its effects first, the run's end last: whoever sees the run ended sees them too.
        let scheduled = self.scripts.lock().remove(id).and_then(|r| r.scheduled);
        if let Some(s) = &scheduled {
            for w in &s.workers {
                let _ = self.kill_worker(super::control::KillParams::by_human(w));
            }
            self.scheduled_script_ended(&s.schedule, s.id, o.state, &cut(&said, MAX_STEP_CHARS * 5));
        }
        let ended = self.store().end_script(
            id,
            o.state,
            o.result.as_deref(),
            o.error.as_deref(),
            calls,
            o.cpu_ms,
            OffsetDateTime::now_utc(),
        );
        if let Err(e) = ended {
            eprintln!("fleetosd: could not record the end of script {id}: {e}");
        }
        let step = if said.is_empty() { o.state.to_owned() } else { format!("{}: {said}", o.state) };
        self.script_step(id, "end", &step);
        self.script_event(id, "script_ended", json!({ "run": id, "caller": caller, "state": o.state, "text": cut(&said, 200) }));
        if scheduled.is_none() {
            self.tell_script_end(id, caller, o.state, o.result.as_deref(), o.error.as_deref());
        }
        self.notify.notify_waiters();
        self.activity_ended();
    }

    /// The caller hears how its script ended: an agent as mail on thread = the run id, the
    /// person through `[notify]` when it did not end done.
    fn tell_script_end(self: &Arc<Self>, id: &str, caller: &str, state: &str, result: Option<&str>, error: Option<&str>) {
        let text = match (result, error) {
            (_, Some(e)) => format!("script {id} {state}: {e}"),
            (Some(r), None) => format!("script {id} {state}: {r}"),
            (None, None) => format!("script {id} {state}"),
        };
        if caller == HUMAN {
            if state != "done" {
                self.notify_human(json!({ "kind": "script_run", "run": id, "outcome": state, "text": text }));
            }
            return;
        }
        let mut env = Envelope::new(
            Address::Endpoint { name: "fleetos.script".into(), host: None },
            Address::Endpoint { name: caller.to_owned(), host: None },
            MessageKind::Tell,
            text,
        );
        if let Ok(thread) = Uuid::parse_str(id) {
            env.thread = thread;
        }
        env.data = Some(json!({ "mail": "script_ended", "run": id, "state": state }));
        self.mail_supervisor(caller, env);
    }

    async fn until_script_ends(&self, id: &str, wait_s: u64) {
        self.until_script_moves(id, wait_s, None).await;
    }

    /// Wait until the run has ended, or with `after` has a step past that one; at most
    /// `wait_s` (50 s), woken by the daemon's changes.
    async fn until_script_moves(&self, id: &str, wait_s: u64, after: Option<i64>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_s.min(MAX_WAIT_S));
        loop {
            let changed = self.notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.scripts.lock().contains_key(id) {
                return;
            }
            if let Some(seq) = after {
                let last = self.store().script_steps(id).ok().and_then(|s| s.last().map(|x| x.seq));
                if last.is_some_and(|l| l > seq) {
                    return;
                }
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return;
            }
        }
    }

    /// A run as `scripts` and `script_run` answer: its fields, the return value as JSON, and
    /// with `steps` what it did.
    fn script_view(&self, id: &str, steps: bool) -> RpcResult {
        let run = self
            .store()
            .script(id)
            .map_err(store_err)?
            .ok_or_else(|| RpcError::app("unknown_script", format!("no script run {id}")))?;
        let mut v = json!({
            "run": run.id,
            "caller": run.caller,
            "state": run.state,
            "calls": run.calls,
            "cpu_ms": run.cpu_ms,
            "created_at": run.created_at.format(&time::format_description::well_known::Rfc3339).ok(),
            "ended_at": run.ended_at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        });
        if let Some(r) = &run.result {
            v["result"] = serde_json::from_str(r).unwrap_or_else(|_| json!(r));
        }
        if let Some(e) = &run.error {
            v["error"] = json!(e);
        }
        if steps {
            v["code"] = json!(run.code);
            let steps = self.store().script_steps(id).map_err(store_err)?;
            v["steps"] = serde_json::to_value(steps).unwrap_or_default();
        } else {
            v["code_head"] = json!(cut(run.code.trim().lines().next().unwrap_or(""), 80));
        }
        Ok(v)
    }

    /// `scripts`: the last runs, or one run with its steps (waiting up to `wait_s` for its end).
    pub(super) async fn scripts(&self, p: ScriptsParams) -> RpcResult {
        if let Some(id) = p.run {
            if p.wait_s > 0 {
                self.until_script_moves(&id, p.wait_s, p.after).await;
            }
            return self.script_view(&id, true);
        }
        let runs = self.store().scripts(None, p.limit.unwrap_or(20).min(200)).map_err(store_err)?;
        let views: Vec<Value> = runs.iter().filter_map(|r| self.script_view(&r.id, false).ok()).collect();
        Ok(json!({ "runs": views }))
    }

    /// Whether `cancel`'s task is a script run, running or not.
    pub(super) fn is_script(&self, params: &Value) -> bool {
        params.get("task").and_then(Value::as_str).is_some_and(|t| {
            self.scripts.lock().contains_key(t) || self.store().script(t).ok().flatten().is_some()
        })
    }

    /// `cancel` of a script: by its caller or the person. Its workers are left as they are.
    pub(super) fn script_cancel(&self, p: CancelParams) -> RpcResult {
        let owner = self.scripts.lock().get(&p.task).map(|r| r.caller.clone());
        match owner {
            None => {
                let state = self.store().script(&p.task).ok().flatten().map(|r| r.state);
                Ok(json!({ "ok": true, "state": state.unwrap_or_else(|| "ended".into()) }))
            }
            Some(c) if c == p.caller || p.caller == HUMAN => {
                self.stop_script(&p.task, "cancelled", format!("cancelled by {}", p.caller));
                Ok(json!({ "ok": true, "state": "cancelling" }))
            }
            Some(c) => Err(RpcError::app(
                "not_supervisor",
                format!("script {} is {c}'s; only {c} or the person may cancel it", p.task),
            )),
        }
    }

    /// On start: scripts the last daemon left running ended with it.
    pub(super) fn interrupt_scripts(self: &Arc<Self>) {
        let left = self.store().running_scripts().unwrap_or_default();
        for r in left {
            let why = "fleetosd ended during the run; its workers were restored, the script was not";
            let _ = self.store().end_script(&r.id, "interrupted", None, Some(why), r.calls, r.cpu_ms, OffsetDateTime::now_utc());
            self.tell_script_end(&r.id, &r.caller, "interrupted", None, Some(why));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::control::tests::daemon;

    async fn run(d: &Arc<Daemon>, code: &str) -> Value {
        let p = RunParams { caller: HUMAN.into(), code: code.into(), wait_s: 10 };
        d.script_run(p).await.expect("started")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_returns_what_it_computes_and_calls_fleetos_as_its_caller() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        let v = run(&d, "const s = await fleetos.status({}); console.log('workers', s.length); return { n: s.length, sum: 1 + 1 };").await;
        assert_eq!(v["state"], json!("done"), "{v}");
        assert_eq!(v["result"], json!({ "n": 0, "sum": 2 }));
        assert_eq!(v["calls"], json!(1));
        let full = d.script_view(v["run"].as_str().expect("ok"), true).expect("ok");
        let steps: Vec<&str> = full["steps"].as_array().expect("ok").iter().map(|s| s["text"].as_str().expect("ok")).collect();
        assert!(steps[0].starts_with("status({}) -> []"), "{steps:?}");
        assert_eq!(steps[1], "workers 0");
        assert!(steps[2].starts_with("done: "), "{steps:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn errors_fail_the_run_and_approve_is_not_a_script_tool() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        let v = run(&d, "throw new Error('boom')").await;
        assert_eq!(v["state"], json!("failed"));
        assert!(v["error"].as_str().expect("ok").contains("boom"), "{v}");
        let v = run(&d, "try { await fleetos.approve({}) } catch (e) { return String(e) }").await;
        assert!(v["result"].as_str().expect("ok").contains("not a function"), "{v}");
        let v = run(&d, "try { await fleetos.done('nope') } catch (e) { return e.message }").await;
        assert!(v["result"].as_str().expect("ok").contains("UUID"), "{v}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_script_is_cancelled_and_the_caller_limit_holds() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        let mut runs = Vec::new();
        for _ in 0..3 {
            let p = RunParams { caller: HUMAN.into(), code: "await new Promise(() => {})".into(), wait_s: 0 };
            runs.push(d.script_run(p).await.expect("ok")["run"].as_str().expect("ok").to_owned());
        }
        let p = RunParams { caller: HUMAN.into(), code: "return 1".into(), wait_s: 0 };
        let refused = d.script_run(p).await.expect_err("refused");
        assert_eq!(refused.reason(), Some("script_limit"));
        for id in &runs {
            let c = d.script_cancel(CancelParams { caller: HUMAN.into(), task: id.clone() }).expect("ok");
            assert_eq!(c["state"], json!("cancelling"));
            d.until_script_ends(id, 5).await;
            let v = d.script_view(id, false).expect("ok");
            assert_eq!(v["state"], json!("cancelled"), "{v}");
        }
        assert!(!d.scripts.any());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn too_many_calls_fail_the_run() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        let v = run(&d, "for (let i = 0; i < 1000; i++) await fleetos.status({});").await;
        assert_eq!(v["state"], json!("failed"));
        assert!(v["error"].as_str().expect("ok").starts_with("script_calls"), "{v}");
    }

    #[test]
    fn cpu_counts_only_while_the_code_runs() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_stop, stopped) = watch::channel(None);
        let o = run_js("while (true) {}", tx, stopped, Duration::from_millis(100));
        assert_eq!(o.state, "failed");
        assert!(o.error.expect("ok").starts_with("script_cpu_ms"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_stop, stopped) = watch::channel(None);
        let o = run_js("return 'x'.repeat(200000)", tx, stopped, Duration::from_secs(5));
        assert!(o.error.unwrap_or_default().contains("over the"), "a big return value fails");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scheduled_script_records_its_run_and_output() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        let now = OffsetDateTime::now_utc();
        for (code, outcome, output) in [("return { ok: 5 }", "done", r#"{"ok":5}"#), ("throw new Error('red')", "failed", "Error: red")] {
            let id = d.store().add_run("nightly", now, Some(now), "running", None).expect("ok");
            let run = d.start_scheduled_script("nightly", id, code, "worktree".into()).expect("started");
            d.until_script_ends(&run, 10).await;
            let r = d.store().runs("nightly", 1).expect("ok").remove(0);
            assert_eq!(r.outcome, outcome);
            assert!(r.output.as_deref().is_some_and(|o| o.starts_with(output)), "{r:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_the_last_daemon_left_is_interrupted() {
        let home = tempfile::tempdir().expect("ok");
        let d = daemon(home.path());
        d.store().add_script("r1", HUMAN, "return 1", OffsetDateTime::now_utc()).expect("ok");
        d.interrupt_scripts();
        assert_eq!(d.store().script("r1").expect("ok").expect("ok").state, "interrupted");
    }
}
