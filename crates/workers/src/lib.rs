//! Persistent workers, DESIGN.md section 9: a long-lived agent process driven over its own
//! control protocol, normalized to one [`Command`] in / [`Event`] out model.
//!
//! | Kind | Process | Protocol |
//! |---|---|---|
//! | agy, opencode | `agy acp`, `opencode acp` | ACP (JSON-RPC 2.0) |
//! | claude | `claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio` (`--dangerously-skip-permissions` instead when bypassed) | stream-json + control requests |
//! | codex | `codex app-server` | codex app-server JSON-RPC |
//! | pi | `pi --mode rpc` | pi RPC (JSONL) |
//!
//! Every message shape here was checked against a real run of that CLI on 2026-11-27.
//! Each protocol is a pure state machine ([`Protocol`]): it takes parsed stdout lines and
//! commands, and returns lines to write plus events. [`spawn`] runs one over a child process.

mod acp;
mod claude;
mod codex;
mod pi;
#[cfg(unix)]
pub mod terminal;
pub mod probe;
pub mod result;

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fleetos_proto::AgentKind;
use fleetos_proto::agent::Driver;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const KILL_CANCEL_WAIT: Duration = Duration::from_secs(10);
pub(crate) const KILL_TERM_WAIT: Duration = Duration::from_secs(5);

/// The fleetos MCP server to attach to the worker, so it can talk to other agents.
#[derive(Debug, Clone)]
pub struct Mcp {
    pub exe: PathBuf,
    pub env: Vec<(String, String)>,
}

/// What a worker is told about the MCP servers in its CLI's own config, of which it starts
/// only those the user chose. How each kind is told is its driver's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMcp {
    /// claude, which starts none of them: a file defining those it keeps.
    pub config: Option<PathBuf>,
    /// claude: the servers of `config` whose every tool is allowed without asking
    /// (`--allowedTools mcp__<server>`); `[workers] mcp_allow`.
    pub allow: Vec<String>,
    /// The other kinds, which start all of them: the names to leave out.
    pub off: Vec<String>,
    /// pi: a config directory of its own for `PI_CODING_AGENT_DIR`, the same as the user's but
    /// with an `mcp.json` of only fleetos and the servers kept, so the others never start.
    pub agent_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub user_mcp: UserMcp,
    /// claude starts every MCP server of the user's own session, plugins' and claude.ai's
    /// included: no `--strict-mcp-config` (spawn `mcp: "all"`).
    pub mcp_all: bool,
    /// The worker's name, which its process and all it runs get as `FLEETOS_WORKER`.
    pub name: String,
    pub kind: AgentKind,
    /// The CLI to run (absolute path or name on PATH).
    pub program: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Existing agent session to continue after a daemon restart.
    pub resume: Option<String>,
    pub mcp: Option<Mcp>,
    /// Variables the agent needs that fleetosd's own environment lacks.
    pub env: Vec<(String, String)>,
    /// The worker runs with its CLI's own permission bypass, so no approval reaches fleetosd
    /// (spawn `permissions: "bypass"`, DESIGN.md section 11).
    pub bypass: bool,
    /// Options of the program's own, after every argument of FleetOS's, each as it is
    /// (specs/agent-args.md).
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Start a turn.
    Prompt(String),
    /// Redirect the running turn. Native for codex and pi; for the others the running turn is
    /// interrupted and the text starts a new turn, as one continuous task.
    Steer(String),
    /// Abort the running turn; the session stays usable.
    Cancel,
    /// End a turn that waits on background jobs as done, with the text it has, and stop those
    /// jobs. Nothing for a CLI that does not wait on background jobs.
    StopBackground,
    /// Answer a permission request from [`Event::ApprovalNeeded`].
    Answer {
        request: String,
        allow: bool,
        note: Option<String>,
    },
    /// Leave a request from [`Event::TypedApproval`] to the person at the worker's own
    /// permission dialog (specs/typed-prompt.md). Only a terminal worker sends it.
    Defer { request: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Cancelled,
    Failed,
}

