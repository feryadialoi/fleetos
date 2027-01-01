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
//!
//! agy (the Antigravity CLI) runs the same way, driven by OSC 7501 alone: its hooks cannot be
//! given per run (only hooks.json files), and none of them can leave its own dialog up while
//! fleetosd decides. `idle` is ready; `blocked` with `kind=permission` is its own dialog, which
//! fleetosd answers with keys (the first option allows, the last, "No", denies, which also
//! stops the turn, so the denial goes on as the next message); `done` ends the turn, its `msg`
//! the reply. The `PreToolUse` hook that install.sh puts in hooks.json only reports each tool
//! call. It starts in Default mode (`--settings {"agentMode":""}`), where every gated call
//! asks. Checked on 2026-12-06 with agy 1.5.25 and Gemini 4 Hydrogen: a new folder reports
//! `blocked` with `msg` "Trust this folder?" (Enter trusts), and a deny ends the turn with
//! "What should Antigravity CLI do instead?".
//!
//! AgentOS runs its plain chat (`agentos chat`), whose hooks have Claude Code's format and come
//! with `--settings` too (specs/agentos.md R-008). Where it differs: OSC 7501 ends its turn
//! (`done`, or `error` with why), `Stop` brings the whole text before that; it takes a message
//! into the running turn, so a steer interrupts nothing; Esc answers an open card "no" and only
//! then stops a turn; it has no permission bypass, so each request is allowed here; and it has no
//! transcript, so what it says between tool calls and its tokens are not reported.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use fleetos_proto::AgentKind;

use crate::{Command, Event, Handle, Outcome, Spec, Usage, count, result, str_at, text_of};

/// The screen size while nobody is attached.
const ROWS: u16 = 40;
const COLS: u16 = 120;
/// Lines of scrollback kept for the screen model.
const SCROLLBACK: usize = 2000;
/// A TUI tells a paste and the Enter after it apart only when they arrive apart.
const PASTE_GAP: Duration = Duration::from_millis(300);
/// Keys pressed one after the other, so that a TUI reads each alone.
const KEY_GAP: Duration = Duration::from_millis(60);
/// With no OSC 7501 from the CLI, how long after `SessionStart` it is taken to be ready.
const READY_FALLBACK: Duration = Duration::from_secs(10);
/// How long the hook of a held approval may wait for its answer.
const APPROVAL_HOOK_TIMEOUT_S: u64 = 86_400;
/// How long after a person's Enter in an attached viewer a turn that begins counts as the one
/// they typed (specs/typed-prompt.md).
const TYPED_WINDOW: Duration = Duration::from_secs(5);
/// How long a held task's prompt waits for the prompt to report `idle` after a typed turn ended.
const HELD_IDLE_WAIT: Duration = Duration::from_secs(2);

/// The last Enter a person typed through a viewer they attached. Only `Terminal::typed` from a
/// person's viewer sets it: what fleetosd writes itself never does.
#[derive(Default)]
struct PersonEnter(Option<std::time::Instant>);

impl PersonEnter {
    /// Keys from a person's viewer: an Enter among them is noted.
    fn keys(&mut self, bytes: &[u8]) {
        if bytes.iter().any(|b| matches!(b, b'\r' | b'\n')) {
            self.0 = Some(std::time::Instant::now());
        }
    }

    /// Use up the Enter: whether one came in the last `within`.
    fn take(&mut self, within: Duration) -> bool {
        self.0.take().is_some_and(|at| at.elapsed() <= within)
    }
}

/// The hook events a terminal worker is started with.
pub const HOOK_EVENTS: [&str; 8] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    // A turn that ended on an API error, which fires no `Stop` (specs/api-error-turn.md).
    "StopFailure",
];

/// Those of an AgentOS worker: how a turn failed, its OSC 7501 report says.
const AGENTOS_EVENTS: [&str; 7] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
];

/// A terminal worker's PTY, shared by fleetosd's driver and everyone attached.
pub struct Terminal {
    inner: Mutex<Inner>,
    hooks: mpsc::UnboundedSender<Hook>,
    /// The folder trust dialog has been answered, or the worker got past it.
    trusted: AtomicBool,
    /// fleetosd answers what the agent asks its terminal, as AgentOS does and ends without an
    /// answer: perhaps nobody is attached, and two viewers would answer twice.
    answers: bool,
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
    /// The viewer that last attached, typed or resized: the PTY takes its size, as tmux's
    /// `window-size latest` does.
    active: Option<u64>,
    /// Keys sent to the trust dialog, so a dialog that does not change is not pressed forever.
    trust_keys: u8,
    /// The dialog's chosen line when the last key went: no new key until the dialog has
    /// redrawn in answer to it.
    trust_seen: String,
    /// The last Enter a person typed in a viewer they attached.
    person_enter: PersonEnter,
}

/// What a viewer is sent: what the agent wrote, or the size its screen now has (which is the
/// active viewer's, so not always this one's).
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    Bytes(Vec<u8>),
    Size(u16, u16),
}

struct Viewer {
    id: u64,
    tx: mpsc::UnboundedSender<Out>,
    size: (u16, u16),
    /// Attached by the person, not by a worker or an agent session above this worker.
    person: bool,
}

enum Hook {
    Call(HookCall),
    /// The process of a hook is gone. When it was an open approval, a person answered that in
    /// the agent's own dialog.
    Gone,
}

/// Says that a hook's process is gone, when dropped.
struct OnGone<'a>(&'a mpsc::UnboundedSender<Hook>);

