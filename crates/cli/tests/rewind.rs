//! Going back in a conversation (specs/rewind.md) against a real daemon and its page.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, write_script};

/// Writes a transcript for its session, as Claude Code does, and does what the words of a prompt
/// say to the files: "one" and "two" and "three" each change some, HOLDON ends when `go` is there.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
printf '%s\n' "$*" >> "$OUT/args"
session=""
prev=""
for a in "$@"; do [ "$prev" = "--resume" ] && session="$a"; prev="$a"; done
if [ -z "$session" ]; then
  n=$(cat "$OUT/count" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$OUT/count"
  session="session-$n"
fi
mkdir -p "$CLAUDE_CONFIG_DIR/projects/shop"
echo '{}' > "$CLAUDE_CONFIG_DIR/projects/shop/$session.jsonl"
read -r line
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r line; do
  case "$line" in *'"type":"user"'*)
    say "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$session\"}"
    printf '%s %s\n' "$session" "$line" >> "$OUT/got"
    asked=${line##*What is asked of you now:}
    case "$asked" in
      *ALPHA*) echo first > a.txt; echo first > b.txt;;
      *BRAVO*) echo second > a.txt; echo second > b.txt; echo made > new.txt; rm -f gone.txt;;
      *CHARLIE*) echo third > a.txt;;
      *HOLDON*) while [ ! -f "$OUT/go" ]; do sleep 0.05; done;;
    esac
    say "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Did what was said.\",\"session_id\":\"$session\"}";;
  esac
done
"#;

struct Stopped(Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fleet {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    client: Client,
    daemon: Option<Stopped>,
    _guard: DaemonGuard,
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

impl Fleet {
    fn new(repository: bool) -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::write(work.join("a.txt"), "start\n").expect("a");
        std::fs::write(work.join("b.txt"), "start\n").expect("b");
        std::fs::write(work.join("gone.txt"), "start\n").expect("gone");
        if repository {
            git(&work, &["init", "-q"]);
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", "first"]);
        }
        let claude = dir.path().join("claude.sh");
        write_script(&claude, CLAUDE);
        let config = format!("[wake]\nenabled = false\n[workers]\nterminal = []\n[programs]\nclaude = \"{}\"\n", claude.display());
        std::fs::write(home.join("config.toml"), config).expect("config");
        let guard = DaemonGuard::new(&home);
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = Client::new(Paths::new(&home));
        let mut fleet = Fleet { dir, rt, client, daemon: None, _guard: guard };
        fleet.start();
        fleet
    }

    fn start(&mut self) {
        let daemon = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .arg("daemon")
            .env("FLEETOS_HOME", self.dir.path().join("h"))
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            .env("OUT", self.dir.path())
            .env_remove("FLEETOS_ENDPOINT")
            .env_remove("FLEETOS_WORKER")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        self.daemon = Some(Stopped(daemon));
        wait_for("the daemon answering", || self.call("ping", json!(null)).is_ok());
    }

    fn call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call(method, params)).map_err(|e| e.to_string())
    }

    fn work(&self, name: &str) -> PathBuf {
        self.dir.path().join("work").join(name)
    }

    fn text(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.work(name)).ok().map(|t| t.trim().to_owned())
    }

    fn got(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("got")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn spawn(&self, name: &str) -> String {
        let p = json!({ "as": "human", "kind": "claude", "name": name, "cwd": self.dir.path().join("work") });
        self.call("spawn", p).expect("spawn")["name"].as_str().expect("a name").to_owned()
    }

    fn state(&self, task: &Value) -> String {
        self.call("result", json!({ "task": task })).expect("task")["state"].as_str().unwrap_or("").to_owned()
    }

    fn begin(&self, worker: &str, prompt: &str) -> Value {
        let p = json!({ "as": "human", "worker": worker, "prompt": prompt });
        self.call("dispatch", p).expect("dispatch")["task"].clone()
    }

    /// Give `worker` a task, wait for its end, and give the event of the message.
    fn task(&self, worker: &str, prompt: &str) -> (Value, Value) {
        let task = self.begin(worker, prompt);
        wait_for("the end of the task", || self.state(&task) == "done");
        let talk = self.call("talk", json!({ "as": "human", "worker": worker })).expect("talk");
        let seq = find(&talk, &task).unwrap_or_else(|| panic!("no message in {talk}"));
        (task, seq)
    }

    fn rewind(&self, mut params: Value) -> Result<Value, String> {
        params["as"] = json!("human");
        self.call("rewind", params)
    }

    fn look(&self, at: &(Value, Value)) -> Result<Value, String> {
        self.rewind(json!({ "op": "look", "task": at.0, "seq": at.1 }))
    }

    fn go(&self, at: &(Value, Value)) -> Result<Value, String> {
        self.rewind(json!({ "op": "go", "task": at.0, "seq": at.1 }))
    }
}

