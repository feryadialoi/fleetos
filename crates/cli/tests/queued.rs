//! A prompt sent to a claude worker is acted on (DESIGN.md section 9.8). A real daemon and a
//! shell script that speaks claude's protocol, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// Ends its first turn. Then, once the file `go` is there, it does what claude does when a
/// command it left in the background ends: it starts a turn of its own and asks to run
/// something. Until that is answered it acts on nothing else, as claude only queues a message
/// sent meanwhile. Each later prompt is noted in the file `reached` and answered. The files are
/// beside the script, and the answer to its request is kept in `answer`.
const CLAUDE: &str = r#"#!/bin/sh
here=$(dirname "$0")
say() { printf '%s\n' "$1"; }
done_turn() { say '{"type":"result","subtype":"success","is_error":false,"result":"'"$1"'"}'; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r first || exit 0
done_turn first
while [ ! -e "$here/go" ]; do sleep 0.05; done
say '{"type":"control_request","request_id":"own-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"touch later"}}}'
queued=
asking=1
reach() { echo reached > "$here/reached"; done_turn second; }
while read -r line; do
  case "$line" in
    *'"type":"control_response"'*)
      printf '%s\n' "$line" > "$here/answer.new"
      mv "$here/answer.new" "$here/answer"
      asking=
      if [ -n "$queued" ]; then reach; fi ;;
    *'"type":"user"'*)
      if [ -n "$asking" ]; then queued=1; else reach; fi ;;
  esac
done
"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A daemon whose claude is [`CLAUDE`], with one worker.
struct Worker {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    client: Client,
    name: Value,
    // Dropped before `dir`, which holds the lock file it reads.
    guard: Option<DaemonGuard>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Worker {
    fn start() -> Worker {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        std::fs::create_dir_all(&home).expect("home");
        let script = dir.path().join("claude.sh");
        std::fs::write(&script, CLAUDE).expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let config = format!(
            "[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            script.display()
        );
        std::fs::write(home.join("config.toml"), config).expect("config");
        let guard = Some(DaemonGuard::new(&home));
        let paths = Paths::new(&home);
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
        rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
            .expect("start daemon");
        let mut worker = Worker {
            client: Client::new(paths),
            name: Value::Null,
            dir,
            rt,
            guard,
        };
        let params = json!({ "as": "human", "kind": "claude", "cwd": worker.dir.path() });
        worker.name = worker.call("spawn", params)["name"].clone();
        worker
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn dispatch(&self, prompt: &str, check: Option<&str>) -> Value {
        let params =
            json!({ "as": "human", "worker": self.name, "prompt": prompt, "check": check });
        self.call("dispatch", params)["task"].clone()
    }

    fn until_state(&self, task: &Value, state: &str) {
        wait_for(&format!("task {task} to be {state}"), || {
            let tasks = self.call("tasks", json!({}));
            let found = tasks.as_array().into_iter().flatten();
            let mut found = found.filter(|t| t["id"] == *task);
            found.next().expect("task")["state"] == json!(state)
        });
    }

    /// Waits for the worker's own request to be denied, and for nobody to be left to answer.
    fn until_denied(&self) {
        wait_for("the worker's own request being answered", || {
            self.file("answer").exists()
        });
        let answer = std::fs::read_to_string(self.file("answer")).expect("answer");
        assert!(answer.contains("\"behavior\":\"deny\""), "{answer}");
        assert!(answer.contains("No task is running"), "{answer}");
        assert_eq!(self.call("approvals", json!({})), json!([]));
    }

    /// A task dispatched now reaches the agent and ends.
    fn the_next_task_reaches_the_agent(&self) {
        let task = self.dispatch("next", None);
        wait_for("the next prompt reaching the agent", || {
            self.file("reached").exists()
        });
        self.until_state(&task, "done");
    }
}

#[test]
fn a_task_after_a_failed_check_reaches_an_agent_that_asked_on_its_own() {
    let w = Worker::start();
    let first = w.dispatch("one", Some("false"));
    w.until_state(&first, "failed");
    std::fs::write(w.file("go"), "").expect("go");
    w.until_denied();
    w.the_next_task_reaches_the_agent();
}

#[test]
fn a_request_of_the_agents_own_while_the_check_runs_is_denied_too() {
    let w = Worker::start();
    // The check has the worker ask, and fails once it has an answer.
    let check = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; false",
        w.file("go").display(),
        w.file("answer").display()
    );
    let first = w.dispatch("one", Some(&check));
    w.until_state(&first, "failed");
    w.until_denied();
    w.the_next_task_reaches_the_agent();
}
