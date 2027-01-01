//! Claude terminal workers' turns against a real daemon and a stand-in TUI that runs its hooks
//! the way Claude Code 2.1.346 did: a turn that ends on an API error (SessionStart,
//! UserPromptSubmit, then StopFailure and no Stop; specs/api-error-turn.md), and a turn that
//! stops with a background command running (`Stop` lists it in `background_tasks`; when it ends
//! Claude runs a `<task-notification>` turn of its own; specs/background-turn.md).

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// Says it takes input (OSC 7501), then for each prompt: `API-FAIL` fails on the API,
/// `SLOW-FAIL` fails after a second (time for a steer), `BG-JOB` and `BG-LONG` stop with a
/// background command running for 1.5 s or 6 s, anything else ends normally. Every prompt is
/// appended to the file `prompts` in its working directory.
const TUI: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time
running = []
args = sys.argv[1:]
hooks = json.loads(args[args.index("--settings") + 1])["hooks"]
def hook(event, data):
    cmd = hooks[event][0]["hooks"][0]["command"]
    return subprocess.run(cmd, shell=True, input=json.dumps({"hook_event_name": event, **data}), text=True, capture_output=True).stdout
def report(state):
    sys.stdout.write("\x1b]7501;state=" + state + ":app=claude-code\x07"); sys.stdout.flush()