/// Tokens and cost of one turn, as the CLI reported them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usage {
    /// Input tokens that did not come through the prompt cache.
    pub input_tokens: u64,
    /// Output tokens, reasoning included.
    pub output_tokens: u64,
    /// Input tokens read from or written to the prompt cache.
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// Add `more` to a running sum that stays `None` until something was reported.
    pub fn merge(sum: &mut Option<Usage>, more: Option<Usage>) {
        let Some(more) = more else { return };
        match sum {
            None => *sum = Some(more),
            Some(s) => {
                s.input_tokens += more.input_tokens;
                s.output_tokens += more.output_tokens;
                s.cached_tokens += more.cached_tokens;
                s.cost_usd = match (s.cost_usd, more.cost_usd) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
            }
        }
    }
}

/// A token count at `key`, 0 when absent.
fn count(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The worker accepted its setup and can take a prompt. `model` is the one the CLI says it
    /// runs, `None` when it has not said.
    Ready {
        session: Option<String>,
        model: Option<String>,
    },
    /// The agent started a tool call. `call` is the CLI's id of it, empty when it gives none;
    /// `full` its input where `detail` is cut.
    Tool { call: String, name: String, detail: String, full: Option<String> },
    /// A tool call ended (specs/conversation.md R-008). `text` is what it gave, without the
    /// `left_out` bytes of its middle; `size` how long it was.
    ToolEnd {
        call: String,
        ok: Option<bool>,
        text: String,
        size: usize,
        left_out: usize,
        diff: Vec<result::FileDiff>,
    },
    /// What the agent wrote between its tool calls: its narration of the work. `before` is the
    /// call that followed it, when the words were only found after that call was reported.
    Said { text: String, before: Option<String> },
    /// The tokens the agent's last model call read: how big its context is now.
    Context { tokens: u64 },
    /// The agent wants permission for a tool call; answer with [`Command::Answer`].
    ApprovalNeeded {
        request: String,
        tool: String,
        /// Shortened for display.
        detail: String,
        /// The whole request, for a decision that must see all of it (the approval policy).
        full: String,
    },
    /// As [`Event::ApprovalNeeded`], but in a turn a person typed in the worker's own terminal
    /// (specs/typed-prompt.md): a person is at the pane, so what the policy holds is left to
    /// them with [`Command::Defer`], and what it allows is answered with [`Command::Answer`].
    TypedApproval {
        request: String,
        tool: String,
        detail: String,
        full: String,
    },
    /// A turn ended. `text` is the agent's final message of the turn.
    TurnEnded {
        outcome: Outcome,
        text: String,
        usage: Option<Usage>,
    },
    /// Something worth showing that is not a state change (protocol error, steer, model not set).
    Note { text: String },
    /// A turn's final text has arrived but it stays open for background jobs (their
    /// descriptions). Emitted once per wait; the daemon bounds that wait.
    BackgroundWait { jobs: Vec<String> },
    /// A permission request from [`Event::ApprovalNeeded`] was answered elsewhere, by a person
    /// in the worker's own terminal: it needs no answer any more.
    ApprovalSettled { request: String },
    /// The process ended.
    Exited { code: Option<i32>, stderr: String },
}

/// Lines to write and events to emit, produced by one protocol step.
#[derive(Debug, Default)]
pub struct Out {
    pub writes: Vec<Value>,
    pub events: Vec<Event>,
}

impl Out {
    fn write(&mut self, v: Value) {
        self.writes.push(v);
    }
    fn event(&mut self, e: Event) {
        self.events.push(e);
    }
}

pub trait Protocol: Send {
    /// argv after the program name.
    fn args(&self) -> Vec<String>;
    /// Extra env for the process.
    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Whether a turn is currently running in the worker process.
    fn is_busy(&self) -> bool {
        false
    }
    fn on_start(&mut self, out: &mut Out);
    fn on_line(&mut self, line: Value, out: &mut Out);
    fn on_command(&mut self, cmd: Command, out: &mut Out);
}

