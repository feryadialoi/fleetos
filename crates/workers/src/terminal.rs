//! Claude Code as a terminal worker: its real TUI runs in a PTY that fleetosd holds, so a person
//! can attach to it from any terminal (`fleetos attach`) while fleetosd drives it.
//!
//! fleetosd types into the PTY and learns what happens from three sources, none of them the
//! screen:
//!
//! - Claude Code's hooks, given with `--settings`, each running `fleetos terminal-hook <event>`,
//!   which hands the hook's input to this driver through fleetosd and prints its answer:
//!   `SessionStart` (session and transcript), `PreToolUse` (each tool call),
//!   `PermissionRequest` (an approval, answered by fleetosd's policy or supervisor, or left
//!   unanswered so Claude's own dialog waits for a person), `PostToolUse` and `Stop`.
//! - OSC 7501, the Program Status Protocol: Claude Code reports `idle`, `working`, `blocked`
//!   and `done` once its terminal answers the `?` query, which this driver does. `idle` is
//!   when the TUI takes input; `idle` during a turn means the turn was interrupted.
//! - The session transcript, read after each hook: what the agent said, its token use and
//!   context size.
//!
//! The one thing read off the screen is the folder trust dialog of a new folder, which no hook
//! sees: it is answered "trust".
//!
//! Checked on 2026-12-06 (Claude Code 2.1.337, Haiku) with a real run: the hooks above fire in
//! an interactive session started with `--permission-mode default` (in auto mode
//! `PermissionRequest` never fires); a `PermissionRequest` hook that prints nothing leaves the
//! native dialog up; OSC 7501 arrives as `state=idle|working|blocked|done:app=claude-code`, with
//! `kind=permission` and a base64 `msg` when blocked.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::{Command, Event, Handle, Outcome, Spec, Usage, compact, count, str_at, text_of};

/// The screen size while nobody is attached.
const ROWS: u16 = 40;
const COLS: u16 = 120;
/// Lines of scrollback kept for the screen model.
const SCROLLBACK: usize = 2000;
/// A TUI tells a paste and the Enter after it apart only when they arrive apart.
const PASTE_GAP: Duration = Duration::from_millis(300);
/// With no OSC 7501 from the CLI, how long after `SessionStart` it is taken to be ready.
const READY_FALLBACK: Duration = Duration::from_secs(10);
/// How long the hook of a held approval may wait for its answer.
const APPROVAL_HOOK_TIMEOUT_S: u64 = 86_400;

/// The hook events a terminal worker is started with.
pub const HOOK_EVENTS: [&str; 6] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
];

/// A terminal worker's PTY, shared by fleetosd's driver and everyone attached.
pub struct Terminal {
    inner: Mutex<Inner>,
    hooks: mpsc::UnboundedSender<HookCall>,
    /// The folder trust dialog has been answered, or the worker got past it.
    trusted: AtomicBool,
    /// The agent's side of the PTY closed: nothing more comes, and viewers are let go.
    closed: AtomicBool,
}

struct Inner {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    screen: vt100::Parser,
    viewers: Vec<Viewer>,
    next_id: u64,
    size: (u16, u16),
    /// Keys sent to the trust dialog, so a dialog that does not change is not pressed forever.
    trust_keys: u8,
    /// The dialog's chosen line when the last key went: no new key until the dialog has
    /// redrawn in answer to it.
    trust_seen: String,
}

struct Viewer {
    id: u64,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    size: (u16, u16),
}

struct HookCall {
    event: String,
    input: Value,
    reply: oneshot::Sender<String>,
}

impl Terminal {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A new viewer of `rows` x `cols`: it gets the screen as it is now, then everything the
    /// agent writes. The screen shrinks to the smallest viewer, so each one sees all of it.
    pub fn attach(&self, rows: u16, cols: u16) -> (u64, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id += 1;
        inner.viewers.push(Viewer {
            id,
            tx,
            size: (rows.max(1), cols.max(1)),
        });
        inner.redraw(id);
        if self.closed.load(Ordering::Relaxed) {
            // The screen as it was left, then the end.
            inner.viewers.retain(|v| v.id != id);
        } else {
            inner.fit();
        }
        (id, rx)
    }