hook("SessionStart", {"session_id": "s1", "transcript_path": os.path.abspath("said.jsonl")})
report("idle")
pasted = ""
for raw in sys.stdin:
    # One bracketed paste is one prompt, however many lines it has.
    pasted += raw
    if "\x1b[200~" in pasted and "\x1b[201~" not in pasted:
        continue
    line = pasted.replace("\x1b[200~", "").replace("\x1b[201~", "").replace("\x1b", "").strip()
    pasted = ""
    if not line:
        continue
    open("prompts", "a").write(line + "\n")
    hook("UserPromptSubmit", {"prompt": line})
    report("working")
    if "PERM-PAR" in line:
        # Two calls of one message: `rm` waits on approval while `git diff` runs and ends.
        rm = {"tool_name": "Bash", "tool_input": {"command": "rm build.log"}}
        diff = {"tool_name": "Bash", "tool_input": {"command": "git diff"}}
        answer = {}
        def ask():
            answer["out"] = hook("PermissionRequest", rm)
        asking = threading.Thread(target=ask)
        asking.start()
        time.sleep(0.5)
        hook("PreToolUse", diff)
        hook("PostToolUse", diff)
        open("diff-done", "w").write("")
        asking.join()
        allowed = '"allow"' in answer.get("out", "")
        if allowed:
            hook("PostToolUse", rm)
        hook("Stop", {"last_assistant_message": "rm allowed" if allowed else "rm not answered", "background_tasks": []})
        report("idle")
    elif "PERM-ONE" in line:
        # One call answered in Claude's own dialog: its hook is let go when the call ends.
        rm = {"tool_name": "Bash", "tool_input": {"command": "rm build.log"}}
        answer = {}
        def ask():
            answer["out"] = hook("PermissionRequest", rm)
        asking = threading.Thread(target=ask)
        asking.start()
        time.sleep(0.5)
        hook("PostToolUse", rm)
        asking.join()
        hook("Stop", {"last_assistant_message": "hook let go: " + repr(answer.get("out")), "background_tasks": []})
        report("idle")
    elif "PERM-TYPED" in line or "PERM-ALLOWED" in line or "PERM-FETCH" in line or "PERM-WEB" in line:
        # A request in a turn a person typed. What the hook printed is kept in `perm-out`. When
        # it printed nothing, Claude's own dialog is up and the person answers on the next line;
        # a `y` runs the command (the file `ran`).
        shell = {"PERM-TYPED": "git push origin main", "PERM-FETCH": "git fetch"}.get(line.split()[0], "ls")
        call = {"tool_name": "Bash", "tool_input": {"command": shell}}
        if "PERM-WEB" in line:
            shell = "https://example.com"
            call = {"tool_name": "WebFetch", "tool_input": {"url": shell}}
        out = hook("PermissionRequest", call)
        open("perm-out", "a").write(repr(out) + "\n")
        if not out:
            open("dialog-open", "w").write("")
            answer = sys.stdin.readline()
            open("dialog-answer", "w").write(repr(answer))
            if answer.strip() == "y":
                open("ran", "w").write(shell)
        elif '"allow"' in out:
            open("ran", "w").write(shell)
        hook("PostToolUse", call)
        hook("Stop", {"last_assistant_message": "typed turn done", "background_tasks": []})
        report("idle")
    elif "AUTO-PERM" in line:
        # The task ends at once; a second later Claude starts a turn of its own that asks.
        def auto():
            hook("UserPromptSubmit", {"prompt": "<task-notification>b1 completed</task-notification>"})
            report("working")
            out = hook("PermissionRequest", {"tool_name": "Bash", "tool_input": {"command": "git push origin main"}})
            open("auto-out", "w").write(out)
            hook("Stop", {"last_assistant_message": "auto turn done", "background_tasks": []})
            report("idle")
        threading.Timer(1.0, auto).start()
        hook("Stop", {"last_assistant_message": "did: " + line[:40], "background_tasks": []})
        report("idle")
    elif "BG-JOB" in line or "BG-LONG" in line:
        job = {"id": "b1", "type": "shell", "status": "running", "description": "e2e suite"}
        running.append(job)
        def done():
            running.remove(job)
            hook("UserPromptSubmit", {"prompt": "<task-notification>b1 completed</task-notification>"})
            hook("Stop", {"last_assistant_message": "suite passed", "background_tasks": []})
        threading.Timer(1.5 if "BG-JOB" in line else 6, done).start()
        hook("Stop", {"last_assistant_message": "started the suite", "background_tasks": list(running)})
    elif "API-FAIL" in line or "SLOW-FAIL" in line:
        if "SLOW-FAIL" in line:
            time.sleep(1.5)
        hook("StopFailure", {"error": "server_error", "last_assistant_message": "API Error: Connection refused"})
        # What Claude Code 2.1.346 reported after an API error: error, not idle.
        report("error")
    elif "LATE-WORDS" in line:
        # Claude Code runs the hook of a call, and writes the words before it a moment after.
        call = {"tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_use_id": "t1"}
        hook("PreToolUse", call)
        with open("said.jsonl", "a") as f:
            for block in [{"type": "text", "text": "I will look."}, {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]:
                f.write(json.dumps({"type": "assistant", "message": {"id": "m1", "content": [block]}}) + "\n")
        hook("PostToolUse", {**call, "tool_response": {"stdout": "a.rs"}})
        hook("Stop", {"last_assistant_message": "Seen.", "background_tasks": []})
        report("idle")
    else:
        hook("Stop", {"last_assistant_message": "did: " + line[:40], "background_tasks": list(running)})
        report("idle")
"#;

/// A stand-in AgentOS chat, as 0.1.67 behaves: it asks its terminal for the cursor and ends without
/// an answer; `idle` comes again with the first key after a turn; `Stop` and then `done` end a
/// turn; a new chat has a passing session id until its first tool call. `CARD` shows a card that its
/// hook or a key answers, `SLOW` runs long enough for a message to join, `FAIL` ends in an error.
const AGENTOS: &str = r#"#!/usr/bin/env python3
import base64, json, os, select, signal, subprocess, sys, time, tty
args = sys.argv[1:]
open("args", "a").write(json.dumps(args) + "\n")
if "--settings" not in args: sys.exit(2)
settings = json.loads(args[args.index("--settings") + 1])
tty.setraw(0)
resumed = args[args.index("--session") + 1] if "--session" in args else None
session = resumed or "passing"
def out(text):
    sys.stdout.write(text); sys.stdout.flush()
def report(state, msg=""):
    more = ":msg=" + base64.b64encode(msg[:160].encode()).decode() if msg else ""
    out("\x1b]7501;state=" + state + ":app=agentos" + more + "\x1b\\")
def start(event, data):
    cmd = settings["hooks"][event][0]["hooks"][0]["command"]
    p = subprocess.Popen(cmd, shell=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, start_new_session=True)
    p.stdin.write(json.dumps({"hook_event_name": event, "session_id": session, **data})); p.stdin.close()
    return p
def hook(event, **data):
    p = start(event, data); said = p.stdout.read(); p.wait(); return said
def keys(wait):
    return os.read(0, 65536).decode() if select.select([0], [], [], wait)[0] else ""
typed = ""
def message(wait):
    """One submitted message, "\x1b" for Esc, or None when nothing came."""
    global typed
    until = time.time() + wait
    while time.time() < until:
        typed += keys(0.05)
        if typed.startswith("\x1b") and not typed.startswith("\x1b["):
            typed = typed[1:]; open("escapes", "a").write("x"); return "\x1b"
        if "\r" in typed:
            line, typed = typed.split("\r", 1)
            return line.replace("\x1b[200~", "").replace("\x1b[201~", "")
    return None
out("\x1b[?u\x1b[c\x1b[6n")
asked = ""
while "R" not in asked:
    got = keys(3)
    if not got: sys.exit("The cursor position could not be read within a normal duration")
    asked += got
hook("SessionStart", source="resume" if resumed else "startup")
if os.path.exists("no-model"): report("error", "no model is configured")
else: report("idle")
def turn(line):
    global session
    open("prompts", "a").write(line + "\n")
    report("idle"); report("working", line)
    hook("UserPromptSubmit", prompt=line)
    said = "did: " + line.strip() + " " + "long " * 60 + "END"
    if "FAIL" in line: return report("error", "the provider is away")
    if "SLOW" in line:
        more = message(2)
        if more == "\x1b": return report("idle")
        said = "joined: " + str(more)
    if "CARD" in line:
        session = resumed or "lasting"
        call = {"tool_name": "Bash", "tool_input": {"command": "git push origin main " + "x" * 300}}
        hook("PreToolUse", **call)
        report("blocked:kind=permission", "Allow it?")
        asks = start("PermissionRequest", call)
        while True:
            key = keys(0.05)
            if key:
                os.killpg(asks.pid, signal.SIGKILL); answer = {"behavior": "allow" if key == "y" else "deny", "message": "by key"}
                break
            if asks.poll() is not None:
                answer = json.loads(asks.stdout.read())["hookSpecificOutput"]["decision"]; break
        report("working", line)
        said = "card: " + json.dumps(answer, sort_keys=True)
        if message(0.7) == "\x1b": return report("idle")
    hook("Stop", last_assistant_message=said)
    report("done", said)
while True:
    line = message(3600)
    if line and line != "\x1b": turn(line)
"#;

/// A stand-in agy: OSC 7501 only. A prompt with `PERM` in it ends in agy's own permission dialog
/// (`blocked`, `kind=permission`), whose answer is the next line read: a key from fleetosd would
/// arrive there too. The answer is kept in `dialog-answer`; every prompt in `prompts`.
const AGY: &str = r#"#!/usr/bin/env python3
import base64, sys
def report(state, more=""):
    sys.stdout.write("\x1b]7501;state=" + state + more + "\x07"); sys.stdout.flush()
def b64(text):
    return base64.b64encode(text.encode()).decode()
report("idle", ":app=antigravity")
for raw in sys.stdin:
    line = raw.replace("\x1b[200~", "").replace("\x1b[201~", "").replace("\x1b", "").strip()
    if not line:
        continue
    open("prompts", "a").write(line + "\n")
    report("working", ":app=antigravity")
    if "PERM" in line:
        report("blocked", ":kind=permission:app=antigravity:msg=" + b64("Approve Bash: git push origin main"))
        open("dialog-open", "w").write("")
        open("dialog-answer", "w").write(repr(sys.stdin.readline()))
        report("working", ":app=antigravity")
    report("done", ":app=antigravity:msg=" + b64("did: " + line[:40]))
    report("idle", ":app=antigravity")
"#;

/// A stand-in `rex` for `rex api call -s <block> <method> -`: it keeps one session view in
/// `rex-view.json` beside it, makes splits and floating layers in it, sets labels and layer
/// states, and logs each call as `<method> <arguments>` to `rex-calls`. With a file `rex-fail`
/// beside it, every call fails.
const REX: &str = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
if os.path.exists(os.path.join(here, "rex-fail")):
    sys.stderr.write("rex: no server\n"); sys.exit(1)
args = sys.argv[1:]
method = args[args.index("-s") + 2]
body = json.loads(sys.stdin.read() or "{}")
open(os.path.join(here, "rex-calls"), "a").write(method + " " + json.dumps(body) + "\n")
vf = os.path.join(here, "rex-view.json")
view = json.load(open(vf)) if os.path.exists(vf) else {"windows": [{"window_id": "window:w", "layers": [
    {"layer_id": "layer:t", "kind": "tiled", "blocks": [{"block_id": "block:me", "label": "shell"}]}]}]}
layers = view["windows"][0]["layers"]
blocks = [b for l in layers for b in l["blocks"]]
out = {}
if method == "session.new_split":
    n = len(blocks) + 1
    b = body["layout"]["block"]
    layers[0]["blocks"].append({"block_id": "block:%d" % n, "label": b["label"]})
    out = {"block_ids": ["block:%d" % n]}
elif method == "session.new_layer":
    n = len(blocks) + 1
    b = body["layout"]["block"]
    layers.append({"layer_id": "layer:%d" % n, "kind": "floating", "blocks": [{"block_id": "block:%d" % n, "label": b["label"]}]})
    out = {"block_ids": ["block:%d" % n]}
elif method == "session.set_block_label":
    for b in blocks:
        if b["block_id"] == body["block_id"]: b["label"] = body["label"]
elif method == "session.set_layer_state":
    for l in layers:
        if l["layer_id"] == body["layer_id"]:
            if body["state"] == "minimized": l["state"] = "minimized"
            else: l.pop("state", None)
elif method == "session.view":
    out = view
json.dump(view, open(vf, "w"))
print(json.dumps(out))
"#;

struct Daemon {
    _dir: tempfile::TempDir,
    _guard: DaemonGuard,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    home: PathBuf,
    /// PATH with the stand-in rex first.
    path: String,
    /// The daemon's process, which the guard stops.
    _daemon: std::process::Child,
}

impl Daemon {
    fn start() -> Daemon {
        Daemon::start_with("")
    }

    /// With more `[workers]` settings.
    fn start_with(workers: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let tui = dir.path().join("claude");
        common::write_script(&tui, TUI);
        let agy = dir.path().join("agy");
        common::write_script(&agy, AGY);
        let agentos = dir.path().join("agentos");
        common::write_script(&agentos, AGENTOS);
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\nagy = \"{}\"\nagentos = \"{}\"\n[workers]\nterminal = [\"claude\", \"agy\", \"agentos\"]\n{workers}",
                tui.display(),
                agy.display(),
                agentos.display()
            ),
        )
        .expect("config");
        // A stand-in rex first on the daemon's PATH (specs/rex.md).
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        common::write_script(&bin.join("rex"), REX);
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let guard = DaemonGuard::new(&home);
        let daemon = std::process::Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", &home)
            .env("PATH", &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start daemon");
        wait_for("the daemon listening", || Paths::new(&home).socket().exists());
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(fleetos_daemon::ensure_running(
            &Paths::new(&home),
            std::path::Path::new(env!("CARGO_BIN_EXE_fleetos")),
        ))
        .expect("start daemon");
        Daemon {
            client: Client::new(Paths::new(&home)),
            rt,
            _guard: guard,
            _dir: dir,
            cwd,
            home,
            path,
            _daemon: daemon,
        }
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    fn worker(&self) -> String {
        let v = self.call(
            "spawn",
            json!({ "as": "human", "kind": "claude", "cwd": self.cwd, "pane": false }),
        );
        let name = v["name"].as_str().expect("name").to_owned();
        wait_for("the worker ready", || self.state(&name) == "idle");
        name
    }

    fn state(&self, worker: &str) -> String {
        let all = self.call("status", json!({ "as": "human" }));
        all.as_array()
            .and_then(|a| a.iter().find(|w| w["name"] == worker))
            .and_then(|w| w["state"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn dispatch(&self, worker: &str, prompt: &str) -> String {
        let v = self.call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt }),
        );
        v["task"].as_str().expect("task").to_owned()
    }

    /// The task's result once it has ended.
    fn ended(&self, task: &str) -> Value {
        let mut got = Value::Null;
        wait_for("the task ending", || {
            got = self.call("result", json!({ "as": "human", "task": task }));
            !matches!(got["state"].as_str(), Some("running" | "queued" | "awaiting_approval") | None)
        });
        got
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// spec: conversation.AC-013
#[test]
fn words_written_after_their_call_say_which_call_it_was() {
    let d = Daemon::start();
    let w = d.worker();
    let done = d.ended(&d.dispatch(&w, "LATE-WORDS please"));
    assert_eq!(done["state"], "done", "{done}");
    let got = d.call("events", json!({ "kinds": ["said", "tool"], "timeout_s": 0 }));
    let of = |kind: &str| got["events"].as_array().and_then(|l| l.iter().find(|e| e["kind"] == json!(kind))).unwrap_or_else(|| panic!("no {kind}: {got}")).clone();
    let (said, tool) = (of("said"), of("tool"));
    assert_eq!(said["data"]["text"], json!("I will look."), "{said}");
    assert_eq!((&said["data"]["before"], &tool["data"]["call"]), (&json!("t1"), &json!("t1")), "{said} {tool}");
}

// spec: api-error-turn.AC-001
// spec: api-error-turn.AC-002
#[test]
fn a_turn_that_ends_on_an_api_error_fails_the_task_and_the_worker_goes_on() {
    let d = Daemon::start();
    let w = d.worker();
    let failed = d.ended(&d.dispatch(&w, "API-FAIL please"));
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(failed.to_string().contains("API Error: Connection refused"), "{failed}");
    wait_for("the worker idle", || d.state(&w) == "idle");

    let next = d.ended(&d.dispatch(&w, "try again"));
    assert_eq!(next["state"], "done", "{next}");
    assert!(next.to_string().contains("did: try again"), "{next}");
}

// spec: api-error-turn.AC-003
#[test]
fn a_steer_waiting_when_the_turn_fails_goes_on_with_the_task() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.dispatch(&w, "SLOW-FAIL please");
    wait_for("the worker busy", || d.state(&w) == "busy");
    d.call(
        "steer",
        json!({ "as": "human", "task": task, "text": "go on instead" }),
    );
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert!(ended.to_string().contains("did: go on instead"), "{ended}");
}

impl Daemon {
    /// The prompts the stand-in TUI has taken.
    fn prompts(&self) -> String {
        std::fs::read_to_string(self.cwd.join("prompts")).unwrap_or_default()
    }

    /// Give `prompt` and wait until its turn has stopped with the background command running.
    fn waiting(&self, worker: &str, prompt: &str) -> String {
        let task = self.dispatch(worker, prompt);
        wait_for("the turn stopping", || self.prompts().contains(prompt));
        std::thread::sleep(Duration::from_millis(700));
        task
    }
}

// spec: background-turn.AC-001
#[test]
fn a_turn_that_stops_with_a_background_command_running_ends_when_it_has() {
    let d = Daemon::start();
    let w = d.worker();
    let ended = d.ended(&d.dispatch(&w, "BG-JOB run the suite"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "suite passed", "{ended}");
}

// spec: background-turn.AC-002
#[test]
fn the_background_wait_is_bounded() {
    let d = Daemon::start_with("background_wait_s = 1\n");
    let w = d.worker();
    let at = Instant::now();
    let ended = d.ended(&d.dispatch(&w, "BG-LONG run the suite"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "started the suite", "{ended}");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
}

// spec: background-turn.AC-003
#[test]
fn a_steer_while_waiting_on_a_background_command_is_typed_at_once() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.waiting(&w, "BG-LONG run the suite");
    d.call(
        "steer",
        json!({ "as": "human", "task": task, "text": "also check the logs" }),
    );
    wait_for("the steer typed", || d.prompts().contains("also check the logs"));
    let now = d.call("result", json!({ "as": "human", "task": task }));
    assert_eq!(now["state"], "running", "{now}");
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "suite passed", "{ended}");
}

// spec: background-turn.AC-004
#[test]
fn a_cancel_while_waiting_on_a_background_command_ends_the_task() {
    let d = Daemon::start();
    let w = d.worker();
    let at = Instant::now();
    let task = d.waiting(&w, "BG-LONG run the suite");
    d.call("cancel", json!({ "as": "human", "task": task }));
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
}

impl Daemon {
    /// The open approval requests of the human.
    fn open_requests(&self) -> Vec<String> {
        let open = self.call("approvals", json!({ "as": "human" }));
        let list = open.get("approvals").unwrap_or(&open);
        list.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| r["request_id"].as_str().or(r["request"].as_str()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

// spec: parallel-approval.AC-001
// spec: typed-prompt.AC-006
#[test]
fn an_approval_stays_open_while_a_parallel_call_ends() {
    let d = Daemon::start();
    let w = d.worker();
    let task = d.dispatch(&w, "PERM-PAR clean up");
    wait_for("the parallel call ending", || d.cwd.join("diff-done").exists());
    std::thread::sleep(Duration::from_millis(300));
    let open = d.open_requests();
    assert_eq!(open.len(), 1, "{open:?}");
    d.call(
        "approve",
        json!({ "as": "human", "request_id": open[0], "allow": true }),
    );
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "rm allowed", "{ended}");
}

// spec: parallel-approval.AC-002
#[test]
fn an_approval_answered_in_the_terminal_is_let_go_when_its_call_ends() {
    let d = Daemon::start();
    let w = d.worker();
    let ended = d.ended(&d.dispatch(&w, "PERM-ONE clean up"));
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"], "hook let go: ''", "{ended}");
    assert!(d.open_requests().is_empty());
}

impl Daemon {
    /// Where the stand-in rex keeps its view and its log.
    fn rex_dir(&self) -> PathBuf {
        self.home.parent().expect("dir").join("bin")
    }

    /// The stand-in rex's calls so far, as (method, arguments).
    fn rex_calls(&self) -> Vec<(String, Value)> {
        std::fs::read_to_string(self.rex_dir().join("rex-calls"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (m, a) = l.split_once(' ')?;
                Some((m.to_owned(), serde_json::from_str(a).ok()?))
            })
            .collect()
    }

    /// Run the fleetos CLI from a Rex terminal (block:me), with the stand-in rex.
    fn cli(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &self.home)
            .env("PATH", &self.path)
            .env("REX_BLOCK", "block:me")
            .env("REX_SERVER", "unix:///x.sock")
            .current_dir(&self.cwd)
            .output()
            .expect("fleetos")
    }

    /// Spawn a terminal worker from the Rex terminal: the spawn's answer.
    fn spawn_in_rex(&self) -> Value {
        let out = self.cli(&["spawn", "--kind", "claude", "--json"]);
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
    }
}

// spec: rex.AC-001
#[test]
fn workers_spawned_in_rex_open_right_of_the_caller_then_below() {
    let d = Daemon::start();
    let first = d.spawn_in_rex();
    let second = d.spawn_in_rex();
    assert_eq!(first["pane"], "rex", "{first}");
    assert_eq!(second["pane"], "rex", "{second}");
    let splits: Vec<Value> = d
        .rex_calls()
        .into_iter()
        .filter(|(m, _)| m == "session.new_split")
        .map(|(_, a)| a)
        .collect();
    assert_eq!(splits.len(), 2, "{splits:?}");
    assert_eq!(splits[0]["anchor_id"], "block:me");
    assert_eq!(splits[0]["direction"], "horizontal");
    assert_eq!(splits[1]["anchor_id"], "block:2");
    assert_eq!(splits[1]["direction"], "vertical");
    for (s, w) in splits.iter().zip([&first, &second]) {
        let name = w["name"].as_str().expect("name");
        assert_eq!(s["focus"], false);
        let block = &s["layout"]["block"];
        assert_eq!(block["label"], format!("▣ {name} · starting"));
        let argv = block["options"]["command"].to_string();
        assert!(argv.contains("\"attach\"") && argv.contains(name), "{argv}");
        assert_eq!(block["options"]["env"]["FLEETOS_HOME"], json!(d.home));
    }
}

// spec: rex.AC-002
#[test]
fn a_rex_panes_label_follows_its_worker() {
    use std::io::{BufRead, Write};
    let d = Daemon::start();
    let w = d.worker();
    // A viewer in Rex block:9, as `fleetos attach` in a Rex pane sends it.
    let mut viewer = std::os::unix::net::UnixStream::connect(Paths::new(&d.home).socket())
        .expect("connect");
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach", "params": {
        "worker": w, "rows": 24, "cols": 80, "rex_block": "block:9", "rex_server": "unix:///x.sock" } });
    writeln!(viewer, "{req}").expect("attach");
    let mut answer = String::new();
    std::io::BufReader::new(viewer.try_clone().expect("clone"))
        .read_line(&mut answer)
        .expect("answer");
    assert!(answer.contains("\"ok\":true"), "{answer}");

    let task = d.dispatch(&w, "PERM-PAR clean up");
    wait_for("the approval", || d.open_requests().len() == 1);
    let open = d.open_requests();
    d.call(
        "approve",
        json!({ "as": "human", "request_id": open[0], "allow": true }),
    );
    assert_eq!(d.ended(&task)["state"], "done");
    let labels = || -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for (m, a) in d.rex_calls() {
            if m == "session.set_block_label" && a["block_id"] == "block:9" {
                let l = a["label"].as_str().unwrap_or_default().to_owned();
                if seen.last() != Some(&l) {
                    seen.push(l);
                }
            }
        }
        seen
    };
    let want: Vec<String> = ["idle", "busy", "approval", "busy", "idle"]
        .iter()
        .map(|s| format!("▣ {w} · {s}"))
        .collect();
    wait_for("the last label", || labels().last() == want.last());
    assert_eq!(labels(), want);
    drop(viewer);
}