/// Turn bookkeeping shared by every protocol.
#[derive(Debug, Default)]
struct Turn {
    busy: bool,
    text: String,
    cancelling: bool,
    /// Steer by interrupt: the prompt to start once the interrupted turn has ended.
    after: Option<String>,
    /// Usage so far; a steer by interrupt carries it into the follow-up turn.
    usage: Option<Usage>,
}

impl Turn {
    fn start(&mut self) {
        self.busy = true;
        self.text.clear();
        self.cancelling = false;
    }

    /// End the turn. Returns the follow-up prompt when this end was a steer, in which case the
    /// task continues and no `TurnEnded` is emitted.
    fn end(
        &mut self,
        outcome: Outcome,
        text: String,
        usage: Option<Usage>,
        out: &mut Out,
    ) -> Option<String> {
        self.busy = false;
        Usage::merge(&mut self.usage, usage);
        if let Some(next) = self.after.take() {
            out.event(Event::Note {
                text: "steered: interrupted the turn, continuing with the new instruction".into(),
            });
            return Some(next);
        }
        let outcome = if self.cancelling && outcome != Outcome::Failed {
            Outcome::Cancelled
        } else {
            outcome
        };
        self.cancelling = false;
        out.event(Event::TurnEnded {
            outcome,
            text,
            usage: self.usage.take(),
        });
        None
    }
}

pub fn protocol(spec: &Spec) -> Box<dyn Protocol> {
    match spec.kind.agent().driver {
        // One that is only held is refused before it gets here.
        Driver::Acp | Driver::Held => Box::new(acp::Acp::new(spec)),
        Driver::Claude => Box::new(claude::Claude::new(spec)),
        Driver::Codex => Box::new(codex::Codex::new(spec)),
        Driver::Pi => Box::new(pi::Pi::new(spec)),
    }
}

/// The prompt that tells a worker to go on after one of its requests was denied, when the agent
/// cannot be told in the answer itself. What was denied stays denied in any form; the rest of
/// what that call did (the `git add` and `git commit` before a held `git push`) still runs.
pub(crate) fn go_on_after_denial(why: &str) -> String {
    format!(
        "A request of yours was denied: {why}\nDo not run what was denied, in this or any other \
         form. If that call also did other things the task needs, do those now, each on its \
         own. Then end your turn with your report."
    )
}

/// Whether `Command::Steer` changes the running turn in place rather than interrupting it.
/// The chat of AgentOS does; over ACP it cannot.
pub fn native_steer(kind: AgentKind, in_terminal: bool) -> bool {
    kind.agent().steers || (in_terminal && kind == AgentKind::Agentos)
}

/// Whether the agent asks its host before risky tool calls. pi runs tools without asking a
/// host; opencode asks for shell commands and edits because its driver configures it to.
pub fn asks_approval(kind: AgentKind) -> bool {
    kind.agent().asks
}

/// A running worker: send commands, receive events. Dropping `commands` or calling `kill`
/// ends the process.
pub struct Handle {
    pub commands: mpsc::UnboundedSender<Command>,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub kill: tokio::sync::oneshot::Sender<()>,
    /// The process group the agent and its children run in (its own, on unix).
    pub pgid: Option<u32>,
    /// A terminal worker's PTY, to attach to.
    #[cfg(unix)]
    pub terminal: Option<std::sync::Arc<terminal::Terminal>>,
}

/// End a process group now, for a caller that cannot wait on its driver (the daemon stopping):
/// TERM, then KILL whatever is left after `wait`.
#[cfg(unix)]
pub fn reap_group(pgid: u32, wait: Duration) {
    let pgid = Some(pgid);
    kill_group(pgid, rustix::process::Signal::TERM);
    let end = std::time::Instant::now() + wait;
    while group_alive(pgid) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    kill_group(pgid, rustix::process::Signal::KILL);
}

#[cfg(unix)]
fn pgid_pid(pgid: Option<u32>) -> Option<rustix::process::Pid> {
    pgid.and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
}

#[cfg(unix)]
pub(crate) fn kill_group(pgid: Option<u32>, sig: rustix::process::Signal) {
    if let Some(pid) = pgid_pid(pgid) {
        let _ = rustix::process::kill_process_group(pid, sig);
    }
}