impl Drop for OnGone<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(Hook::Gone);
    }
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
    /// agent writes. The screen takes its size until another viewer is used. `person` is
    /// whether the person attached it: only their Enter can start a typed turn.
    pub fn attach(
        &self,
        rows: u16,
        cols: u16,
        person: bool,
    ) -> (u64, mpsc::UnboundedReceiver<Out>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id += 1;
        inner.viewers.push(Viewer {
            id,
            tx,
            size: (rows.max(1), cols.max(1)),
            person,
        });
        if self.closed.load(Ordering::Relaxed) {
            // The screen as it was left, then the end.
            inner.redraw(id);
            inner.viewers.retain(|v| v.id != id);
        } else {
            inner.active = Some(id);
            if !inner.fit() {
                inner.redraw(id);
            }
        }
        (id, rx)
    }

    /// Keys typed in viewer `id`: the screen takes that viewer's size, then the keys go to the
    /// agent.
    pub fn typed(&self, id: u64, bytes: &[u8]) {
        let mut inner = self.lock();
        if inner.active != Some(id) {
            inner.active = Some(id);
            inner.fit();
        }
        if inner.viewers.iter().any(|v| v.id == id && v.person) {
            inner.person_enter.keys(bytes);
        }
        let _ = inner.writer.write_all(bytes);
        let _ = inner.writer.flush();
    }

    /// Whether a person pressed Enter in a viewer they attached within `within`; the Enter is
    /// used up by asking (specs/typed-prompt.md).
    fn person_typed(&self, within: Duration) -> bool {
        self.lock().person_enter.take(within)
    }

    /// Keys for the agent, as if typed in its own terminal.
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
        inner.active = Some(id);
        inner.fit();
    }

    pub fn detach(&self, id: u64) {
        let mut inner = self.lock();
        inner.viewers.retain(|v| v.id != id);
        if inner.active == Some(id) {
            inner.active = inner.viewers.last().map(|v| v.id);
        }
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

    /// The first screenful of what has scrolled away, when something has.
    fn top_of_history(&self) -> Option<String> {
        let mut inner = self.lock();
        let screen = inner.screen.screen_mut();
        screen.set_scrollback(usize::MAX);
        let top = (screen.scrollback() > 0).then(|| screen.contents());
        screen.set_scrollback(0);
        top
    }

    /// Hand a hook's input to the driver and wait for what the hook prints. Empty when the
    /// worker is gone. Dropped when the hook's process ends before that.
    pub async fn hook(&self, event: &str, input: Value) -> String {
        // Before `answer`, so that it is dropped after it.
        let _gone = OnGone(&self.hooks);
        let (reply, answer) = oneshot::channel();
        let call = HookCall {
            event: event.to_owned(),
            input,
            reply,
        };
        if self.hooks.send(Hook::Call(call)).is_err() {
            return String::new();
        }
        answer.await.unwrap_or_default()
    }

    fn write(&self, bytes: &[u8]) {
        self.input(bytes);
    }
}

impl Inner {
    /// Size the PTY to the active viewer, or back to the default with none, and redraw every
    /// viewer when that changed: whether it did.
    fn fit(&mut self) -> bool {
        let size = self
            .viewers
            .iter()
            .find(|v| Some(v.id) == self.active)
            .map(|v| v.size)
            .unwrap_or((ROWS, COLS));
        if size == self.size {
            return false;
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
        true
    }

    /// Tell one viewer the screen's size, then clear it and draw the screen as it is now.
    fn redraw(&mut self, id: u64) {
        let (rows, cols) = self.size;
        let frame = drawing(self.screen.screen());
        self.viewers.retain(|v| {
            v.id != id
                || (v.tx.send(Out::Size(rows, cols)).is_ok()
                    && v.tx.send(Out::Bytes(frame.clone())).is_ok())
        });
    }
}

/// What clears a terminal of the same size and draws `screen` there.
pub fn drawing(screen: &vt100::Screen) -> Vec<u8> {
    let mut frame = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
    frame.extend(screen.contents_formatted());
    // The modes the agent set (bracketed paste, mouse reports, application cursor keys), so
    // a viewer that joins late sends keys as the agent expects them.
    frame.extend(screen.input_mode_formatted());
    frame.extend(screen.cursor_state_formatted());
    frame
}

/// One OSC 7501 report from the agent.
#[derive(Debug, Clone, PartialEq)]
struct Status {
    state: String,
    /// What it is blocked on: `permission`, `auth`, `question`.
    kind: Option<String>,
    /// The detail it gave, decoded from base64.
    msg: Option<String>,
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
    let mut status = Status {
        state: String::new(),
        kind: None,
        msg: None,
    };
    for pair in body.split(':') {
        match pair.split_once('=') {
            Some(("state", v)) => status.state = v.to_owned(),
            Some(("kind", v)) => status.kind = Some(v.to_owned()),
            Some(("msg", v)) => {
                status.msg = base64(v).and_then(|b| String::from_utf8(b).ok());
            }
            _ => {}
        }
    }
    (!status.state.is_empty()).then_some(status)
}

/// Standard base64, padding optional.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().take_while(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// What a TUI asks its terminal at its start: its keyboard modes, what it is, and where the
/// cursor is.
const ASKS_KEYBOARD: &[u8] = b"\x1b[?u";
const ASKS_KIND: &[u8] = b"\x1b[c";
const ASKS_CURSOR: &[u8] = b"\x1b[6n";

/// Takes the questions out of `buf`, and with them the start of one that the read cut: what is
/// left to draw, the questions, and that start.
fn questions(buf: &[u8]) -> (Vec<u8>, Vec<&'static [u8]>, Vec<u8>) {
    let all = [ASKS_KEYBOARD, ASKS_KIND, ASKS_CURSOR];
    let (mut draw, mut asked, mut at) = (Vec::with_capacity(buf.len()), Vec::new(), 0);
    while at < buf.len() {
        let rest = &buf[at..];
        if let Some(q) = all.into_iter().find(|q| rest.starts_with(q)) {
            asked.push(q);
            at += q.len();
        } else if all.iter().any(|q| q.starts_with(rest)) {
            return (draw, asked, rest.to_vec());
        } else {
            draw.push(buf[at]);
            at += 1;
        }
    }
    (draw, asked, Vec::new())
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
    let mut cut: Vec<u8> = Vec::new();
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
        let mut asked = Vec::new();
        let drawn;
        let chunk = if term.answers {
            cut.extend_from_slice(chunk);
            (drawn, asked, cut) = questions(&cut);
            &drawn[..]
        } else {
            chunk
        };
        let mut inner = term.lock();
        inner.screen.process(chunk);
        for question in asked {
            let (row, col) = inner.screen.screen().cursor_position();
            let answer = match question {
                ASKS_KIND => "\x1b[?62;22c".to_owned(),
                ASKS_CURSOR => format!("\x1b[{};{}R", row + 1, col + 1),
                // No answer is a "no" to the keyboard modes.
                _ => continue,
            };
            let _ = inner.writer.write_all(answer.as_bytes());
            let _ = inner.writer.flush();
        }
        inner
            .viewers
            .retain(|v| v.tx.send(Out::Bytes(chunk.to_vec())).is_ok());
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

/// An agent's real TUI as a terminal worker. `exe` is the fleetos binary its hooks run, `home` the FLEETOS_HOME they reach fleetosd through.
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
    match spec.kind {
        AgentKind::Agy => cmd.args(agy_args(spec)),
        AgentKind::Agentos => cmd.args(agentos_args(spec, exe)),
        _ => cmd.args(args(spec, exe)),
    }
    cmd.args(&spec.args);
    cmd.cwd(&spec.cwd);
    if spec.kind == AgentKind::Agentos {
        // It would ask the terminal for its picture format, which depends on who is attached.
        cmd.env("AGENTOS_TUI_IMAGES", "off");
    }
    for (name, value) in &spec.env {
        cmd.env(name, value);
    }
    cmd.env("PWD", &spec.cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("FLEETOS_MANAGED", "1");
    cmd.env("FLEETOS_HOME", home);
    cmd.env("FLEETOS_WORKER", &spec.name);
    // Hooks installed for every session (agy's hooks.json) act only in a terminal worker.
    cmd.env("FLEETOS_TERMINAL", "1");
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
            active: None,
            size: (ROWS, COLS),
            trust_keys: 0,
            trust_seen: String::new(),
            person_enter: PersonEnter::default(),
        }),
        hooks: hook_tx,
        // agy's trust dialog is answered from its OSC 7501 report, not the screen.
        trusted: AtomicBool::new(spec.kind != AgentKind::Claude),
        answers: spec.kind == AgentKind::Agentos,
        closed: AtomicBool::new(false),
    });

    let (status_tx, status_rx) = mpsc::unbounded_channel();
    let t = term.clone();
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        read_pty(t, reader, status_tx);
        let _ = read_tx.send(());
    });

    let (exit_tx, exit_rx) = oneshot::channel();
    std::thread::spawn(move || {
        let code = child.wait().ok().map(|s| s.exit_code() as i32);
        // What it said last is on the screen before its end is told. Something it left running
        // can hold the terminal open, so not for long.
        let _ = read_rx.recv_timeout(Duration::from_millis(500));
        let _ = exit_tx.send(code);
    });

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (kill_tx, kill_rx) = oneshot::channel();
    let driver = Driver {
        kind: spec.kind,
        bypass: spec.bypass,
        unusable: None,
        dialog: None,
        term: term.clone(),
        ev: ev_tx,
        model: spec.model.clone(),
        ready: false,
        backlog: Vec::new(),
        session: None,
        transcript: None,
        offset: 0,
        turn: None,
        held: None,
        idle_seen: true,
        held_at: None,
        perms: HashMap::new(),
        perm_calls: HashMap::new(),
        open: HashSet::new(),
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
    a.extend(["--settings".into(), hook_settings(exe, &HOOK_EVENTS).to_string()]);
    if !spec.mcp_all {
        a.push("--strict-mcp-config".into());
    }
    a.extend(crate::claude::mcp_args(
        spec.mcp.as_ref(),
        spec.user_mcp.config.as_deref(),
        &spec.user_mcp.allow,
    ));
    a
}