// spec: rex.AC-003
#[test]
fn the_floating_console_shows_hides_and_shows_again() {
    let d = Daemon::start();
    let said: Vec<String> = (0..3)
        .map(|_| {
            let out = d.cli(&["console", "--float"]);
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        })
        .collect();
    assert_eq!(said, ["console shown", "console hidden", "console shown"]);
    let calls = d.rex_calls();
    let layers = calls.iter().filter(|(m, _)| m == "session.new_layer").count();
    assert_eq!(layers, 1, "{calls:?}");
    let states: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "session.set_layer_state")
        .map(|(_, a)| &a["state"])
        .collect();
    assert_eq!(states, [&json!("minimized"), &json!("normal")]);
}

// spec: rex.AC-004
#[test]
fn a_failing_rex_never_fails_a_spawn() {
    let d = Daemon::start();
    std::fs::write(d.rex_dir().join("rex-fail"), "").expect("fail");
    let spawned = d.spawn_in_rex();
    let name = spawned["name"].as_str().expect("spawned");
    let pane = spawned["pane"].as_str().unwrap_or_default();
    assert!(pane.starts_with("none: rex session.view"), "{spawned}");
    wait_for("the worker ready", || d.state(name) == "idle");
}

impl Daemon {
    /// A worker of `kind` under `worktree` permissions, ready.
    fn worker_of(&self, kind: &str) -> String {
        let v = self.call(
            "spawn",
            json!({ "as": "human", "kind": kind, "cwd": self.cwd, "pane": false,
                    "permissions": "worktree" }),
        );
        let name = v["name"].as_str().expect("name").to_owned();
        wait_for("the worker ready", || self.state(&name) == "idle");
        name
    }