#[cfg(unix)]
fn group_alive(pgid: Option<u32>) -> bool {
    pgid_pid(pgid).is_some_and(|pid| rustix::process::test_kill_process_group(pid).is_ok())
}

async fn flush_out(
    out: &mut Out,
    stdin: &mut Option<tokio::process::ChildStdin>,
    ev_tx: &mpsc::UnboundedSender<Event>,
) {
    if let Some(w_in) = stdin.as_mut() {
        for w in out.writes.drain(..) {
            let mut buf = serde_json::to_vec(&w).unwrap_or_default();
            buf.push(b'\n');
            if w_in.write_all(&buf).await.is_err() {
                break;
            }
        }
        let _ = w_in.flush().await;
    } else {
        out.writes.clear();
    }
    for e in out.events.drain(..) {
        let _ = ev_tx.send(e);
    }
}

pub fn spawn(spec: &Spec) -> std::io::Result<Handle> {
    spawn_as(spec, true)
}

/// Like [`spawn`], for a process that answers asks and is no worker (a warm answerer, DESIGN.md
/// section 16.9): it gets no `FLEETOS_WORKER`, so the `fleetos` CLI in it does not act as one.
pub fn spawn_answerer(spec: &Spec) -> std::io::Result<Handle> {
    spawn_as(spec, false)
}

/// The company behind a worker's model, for `FLEETOS_PROVIDER`. agy, opencode and pi can run
/// other vendors' models, so the model name decides where it can.
pub fn provider(kind: AgentKind, model: Option<&str>) -> String {
    let known = |name: &str| match name.to_ascii_lowercase().as_str() {
        "anthropic" => Some("Anthropic"),
        "openai" => Some("OpenAI"),
        "google" => Some("Google"),
        _ => None,
    };
    let agent = kind.agent();
    let lower = model.unwrap_or_default().to_ascii_lowercase();
    let of_model = agent.provider_of.iter().find(|(start, _)| lower.starts_with(start.as_str()));
    match of_model.map(|(_, p)| p).or(agent.provider.as_ref()) {
        Some(p) => p.clone(),
        None => match model.and_then(|m| m.split_once('/')).map(|(p, _)| p) {
            Some(p) if !p.is_empty() => known(p).unwrap_or(p).into(),
            _ => "unknown".into(),
        },
    }
}