/// The tool and what it would do, from agy's report of its dialog: `Approve Bash: rm -f x`.
/// The call a Claude hook is about, the same for its `PermissionRequest` and `PostToolUse`:
/// tool and input.
fn call_of(hook: &Value) -> Value {
    json!({
        "tool": hook.get("tool_name").cloned().unwrap_or(Value::Null),
        "input": hook.get("tool_input").cloned().unwrap_or(Value::Null),
    })
}

/// The background commands a Claude `Stop` hook reports still running, by description.
fn running_jobs(stop: &Value) -> Vec<String> {
    let Some(tasks) = stop.get("background_tasks").and_then(Value::as_array) else {
        return Vec::new();
    };
    tasks
        .iter()
        .filter(|t| str_at(t, "/status") == Some("running"))
        .map(|t| {
            ["/description", "/command", "/id"]
                .iter()
                .find_map(|k| str_at(t, k))
                .unwrap_or("background job")
                .to_owned()
        })
        .collect()
}

fn dialog_request(msg: &str) -> (String, String) {
    let line = msg.lines().next().unwrap_or("").trim();
    match line.strip_prefix("Approve ").and_then(|r| r.split_once(": ")) {
        Some((tool, what)) if !tool.contains(' ') => (tool.to_owned(), what.to_owned()),
        _ => ("permission".to_owned(), msg.trim().to_owned()),
    }
}

/// argv after `agy`.
fn agy_args(spec: &Spec) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if spec.bypass {
        a.push("--dangerously-skip-permissions".into());
    } else {
        // Default mode: every gated call shows its dialog, which the policy answers.
        a.extend(["--settings".into(), r#"{"agentMode":""}"#.into()]);
    }
    if let Some(m) = &spec.model {
        a.extend(["--model".into(), m.clone()]);
    }
    if let Some(s) = &spec.resume {
        a.extend(["--conversation".into(), s.clone()]);
    }
    if let Some(e) = &spec.effort {
        a.extend(["--effort".into(), e.clone()]);
    }
    a
}

/// argv after `agentos`.
fn agentos_args(spec: &Spec, exe: &Path) -> Vec<String> {
    let mut settings = hook_settings(exe, &AGENTOS_EVENTS);
    // Whatever the user's default mode, the policy sees every gated call.
    settings["permissions"] = json!({ "mode": "ask" });
    if let Some(mcp) = &spec.mcp {
        // In place of the extension's server and its channel: FleetOS types the mail itself.
        let env: serde_json::Map<String, Value> =
            mcp.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        settings["mcpServers"] = json!({ "fleetos": {
            "command": mcp.exe, "args": ["mcp", "--kind", "agentos"], "env": env } });
    }
    let mut a: Vec<String> = vec!["chat".into(), "--settings".into(), settings.to_string()];
    if let Some(m) = &spec.model {
        a.extend(["--model".into(), m.clone()]);
    }
    if let Some(s) = &spec.resume {
        a.extend(["--session".into(), s.clone()]);
    }
    a
}

/// A prompt as AgentOS's input takes it for a message: at its start `/` is a command of the chat
/// and `!` one of the shell, at its end `\\` makes Enter a new line and `@name` opens a list.
fn agentos_prompt(text: &str) -> String {
    let text = text.trim();
    let task = if text.starts_with(['/', '!']) { "Task: " } else { "" };
    format!("{task}{text} ")
}

/// `--settings` that run `fleetos terminal-hook <event>` on each of `events`.
fn hook_settings(exe: &Path, events: &[&str]) -> Value {
    let quoted = format!("'{}'", exe.display().to_string().replace('\'', r"'\''"));
    let mut hooks = serde_json::Map::new();
    for &event in events {
        let mut hook =
            json!({ "type": "command", "command": format!("{quoted} terminal-hook {event}") });
        if event == "PermissionRequest" {
            hook["timeout"] = json!(APPROVAL_HOOK_TIMEOUT_S);
        }
        let mut group = json!({ "hooks": [hook] });
        if matches!(event, "PreToolUse" | "PermissionRequest" | "PostToolUse" | "PostToolUseFailure") {
            group["matcher"] = json!("*");
        }
        hooks.insert(event.into(), json!([group]));
    }
    json!({ "hooks": hooks })
}

/// What a `PermissionRequest` hook prints to answer the call.
fn permission(allow: bool, note: Option<String>) -> String {
    let mut decision = json!({ "behavior": if allow { "allow" } else { "deny" } });
    if !allow {
        decision["message"] = json!(note.unwrap_or_else(|| "denied by fleetosd".into()));
    }
    json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision } })
        .to_string()
}