    /// Join the worker's terminal as the person's own `fleetos attach` does.
    fn attach(&self, worker: &str) -> std::os::unix::net::UnixStream {
        use std::io::{Read, Write};
        let mut viewer = std::os::unix::net::UnixStream::connect(Paths::new(&self.home).socket())
            .expect("connect");
        let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "attach", "params": {
            "worker": worker, "rows": 24, "cols": 80 } });
        writeln!(viewer, "{req}").expect("attach");
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while viewer.read_exact(&mut byte).is_ok() && byte[0] != b'\n' {
            answer.push(byte[0]);
        }
        assert!(String::from_utf8_lossy(&answer).contains("\"ok\":true"), "{answer:?}");
        viewer
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.cwd.join(name)).unwrap_or_default()
    }
}

/// Keys typed in an attached viewer, then Enter.
fn type_line(viewer: &mut std::os::unix::net::UnixStream, text: &str) {
    press(viewer, &format!("{text}\r"));
}

/// Keys typed in an attached viewer.
fn press(viewer: &mut std::os::unix::net::UnixStream, data: &str) {
    use std::io::Write;
    let mut frame = vec![0u8];
    frame.extend((data.len() as u16).to_be_bytes());
    frame.extend(data.as_bytes());
    viewer.write_all(&frame).expect("keys");
}