    /// Keys from a viewer, as if typed in the agent's own terminal.
    pub fn input(&self, bytes: &[u8]) {
        let mut inner = self.lock();
        let _ = inner.writer.write_all(bytes);
        let _ = inner.writer.flush();
    }

    pub fn resize(&self, id: u64, rows: u16, cols: u16) {
        let mut inner = self.lock();
        if let Some(v) = inner.viewers.iter_mut().find(|v| v.id == id) {
            v.size = (rows.max(1), cols.max(1));
        }
        inner.fit();
    }

    pub fn detach(&self, id: u64) {
        let mut inner = self.lock();
        inner.viewers.retain(|v| v.id != id);
        inner.fit();
    }

    /// How many viewers are attached.
    pub fn viewers(&self) -> usize {
        self.lock().viewers.len()
    }

    /// The screen as plain text.
    pub fn screen(&self) -> String {
        self.lock().screen.screen().contents()
    }

    /// Hand a hook's input to the driver and wait for what the hook prints. Empty when the
    /// worker is gone.
    pub async fn hook(&self, event: &str, input: Value) -> String {
        let (reply, answer) = oneshot::channel();
        let call = HookCall {
            event: event.to_owned(),
            input,
            reply,
        };
        if self.hooks.send(call).is_err() {
            return String::new();
        }
        answer.await.unwrap_or_default()
    }

    fn write(&self, bytes: &[u8]) {
        self.input(bytes);
    }
}

impl Inner {
    /// Size the PTY to the smallest viewer, or back to the default with none, and redraw
    /// every viewer when that changed.
    fn fit(&mut self) {
        let size = self
            .viewers
            .iter()
            .map(|v| v.size)
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
            .unwrap_or((ROWS, COLS));
        if size == self.size {
            return;
        }
        self.size = size;
        let (rows, cols) = size;
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        self.screen.screen_mut().set_size(rows, cols);
        let ids: Vec<u64> = self.viewers.iter().map(|v| v.id).collect();
        for id in ids {
            self.redraw(id);
        }
    }

    /// Clear one viewer and draw the screen as it is now.
    fn redraw(&mut self, id: u64) {
        let mut frame = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
        frame.extend(self.screen.screen().contents_formatted());
        frame.extend(self.screen.screen().cursor_state_formatted());
        self.viewers
            .retain(|v| v.id != id || v.tx.send(frame.clone()).is_ok());
    }
}

/// One OSC 7501 report from the agent.
#[derive(Debug, Clone, PartialEq)]
struct Status {
    state: String,
}

/// The OSC 7501 bodies in `buf`, and where an unfinished one starts (to keep for the next
/// read). A body ends at BEL or ST.
fn osc_7501(buf: &[u8]) -> (Vec<String>, Option<usize>) {
    const START: &[u8] = b"\x1b]7501;";
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(i) = buf[at..].windows(START.len()).position(|w| w == START) {
        let start = at + i + START.len();
        match buf[start..].iter().position(|b| *b == 0x07 || *b == 0x1b) {
            Some(e) => {
                found.push(String::from_utf8_lossy(&buf[start..start + e]).into_owned());
                at = start + e;
            }
            None => return (found, Some(at + i)),
        }
    }
    // A start cut by the read: keep a tail that may be the beginning of one.
    let tail = buf.len().saturating_sub(START.len() - 1);
    let cut = (tail..buf.len()).find(|&i| START.starts_with(&buf[i..]));
    (found, cut)
}

fn status_of(body: &str) -> Option<Status> {
    body.split(':').find_map(|pair| {
        pair.strip_prefix("state=").map(|s| Status {
            state: s.to_owned(),
        })
    })
}