/// The seq of the event that says `task` was dispatched, anywhere in `v`.
fn find(v: &Value, task: &Value) -> Option<Value> {
    match v {
        Value::Object(o) if o.get("kind") == Some(&json!("dispatched")) && o.get("task") == Some(task) => {
            o.get("seq").cloned()
        }
        Value::Object(o) => o.values().find_map(|v| find(v, task)),
        Value::Array(a) => a.iter().find_map(|v| find(v, task)),
        _ => None,
    }
}

// spec: rewind.AC-001
// spec: rewind.AC-002
// spec: rewind.AC-003
// spec: rewind.AC-004
#[test]
fn going_back_puts_back_what_the_agent_changed_and_can_be_undone() {
    let f = Fleet::new(true);
    let w = f.spawn("shop");
    std::fs::write(f.work("staged.txt"), "staged\n").expect("staged");
    git(&f.work(""), &["add", "staged.txt"]);
    std::fs::write(f.work("loose.txt"), "loose\n").expect("loose");
    let head = git(&f.work(""), &["rev-parse", "HEAD"]);
    let index = git(&f.work(""), &["ls-files", "-s"]);
    let _one = f.task(&w, "ALPHA");
    let two = f.task(&w, "BRAVO");
    let three = f.task(&w, "CHARLIE");
    // The person changes a file the agent changed.
    std::fs::write(f.work("b.txt"), "mine\n").expect("b");

    let look = f.look(&two).expect("look");
    assert_eq!(look["kept"], true, "{look}");
    assert_eq!(look["files"], json!(["a.txt", "gone.txt", "new.txt"]), "{look}");
    assert_eq!(look["left"][0]["path"], "b.txt", "{look}");
    assert_eq!(f.text("a.txt").as_deref(), Some("third"), "looking changed a file");
    // Only the person.
    let p = json!({ "as": "claude.other", "op": "go", "task": two.0, "seq": two.1 });
    assert!(f.call("rewind", p).is_err());

    let gone = f.go(&two).expect("go");
    assert_eq!(gone["text"], "BRAVO", "{gone}");
    assert_eq!(f.text("a.txt").as_deref(), Some("first"));
    assert_eq!(f.text("b.txt").as_deref(), Some("mine"), "the person's change was lost");
    assert_eq!(f.text("gone.txt").as_deref(), Some("start"));
    assert_eq!(f.text("new.txt"), None);
    assert_eq!(f.text("staged.txt").as_deref(), Some("staged"));
    assert_eq!(f.text("loose.txt").as_deref(), Some("loose"));
    assert_eq!(git(&f.work(""), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&f.work(""), &["ls-files", "-s"]), index, "the index changed");
    // Pressed twice: the same answer, and nothing more happens.
    let twice = f.go(&two).expect("go again");
    assert_eq!(twice["undo"], gone["undo"], "{twice}");
    assert_eq!(f.text("a.txt").as_deref(), Some("first"));
    // A page opened again is told what it can undo.
    assert_eq!(f.look(&two).expect("look again")["undo"], gone["undo"]);
    // A message after the one gone back to is gone.
    assert!(f.go(&three).is_err());

    // Undone: each file has the bytes it had, and the session is the one it had.
    wait_for("the new process", || f.rewind(json!({ "op": "undo", "undo": gone["undo"] })).is_ok());
    assert_eq!(f.text("a.txt").as_deref(), Some("third"));
    assert_eq!(f.text("b.txt").as_deref(), Some("mine"));
    assert_eq!(f.text("gone.txt"), None);
    assert_eq!(f.text("new.txt").as_deref(), Some("made"));
    assert!(f.rewind(json!({ "op": "undo", "undo": gone["undo"] })).is_err(), "undone twice");
    f.task(&w, "after undo");
    let last = f.got().pop().expect("a prompt");
    assert!(last.starts_with("session-1 "), "not the earlier session: {last}");
    assert!(!last.contains("new session"), "{last}");

    // Back again, and the next message goes to a new session with the earlier words only.
    std::fs::write(f.work("b.txt"), "second\n").expect("b");
    f.go(&two).expect("go");
    f.task(&w, "next");
    let last = f.got().pop().expect("a prompt");
    assert!(!last.starts_with("session-1 "), "{last}");
    assert!(last.contains("The person: ALPHA") && last.contains("You: Did what was said."), "{last}");
    assert!(!last.contains("BRAVO") && !last.contains("CHARLIE") && !last.contains("after undo"), "{last}");
    assert!(last.contains("next"), "{last}");
    // A message was sent: it cannot be undone, and the message that is gone cannot be gone back to.
    assert!(f.look(&three).is_err());
    f.task(&w, "and then");
    assert!(!f.got().pop().expect("a prompt").contains("new session"), "the words went twice");
}