/// The running turn.
struct Turn {
    /// Started by fleetosd's prompt, not typed by a person in the terminal.
    ours: bool,
    /// A person typed the prompt: an Enter from their own attached viewer came just before the
    /// turn began (specs/typed-prompt.md). Never true with `ours`.
    typed: bool,
    cancelling: bool,
    /// A steer: the prompt to type once the interrupted turn has stopped, as the same task.
    after: Option<String>,
    /// The last thing the agent said.
    text: String,
    /// Usage per model message of this turn; a message's last transcript line has its total.
    usage: HashMap<String, Value>,
    /// Stopped with background commands running: the text it stopped with. The task goes on
    /// until a stop with none running (specs/background-turn.md).
    waiting: Option<String>,
    /// AgentOS reported `working` in this turn. Before that, `idle` is only its answer to the
    /// first key after the last turn.
    begun: bool,
    /// What AgentOS's `Stop` hook said; the turn ends with the report after it.
    stopped: Option<String>,
}

impl Turn {
    fn new(ours: bool) -> Turn {
        Turn {
            ours,
            typed: false,
            cancelling: false,
            waiting: None,
            begun: false,
            stopped: None,
            after: None,
            text: String::new(),
            usage: HashMap::new(),
        }
    }
}

struct Driver {
    kind: AgentKind,
    /// Every permission request of AgentOS is allowed at once: it has no flag for that.
    bypass: bool,
    /// Why AgentOS takes no message, such as no model: each task fails with it.
    unusable: Option<String>,
    /// agy's own permission dialog is up: the request it was reported as.
    dialog: Option<String>,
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
    /// A task's prompt held while a turn a person typed is open: typed once it has ended
    /// (specs/typed-prompt.md R-007).
    held: Option<String>,
    /// The prompt reported `idle` since the last turn ended, so the next prompt is not typed
    /// into the end of that one.
    idle_seen: bool,
    /// When the turn ended that a prompt was held behind: it is typed without waiting for
    /// `idle` once `HELD_IDLE_WAIT` has passed.
    held_at: Option<tokio::time::Instant>,
    /// Approvals waiting on fleetosd: request id -> the hook's reply.
    perms: HashMap<String, oneshot::Sender<String>>,
    /// Each open approval's call, as `call_of` gives it, so a parallel call's end does not
    /// settle it (specs/parallel-approval.md).
    perm_calls: HashMap<String, Value>,
    /// The calls that began and have not ended, by the CLI's id.
    open: HashSet<String>,
    next: u64,
    /// With no OSC 7501, when the worker counts as ready anyway.
    ready_by: Option<tokio::time::Instant>,
}