// spec: typed-prompt.AC-003
// spec: typed-prompt.AC-007
#[test]
fn an_order_typed_after_the_task_ended_reaches_the_dialog_and_runs_when_answered() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    assert_eq!(d.ended(&d.dispatch(&w, "first task"))["state"], "done");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-TYPED push it");
    wait_for("the dialog", || d.cwd.join("dialog-open").exists());
    // Nobody refused it, and no supervisor is asked: the hook printed nothing.
    assert_eq!(d.file("perm-out"), "''\n");
    assert!(d.open_requests().is_empty());
    assert!(d.file("ran").is_empty());
    // The person answers yes in the pane, and the command runs.
    type_line(&mut viewer, "y");
    wait_for("the command running", || d.file("ran") == "git push origin main");
    assert_eq!(d.file("dialog-answer"), "'y\\n'");
    // The worker takes its next task as before.
    wait_for("the worker idle", || d.state(&w) == "idle");
    let next = d.ended(&d.dispatch(&w, "next task"));
    assert_eq!(next["state"], "done", "{next}");
    assert!(next.to_string().contains("did: next task"), "{next}");
}

// spec: typed-prompt.AC-011
#[test]
fn a_typed_git_fetch_the_policy_does_not_cover_is_left_to_the_dialog() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-FETCH please");
    // The worktree policy may allow it or hold it: either way it is not refused.
    wait_for("the dialog or the command", || {
        d.cwd.join("dialog-open").exists() || d.file("ran") == "git fetch"
    });
    if d.cwd.join("dialog-open").exists() {
        type_line(&mut viewer, "y");
    }
    wait_for("git fetch running", || d.file("ran") == "git fetch");
    assert!(d.open_requests().is_empty());
}