#[test]
fn it_is_refused_while_an_agent_works_and_a_restart_does_not_lose_the_way_back() {
    let mut f = Fleet::new(true);
    let w = f.spawn("shop");
    let one = f.task(&w, "ALPHA");
    let busy = f.begin(&w, "HOLDON");
    wait_for("the task to run", || f.state(&busy) == "running");
    let refused = f.go(&one).expect_err("while it works");
    assert!(refused.contains("It works now"), "{refused}");
    std::fs::write(f.dir.path().join("go"), "").expect("go");
    wait_for("the end", || f.state(&busy) == "done");

    // Another agent in the same folder.
    std::fs::remove_file(f.dir.path().join("go")).expect("go");
    let other = f.spawn("second");
    let theirs = f.begin(&other, "HOLDON");
    wait_for("the task to run", || f.state(&theirs) == "running");
    let refused = f.go(&one).expect_err("another works there");
    assert!(refused.contains("same folder"), "{refused}");
    std::fs::write(f.dir.path().join("go"), "").expect("go");
    wait_for("the end", || f.state(&theirs) == "done");

    let gone = f.go(&one).expect("go");
    assert_eq!(f.text("a.txt").as_deref(), Some("start"), "{gone}");
    // The daemon stops and starts again: what was done can still be undone, and the session it
    // had can no longer be opened.
    f.daemon = None;
    std::fs::remove_dir_all(f.dir.path().join("claude")).expect("transcripts");
    f.start();
    assert_eq!(f.text("a.txt").as_deref(), Some("start"));
    let mut undone = Err(String::new());
    wait_for("the undo", || {
        undone = f.rewind(json!({ "op": "undo", "undo": gone["undo"] }));
        undone.is_ok()
    });
    let undone = undone.expect("undo");
    assert_eq!(f.text("a.txt").as_deref(), Some("first"), "{undone}");
    assert!(undone["why"].as_str().is_some_and(|w| w.contains("cannot be opened")), "{undone}");
    f.task(&w, "next");
    let last = f.got().pop().expect("a prompt");
    assert!(last.contains("new session") && last.contains("The person: ALPHA"), "{last}");
}

#[test]
fn going_back_twice_goes_as_far_as_both() {
    let f = Fleet::new(true);
    let w = f.spawn("shop");
    let one = f.task(&w, "ALPHA");
    let two = f.task(&w, "BRAVO");
    let _three = f.task(&w, "CHARLIE");
    // Back to the second, then at once further back to the first.
    f.go(&two).expect("go");
    let handled = |at: &(Value, Value)| f.call("handled", json!({ "as": "human" })).expect("handled").to_string().contains(at.0.as_str().expect("id"));
    assert!(!handled(&one), "work before it still waits to be looked at");
    assert!(handled(&two), "work that is gone waits for nobody");
    let gone = f.go(&one).expect("further");
    assert_eq!(gone["left"], json!([]), "{gone}");
    assert_eq!(f.text("a.txt").as_deref(), Some("start"), "{gone}");
    assert_eq!(f.text("new.txt"), None);
    wait_for("the undo", || f.rewind(json!({ "op": "undo", "undo": gone["undo"] })).is_ok());
    assert_eq!(f.text("a.txt").as_deref(), Some("third"), "the undo goes back over both");
    assert_eq!(f.text("new.txt").as_deref(), Some("made"));

    // Back to the second, a new message, and then back past it: nothing counts as somebody else's.
    f.go(&two).expect("go");
    let next = f.task(&w, "CHARLIE again");
    assert_eq!(f.text("a.txt").as_deref(), Some("third"));
    let gone = f.go(&one).expect("over the first rewind");
    assert_eq!(gone["left"], json!([]), "{gone}");
    assert_eq!(f.text("a.txt").as_deref(), Some("start"), "{gone}");
    assert!(f.look(&next).is_err());
}

#[test]
fn outside_git_only_the_conversation_goes_back() {
    let f = Fleet::new(false);
    let w = f.spawn("shop");
    let one = f.task(&w, "ALPHA");
    let look = f.look(&one).expect("look");
    assert_eq!((&look["kept"], &look["files"]), (&json!(false), &json!([])), "{look}");
    assert!(look["why"].as_str().is_some_and(|w| w.contains("not in git")), "{look}");
    let gone = f.go(&one).expect("go");
    assert_eq!(gone["text"], "ALPHA", "{gone}");
    assert_eq!(f.text("a.txt").as_deref(), Some("first"));
    assert!(f.rewind(json!({ "op": "look", "task": one.0, "seq": 999999 })).is_err());
}