fn spawn_as(spec: &Spec, worker: bool) -> std::io::Result<Handle> {
    let mut proto = protocol(spec);
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(proto.args())
        .args(&spec.args)
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .envs(proto.env())
        .current_dir(&spec.cwd)
        .env("PWD", &spec.cwd)
        // Driven by fleetosd: `fleetos hook` stays quiet in it (DESIGN.md section 8).
        .env("FLEETOS_MANAGED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if worker {
        // The `fleetos` CLI in its shells and tools acts as this worker (DESIGN.md section 10).
        cmd.env("FLEETOS_WORKER", &spec.name);
        cmd.env("FLEETOS_PROVIDER", provider(spec.kind, spec.model.as_deref()));
        cmd.env("FLEETOS_MODEL", spec.model.as_deref().unwrap_or("default"));
    } else {
        cmd.env_remove("FLEETOS_WORKER");
        // As the one-shot wake: on the process too, so a fleetos server the agent takes from its
        // own config (agy) still answers as this endpoint, with these hops.
        if let Some(m) = &spec.mcp {
            cmd.envs(m.env.iter().map(|(k, v)| (k, v)));
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pgid = child.id();
    let mut stdin = Some(
        child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("no stdin"))?,
    );
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("no stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("no stderr"))?;
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
    let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();

    // Keep only the tail of stderr; read it all so the child never blocks on a full pipe.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        let s = String::from_utf8_lossy(&buf).into_owned();
        let tail: String = s
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        tail
    });

    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut out = Out::default();
        proto.on_start(&mut out);
        let mut commands_open = true;
        let mut killed = false;
        loop {
            flush_out(&mut out, &mut stdin, &ev_tx).await;
            tokio::select! {
                // In this order: a task given just before the kill is begun, so that it is
                // cancelled and not left without an end.
                biased;
                cmd = cmd_rx.recv(), if commands_open => match cmd {
                    Some(c) => proto.on_command(c, &mut out),
                    None => commands_open = false,
                },
                _ = &mut kill_rx => {
                    killed = true;
                    break;
                }
                line = lines.next_line() => match line {
                    Ok(Some(l)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                            proto.on_line(v, &mut out);
                        }
                    }
                    _ => break,
                },
            }
        }
        if killed && proto.is_busy() {
            proto.on_command(Command::Cancel, &mut out);
            flush_out(&mut out, &mut stdin, &ev_tx).await;
            let cancel_deadline = tokio::time::Instant::now() + KILL_CANCEL_WAIT;
            while proto.is_busy() {
                match tokio::time::timeout_at(cancel_deadline, lines.next_line()).await {
                    Ok(Ok(Some(l))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                            proto.on_line(v, &mut out);
                            flush_out(&mut out, &mut stdin, &ev_tx).await;
                        }
                    }
                    _ => break,
                }
            }
        }
        drop(stdin);
        let term_deadline = tokio::time::Instant::now() + KILL_TERM_WAIT;
        let status = if killed {
            #[cfg(unix)]
            kill_group(pgid, rustix::process::Signal::TERM);
            #[cfg(not(unix))]
            let _ = child.start_kill();
            let status = match tokio::time::timeout_at(term_deadline, child.wait()).await {
                Ok(res) => res.ok(),
                Err(_) => {
                    #[cfg(unix)]
                    kill_group(pgid, rustix::process::Signal::KILL);
                    let _ = child.start_kill();
                    child.wait().await.ok()
                }
            };
            #[cfg(unix)]
            {
                while group_alive(pgid) {
                    if tokio::time::Instant::now() >= term_deadline {
                        kill_group(pgid, rustix::process::Signal::KILL);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            status
        } else {
            match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(res) => {
                    #[cfg(unix)]
                    kill_group(pgid, rustix::process::Signal::TERM);
                    res.ok()
                }
                Err(_) => {
                    #[cfg(unix)]
                    kill_group(pgid, rustix::process::Signal::TERM);
                    #[cfg(not(unix))]
                    let _ = child.start_kill();
                    match tokio::time::timeout(KILL_TERM_WAIT, child.wait()).await {
                        Ok(res) => res.ok(),
                        Err(_) => {
                            #[cfg(unix)]
                            kill_group(pgid, rustix::process::Signal::KILL);
                            let _ = child.start_kill();
                            child.wait().await.ok()
                        }
                    }
                }
            }
        };
        let stderr = match tokio::time::timeout(Duration::from_secs(2), stderr_task).await {
            Ok(Ok(s)) => s,
            _ => {
                #[cfg(unix)]
                kill_group(pgid, rustix::process::Signal::KILL);
                String::new()
            }
        };
        let _ = ev_tx.send(Event::Exited {
            code: status.and_then(|s| s.code()),
            stderr,
        });
    });

    Ok(Handle {
        commands: cmd_tx,
        events: ev_rx,
        kill: kill_tx,
        pgid,
        #[cfg(unix)]
        terminal: None,
    })
}