/// The agent's output: into the screen model, out to every viewer, and its OSC 7501 reports to
/// the driver. Ends when the PTY closes.
fn read_pty(
    term: Arc<Terminal>,
    mut reader: Box<dyn Read + Send>,
    status: mpsc::UnboundedSender<Status>,
) {
    let mut buf = [0u8; 8192];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = &buf[..n];
        carry.extend_from_slice(chunk);
        let (bodies, keep) = osc_7501(&carry);
        for body in bodies {
            if body == "?" {
                // fleetosd is the agent's terminal: it speaks the protocol.
                term.write(b"\x1b]7501;?\x1b\\");
            } else if let Some(s) = status_of(&body) {
                let _ = status.send(s);
            }
        }
        carry = match keep {
            Some(at) if carry.len() - at <= 4096 => carry.split_off(at),
            _ => Vec::new(),
        };
        let mut inner = term.lock();
        inner.screen.process(chunk);
        inner.viewers.retain(|v| v.tx.send(chunk.to_vec()).is_ok());
        if !term.trusted.load(Ordering::Relaxed) {
            answer_trust(&mut inner);
        }
    }
    term.closed.store(true, Ordering::Relaxed);
    // Dropping their senders ends every attached viewer.
    term.lock().viewers.clear();
}

/// A new folder shows Claude Code's trust dialog before anything else. Pick "trust" and
/// confirm; a few keys at most.
fn answer_trust(inner: &mut Inner) {
    let text = inner.screen.screen().contents();
    if !text.contains("trust this folder") || inner.trust_keys >= 6 {
        return;
    }
    let chosen = text
        .lines()
        .find(|l| l.trim_start().starts_with('❯'))
        .unwrap_or("");
    if chosen.is_empty() || chosen == inner.trust_seen {
        return;
    }
    inner.trust_seen = chosen.to_owned();
    let key: &[u8] = if chosen.contains("trust") || chosen.contains("Yes") {
        b"\r"
    } else {
        b"\x1b[B"
    };
    inner.trust_keys += 1;
    let _ = inner.writer.write_all(key);
    let _ = inner.writer.flush();
}

/// `claude` as a terminal worker. `exe` is the fleetos binary its hooks run, `home` the
/// FLEETOS_HOME they reach fleetosd through.
pub fn spawn(spec: &Spec, exe: &Path, home: &Path) -> std::io::Result<Handle> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(std::io::Error::other)?;
    let mut cmd = CommandBuilder::new(&spec.program);
    cmd.args(args(spec, exe));
    cmd.cwd(&spec.cwd);
    cmd.env("PWD", &spec.cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("FLEETOS_MANAGED", "1");
    cmd.env("FLEETOS_HOME", home);
    cmd.env("FLEETOS_WORKER", &spec.name);
    cmd.env(
        "FLEETOS_PROVIDER",
        crate::provider(spec.kind, spec.model.as_deref()),
    );
    cmd.env("FLEETOS_MODEL", spec.model.as_deref().unwrap_or("default"));
    // A daemon started from inside a Claude Code session must not make the worker think it is
    // nested in one.
    for var in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SSE_PORT",
    ] {
        cmd.env_remove(var);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(std::io::Error::other)?;
    drop(pair.slave);
    // The PTY's child leads a session of its own: its pid is its process group.
    let pgid = child.process_id();
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(std::io::Error::other)?;
    let writer = pair.master.take_writer().map_err(std::io::Error::other)?;

    let (hook_tx, hook_rx) = mpsc::unbounded_channel();
    let term = Arc::new(Terminal {
        inner: Mutex::new(Inner {
            writer,
            master: pair.master,
            screen: vt100::Parser::new(ROWS, COLS, SCROLLBACK),
            viewers: Vec::new(),
            next_id: 0,
            size: (ROWS, COLS),
            trust_keys: 0,
            trust_seen: String::new(),
        }),
        hooks: hook_tx,
        trusted: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });

    let (status_tx, status_rx) = mpsc::unbounded_channel();
    let t = term.clone();
    std::thread::spawn(move || read_pty(t, reader, status_tx));

    let (exit_tx, exit_rx) = oneshot::channel();
    std::thread::spawn(move || {
        let code = child.wait().ok().map(|s| s.exit_code() as i32);
        let _ = exit_tx.send(code);
    });

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (kill_tx, kill_rx) = oneshot::channel();
    let driver = Driver {
        term: term.clone(),
        ev: ev_tx,
        model: spec.model.clone(),
        ready: false,
        backlog: Vec::new(),
        session: None,
        transcript: None,
        offset: 0,
        turn: None,
        perms: HashMap::new(),
        next: 0,
        ready_by: None,
    };
    tokio::spawn(driver.run(cmd_rx, hook_rx, status_rx, kill_rx, exit_rx, pgid));
    Ok(Handle {
        commands: cmd_tx,
        events: ev_rx,
        kill: kill_tx,
        pgid,
        terminal: Some(term),
    })
}