// spec: typed-prompt.AC-011
#[test]
fn a_typed_order_for_a_tool_the_policy_does_not_cover_is_left_to_the_dialog() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-WEB please");
    wait_for("the dialog", || d.cwd.join("dialog-open").exists());
    assert_eq!(d.file("perm-out"), "''\n");
    assert!(d.open_requests().is_empty());
    type_line(&mut viewer, "y");
    wait_for("the tool running", || d.file("ran") == "https://example.com");
}

// spec: typed-prompt.AC-004
#[test]
fn a_typed_request_the_policy_allows_is_allowed_without_a_dialog() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-ALLOWED please");
    wait_for("the command running", || d.file("ran") == "ls");
    assert!(d.file("perm-out").contains("allow"), "{}", d.file("perm-out"));
    assert!(!d.cwd.join("dialog-open").exists());
}

// spec: typed-prompt.AC-005
#[test]
fn a_turn_the_worker_started_itself_is_still_refused_at_once() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    // A person is attached, but typed nothing: the turn begins on its own.
    let _viewer = d.attach(&w);
    assert_eq!(d.ended(&d.dispatch(&w, "AUTO-PERM please"))["state"], "done");
    wait_for("the refusal", || !d.file("auto-out").is_empty());
    let out = d.file("auto-out");
    assert!(out.contains("deny") && out.contains("No task is running"), "{out}");
    assert!(out.contains("fleetos dispatch"), "it says what to do next: {out}");
    assert!(d.open_requests().is_empty());
}