/// A value as text, whole: a string as itself, anything else as JSON.
fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn compact(v: &Value) -> String {
    let mut s = text_of(v);
    // Too long to keep whole: short fields first, so the path or command of a call survives the
    // cut and a file's whole content does not push it out (DESIGN.md 16.31). Still JSON.
    if s.chars().count() > 300
        && let Value::Object(m) = v
    {
        let mut fields: Vec<(String, String)> = m
            .iter()
            .map(|(k, v)| (Value::String(k.clone()).to_string(), v.to_string()))
            .collect();
        fields.sort_by_key(|(_, v)| v.len());
        let inner: Vec<String> = fields.iter().map(|(k, v)| format!("{k}:{v}")).collect();
        s = format!("{{{}}}", inner.join(","));
    }
    if s.chars().count() > 300 {
        let cut: String = s.chars().take(300).collect();
        format!("{cut}...")
    } else {
        s
    }
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_call_keeps_its_path_through_the_cut() {
        use serde_json::json;
        let input = json!({ "content": "x".repeat(1000), "file_path": "/p/wc.py" });
        let detail = compact(&input);
        assert!(detail.starts_with("{\"file_path\":\"/p/wc.py\","), "{detail}");
        let small = json!({ "description": "list", "command": "ls" });
        assert_eq!(compact(&small), small.to_string(), "a short one stays as it was");
    }

    /// Feed a protocol and collect everything it produced.
    pub(crate) fn run(p: &mut dyn Protocol, steps: Vec<Step>) -> (Vec<Value>, Vec<Event>) {
        let mut out = Out::default();
        p.on_start(&mut out);
        for s in steps {
            match s {
                Step::Line(v) => p.on_line(v, &mut out),
                Step::Cmd(c) => p.on_command(c, &mut out),
            }
        }
        (out.writes, out.events)
    }

    /// Real stdout lines of one CLI, captured on 2026-11-28 (tests/fixtures).
    pub(crate) fn captured(jsonl: &str) -> Vec<Value> {
        jsonl
            .lines()
            .map(|l| serde_json::from_str(l).expect("captured line"))
            .collect()
    }

    pub(crate) fn usages(events: &[Event]) -> Vec<Option<Usage>> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn usage(input: u64, output: u64, cached: u64, cost_usd: Option<f64>) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cost_usd,
        }
    }

    #[test]
    fn a_steered_turn_keeps_the_usage_of_the_interrupted_one() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.after = Some("new".into());
        t.end(
            Outcome::Cancelled,
            String::new(),
            Some(usage(1, 2, 3, Some(0.5))),
            &mut out,
        );
        t.start();
        t.end(
            Outcome::Done,
            String::new(),
            Some(usage(10, 20, 30, Some(0.25))),
            &mut out,
        );
        assert_eq!(usages(&out.events), [Some(usage(11, 22, 33, Some(0.75)))]);
    }

    pub(crate) enum Step {
        Line(Value),
        Cmd(Command),
    }

    /// Each kind is told in its own way to leave the user's other MCP servers out.
    #[test]
    fn only_the_chosen_mcp_servers_of_the_users_start() {
        let told = |kind, user_mcp| {
            let spec = Spec {
                mcp_all: false,
                user_mcp,
                ..spec(kind)
            };
            let p = protocol(&spec);
            (p.args().join(" "), p.env())
        };
        let kept = || UserMcp {
            config: Some("/h/worker-mcp/w.json".into()),
            ..UserMcp::default()
        };
        let off = || UserMcp {
            off: vec!["discord".into(), "chrome-devtools".into()],
            ..UserMcp::default()
        };
        let (args, _) = told(AgentKind::Claude, UserMcp::default());
        assert!(args.contains("--strict-mcp-config"), "{args}");
        assert!(!args.contains("--mcp-config"), "{args}");
        // `mcp: "all"`: every server of the user's session, claude.ai connectors too.
        let all = protocol(&Spec {
            mcp_all: true,
            ..spec(AgentKind::Claude)
        })
        .args()
        .join(" ");
        assert!(!all.contains("--strict-mcp-config"), "{all}");
        let (args, _) = told(AgentKind::Claude, kept());
        assert!(args.contains("--mcp-config /h/worker-mcp/w.json"), "{args}");
        assert!(!args.contains("mcp__jira"), "{args}");
        let allowed = UserMcp {
            allow: vec!["jira".into(), "memoryos".into()],
            ..kept()
        };
        let (args, _) = told(AgentKind::Claude, allowed);
        assert!(
            args.contains("--allowedTools mcp__jira --allowedTools mcp__memoryos"),
            "{args}"
        );

        let (args, _) = told(AgentKind::Codex, off());
        assert!(
            args.starts_with(
                "-c mcp_servers.discord.enabled=false -c mcp_servers.chrome-devtools.enabled=false"
            ),
            "{args}"
        );
        let (args, _) = told(AgentKind::Pi, off());
        assert!(
            args.contains("--exclude-tools mcp__discord__*,mcp__chrome_devtools__*"),
            "{args}"
        );
        let (_, env) = told(AgentKind::Opencode, off());
        let [(name, config)] = &env[..] else {
            panic!("{env:?}")
        };
        assert_eq!(name, "OPENCODE_CONFIG_CONTENT");
        let config: Value = serde_json::from_str(config).expect("json");
        assert_eq!(config["mcp"]["discord"]["enabled"], false);
        // No server to switch off: only the permission config opencode is always given.
        let (_, env) = told(AgentKind::Opencode, UserMcp::default());
        let config: Value = serde_json::from_str(&env[0].1).expect("json");
        assert!(config.get("mcp").is_none() && config.get("permission").is_some(), "{config}");

        let own_dir = UserMcp {
            agent_dir: Some("/h/worker-mcp/w.pi".into()),
            ..UserMcp::default()
        };
        let (args, env) = told(AgentKind::Pi, own_dir);
        assert!(!args.contains("--exclude-tools"), "{args}");
        assert_eq!(
            env,
            [(
                "PI_CODING_AGENT_DIR".to_owned(),
                "/h/worker-mcp/w.pi".to_owned()
            )]
        );
        assert_eq!(told(AgentKind::Pi, UserMcp::default()).1, Vec::new());
    }

    #[test]
    fn provider_follows_the_kind_then_the_model() {
        use super::provider;
        assert_eq!(provider(AgentKind::Claude, Some("opus")), "Anthropic");
        assert_eq!(provider(AgentKind::Codex, None), "OpenAI");
        assert_eq!(provider(AgentKind::Agy, None), "Google");
        assert_eq!(provider(AgentKind::Agy, Some("gemini-3")), "Google");
        assert_eq!(provider(AgentKind::Agy, Some("Claude-Sonnet")), "Anthropic");
        assert_eq!(
            provider(AgentKind::Opencode, Some("anthropic/x")),
            "Anthropic"
        );
        assert_eq!(provider(AgentKind::Opencode, Some("OpenAI/gpt")), "OpenAI");
        assert_eq!(provider(AgentKind::Pi, Some("google/gemini")), "Google");
        assert_eq!(
            provider(AgentKind::Pi, Some("opencode-go/glm")),
            "opencode-go"
        );
        assert_eq!(provider(AgentKind::Pi, Some("glm")), "unknown");
        assert_eq!(provider(AgentKind::Opencode, None), "unknown");
    }

    pub(crate) fn spec(kind: AgentKind) -> Spec {
        Spec {
            mcp_all: false,
            name: format!("{kind}.w.w1"),
            kind,
            program: kind.as_str().into(),
            cwd: "/w".into(),
            model: Some("m1".into()),
            effort: None,
            resume: None,
            mcp: None,
            env: Vec::new(),
            user_mcp: UserMcp::default(),
            bypass: false,
            args: Vec::new(),
        }
    }

    #[test]
    fn steer_by_interrupt_continues_the_task() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.after = Some("new".into());
        t.cancelling = true;
        assert_eq!(
            t.end(Outcome::Cancelled, "x".into(), None, &mut out),
            Some("new".into())
        );
        assert!(
            !out.events
                .iter()
                .any(|e| matches!(e, Event::TurnEnded { .. }))
        );
        t.start();
        assert_eq!(t.end(Outcome::Done, "y".into(), None, &mut out), None);
        assert_eq!(
            out.events.last(),
            Some(&Event::TurnEnded {
                outcome: Outcome::Done,
                text: "y".into(),
                usage: None,
            })
        );
    }

    #[test]
    fn a_cancel_marks_the_turn_cancelled() {
        let mut t = Turn::default();
        let mut out = Out::default();
        t.start();
        t.cancelling = true;
        t.end(Outcome::Done, String::new(), None, &mut out);
        assert_eq!(
            out.events.last(),
            Some(&Event::TurnEnded {
                outcome: Outcome::Cancelled,
                text: String::new(),
                usage: None,
            })
        );
    }
}