impl Driver {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut hooks: mpsc::UnboundedReceiver<Hook>,
        mut status: mpsc::UnboundedReceiver<Status>,
        mut kill: oneshot::Receiver<()>,
        mut exit: oneshot::Receiver<Option<i32>>,
        pgid: Option<u32>,
    ) {
        let mut commands_open = true;
        let code = loop {
            let fallback = self.ready_by;
            let held_wake = self
                .held_at
                .filter(|_| self.held.is_some() && self.turn.is_none())
                .map(|at| at + HELD_IDLE_WAIT);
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
                Some(hook) = hooks.recv() => match hook {
                    Hook::Call(call) => self.on_hook(call).await,
                    Hook::Gone => self.release_gone(),
                },
                Some(s) = status.recv() => self.on_status(s).await,
                _ = async { tokio::time::sleep_until(fallback.unwrap_or_else(tokio::time::Instant::now)).await },
                    if fallback.is_some() && !self.ready => self.become_ready().await,
                _ = async { tokio::time::sleep_until(held_wake.unwrap_or_else(tokio::time::Instant::now)).await },
                    if held_wake.is_some() => {}
            }
            self.type_held().await;
        };
        for (_, reply) in self.perms.drain() {
            let _ = reply.send(String::new());
        }
        let screen = self.term.screen();
        let tail: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
        let mut stderr = tail[tail.len().saturating_sub(15)..].join("\n");
        // One that ended as it started may say why first and then its whole help, which
        // pushes the reason off the screen.
        if !self.ready
            && let Some(top) = self.term.top_of_history()
        {
            let head: Vec<&str> = top.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
            stderr = format!("{}\n[...]\n{stderr}", head.join("\n"));
        }
        if self.kind == AgentKind::Agentos && stderr.contains("unexpected argument '--settings'") {
            stderr = "this AgentOS is too old to run in a terminal (it does not know `agentos chat \
                      --settings`): update it, or spawn it with interactive: false"
                .into();
        }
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
        if !self.ready && !matches!(cmd, Command::Answer { .. } | Command::Defer { .. }) {
            self.backlog.push(cmd);
            return;
        }
        // A turn a person typed is open: a task's prompt waits for it, and a cancel of that
        // task never interrupts the person's turn (specs/typed-prompt.md R-007).
        if self.turn.as_ref().is_some_and(|t| t.typed) {
            match cmd {
                Command::Prompt(text) | Command::Steer(text) => {
                    self.hold(text);
                    return;
                }
                Command::Cancel => {
                    if self.held.take().is_some() {
                        self.emit(Event::TurnEnded {
                            outcome: Outcome::Cancelled,
                            text: String::new(),
                            usage: None,
                        });
                    }
                    return;
                }
                other => return self.on_command_turn(other).await,
            }
        }
        self.on_command_turn(cmd).await
    }

    /// A command that is no task prompt held behind a typed turn.
    async fn on_command_turn(&mut self, cmd: Command) {
        // Waiting on background commands, no turn runs: a steer is typed at once, a cancel or
        // the end of the wait ends the task now.
        if let Some(waited) = self.turn.as_ref().and_then(|t| t.waiting.clone()) {
            match cmd {
                Command::Steer(text) | Command::Prompt(text) => {
                    if let Some(t) = self.turn.as_mut() {
                        t.waiting = None;
                    }
                    self.type_text(&text).await;
                    return;
                }
                Command::Cancel => {
                    self.end_turn(Outcome::Cancelled, Some(waited));
                    return;
                }
                Command::StopBackground => {
                    self.emit(Event::Note {
                        text: "the background commands were left running: a terminal worker \
                               cannot stop them"
                            .into(),
                    });
                    self.end_turn(Outcome::Done, Some(waited));
                    return;
                }
                Command::Answer { .. } | Command::Defer { .. } => {}
            }
        }
        match cmd {
            Command::Prompt(text) => self.start_turn(&text).await,
            Command::Steer(text) if self.turn.is_none() => self.start_turn(&text).await,
            Command::Steer(text) if self.kind == AgentKind::Agentos => {
                // A message joins its running turn. A card takes no typing, so there the
                // instruction is the answer to the card.
                let Some(request) = self.perms.keys().next().cloned() else {
                    self.type_text(&text).await;
                    return;
                };
                self.perm_calls.remove(&request);
                if let Some(reply) = self.perms.remove(&request) {
                    let _ = reply.send(permission(false, Some(text)));
                }
                self.emit(Event::ApprovalSettled { request });
            }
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
                    if self.kind == AgentKind::Agentos {
                        // Each open card takes one Esc as its "no".
                        for _ in 0..self.perms.len() {
                            tokio::time::sleep(KEY_GAP).await;
                            self.term.write(b"\x1b");
                        }
                    }
                }
            }
            Command::StopBackground => {}
            Command::Defer { request } => {
                // agy's own dialog is up in the pane already. Claude's dialog is waiting on
                // this hook, which prints nothing so that the dialog stays for the person.
                self.perm_calls.remove(&request);
                if let Some(reply) = self.perms.remove(&request) {
                    let _ = reply.send(String::new());
                }
            }
            Command::Answer {
                request,
                allow,
                note,
            } => {
                if self.dialog.as_deref() == Some(request.as_str()) {
                    self.answer_dialog(allow, note).await;
                    return;
                }
                self.perm_calls.remove(&request);
                let Some(reply) = self.perms.remove(&request) else {
                    self.emit(Event::Note {
                        text: format!("no open permission request {request}"),
                    });
                    return;
                };
                let _ = reply.send(permission(allow, note));
            }
        }
    }

    async fn start_turn(&mut self, text: &str) {
        // What the transcript gained since the last turn belongs to that turn.
        self.read_transcript(false);
        self.turn = Some(Turn::new(true));
        if let Some(why) = self.unusable.clone() {
            self.end_turn(Outcome::Failed, Some(why));
            return;
        }
        // An Enter of the person's from before is not this turn's.
        self.term.person_typed(Duration::ZERO);
        self.type_text(text).await;
    }

    /// A task's prompt while a turn a person typed is open: kept for when it ends, a second
    /// one (a steer) joining the first (specs/typed-prompt.md R-007).
    fn hold(&mut self, text: String) {
        match self.held.as_mut() {
            Some(held) => {
                held.push_str("\n\n");
                held.push_str(&text);
            }
            None => {
                self.held = Some(text);
                self.emit(Event::Note {
                    text: "a turn typed in the terminal is open: the task waits for it to end".into(),
                });
            }
        }
    }

    /// Type the prompt held behind a typed turn once no turn is open.
    async fn type_held(&mut self) {
        let waited = self.held_at.is_some_and(|at| at.elapsed() >= HELD_IDLE_WAIT);
        if self.turn.is_some() || !self.ready || !(self.idle_seen || waited) {
            return;
        }
        let Some(text) = self.held.take() else { return };
        self.emit(Event::Note {
            text: "the turn typed in the terminal ended: starting the task".into(),
        });
        self.start_turn(&text).await;
    }

    /// A turn began that fleetosd did not start: it is a person's when their Enter, typed in
    /// a viewer they attached, came just before (specs/typed-prompt.md R-001).
    fn adopt_typed(&mut self) {
        let typed = self.turn.as_ref().is_some_and(|t| !t.ours && !t.typed)
            && self.term.person_typed(TYPED_WINDOW);
        if typed && let Some(t) = self.turn.as_mut() {
            t.typed = true;
        }
    }

    /// Ask for approval of a request: as a task's, or as a person's when they typed the turn.
    fn ask(&self, request: String, tool: String, detail: String, full: String) {
        let typed = self.turn.as_ref().is_some_and(|t| t.typed);
        self.emit(if typed {
            Event::TypedApproval { request, tool, detail, full }
        } else {
            Event::ApprovalNeeded { request, tool, detail, full }
        });
    }

    /// Paste `text` into the prompt and press Enter.
    async fn type_text(&self, text: &str) {
        let text = match self.kind {
            AgentKind::Agentos => agentos_prompt(text),
            _ => text.to_owned(),
        };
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
        if s.state == "idle" {
            self.idle_seen = true;
        }
        if self.kind == AgentKind::Agy {
            self.on_agy_status(&s).await;
        }
        if self.kind == AgentKind::Agentos {
            self.on_agentos_status(&s).await;
        }
        match s.state.as_str() {
            // The input box is up.
            "idle" if !self.ready => self.become_ready().await,
            "idle" => {
                // Idle in the middle of a turn: it was interrupted (Esc), which no hook reports.
                // A turn waiting on background commands stopped already and goes on.
                let waiting = self.turn.as_ref().is_some_and(|t| {
                    t.waiting.is_some() || (self.kind == AgentKind::Agentos && !t.begun)
                });
                if self.turn.is_some() && !waiting && !self.go_on().await {
                    self.release_perms();
                    self.end_turn(Outcome::Cancelled, None);
                }
            }
            "working" if self.turn.is_none() && self.ready => {
                // A turn fleetosd did not start: a person typed a prompt in the terminal, or
                // the CLI began one of its own.
                self.turn = Some(Turn::new(false));
                if let Some(t) = self.turn.as_mut() {
                    t.begun = true;
                }
                self.adopt_typed();
            }
            _ => {}
        }
    }

    /// What AgentOS reports beyond what the others report: how a turn ended, and that it cannot
    /// take one.
    async fn on_agentos_status(&mut self, s: &Status) {
        match s.state.as_str() {
            "working" | "blocked" => {
                self.unusable = None;
                if let Some(t) = self.turn.as_mut() {
                    t.begun = true;
                    // The Esc of the cancel was taken by a card, as its answer.
                    if t.cancelling {
                        self.term.write(b"\x1b");
                    }
                }
            }
            // A person's key in the moment the turn ended clears `done` before it is reported.
            "idle" => {
                self.unusable = None;
                if let Some(said) = self.turn.as_mut().and_then(|t| t.stopped.take()) {
                    self.end_turn(Outcome::Done, Some(said));
                    self.idle_seen = true;
                }
            }
            "done" => {
                let said = self.turn.as_mut().and_then(|t| t.stopped.take());
                self.release_perms();
                self.end_turn(Outcome::Done, said.or_else(|| s.msg.clone()));
                // It takes a message now: `idle` comes only with the next key.
                self.idle_seen = true;
            }
            "error" => {
                let why = s.msg.clone().unwrap_or_else(|| "AgentOS reported an error".into());
                self.release_perms();
                if self.turn.is_some() {
                    self.end_turn(Outcome::Failed, Some(why));
                } else {
                    self.emit(Event::Note { text: format!("AgentOS takes no task: {why}") });
                    self.unusable = Some(why);
                }
                self.idle_seen = true;
                self.become_ready().await;
            }
            _ => {}
        }
    }

    /// What agy reports beyond what both report: its trust dialog, its own permission dialog,
    /// and the end of a turn.
    async fn on_agy_status(&mut self, s: &Status) {
        let msg = s.msg.clone().unwrap_or_default();
        match s.state.as_str() {
            "blocked" if !self.ready && msg.contains("Trust this folder") => {
                self.term.write(b"\r");
            }
            "blocked" if s.kind.as_deref() == Some("permission") && self.dialog.is_none() => {
                self.next += 1;
                let request = format!("terminal-{}", self.next);
                let (tool, detail) = dialog_request(&msg);
                self.ask(request.clone(), tool, detail, msg);
                self.dialog = Some(request);
            }
            // Its dialog went away: answered in the terminal, or by fleetosd.
            "working" | "idle" | "done" => {
                if let Some(request) = self.dialog.take() {
                    self.emit(Event::ApprovalSettled { request });
                }
                if s.state == "done" && self.turn.is_some() && !self.go_on().await {
                    self.end_turn(Outcome::Done, s.msg.clone());
                }
            }
            _ => {}
        }
    }

    /// Answer agy's dialog with keys: the first option allows, the last ("No") denies. A
    /// denial stops agy's turn, so the reason is typed as the next message and the task goes on.
    async fn answer_dialog(&mut self, allow: bool, note: Option<String>) {
        self.dialog = None;
        let screen = self.term.screen();
        let options: Vec<bool> = screen
            .lines()
            .filter_map(|l| {
                let l = l.trim_start();
                let (chosen, rest) = match l.strip_prefix('>') {
                    Some(r) => (true, r.trim_start()),
                    None => (false, l),
                };
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                (digits > 0 && rest[digits..].starts_with(". ")).then_some(chosen)
            })
            .collect();
        let at = options.iter().position(|c| *c).unwrap_or(0);
        let to = if allow { 0 } else { options.len().saturating_sub(1) };
        let key: &[u8] = if to > at { b"\x1b[B" } else { b"\x1b[A" };
        for _ in 0..at.abs_diff(to) {
            self.term.write(key);
            tokio::time::sleep(KEY_GAP).await;
        }
        self.term.write(b"\r");
        if !allow && let Some(t) = self.turn.as_mut() {
            t.after = Some(note.unwrap_or_else(|| {
                "The supervisor denied that action. Do not try it again; go on without it.".into()
            }));
        }
    }

    async fn on_hook(&mut self, call: HookCall) {
        let HookCall {
            event,
            input,
            reply,
        } = call;
        if self.kind == AgentKind::Agy {
            match event.as_str() {
                "SessionStart" => {
                    self.session = str_at(&input, "/conversationId").map(str::to_owned);
                }
                "PreToolUse" => {
                    let call = input.get("toolCall").unwrap_or(&input);
                    let name = ["/name", "/toolName", "/tool_name"]
                        .iter()
                        .find_map(|k| str_at(call, k))
                        .unwrap_or("tool");
                    let args = ["args", "arguments", "input", "tool_input"]
                        .iter()
                        .find_map(|k| call.get(*k));
                    self.emit(Event::tool("", name, args));
                }
                _ => {}
            }
            let _ = reply.send(String::new());
            return;
        }
        if self.kind == AgentKind::Agentos {
            self.on_agentos_hook(&event, &input, reply);
            return;
        }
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
                // Claude reports `working` as well, but it may come after this hook.
                self.adopt_typed();
                let _ = reply.send(String::new());
            }
            "PreToolUse" => {
                self.read_transcript(true);
                self.call_begins(&input);
                let _ = reply.send(String::new());
            }
            "PermissionRequest" => self.on_permission(&input, reply),
            "PostToolUse" | "PostToolUseFailure" => {
                // This call's request, still open here, was answered in Claude's own dialog.
                // A parallel call's end says nothing about the others.
                let call = call_of(&input);
                let answered: Vec<String> = self
                    .perm_calls
                    .iter()
                    .filter(|(_, c)| **c == call)
                    .map(|(r, _)| r.clone())
                    .collect();
                for request in answered {
                    self.release_perm(&request);
                }
                self.read_transcript(true);
                self.call_ended(&event, &input);
                let _ = reply.send(String::new());
            }
            "Stop" => {
                self.release_perms();
                self.read_transcript(true);
                let last = str_at(&input, "/last_assistant_message").map(str::to_owned);
                let _ = reply.send(String::new());
                // A turn that ended before the steer's interrupt landed goes on all the same.
                if self.turn.is_none() || self.go_on().await {
                    return;
                }
                // Background commands still running: Claude wakes the session when they end,
                // and the task goes on until then (specs/background-turn.md).
                let jobs = running_jobs(&input);
                // A turn a person typed is no task: it ends here, and what Claude starts when the
                // command ends is a turn of its own.
                if let Some(t) = self.turn.as_mut()
                    && !jobs.is_empty()
                    && !t.cancelling
                    && !t.typed
                {
                    if t.waiting.replace(last.unwrap_or_default()).is_none() {
                        self.emit(Event::Note {
                            text: format!(
                                "turn ended with {} background job(s) running, waiting for them: {}",
                                jobs.len(),
                                jobs.join("; ")
                            ),
                        });
                        self.emit(Event::BackgroundWait { jobs });
                    }
                    return;
                }
                self.end_turn(Outcome::Done, last);
            }
            "StopFailure" => {
                // The turn ended on an API error: no `Stop` comes, and the prompt takes input
                // again. A steer waiting for the turn goes on now; otherwise the task failed.
                self.release_perms();
                self.read_transcript(true);
                let error = ["/last_assistant_message", "/error"]
                    .iter()
                    .find_map(|k| str_at(&input, k))
                    .unwrap_or("the turn ended on an API error")
                    .to_owned();
                let _ = reply.send(String::new());
                if self.turn.is_some() && !self.go_on().await {
                    self.end_turn(Outcome::Failed, Some(error));
                }
            }
            _ => {
                let _ = reply.send(String::new());
            }
        }
    }

    fn on_agentos_hook(&mut self, event: &str, input: &Value, reply: oneshot::Sender<String>) {
        // A new conversation has a passing id until its first message is stored.
        let passing = match event {
            "SessionStart" => str_at(input, "/source") != Some("resume"),
            other => other == "UserPromptSubmit",
        };
        let id = str_at(input, "/session_id").filter(|_| !passing);
        if id.is_some() && self.session.as_deref() != id {
            self.session = id.map(str::to_owned);
            if self.ready {
                self.emit(Event::Ready {
                    session: self.session.clone(),
                    model: self.model.clone(),
                });
            }
        }
        match event {
            "SessionStart" if !self.ready && self.ready_by.is_none() => {
                self.ready_by = Some(tokio::time::Instant::now() + READY_FALLBACK);
            }
            "UserPromptSubmit" => {
                if self.turn.is_none() {
                    self.turn = Some(Turn::new(false));
                }
                self.adopt_typed();
            }
            "PreToolUse" => {
                if let Some(t) = self.turn.as_mut() {
                    t.stopped = None;
                }
                self.call_begins(input);
            }
            "PostToolUse" | "PostToolUseFailure" => self.call_ended(event, input),
            "PermissionRequest" if self.bypass => {
                let _ = reply.send(permission(true, None));
                return;
            }
            "PermissionRequest" => return self.on_permission(input, reply),
            "Stop" => {
                let said = str_at(input, "/last_assistant_message").unwrap_or_default();
                if let Some(t) = self.turn.as_mut() {
                    t.stopped = Some(said.to_owned());
                }
            }
            _ => {}
        }
        let _ = reply.send(String::new());
    }

    /// A `PreToolUse` hook.
    fn call_begins(&mut self, input: &Value) {
        let call = str_at(input, "/tool_use_id").unwrap_or_default();
        if !call.is_empty() {
            self.open.insert(call.to_owned());
        }
        self.emit(Event::tool(call, str_at(input, "/tool_name").unwrap_or("tool"), input.get("tool_input")));
    }

    /// A `PostToolUse` or `PostToolUseFailure` hook, unless the transcript had the result first.
    fn call_ended(&mut self, event: &str, input: &Value) {
        let Some(call) = str_at(input, "/tool_use_id").filter(|c| self.open.remove(*c)) else { return };
        let end = if event == "PostToolUse" {
            let said = input.get("tool_response").unwrap_or(&Value::Null);
            Event::tool_end(call, Some(true), &result::claude_text(said), result::claude_diff(said))
        } else {
            Event::tool_end(call, Some(false), str_at(input, "/error").unwrap_or_default(), Vec::new())
        };
        self.emit(end);
    }

    /// A call waits for an answer, by Command::Answer or in the terminal.
    fn on_permission(&mut self, input: &Value, reply: oneshot::Sender<String>) {
        self.next += 1;
        let request = format!("terminal-{}", self.next);
        let tool_input = input.get("tool_input").cloned().unwrap_or(json!({}));
        self.ask(
            request.clone(),
            str_at(input, "/tool_name").unwrap_or("tool").to_owned(),
            crate::claude::approval_detail(&tool_input),
            text_of(&tool_input),
        );
        self.perm_calls.insert(request.clone(), call_of(input));
        self.perms.insert(request, reply);
    }

    /// Let go of the approvals whose hooks are gone: the agent stopped them, because the call
    /// was answered in the terminal.
    fn release_gone(&mut self) {
        let gone: Vec<String> = self
            .perms
            .iter()
            .filter(|(_, reply)| reply.is_closed())
            .map(|(request, _)| request.clone())
            .collect();
        for request in gone {
            self.release_perm(&request);
        }
    }

    /// Let go of approvals answered in the terminal: their hooks print nothing, and fleetosd
    /// forgets them.
    fn release_perms(&mut self) {
        self.perm_calls.clear();
        for (request, reply) in self.perms.drain() {
            let _ = reply.send(String::new());
            let _ = self.ev.send(Event::ApprovalSettled { request });
        }
    }

    /// Let go of one approval answered in the terminal.
    fn release_perm(&mut self, request: &str) {
        self.perm_calls.remove(request);
        if let Some(reply) = self.perms.remove(request) {
            let _ = reply.send(String::new());
            let _ = self.ev.send(Event::ApprovalSettled {
                request: request.to_owned(),
            });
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
        self.idle_seen = false;
        self.held_at = self.held.is_some().then(tokio::time::Instant::now);
        let outcome = if turn.cancelling && outcome == Outcome::Done {
            Outcome::Cancelled
        } else {
            outcome
        };
        // Its last words, which the turn's end carries (not said again on a line of their own).
        let text = last
            .filter(|t| !t.trim().is_empty())
            .map(|t| t.trim().to_owned())
            .unwrap_or(turn.text);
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
        // Claude writes its words a moment after the hook of the call that follows them, so they
        // wait here for that call, whose place they get (specs/conversation.md R-001).
        let mut words: Vec<String> = Vec::new();
        for line in buf[..end].split(|b| *b == b'\n') {
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if report && str_at(&v, "/type") == Some("user") {
                for (call, end) in result::claude_ends(&v) {
                    if self.open.remove(&call) {
                        self.emit(end);
                    }
                }
            }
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
                        words.push(text);
                    }
                } else if let Some(call) = str_at(&b, "/id").filter(|_| str_at(&b, "/type") == Some("tool_use")) {
                    for text in words.drain(..) {
                        self.emit(Event::Said { text, before: Some(call.to_owned()) });
                    }
                }
            }
        }
        for text in words {
            self.emit(Event::Said { text, before: None });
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
    fn reads_agy_reports() {
        let s = status_of(
            "state=blocked:kind=permission:app=antigravity:msg=QXBwcm92ZSBCYXNoOiBybSAtZiBSRUFETUUubWQ=",
        )
        .expect("a status");
        assert_eq!(s.state, "blocked");
        assert_eq!(s.kind.as_deref(), Some("permission"));
        assert_eq!(s.msg.as_deref(), Some("Approve Bash: rm -f README.md"));
        assert_eq!(
            dialog_request("Approve Bash: rm -f README.md"),
            ("Bash".into(), "rm -f README.md".into())
        );
        assert_eq!(dialog_request("Trust this folder?").0, "permission");
        assert_eq!(base64("ZG9uZQ"), Some(b"done".to_vec()));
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

    /// A terminal around a real PTY running `cat`, with nothing driving it.
    fn cat_terminal() -> (Arc<Terminal>, Box<dyn portable_pty::Child + Send + Sync>) {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty");
        let child = pair
            .slave
            .spawn_command(CommandBuilder::new("cat"))
            .expect("cat");
        drop(pair.slave);
        let writer = pair.master.take_writer().expect("writer");
        let (hooks, _) = mpsc::unbounded_channel();
        let term = Arc::new(Terminal {
            inner: Mutex::new(Inner {
                writer,
                master: pair.master,
                screen: vt100::Parser::new(ROWS, COLS, SCROLLBACK),
                viewers: Vec::new(),
                next_id: 0,
                active: None,
                size: (ROWS, COLS),
                trust_keys: 0,
                trust_seen: String::new(),
                person_enter: PersonEnter::default(),
            }),
            hooks,
            trusted: AtomicBool::new(true),
            answers: false,
            closed: AtomicBool::new(false),
        });
        (term, child)
    }

    // spec: agentos.AC-008
    #[test]
    fn agentos_gets_its_hooks_and_fleetos_for_this_chat_only() {
        let mut spec = crate::tests::spec(fleetos_proto::AgentKind::Agentos);
        spec.model = Some("claude/haiku".into());
        spec.resume = Some("s1".into());
        spec.mcp = Some(crate::Mcp {
            exe: "/bin/fleetos".into(),
            env: vec![("FLEETOS_ENDPOINT".into(), "agentos.a".into())],
        });
        let a = agentos_args(&spec, Path::new("/bin/fleetos"));
        assert_eq!(a[..2], ["chat", "--settings"]);
        assert_eq!(a[3..], ["--model", "claude/haiku", "--session", "s1"]);
        let settings: Value = serde_json::from_str(&a[2]).expect("json");
        assert_eq!(settings["permissions"]["mode"], "ask");
        let server = &settings["mcpServers"]["fleetos"];
        assert_eq!(server["args"], json!(["mcp", "--kind", "agentos"]));
        assert_eq!(server["env"], json!({ "FLEETOS_ENDPOINT": "agentos.a" }));
        let ask = &settings["hooks"]["PermissionRequest"][0]["hooks"][0];
        assert_eq!(ask["command"], "'/bin/fleetos' terminal-hook PermissionRequest");
        assert_eq!(ask["timeout"], APPROVAL_HOOK_TIMEOUT_S);
    }

    // spec: agentos.AC-008
    #[test]
    fn what_agentos_asks_its_terminal_is_taken_out_also_when_cut() {
        let (draw, asked, cut) = questions(b"a\x1b[?u\x1b[c\x1b[2Jb\x1b[6n\x1b[");
        assert_eq!(draw, b"a\x1b[2Jb");
        assert_eq!(asked, [ASKS_KEYBOARD, ASKS_KIND, ASKS_CURSOR]);
        assert_eq!(cut, b"\x1b[");
        let (draw, asked, cut) = questions(b"\x1b[1mx");
        assert_eq!((draw.as_slice(), asked.len(), cut.len()), (&b"\x1b[1mx"[..], 0, 0));
    }

    // spec: agentos.AC-010
    #[test]
    fn a_task_is_never_a_command_of_the_agentos_chat() {
        assert_eq!(agentos_prompt("fix it\nnow\n"), "fix it\nnow ");
        assert_eq!(agentos_prompt("/clear"), "Task: /clear ");
        assert_eq!(agentos_prompt("!rm -rf x"), "Task: !rm -rf x ");
        assert_eq!(agentos_prompt("look in C:\\"), "look in C:\\ ");
    }

    // spec: typed-prompt.AC-001
    #[test]
    fn a_persons_enter_is_noted_once_and_for_a_while() {
        let mut e = PersonEnter::default();
        e.keys(b"push");
        assert!(!e.take(TYPED_WINDOW), "no Enter yet");
        e.keys(b"push\r");
        assert!(e.take(TYPED_WINDOW));
        assert!(!e.take(TYPED_WINDOW), "used up by the turn it started");
        e.keys(b"\n");
        e.0 = std::time::Instant::now().checked_sub(TYPED_WINDOW * 2);
        assert!(!e.take(TYPED_WINDOW), "too long ago");

        let (term, mut child) = cat_terminal();
        let (id, _rx) = term.attach(24, 80, true);
        term.typed(id, b"push\r");
        assert!(term.person_typed(TYPED_WINDOW), "from the person's own viewer");
        let _ = child.kill();
    }

    // spec: typed-prompt.AC-002
    #[test]
    fn only_the_persons_viewer_makes_a_typed_turn() {
        let (term, mut child) = cat_terminal();
        // A worker or an agent session above this worker joined, and pressed Enter.
        let (agent, _rx) = term.attach(24, 80, false);
        term.typed(agent, b"push\r");
        assert!(!term.person_typed(TYPED_WINDOW));
        // What fleetosd writes itself: a task's prompt, a steer, mail, a dialog answer.
        term.input(b"\x1b[200~push\x1b[201~");
        term.input(b"\r");
        term.write(b"\r");
        assert!(!term.person_typed(TYPED_WINDOW));
        let _ = child.kill();
    }
}