/// argv after `claude`.
fn args(spec: &Spec, exe: &Path) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if spec.bypass {
        a.push("--dangerously-skip-permissions".into());
    } else {
        // Whatever the user's default mode, the policy sees every gated call.
        a.extend(["--permission-mode".into(), "default".into()]);
    }
    if let Some(m) = &spec.model {
        a.extend(["--model".into(), m.clone()]);
    }
    if let Some(s) = &spec.resume {
        a.extend(["--resume".into(), s.clone()]);
    }
    if let Some(e) = &spec.effort {
        a.extend(["--effort".into(), e.clone()]);
    }
    a.extend(["--settings".into(), hook_settings(exe).to_string()]);
    a.push("--strict-mcp-config".into());
    a.extend(crate::claude::mcp_args(
        spec.mcp.as_ref(),
        spec.user_mcp.config.as_deref(),
        &spec.user_mcp.allow,
    ));
    a
}

/// `--settings` that run `fleetos terminal-hook <event>` on each hook event.
fn hook_settings(exe: &Path) -> Value {
    let quoted = format!("'{}'", exe.display().to_string().replace('\'', r"'\''"));
    let mut hooks = serde_json::Map::new();
    for event in HOOK_EVENTS {
        let mut hook =
            json!({ "type": "command", "command": format!("{quoted} terminal-hook {event}") });
        if event == "PermissionRequest" {
            hook["timeout"] = json!(APPROVAL_HOOK_TIMEOUT_S);
        }
        let mut group = json!({ "hooks": [hook] });
        if matches!(event, "PreToolUse" | "PermissionRequest" | "PostToolUse") {
            group["matcher"] = json!("*");
        }
        hooks.insert(event.into(), json!([group]));
    }
    json!({ "hooks": hooks })
}

/// The running turn.
struct Turn {
    /// Started by fleetosd's prompt, not typed by a person in the terminal.
    ours: bool,
    cancelling: bool,
    /// A steer: the prompt to type once the interrupted turn has stopped, as the same task.
    after: Option<String>,
    /// The last thing the agent said.
    text: String,
    /// Usage per model message of this turn; a message's last transcript line has its total.
    usage: HashMap<String, Value>,
}

impl Turn {
    fn new(ours: bool) -> Turn {
        Turn {
            ours,
            cancelling: false,
            after: None,
            text: String::new(),
            usage: HashMap::new(),
        }
    }
}

struct Driver {
    term: Arc<Terminal>,
    ev: mpsc::UnboundedSender<Event>,
    model: Option<String>,
    ready: bool,
    backlog: Vec<Command>,
    session: Option<String>,
    transcript: Option<PathBuf>,
    /// How far the transcript has been read.
    offset: u64,
    turn: Option<Turn>,
    /// Approvals waiting on fleetosd: request id -> the hook's reply.
    perms: HashMap<String, oneshot::Sender<String>>,
    next: u64,
    /// With no OSC 7501, when the worker counts as ready anyway.
    ready_by: Option<tokio::time::Instant>,
}