// spec: typed-prompt.AC-008
#[test]
fn a_task_dispatched_behind_a_typed_turn_waits_for_it_and_then_runs() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-TYPED push it");
    wait_for("the dialog", || d.cwd.join("dialog-open").exists());
    let task = d.dispatch(&w, "held task");
    std::thread::sleep(Duration::from_millis(1500));
    // Not typed into the open dialog, not lost.
    assert!(!d.prompts().contains("held task"), "{}", d.prompts());
    assert!(d.file("dialog-answer").is_empty());
    let now = d.call("result", json!({ "as": "human", "task": task }));
    assert_eq!(now["state"], "running", "{now}");
    type_line(&mut viewer, "y");
    let ended = d.ended(&task);
    assert_eq!(ended["state"], "done", "{ended}");
    assert!(ended.to_string().contains("did: held task"), "{ended}");
    assert_eq!(d.file("dialog-answer"), "'y\\n'");
}

// spec: typed-prompt.AC-009
#[test]
fn cancelling_a_task_held_behind_a_typed_turn_leaves_the_typed_turn_alone() {
    let d = Daemon::start();
    let w = d.worker_of("claude");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM-TYPED push it");
    wait_for("the dialog", || d.cwd.join("dialog-open").exists());
    let task = d.dispatch(&w, "held task");
    std::thread::sleep(Duration::from_millis(500));
    d.call("cancel", json!({ "as": "human", "task": task }));
    assert_eq!(d.ended(&task)["state"], "cancelled");
    type_line(&mut viewer, "y");
    wait_for("the command running", || d.file("ran") == "git push origin main");
    // No Escape reached the typed turn, and the held prompt was never typed.
    assert_eq!(d.file("dialog-answer"), "'y\\n'");
    assert!(!d.prompts().contains("held task"), "{}", d.prompts());
}

// spec: typed-prompt.AC-010
#[test]
fn agy_leaves_its_own_dialog_to_the_person_who_typed_the_turn() {
    let d = Daemon::start();
    let w = d.worker_of("agy");
    let mut viewer = d.attach(&w);
    type_line(&mut viewer, "PERM push it");
    wait_for("agy's dialog", || d.cwd.join("dialog-open").exists());
    std::thread::sleep(Duration::from_millis(1200));
    // FleetOS pressed no key and listed no approval.
    assert!(d.file("dialog-answer").is_empty(), "{}", d.file("dialog-answer"));
    assert!(d.open_requests().is_empty());
    type_line(&mut viewer, "y");
    wait_for("the answer", || d.file("dialog-answer") == "'y\\n'");
}