impl Driver {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut hooks: mpsc::UnboundedReceiver<HookCall>,
        mut status: mpsc::UnboundedReceiver<Status>,
        mut kill: oneshot::Receiver<()>,
        mut exit: oneshot::Receiver<Option<i32>>,
        pgid: Option<u32>,
    ) {
        let mut commands_open = true;
        let code = loop {
            let fallback = self.ready_by;
            tokio::select! {
                code = &mut exit => break code.ok().flatten(),
                _ = &mut kill => {
                    self.stop(pgid, &mut exit).await;
                    break None;
                }
                cmd = commands.recv(), if commands_open => match cmd {
                    Some(c) => self.on_command(c).await,
                    None => commands_open = false,
                },
                Some(call) = hooks.recv() => self.on_hook(call).await,
                Some(s) = status.recv() => self.on_status(s).await,
                _ = async { tokio::time::sleep_until(fallback.unwrap_or_else(tokio::time::Instant::now)).await },
                    if fallback.is_some() && !self.ready => self.become_ready().await,
            }
        };
        for (_, reply) in self.perms.drain() {
            let _ = reply.send(String::new());
        }
        let screen = self.term.screen();
        let tail: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
        let stderr = tail[tail.len().saturating_sub(15)..].join("\n");
        let _ = self.ev.send(Event::Exited { code, stderr });
    }

    fn emit(&self, e: Event) {
        let _ = self.ev.send(e);
    }

    /// Cancel a running turn, then end the process group: TERM, and KILL what is left.
    async fn stop(&mut self, pgid: Option<u32>, exit: &mut oneshot::Receiver<Option<i32>>) {
        if self.turn.is_some() {
            self.term.write(b"\x1b");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        #[cfg(unix)]
        crate::kill_group(pgid, rustix::process::Signal::TERM);
        if tokio::time::timeout(crate::KILL_TERM_WAIT, &mut *exit)
            .await
            .is_err()
        {
            #[cfg(unix)]
            crate::kill_group(pgid, rustix::process::Signal::KILL);
        }
    }

    async fn on_command(&mut self, cmd: Command) {
        if !self.ready && !matches!(cmd, Command::Answer { .. }) {
            self.backlog.push(cmd);
            return;
        }
        match cmd {
            Command::Prompt(text) => self.start_turn(&text).await,
            Command::Steer(text) if self.turn.is_none() => self.start_turn(&text).await,
            Command::Steer(text) => {
                // A message typed during a turn waits for the turn to end, so interrupt it and
                // go on with the new instruction once it has stopped, as one task.
                if let Some(t) = self.turn.as_mut() {
                    t.after = Some(text);
                }
                self.term.write(b"\x1b");
            }
            Command::Cancel => {
                if let Some(t) = self.turn.as_mut() {
                    t.cancelling = true;
                    self.term.write(b"\x1b");
                }
            }
            Command::StopBackground => {}
            Command::Answer {
                request,
                allow,
                note,
            } => {
                let Some(reply) = self.perms.remove(&request) else {
                    self.emit(Event::Note {
                        text: format!("no open permission request {request}"),
                    });
                    return;
                };
                let mut decision = json!({ "behavior": if allow { "allow" } else { "deny" } });
                if !allow {
                    decision["message"] =
                        json!(note.unwrap_or_else(|| "denied by fleetosd".into()));
                }
                let out = json!({ "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest", "decision": decision } });
                let _ = reply.send(out.to_string());
            }
        }
    }

    async fn start_turn(&mut self, text: &str) {
        // What the transcript gained since the last turn belongs to that turn.
        self.read_transcript(false);
        self.turn = Some(Turn::new(true));
        self.type_text(text).await;
    }

    /// Paste `text` into the prompt and press Enter.
    async fn type_text(&self, text: &str) {
        let mut paste = b"\x1b[200~".to_vec();
        paste.extend(text.replace("\x1b", "").as_bytes());
        paste.extend(b"\x1b[201~");
        self.term.write(&paste);
        tokio::time::sleep(PASTE_GAP).await;
        self.term.write(b"\r");
    }

    async fn become_ready(&mut self) {
        if self.ready {
            return;
        }
        self.ready = true;
        self.term.trusted.store(true, Ordering::Relaxed);
        self.emit(Event::Ready {
            session: self.session.clone(),
            model: self.model.clone(),
        });
        for cmd in std::mem::take(&mut self.backlog) {
            self.on_command(cmd).await;
        }
    }

    async fn on_status(&mut self, s: Status) {
        match s.state.as_str() {
            // The input box is up.
            "idle" if !self.ready => self.become_ready().await,
            "idle" => {
                // Idle in the middle of a turn: it was interrupted (Esc), which no hook reports.
                if self.turn.is_some() && !self.go_on().await {
                    self.release_perms();
                    self.end_turn(Outcome::Cancelled, None);
                }
            }
            "working" if self.turn.is_none() && self.ready => {
                // A person typed a prompt in the terminal.
                self.turn = Some(Turn::new(false));
            }
            _ => {}
        }
    }

    async fn on_hook(&mut self, call: HookCall) {
        let HookCall {
            event,
            input,
            reply,
        } = call;
        match event.as_str() {
            "SessionStart" => {
                self.session = str_at(&input, "/session_id").map(str::to_owned);
                if let Some(path) = str_at(&input, "/transcript_path") {
                    let path = PathBuf::from(path);
                    // A resumed session's earlier turns are not this run's.
                    self.offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    self.transcript = Some(path);
                }
                if self.ready {
                    self.emit(Event::Ready {
                        session: self.session.clone(),
                        model: self.model.clone(),
                    });
                } else if self.ready_by.is_none() {
                    self.ready_by = Some(tokio::time::Instant::now() + READY_FALLBACK);
                }
                let _ = reply.send(String::new());
            }
            "UserPromptSubmit" => {
                self.release_perms();
                if self.turn.is_none() {
                    self.turn = Some(Turn::new(false));
                }
                let _ = reply.send(String::new());
            }
            "PreToolUse" => {
                self.read_transcript(true);
                self.emit(Event::Tool {
                    name: str_at(&input, "/tool_name").unwrap_or("tool").to_owned(),
                    detail: input.get("tool_input").map(compact).unwrap_or_default(),
                });
                let _ = reply.send(String::new());
            }
            "PermissionRequest" => {
                self.next += 1;
                let request = format!("terminal-{}", self.next);
                let tool_input = input.get("tool_input").cloned().unwrap_or(json!({}));
                self.emit(Event::ApprovalNeeded {
                    request: request.clone(),
                    tool: str_at(&input, "/tool_name").unwrap_or("tool").to_owned(),
                    detail: crate::claude::approval_detail(&tool_input),
                    full: text_of(&tool_input),
                });
                // Answered by Command::Answer, or released once answered in the terminal.
                self.perms.insert(request, reply);
            }
            "PostToolUse" => {
                // A request still open here was answered in Claude's own dialog.
                self.release_perms();
                self.read_transcript(true);
                let _ = reply.send(String::new());
            }
            "Stop" => {
                self.release_perms();
                self.read_transcript(true);
                let last = str_at(&input, "/last_assistant_message").map(str::to_owned);
                let _ = reply.send(String::new());
                // A turn that ended before the steer's interrupt landed goes on all the same.
                if self.turn.is_some() && !self.go_on().await {
                    self.end_turn(Outcome::Done, last);
                }
            }
            _ => {
                let _ = reply.send(String::new());
            }
        }
    }

    /// Let go of approvals answered in the terminal: their hooks print nothing, and fleetosd
    /// forgets them.
    fn release_perms(&mut self) {
        for (request, reply) in self.perms.drain() {
            let _ = reply.send(String::new());
            let _ = self.ev.send(Event::ApprovalSettled { request });
        }
    }

    /// A steered turn has stopped: type the new instruction, the task going on. False when
    /// the turn was not steered.
    async fn go_on(&mut self) -> bool {
        let Some(next) = self.turn.as_mut().and_then(|t| t.after.take()) else {
            return false;
        };
        self.release_perms();
        self.emit(Event::Note {
            text: "steered: interrupted the turn, continuing with the new instruction".into(),
        });
        self.type_text(&next).await;
        true
    }

    fn end_turn(&mut self, outcome: Outcome, last: Option<String>) {
        let Some(turn) = self.turn.take() else { return };
        let outcome = if turn.cancelling && outcome == Outcome::Done {
            Outcome::Cancelled
        } else {
            outcome
        };
        let last = last.filter(|t| !t.trim().is_empty());
        if let Some(l) = &last
            && l.trim() != turn.text
        {
            // Its last words, not yet in the transcript when the turn ended.
            self.emit(Event::Said {
                text: l.trim().to_owned(),
            });
        }
        let text = last.unwrap_or(turn.text);
        if !turn.ours {
            self.emit(Event::Note {
                text: "a turn typed in the terminal ended".into(),
            });
            return;
        }
        let usage = (!turn.usage.is_empty()).then(|| {
            let mut sum = Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
                cost_usd: None,
            };
            for u in turn.usage.values() {
                sum.input_tokens += count(u, "input_tokens");
                sum.output_tokens += count(u, "output_tokens");
                sum.cached_tokens +=
                    count(u, "cache_read_input_tokens") + count(u, "cache_creation_input_tokens");
            }
            sum
        });
        self.emit(Event::TurnEnded {
            outcome,
            text,
            usage,
        });
    }

    /// Read what the transcript gained: what the agent said, its usage, its context size.
    fn read_transcript(&mut self, report: bool) {
        let Some(path) = &self.transcript else { return };
        let Ok(mut file) = std::fs::File::open(path) else {
            return;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        // Only whole lines; a line still being written is read next time.
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            return;
        };
        self.offset += end as u64 + 1;
        for line in buf[..end].split(|b| *b == b'\n') {
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if !report || str_at(&v, "/type") != Some("assistant") {
                continue;
            }
            if let Some(model) = str_at(&v, "/message/model").filter(|m| !m.starts_with('<')) {
                self.model = Some(model.to_owned());
            }
            if let Some(u) = v.pointer("/message/usage") {
                let tokens = count(u, "input_tokens")
                    + count(u, "cache_read_input_tokens")
                    + count(u, "cache_creation_input_tokens");
                if tokens > 0 {
                    self.emit(Event::Context { tokens });
                }
                if let (Some(turn), Some(id)) = (self.turn.as_mut(), str_at(&v, "/message/id")) {
                    turn.usage.insert(id.to_owned(), u.clone());
                }
            }
            let blocks = v
                .pointer("/message/content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for b in blocks {
                if str_at(&b, "/type") == Some("text") {
                    let text = str_at(&b, "/text").unwrap_or("").trim().to_owned();
                    if !text.is_empty() {
                        if let Some(turn) = self.turn.as_mut() {
                            turn.text = text.clone();
                        }
                        self.emit(Event::Said { text });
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
    fn finds_osc_7501_bodies_and_keeps_a_cut_one() {
        let (found, keep) =
            osc_7501(b"ab\x1b]7501;state=idle:app=claude-code\x07cd\x1b]7501;?\x1b\\");
        assert_eq!(found, ["state=idle:app=claude-code", "?"]);
        assert_eq!(keep, None);
        let buf = b"xx\x1b]7501;state=wor";
        let (found, keep) = osc_7501(buf);
        assert!(found.is_empty());
        assert_eq!(keep, Some(2));
        let (_, keep) = osc_7501(b"xx\x1b]75");
        assert_eq!(keep, Some(2));
    }

    #[test]
    fn reads_the_state() {
        assert_eq!(
            status_of("state=blocked:app=claude-code:kind=permission").map(|s| s.state),
            Some("blocked".into())
        );
        assert_eq!(status_of("app=x"), None);
    }

    #[test]
    fn starts_in_default_mode_with_hooks_through_fleetos() {
        let mut spec = crate::tests::spec(fleetos_proto::AgentKind::Claude);
        spec.model = Some("haiku".into());
        let a = args(&spec, Path::new("/bin/fleet os"));
        assert!(
            a.windows(2).any(|w| w == ["--permission-mode", "default"]),
            "{a:?}"
        );
        assert!(!a.iter().any(|x| x == "-p"));
        let settings: Value = serde_json::from_str(
            &a[a.iter().position(|x| x == "--settings").expect("settings") + 1],
        )
        .expect("json");
        for event in HOOK_EVENTS {
            let command = settings["hooks"][event][0]["hooks"][0]["command"]
                .as_str()
                .expect(event);
            assert_eq!(command, format!("'/bin/fleet os' terminal-hook {event}"));
        }
        spec.bypass = true;
        let a = args(&spec, Path::new("/bin/fleetos"));
        assert!(a.iter().any(|x| x == "--dangerously-skip-permissions"));
        assert!(!a.iter().any(|x| x == "--permission-mode"));
    }
}