impl Daemon {
    /// A task for an AgentOS worker, and its result once it has ended.
    fn does(&self, worker: &str, prompt: &str) -> Value {
        self.ended(&self.dispatch(worker, prompt))
    }

    fn open_request(&self) -> String {
        wait_for("a request", || self.open_requests().len() == 1);
        self.open_requests().remove(0)
    }

    fn approve(&self, allow: bool, note: Option<&str>) {
        let request = self.open_request();
        self.call("approve", json!({ "as": "human", "request_id": request, "allow": allow, "note": note }));
    }
}

// spec: agentos.AC-009
// spec: agentos.AC-010
#[test]
fn agentos_runs_its_chat_and_each_turn_ends_its_task() {
    let d = Daemon::start();
    let w = d.worker_of("agentos");
    // More than the one line that its report holds, and the next task too.
    for prompt in ["first", "/clear it"] {
        let got = d.does(&w, prompt);
        assert_eq!(got["state"], "done", "{got}");
        assert!(got.to_string().contains("long END"), "{got}");
    }
    assert!(d.file("prompts").contains("Task: /clear it"), "{}", d.file("prompts"));
    let got = d.does(&w, "FAIL now");
    assert_eq!(got["state"], "failed", "{got}");
    assert!(got.to_string().contains("the provider is away"), "{got}");
    assert_eq!(d.does(&w, "and on")["state"], "done");
}

// spec: agentos.AC-009
#[test]
fn a_task_for_an_agentos_without_a_model_fails_with_its_words() {
    let d = Daemon::start();
    std::fs::write(d.cwd.join("no-model"), "").expect("file");
    let w = d.worker_of("agentos");
    let got = d.does(&w, "anything");
    assert_eq!(got["state"], "failed", "{got}");
    assert!(got.to_string().contains("no model is configured"), "{got}");
}

// spec: agentos.AC-011
#[test]
fn a_steer_joins_the_running_agentos_turn() {
    let d = Daemon::start();
    let w = d.worker_of("agentos");
    let task = d.dispatch(&w, "SLOW work");
    wait_for("the turn", || d.file("prompts").contains("SLOW"));
    std::thread::sleep(Duration::from_millis(300));
    let how = d.call("steer", json!({ "as": "human", "task": task, "text": "use tabs" }));
    assert_eq!(how["how"], "in place");
    let got = d.ended(&task);
    assert_eq!(got["state"], "done", "{got}");
    assert!(got.to_string().contains("joined: use tabs"), "{got}");
    // At a card it is the answer.
    let task = d.dispatch(&w, "CARD one");
    d.open_request();
    d.call("steer", json!({ "as": "human", "task": task, "text": "do not push" }));
    let got = d.ended(&task).to_string();
    assert!(got.contains("deny") && got.contains("do not push"), "{got}");
    assert!(d.open_requests().is_empty());
    assert!(d.file("escapes").is_empty(), "nothing was interrupted");
}

// spec: agentos.AC-012
#[test]
fn an_agentos_card_is_answered_by_the_supervisor_or_the_person_at_it() {
    let d = Daemon::start();
    let w = d.worker_of("agentos");
    let task = d.dispatch(&w, "CARD one");
    d.approve(true, None);
    assert!(d.ended(&task).to_string().contains("allow"));
    let task = d.dispatch(&w, "CARD two");
    d.approve(false, Some("not on a Friday"));
    let got = d.ended(&task).to_string();
    assert!(got.contains("deny") && got.contains("not on a Friday"), "{got}");

    let task = d.dispatch(&w, "CARD three");
    d.open_request();
    let mut viewer = d.attach(&w);
    press(&mut viewer, "y");
    assert!(d.ended(&task).to_string().contains("by key"));
    assert!(d.open_requests().is_empty());
}

// spec: agentos.AC-013
#[test]
fn a_cancel_with_an_open_agentos_card_stops_the_turn() {
    let d = Daemon::start();
    let w = d.worker_of("agentos");
    let task = d.dispatch(&w, "CARD one");
    d.open_request();
    d.call("cancel", json!({ "as": "human", "task": task }));
    assert_eq!(d.ended(&task)["state"], "cancelled");
    assert!(d.open_requests().is_empty());
    wait_for("the worker free", || d.state(&w) == "idle");
    assert_eq!(d.does(&w, "next")["state"], "done");
}

// spec: agentos.AC-014
#[test]
fn an_agentos_worker_is_known_by_the_lasting_id_of_its_conversation() {
    let d = Daemon::start();
    let w = d.worker_of("agentos");
    let session = || {
        let all = d.call("status", json!({ "as": "human" }));
        let all = all.as_array().cloned().unwrap_or_default();
        all.iter().find(|x| x["name"] == json!(w)).map(|x| x["session"].clone())
    };
    assert_eq!(session(), Some(Value::Null), "a passing id opens nothing");
    let task = d.dispatch(&w, "CARD one");
    d.approve(true, None);
    d.ended(&task);
    assert_eq!(session(), Some(json!("lasting")));
}
