//! Bounded supervision (DESIGN.md section 10): depth, live workers and the subtree token budget.
//! A real daemon, real git and a shell script that speaks pi's protocol, no mocks.
//! The budgets here are of all time (`budget_window = "total"`), so no result depends on the
//! day the test runs in; the daily window is tested with a set clock in the daemon's own tests.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths, Presence};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp};

/// A worker that serves any number of turns, each using 1234 tokens. A prompt with
/// `please-hold` runs until it is steered or aborted, one with `please-quit` ends the process,
/// one with `please-linger` runs likewise and takes a second to end once told to, and one with
/// `please-run` first runs the shell script `run-$FLEETOS_WORKER` beside this one,
/// as an agent runs its shell tool: in a child of the worker process, with its environment.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
end_turn() {
  say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}],"usage":{"input":1000,"output":200,"cacheRead":30,"cacheWrite":4}}}'
  say '{"type":"agent_settled","aborted":false}'
}
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
while read -r line; do
  case "$line" in
    *'"type":"steer"'*|*'"type":"abort"'*)
      if [ -n "$linger" ]; then sleep 1; linger=; fi
      end_turn ;;
    *'"type":"prompt"'*)
      case "$line" in
        *please-quit*) exit 0 ;;
        *please-hold*) ;;
        *please-linger*) linger=1 ;;
        *please-run*)
          run="$(dirname "$0")/run-$FLEETOS_WORKER"
          sh "$run" </dev/null >"$run.out" 2>&1
          echo $? >"$run.code"
          end_turn ;;
        *) end_turn ;;
      esac ;;
  esac
done
"#;

/// A claude-protocol worker that asks to push, and waits.
const ASKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5"}'
say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
while read -r line; do :; done
"#;

/// A daemon of its own home, whose pi is [`WORKER`] and whose claude is [`ASKER`], with
/// `limits` as the `[limits]` table.
struct Daemon {
    dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    // Dropped before `dir`, which holds the lock file it reads.
    guard: Option<DaemonGuard>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Daemon {
    fn start(limits: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write script");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&path, mode).expect("chmod");
            path.display().to_string()
        };
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n[limits]\n{limits}\n[programs]\npi = \"{}\"\n\
                 claude = \"{}\"\n",
                script("worker.sh", WORKER),
                script("asker.sh", ASKER),
            ),
        )
        .expect("write config");
        let guard = DaemonGuard::new(&home);
        let daemon = Daemon {
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            dir,
            home,
            cwd,
            guard: Some(guard),
        };
        daemon.run();
        daemon
    }

    fn run(&self) {
        let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
        self.rt
            .block_on(fleetos_daemon::ensure_running(&Paths::new(&self.home), exe))
            .expect("start daemon");
    }

    fn restart(&self) {
        common::stop_daemon(&self.home);
        wait_for("the daemon stopping", || {
            self.rt
                .block_on(self.client.call("ping", json!(null)))
                .is_err()
        });
        self.run();
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// The reason and message of a call that must be refused.
    fn refused(&self, method: &str, params: Value) -> (String, String) {
        let answer = self.rt.block_on(self.client.call(method, params));
        match answer {
            Err(ClientError::Rpc(e)) => (e.reason().unwrap_or("").to_owned(), e.message),
            other => panic!("{method} was not refused: {other:?}"),
        }
    }

    fn spawn_params(&self, caller: &str) -> Value {
        json!({ "as": caller, "kind": "pi", "cwd": self.cwd })
    }

    fn spawn(&self, caller: &str) -> String {
        name_of(&self.call("spawn", self.spawn_params(caller))["name"])
    }

    fn spawn_kind(&self, caller: &str, kind: &str) -> String {
        let params = json!({ "as": caller, "kind": kind, "cwd": self.cwd });
        name_of(&self.call("spawn", params)["name"])
    }

    fn spawn_refused(&self, caller: &str) -> (String, String) {
        self.refused("spawn", self.spawn_params(caller))
    }

    /// Make a worker's name a live endpoint, as its own `fleetos mcp` would, so it can
    /// supervise. The script has no MCP server.
    fn register(&self, worker: &str) -> Presence {
        let project = worker.split('.').nth(1).expect("project in the name");
        let params = json!({ "kind": "pi", "project": project, "name": worker });
        let presence = self
            .rt
            .block_on(Presence::register(&Paths::new(&self.home), params))
            .expect("register a worker");
        assert_eq!(presence.name, worker);
        presence
    }

    /// An agent session, a supervisor that is no worker.
    fn session(&self) -> Presence {
        let params = json!({ "kind": "claude", "project": "home" });
        self.rt
            .block_on(Presence::register(&Paths::new(&self.home), params))
            .expect("register a session")
    }

    fn status(&self, worker: &str) -> Value {
        self.call("status", json!({ "worker": worker }))[0].clone()
    }

    fn workers(&self) -> usize {
        let status = self.call("status", json!({}));
        status.as_array().map_or(0, Vec::len)
    }

    fn task(&self, id: &str) -> Value {
        self.call("tasks", json!({ "limit": 200 }))
            .as_array()
            .and_then(|tasks| tasks.iter().find(|t| t["id"] == json!(id)))
            .cloned()
            .expect("task")
    }

    fn dispatch(&self, worker: &str, prompt: &str) -> String {
        let params = json!({ "as": "human", "worker": worker, "prompt": prompt });
        name_of(&self.call("dispatch", params)["task"])
    }

    fn until_task(&self, id: &str, state: &str) {
        wait_for(&format!("task {id} to be {state}"), || {
            self.task(id)["state"] == json!(state)
        });
    }

    /// One whole turn of `worker`: 1234 more tokens.
    fn turn(&self, worker: &str) {
        let task = self.dispatch(worker, "work");
        self.until_task(&task, "done");
    }

    fn until_exited(&self, worker: &str) {
        wait_for(&format!("{worker} to exit"), || {
            self.status(worker)["state"] == json!("exited")
        });
    }

    /// Run `script` in the shell of `worker`, a [`WORKER`], during a turn of its own. In it
    /// `fleetos` is the binary under test, with only the environment the worker gives its
    /// shell: nothing here sets `FLEETOS_HOME` or `FLEETOS_WORKER`. Returns its exit status and
    /// output.
    fn shell(&self, worker: &str, script: &str) -> (bool, String) {
        let run = self.dir.path().join(format!("run-{worker}"));
        let bin = env!("CARGO_BIN_EXE_fleetos");
        std::fs::write(&run, format!("fleetos() {{ '{bin}' \"$@\"; }}\n{script}\n"))
            .expect("write the shell script");
        let task = self.dispatch(worker, "please-run");
        self.until_task(&task, "done");
        let read = |suffix: &str| {
            let path = format!("{}.{suffix}", run.display());
            std::fs::read_to_string(path).expect("what the shell left")
        };
        (read("code").trim() == "0", read("out"))
    }

    /// A command that must work in the shell of `worker`; its JSON answer.
    fn shell_json(&self, worker: &str, command: &str) -> Value {
        let (ok, out) = self.shell(worker, command);
        assert!(ok, "{command} in {worker}: {out}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{command}: {e}: {out}"))
    }

    /// A command that must be refused in the shell of `worker`; what it said.
    fn shell_refused(&self, worker: &str, command: &str) -> String {
        let (ok, out) = self.shell(worker, command);
        assert!(!ok, "{command} in {worker} was not refused: {out}");
        out
    }

    /// The open approval of `task`, once there is one.
    fn approval_of(&self, task: &str) -> Option<String> {
        let open = self.call("approvals", json!({}));
        let found = open.as_array()?.iter().find(|a| a["task"] == json!(task))?;
        Some(name_of(&found["request_id"]))
    }

    fn ask_approval(&self, worker: &str, approvals: &str) -> (String, String) {
        let params =
            json!({ "as": "human", "worker": worker, "prompt": "push", "approvals": approvals });
        let task = name_of(&self.call("dispatch", params)["task"]);
        wait_for(&format!("{worker} asking"), || {
            self.approval_of(&task).is_some()
        });
        let request = self.approval_of(&task).expect("the request");
        (task, request)
    }

    /// Kill `worker` and wait for its `exited` event, which comes once its name is free.
    fn kill(&self, worker: &str) {
        let exits = || {
            let params = json!({ "since": 0, "worker": worker, "kinds": ["exited"] });
            let answer = self.call("events", params);
            answer["events"].as_array().map_or(0, Vec::len)
        };
        let before = exits();
        self.call("kill", json!({ "as": "human", "worker": worker }));
        self.until_exited(worker);
        wait_for(&format!("the exit of {worker}"), || exits() > before);
    }
}

fn name_of(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn depth_three_is_allowed_and_four_is_refused_with_the_chain() {
    let d = Daemon::start("");
    let root = d.session();
    assert_eq!(root.name, "claude.home.1");
    let w1 = d.spawn(&root.name);
    let p1 = d.register(&w1);
    let w2 = d.spawn(&w1);
    let p2 = d.register(&w2);
    let w3 = d.spawn(&w2);
    let p3 = d.register(&w3);
    for (worker, depth) in [(&w1, 1), (&w2, 2), (&w3, 3)] {
        assert_eq!(d.status(worker)["depth"], json!(depth), "{worker}");
        assert_eq!(d.status(worker)["root"], json!("claude.home.1"), "{worker}");
    }

    let (reason, message) = d.spawn_refused(&w3);
    assert_eq!(reason, "depth_limit");
    let chain = format!("claude.home.1 > {w1} > {w2} > {w3} > new worker");
    assert!(message.starts_with("depth_limit: "), "{message}");
    assert!(message.contains(&chain), "{message}");
    assert!(message.contains("depth 4, over max_depth 3"), "{message}");
    assert_eq!(d.workers(), 3, "nothing was added");

    // A restart restores the chain with the depths it had.
    drop((root, p1, p2, p3));
    d.restart();
    assert_eq!(d.status(&w3)["depth"], json!(3));
    let _p3 = d.register(&w3);
    let (reason, message) = d.spawn_refused(&w3);
    assert_eq!(reason, "depth_limit");
    assert!(message.contains(&chain), "{message}");

    // The human is a root like any agent session.
    let top = d.spawn("human");
    assert_eq!(d.status(&top)["depth"], json!(1));
}

#[test]
fn a_supervisor_and_the_machine_have_limits_and_an_ended_worker_frees_its_place() {
    let d = Daemon::start("max_workers_per_supervisor = 2\nmax_workers = 3\n");
    let other = d.session();
    let first = d.spawn("human");
    let second = d.spawn("human");
    let (reason, message) = d.spawn_refused("human");
    assert_eq!(reason, "supervisor_limit", "{message}");
    assert!(message.contains("human has 2 live workers"), "{message}");
    assert!(
        message.contains("max_workers_per_supervisor is 2"),
        "{message}"
    );

    let third = d.spawn(&other.name);
    let (reason, message) = d.spawn_refused(&other.name);
    assert_eq!(reason, "machine_limit", "{message}");
    assert!(message.starts_with("machine_limit: "), "{message}");
    assert!(
        message.contains("3 live workers, and max_workers is 3"),
        "{message}"
    );

    // A killed worker frees a place, of its supervisor and of the machine.
    d.kill(&first);
    let fourth = d.spawn("human");
    assert_eq!(d.spawn_refused(&other.name).0, "machine_limit");

    // So does one that ends by itself.
    d.dispatch(&second, "please-quit");
    d.until_exited(&second);
    d.spawn("human");
    assert_eq!(d.spawn_refused("human").0, "supervisor_limit");
    for worker in [third, fourth] {
        assert_eq!(d.status(&worker)["state"], json!("idle"), "{worker}");
    }
}

#[test]
fn of_spawns_racing_for_the_last_place_exactly_one_wins() {
    let d = Daemon::start("max_workers = 1\n");
    for round in 0..5 {
        let answers = d.rt.block_on(async {
            let (a, b, c, e) = tokio::join!(
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
                d.client.call("spawn", d.spawn_params("human")),
            );
            [a, b, c, e]
        });
        let mut won = Vec::new();
        for answer in answers {
            match answer {
                Ok(worker) => won.push(name_of(&worker["name"])),
                Err(ClientError::Rpc(e)) => {
                    assert_eq!(e.reason(), Some("machine_limit"), "{e:?}");
                }
                Err(e) => panic!("round {round}: {e}"),
            }
        }
        assert_eq!(won.len(), 1, "round {round}: {won:?}");
        d.kill(&won[0]);
    }
}

#[test]
fn a_refused_worktree_spawn_leaves_nothing_behind() {
    let d = Daemon::start("max_workers_per_supervisor = 1\nmax_depth = 1\n");
    let repo = d.dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git(&repo, &["init", "-q", "-b", "scratch"]);
    for (key, value) in [
        ("user.name", "fleetos test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
    let params =
        |caller: &str| json!({ "as": caller, "kind": "pi", "cwd": repo, "worktree": true });
    let first = name_of(&d.call("spawn", params("human"))["name"]);
    assert_eq!(first, "pi.repo.w1");
    let _first = d.register(&first);
    let untouched = || {
        let branches = git(
            &repo,
            &["branch", "--list", "fleetos/*", "--format=%(refname:short)"],
        );
        assert_eq!(branches, "fleetos/pi.repo.w1");
        let trees = std::fs::read_dir(repo.join(".fleetos/worktrees"))
            .expect("worktrees")
            .count();
        assert_eq!(trees, 1);
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);
    };

    for (caller, wanted) in [
        ("human", "supervisor_limit"),
        (first.as_str(), "depth_limit"),
    ] {
        assert_eq!(d.refused("spawn", params(caller)).0, wanted);
        untouched();
    }
    assert_eq!(d.workers(), 1);

    // The name the refused spawns would have taken is nobody's.
    let other = d.session();
    let next = d.call("spawn", params(&other.name));
    assert_eq!(next["name"], json!("pi.repo.w2"), "{next}");
}

#[test]
fn a_subtree_over_its_token_budget_gets_no_spawn_or_dispatch() {
    // Two turns are exactly the budget, which is not yet more than it.
    let d = Daemon::start("subtree_token_budget = 2468\nbudget_window = \"total\"\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    let lead_session = d.register(&lead);
    let child = d.spawn(&lead);
    let idle = d.spawn(&root.name);

    d.turn(&lead);
    d.turn(&child);
    d.turn(&child);
    // 3702 under the root: the lead's turn and, through the lead, its child's two.
    let over = |reason: &str, message: &str| {
        assert_eq!(reason, "budget_exceeded", "{message}");
        assert!(message.starts_with("budget_exceeded: "), "{message}");
        assert!(message.contains("under claude.home.1"), "{message}");
        assert!(message.contains("used 3702 tokens"), "{message}");
        assert!(
            message.contains("subtree_token_budget of 2468"),
            "{message}"
        );
    };
    let dispatch = |worker: &str| {
        let params = json!({ "as": "human", "worker": worker, "prompt": "more" });
        d.refused("dispatch", params)
    };
    let check = |callers: &[&str]| {
        for caller in callers {
            let (reason, message) = d.spawn_refused(caller);
            over(&reason, &message);
        }
        for worker in [&lead, &idle] {
            let (reason, message) = dispatch(worker);
            over(&reason, &message);
        }
    };
    let tasks = || d.call("tasks", json!({})).as_array().map(Vec::len);
    // The child's own subtree is empty; it is refused as part of the root's.
    check(&[&root.name, &lead]);
    assert_eq!((tasks(), d.workers()), (Some(3), 3));
    let limits = d.call("limits", json!({}));
    assert_eq!(limits["subtree_tokens"], json!({ "claude.home.1": 3702 }));

    // Another root has a budget of its own.
    let own = d.spawn("human");
    d.turn(&own);

    // An exited worker's tokens still count, its name or not, and after a restart too.
    d.kill(&child);
    check(&[&root.name, &lead]);
    drop((root, lead_session));
    d.restart();
    let (reason, message) = dispatch(&lead);
    over(&reason, &message);
    d.turn(&own);
}

#[test]
fn a_resumed_workers_token_total_survives_a_daemon_restart() {
    let d = Daemon::start("");
    // The first worker of the name is killed: its turn is not the second one's.
    let first = d.spawn("human");
    d.turn(&first);
    d.kill(&first);
    let worker = d.spawn("human");
    assert_eq!(worker, first);
    d.turn(&worker);
    d.turn(&worker);
    let idle = d.spawn("human");
    let total = json!({
        "input_tokens": 2000, "output_tokens": 400, "cached_tokens": 68, "cost_usd": null,
    });
    assert_eq!(d.status(&worker)["usage"], total);

    d.restart();
    wait_for("the workers to resume", || {
        d.status(&worker)["state"] == json!("idle") && d.status(&idle)["state"] == json!("idle")
    });
    assert_eq!(d.status(&worker)["usage"], total);
    // A worker that has had no turn has no usage, as before the restart.
    assert_eq!(d.status(&idle)["usage"], json!(null));
    let fleetos = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &d.home)
            .env("COLUMNS", "100")
            .env_remove("FLEETOS_WORKER")
            .output()
            .expect("run fleetos");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let status: Value = serde_json::from_str(&fleetos(&["status"])).expect("status as JSON");
    let of_worker = status.as_array().and_then(|all| {
        all.iter().find(|w| w["name"] == json!(worker))
    });
    assert_eq!(of_worker.expect("the worker")["usage"], total);
    let frame = fleetos(&["top", "--once"]);
    assert!(frame.contains(" · 2 workers · 2.5k tokens"), "{frame}");

    // The next turn adds to the restored total.
    d.turn(&worker);
    assert_eq!(d.status(&worker)["usage"]["input_tokens"], json!(3000));
}

#[test]
fn a_dispatch_at_the_budget_is_still_allowed() {
    let d = Daemon::start("subtree_token_budget = 2468\nbudget_window = \"total\"\n");
    let worker = d.spawn("human");
    d.turn(&worker);
    d.turn(&worker);
    // Exactly the budget: neither is refused.
    d.spawn("human");
    d.turn(&worker);
    assert_eq!(d.spawn_refused("human").0, "budget_exceeded");
}

#[test]
fn a_handover_to_an_existing_worker_is_a_dispatch_for_the_budget() {
    let d = Daemon::start("subtree_token_budget = 1000\nbudget_window = \"total\"\n");
    let (busy, spare) = (d.spawn("human"), d.spawn("human"));
    let held = d.dispatch(&busy, "please-hold");
    d.until_task(&held, "running");
    d.turn(&spare);
    for to in [spare.as_str(), "pi"] {
        let params = json!({ "as": "human", "task": held, "to": to });
        assert_eq!(d.refused("handover", params).0, "budget_exceeded", "{to}");
    }
    assert_eq!(d.task(&held)["state"], json!("running"));
    assert_eq!(d.workers(), 2);
}

#[test]
fn a_handover_spawns_at_the_depth_of_the_old_worker_and_counts_like_any_spawn() {
    let d = Daemon::start("max_depth = 2\nmax_workers_per_supervisor = 2\n");
    let w1 = d.spawn("human");
    let _p1 = d.register(&w1);
    let w2 = d.spawn(&w1);
    let _p2 = d.register(&w2);
    assert_eq!(d.spawn_refused(&w2).0, "depth_limit");
    let held = d.dispatch(&w2, "please-hold");
    d.until_task(&held, "running");
    let params = json!({ "as": "human", "task": held, "to": "pi" });

    // With its supervisor full, the handover is refused and the task goes on.
    let sibling = d.spawn(&w1);
    let (reason, message) = d.refused("handover", params.clone());
    assert_eq!(reason, "supervisor_limit", "{message}");
    assert_eq!(d.task(&held)["state"], json!("running"));
    d.kill(&sibling);

    // At the depth limit, the successor stands where the old worker stands.
    let answer = d.call("handover", params);
    let successor = name_of(&answer["worker"]);
    let status = d.status(&successor);
    assert_eq!(status["depth"], json!(2), "{status}");
    assert_eq!(status["supervisor"], json!(w1), "{status}");
    d.until_task(&held, "cancelled");
    let _p3 = d.register(&successor);
    assert_eq!(d.spawn_refused(&successor).0, "depth_limit");
}

#[test]
fn the_mcp_tools_pass_a_refusal_through() {
    let d = Daemon::start("max_workers_per_supervisor = 1\n");
    let mut supervisor = Mcp::start(&d.home, "claude", "home", &d.cwd);
    supervisor.tool("fleetos_spawn", json!({ "kind": "pi" }));
    let answer = supervisor.request(
        "tools/call",
        json!({ "name": "fleetos_spawn", "arguments": { "kind": "pi" } }),
    );
    assert_eq!(answer["isError"], json!(true), "{answer}");
    let said = answer["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        said.starts_with("supervisor_limit: claude.home.1 has 1 live workers"),
        "{said}"
    );
}

#[test]
fn top_nests_workers_under_their_supervisors_and_counts_their_tokens() {
    let d = Daemon::start("max_workers_per_supervisor = 2\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    let _lead = d.register(&lead);
    let helper = d.spawn(&lead);
    let second = d.spawn(&lead);
    d.turn(&helper);

    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["top", "--once"])
        .env("FLEETOS_HOME", &d.home)
        .env("COLUMNS", "100")
        .output()
        .expect("fleetos top");
    assert!(out.status.success(), "{out:?}");
    let frame = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("{frame}");
    assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");
    let at = |wanted: &str| {
        frame
            .lines()
            .position(|l| l.contains(wanted))
            .unwrap_or_else(|| panic!("no line with {wanted:?} in\n{frame}"))
    };
    assert!(frame.contains(" · 3 workers · 1.2k tokens"), "{frame}");
    assert!(at(&format!("▾ {}", root.name)) < at(&format!("└─   {lead}")), "{frame}");
    assert!(at(&format!("   ├─   {helper}")) < at(&format!("   └─   {second}")), "{frame}");
}

/// fleetosd knows a caller by its process, not by `FLEETOS_WORKER` (DESIGN.md section 16.24).
#[test]
fn a_caller_is_the_worker_or_agent_session_its_process_runs_in() {
    let d = Daemon::start("max_depth = 2\n");
    let fleetos = |args: &[&str]| -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &d.home)
            .env_remove("FLEETOS_WORKER")
            .current_dir(&d.cwd)
            .output()
            .expect("run fleetos");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    let lead = d.spawn("human");
    let other = d.spawn("human");

    // From the person's terminal, a spawn may go under another supervisor.
    let (ok, out) = fleetos(&["spawn", "--kind", "pi", "--no-pane", "--supervisor", &lead]);
    assert!(ok, "{out}");
    let placed = name_of(&serde_json::from_str::<Value>(&out).expect("json")["name"]);
    assert_eq!(d.status(&placed)["supervisor"], json!(lead));

    // In a worker's shell, unsetting the variable does not make it the human: the spawn is
    // its own child, and another worker's name is refused.
    let spawned = d.shell_json(&lead, "env -u FLEETOS_WORKER fleetos spawn --kind pi --no-pane");
    let child = name_of(&spawned["name"]);
    assert_eq!(d.status(&child)["supervisor"], json!(lead));
    let said = d.shell_refused(&lead, &format!("FLEETOS_WORKER={other} fleetos kill {other}"));
    assert!(said.contains(&format!("inside worker {lead}")), "{said}");
    let said = d.shell_refused(&lead, &format!("fleetos spawn --kind pi --supervisor {other}"));
    assert!(said.contains("supervisor_not_yours"), "{said}");
    assert_eq!(d.status(&other)["state"], json!("idle"));

    // Under an agent session, a plain `fleetos spawn` is that session's.
    let mut session = Mcp::start(&d.home, "claude", "home", &d.cwd);
    let me = name_of(&session.tool("fleetos_whoami", json!({}))["name"]);
    let (ok, out) = fleetos(&["spawn", "--kind", "pi", "--no-pane"]);
    assert!(ok, "{out}");
    let theirs = name_of(&serde_json::from_str::<Value>(&out).expect("json")["name"]);
    assert_eq!(d.status(&theirs)["supervisor"], json!(me));
}

/// `fleetos adopt` moves a running worker under another supervisor (DESIGN.md section 16.25).
#[test]
fn the_human_adopts_a_running_worker_into_an_agents_tree() {
    let d = Daemon::start("max_depth = 2\n");
    let fleetos = |args: &[&str]| -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &d.home)
            .env_remove("FLEETOS_WORKER")
            .current_dir(&d.cwd)
            .output()
            .expect("run fleetos");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    // The agent session runs under a shell of its own, so this test's process is the human.
    let mut agent = Mcp::start_under_shell(&d.home, "claude", "home", &d.cwd);
    let me = name_of(&agent.tool("fleetos_whoami", json!({}))["name"]);

    // A worker the human spawned, waiting on an approval its supervisor answers.
    let asker = d.spawn_kind("human", "claude");
    let (task, request) = d.ask_approval(&asker, "supervisor");
    let (ok, out) = fleetos(&["adopt", &asker, "--to", &me]);
    assert!(ok, "{out}");
    let status = d.status(&asker);
    assert_eq!(status["supervisor"], json!(me), "{status}");
    assert_eq!(status["state"], json!("awaiting_approval"), "{status}");
    assert_eq!(d.task(&task)["supervisor"], json!(me));

    // The agent hears that the worker is its own now, and gets the open request again.
    let mut said = String::new();
    while !said.contains(&request) {
        let got = agent.tool("fleetos_wait", json!({ "any": true, "timeout_s": 10 }));
        let text = got["messages"][0]["text"].as_str().unwrap_or_default().to_owned();
        assert!(!text.is_empty(), "no mail with the request: {said}");
        said += &text;
    }
    assert!(said.contains("now supervised by you"), "{said}");
    agent.tool("fleetos_approve", json!({ "request_id": request, "allow": true }));
    d.until_task(&task, "running");

    // Not into its own tree, not over the depth limit, and only by the human.
    let lead = d.spawn("human");
    let child = name_of(&d.shell_json(&lead, "fleetos spawn --kind pi --no-pane")["name"]);
    let (ok, out) = fleetos(&["adopt", &lead, "--to", &child]);
    assert!(!ok && out.contains("adopt_cycle"), "{out}");
    let (ok, out) = fleetos(&["adopt", &lead, "--to", &asker]);
    assert!(!ok && out.contains("depth_limit"), "{out}");
    let other = d.spawn("human");
    let said = d.shell_refused(&lead, &format!("fleetos adopt {other} --to {lead}"));
    assert!(said.contains("adopt_human_only"), "{said}");
    assert_eq!(d.status(&other)["supervisor"], json!("human"));

    // A worker with its own worker moves whole.
    let (ok, out) = fleetos(&["adopt", &lead, "--to", &me]);
    assert!(ok, "{out}");
    let below = d.status(&child);
    assert_eq!(below["supervisor"], json!(lead), "{below}");
    assert_eq!(below["root"], json!(me), "{below}");
    assert_eq!(below["depth"], json!(2), "{below}");
}

/// A request only the human answers (DESIGN.md section 16.26).
#[test]
fn an_agent_asks_the_human_and_only_the_human_answers() {
    let d = Daemon::start("");
    let fleetos = |args: &[&str]| -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(args)
            .env("FLEETOS_HOME", &d.home)
            .env_remove("FLEETOS_WORKER")
            .current_dir(&d.cwd)
            .output()
            .expect("run fleetos");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    // Under a shell of its own, so this test's process is the human.
    let mut agent = Mcp::start_under_shell(&d.home, "claude", "home", &d.cwd);
    let me = name_of(&agent.tool("fleetos_whoami", json!({}))["name"]);
    let asked = agent.tool(
        "fleetos_request_approval",
        json!({ "question": "Install the new build with cargo install", "detail": "cargo install --path crates/cli" }),
    );
    let request = name_of(&asked["request_id"]);
    let open = d.call("approvals", json!({}));
    let listed = open.as_array().and_then(|all| all.iter().find(|a| a["request_id"] == json!(request)));
    let listed = listed.unwrap_or_else(|| panic!("not listed: {open}"));
    assert_eq!(listed["worker"], json!(me));
    assert_eq!(listed["tool"], json!("request_approval"));

    // Not the agent itself, and not a worker.
    let r = agent.request(
        "tools/call",
        json!({ "name": "fleetos_approve", "arguments": { "request_id": request, "allow": true } }),
    );
    assert_eq!(r["isError"], json!(true), "{r}");
    assert!(r.to_string().contains("human_only"), "{r}");
    let worker = d.spawn("human");
    let said = d.shell_refused(&worker, &format!("fleetos approve {request} --allow"));
    assert!(said.contains("only the human answers"), "{said}");

    // The human answers; the agent reads it on the thread, from `human`.
    let (ok, out) = fleetos(&["approve", &request, "--allow", "--note", "go ahead"]);
    assert!(ok, "{out}");
    let got = agent.tool("fleetos_wait", json!({ "thread": asked["thread"], "timeout_s": 10 }));
    let message = &got["messages"][0];
    assert_eq!(message["from"], json!("human"), "{got}");
    let text = message["text"].as_str().unwrap_or_default();
    assert!(text.contains("allowed") && text.contains("go ahead"), "{text}");
    let open = d.call("approvals", json!({}));
    assert!(!open.to_string().contains(&request), "{open}");
}

/// `interactive` runs a claude worker's real TUI without config `[workers] terminal`
/// (DESIGN.md section 16.27).
#[test]
fn an_interactive_spawn_runs_in_a_terminal_whatever_the_config_says() {
    let d = Daemon::start("");
    let (reason, message) = d.refused(
        "spawn",
        json!({ "as": "human", "kind": "pi", "cwd": d.cwd, "interactive": true }),
    );
    assert_eq!(reason, "", "{message}");
    assert!(message.contains("these can: claude, agy, agentos"), "{message}");

    let headless = d.spawn_kind("human", "claude");
    assert_ne!(d.status(&headless)["terminal"], json!(true));
    let spawned = d.call(
        "spawn",
        json!({ "as": "human", "kind": "claude", "cwd": d.cwd, "interactive": true }),
    );
    let tui = name_of(&spawned["name"]);
    assert_eq!(spawned["terminal"], json!(true), "{spawned}");
    assert_eq!(d.status(&tui)["terminal"], json!(true));
    d.kill(&tui);
}

#[test]
fn the_cli_in_a_workers_shell_acts_as_that_worker() {
    let d = Daemon::start("max_depth = 2\n");
    // No worker here has `fleetos mcp`, so none is a registered endpoint.
    let root = d.session();
    let lead = d.spawn(&root.name);

    // A spawn from its shell is its own child, not a root under the human.
    let spawned = d.shell_json(&lead, "fleetos spawn --kind pi");
    let child = name_of(&spawned["name"]);
    let status = d.status(&child);
    assert_eq!(status["supervisor"], json!(lead), "{status}");
    assert_eq!(status["depth"], json!(2), "{status}");
    assert_eq!(status["root"], json!("claude.home.1"), "{status}");

    // At the depth limit the shell is refused like the MCP tools.
    let said = d.shell_refused(&child, "fleetos spawn --kind pi");
    let chain = format!("claude.home.1 > {lead} > {child} > new worker");
    assert!(said.contains("depth_limit: "), "{said}");
    assert!(said.contains(&chain), "{said}");
    assert_eq!(d.workers(), 2);

    // It controls its own workers, and only those.
    let task = d.shell_json(&lead, &format!("fleetos dispatch {child} work"));
    let task = name_of(&task["task"]);
    d.until_task(&task, "done");
    assert_eq!(d.task(&task)["supervisor"], json!(lead));
    let other = d.spawn("human");
    let held = d.dispatch(&other, "please-hold");
    d.until_task(&held, "running");
    for command in [
        format!("fleetos dispatch {other} work"),
        format!("fleetos cancel {held}"),
        format!("fleetos handover {held} --to pi"),
        format!("fleetos kill {other}"),
        format!("fleetos kill {lead}"),
    ] {
        let said = d.shell_refused(&lead, &command);
        assert!(said.contains("is supervised by"), "{command}: {said}");
    }
    assert_eq!(d.task(&held)["state"], json!("running"));
    assert_eq!(d.workers(), 3);

    // Reading is as it was: a worker sees everything.
    let (ok, seen) = d.shell(&lead, "fleetos status && fleetos tasks");
    assert!(
        ok && seen.contains(&other) && seen.contains(&held),
        "{seen}"
    );

    d.shell_json(&lead, &format!("fleetos kill {child}"));
    d.until_exited(&child);
}

#[test]
fn a_workers_shell_is_held_to_its_subtree_budget() {
    let d = Daemon::start("subtree_token_budget = 1000\nbudget_window = \"total\"\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    // Under budget it spawns and dispatches. Once the child's turn is stored, the root's
    // subtree is over it, and the lead's shell gets no more.
    let script = r#"set -e
child=$(fleetos spawn --kind pi | sed -n 's/.*"name": "\([^"]*\)".*/\1/p')
fleetos dispatch "$child" work
n=0
until fleetos tasks | grep -q '"state": "done"'; do
  n=$((n+1)); [ $n -lt 600 ]; sleep 0.05
done
if fleetos spawn --kind pi; then exit 1; fi
if fleetos dispatch "$child" more; then exit 1; fi"#;
    let (ok, out) = d.shell(&lead, script);
    assert!(ok, "{out}");
    let refusals = out
        .matches("budget_exceeded: the workers under claude.home.1 have used 1234 tokens")
        .count();
    assert_eq!(refusals, 2, "{out}");
}

#[test]
fn a_workers_shell_answers_only_what_its_mcp_tools_could() {
    let d = Daemon::start("");
    let lead = d.spawn("human");
    let child = |d: &Daemon| name_of(&d.shell_json(&lead, "fleetos spawn --kind claude")["name"]);
    let (guarded, routine, others) = (child(&d), child(&d), d.spawn_kind("human", "claude"));
    let (_, humans) = d.ask_approval(&guarded, "human");
    let (_, own) = d.ask_approval(&routine, "supervisor");
    let (_, strange) = d.ask_approval(&others, "supervisor");

    // The human's to answer, though the lead supervises the worker that asks.
    for answer in ["--allow", "--deny"] {
        let said = d.shell_refused(&lead, &format!("fleetos approve {humans} {answer}"));
        assert!(said.contains("approvals go to the human"), "{said}");
    }
    // Another supervisor's worker is not its to answer for.
    let said = d.shell_refused(&lead, &format!("fleetos approve {strange} --allow"));
    assert!(said.contains("is supervised by human"), "{said}");
    let open = || d.call("approvals", json!({})).as_array().map(Vec::len);
    assert_eq!(open(), Some(3), "all are still open");

    d.shell_json(&lead, &format!("fleetos approve {own} --allow"));
    assert_eq!(open(), Some(2));
    // The same command outside a worker is the human's.
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["approve", &humans, "--allow"])
        .env("FLEETOS_HOME", &d.home)
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("fleetos approve");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(open(), Some(1));
}

#[test]
fn a_done_check_acts_as_the_worker_whose_work_it_checks() {
    let d = Daemon::start("max_depth = 2\n");
    let root = d.session();
    let lead = d.spawn(&root.name);
    // A check as one that runs the worker's code may be: it calls the CLI. The binary under
    // test is all it is given; `FLEETOS_HOME` and `FLEETOS_WORKER` are the daemon's to set.
    let checked = |worker: &str| {
        let bin = env!("CARGO_BIN_EXE_fleetos");
        let check = format!("test \"$FLEETOS_MANAGED\" = 1 && '{bin}' spawn --kind pi");
        let params = json!({ "as": "human", "worker": worker, "prompt": "work", "check": check });
        let task = name_of(&d.call("dispatch", params)["task"]);
        wait_for(&format!("the check of {worker}"), || {
            matches!(d.task(&task)["state"].as_str(), Some("done" | "failed"))
        });
        d.task(&task)
    };

    let passed = checked(&lead);
    assert_eq!(passed["state"], json!("done"), "{passed}");
    assert_eq!(d.workers(), 2);
    let status = d.call("status", json!({}));
    let child = status
        .as_array()
        .and_then(|all| all.iter().find(|w| w["name"] != json!(lead)))
        .expect("what the check spawned");
    assert_eq!(child["supervisor"], json!(lead), "{child}");
    assert_eq!(child["depth"], json!(2), "{child}");
    assert_eq!(child["root"], json!("claude.home.1"), "{child}");

    // At the depth limit the spawn in the check is refused, and so the check fails.
    let child = name_of(&child["name"]);
    let refused = checked(&child);
    assert_eq!(refused["state"], json!("failed"), "{refused}");
    let said = refused["result"].as_str().unwrap_or("");
    assert!(said.starts_with("check failed: "), "{said}");
    let chain = format!("claude.home.1 > {lead} > {child} > new worker");
    assert!(said.contains("depth_limit: "), "{said}");
    assert!(said.contains(&chain), "{said}");
    assert_eq!(d.workers(), 2, "nothing was added");
}

/// A chain of workers under an agent session, each spawned by the one above it, and so at
/// depths 1 to 3. The first two are endpoints, as supervisors are.
struct Chain {
    d: Daemon,
    root: Presence,
    w1: String,
    w2: String,
    w3: String,
    _above: [Presence; 2],
}

impl Chain {
    fn start() -> Chain {
        let d = Daemon::start("");
        let root = d.session();
        let w1 = d.spawn(&root.name);
        let first = d.register(&w1);
        let w2 = d.spawn(&w1);
        let second = d.register(&w2);
        let w3 = d.spawn(&w2);
        Chain {
            d,
            root,
            w1,
            w2,
            w3,
            _above: [first, second],
        }
    }

    /// The workers whose events of `kind` there are, in the order they happened.
    fn who(&self, kind: &str) -> Vec<String> {
        let params = json!({ "since": 0, "kinds": [kind] });
        let events = self.d.call("events", params);
        let events = events["events"].as_array().expect("events");
        events.iter().map(|e| name_of(&e["worker"])).collect()
    }

    /// Whether `supervisor` has been mailed that `worker` exited.
    fn was_told(&self, supervisor: &str, worker: &str) -> bool {
        let inbox = self.d.call("inbox", json!({ "as": supervisor }));
        let wanted = format!("worker {worker}: exited");
        inbox.to_string().contains(&wanted)
    }
}

#[test]
fn every_supervisor_above_a_worker_controls_it_and_nobody_else_does() {
    let c = Chain::start();
    let (d, root) = (&c.d, c.root.name.as_str());
    let side = d.spawn(&c.w1);
    let asker = d.spawn_kind(&c.w2, "claude");
    let stranger = d.session();
    let held = d.dispatch(&c.w3, "please-hold");
    d.until_task(&held, "running");

    // Not its sibling, nothing under it, not itself, and no other session.
    for (caller, target) in [
        (&side, &c.w2),
        (&side, &c.w3),
        (&c.w3, &c.w2),
        (&c.w3, &c.w1),
        (&c.w3, &c.w3),
        (&c.w2, &c.w1),
        (&c.w2, &side),
        (&stranger.name, &c.w3),
    ] {
        let said = d.refused("kill", json!({ "as": caller, "worker": target }));
        assert_eq!(said.0, "not_supervisor", "{caller} on {target}: {said:?}");
        let params = json!({ "as": caller, "worker": target, "prompt": "x" });
        let said = d.refused("dispatch", params);
        assert_eq!(said.0, "not_supervisor", "{caller} on {target}: {said:?}");
    }
    for (method, params) in [
        ("steer", json!({ "as": side, "task": held, "text": "x" })),
        ("cancel", json!({ "as": side, "task": held })),
        ("handover", json!({ "as": side, "task": held, "to": "pi" })),
    ] {
        assert_eq!(d.refused(method, params).0, "not_supervisor", "{method}");
    }

    // The root, two levels up, and the worker between.
    d.call(
        "steer",
        json!({ "as": root, "task": held, "text": "finish" }),
    );
    d.until_task(&held, "done");
    let sent = d.call(
        "dispatch",
        json!({ "as": root, "worker": c.w3, "prompt": "please-hold" }),
    );
    let task = name_of(&sent["task"]);
    d.until_task(&task, "running");
    d.call("cancel", json!({ "as": c.w1, "task": task }));
    d.until_task(&task, "cancelled");

    let (asking, request) = d.ask_approval(&asker, "supervisor");
    let allow = |caller: &str| json!({ "as": caller, "request_id": request, "allow": true });
    assert_eq!(d.refused("approve", allow(&side)).0, "not_supervisor");
    d.call("approve", allow(root));
    assert_eq!(d.approval_of(&asking), None);

    let task = d.dispatch(&c.w3, "please-hold");
    d.until_task(&task, "running");
    let moved = d.call("handover", json!({ "as": root, "task": task, "to": side }));
    // Its prompt repeats the one that holds.
    let moved = name_of(&moved["task"]);
    d.until_task(&moved, "running");
    d.call("cancel", json!({ "as": root, "task": moved }));
    d.until_task(&moved, "cancelled");

    let killed = d.call("kill", json!({ "as": root, "worker": c.w3 }));
    assert_eq!(killed["stopped"], json!([c.w3]), "{killed}");
    d.until_exited(&c.w3);
    for up in [&c.w1, &c.w2, &side] {
        assert_ne!(d.status(up)["state"], json!("exited"), "{up}");
    }
}

#[test]
fn killing_a_worker_stops_its_subtree_deepest_first() {
    let c = Chain::start();
    let d = &c.d;
    // The deepest is slow to stop, so the ones above would be gone first if not held back.
    let held = d.dispatch(&c.w3, "please-linger");
    d.until_task(&held, "running");

    let killed = d.call("kill", json!({ "as": c.root.name, "worker": c.w1 }));
    let order = [c.w3.clone(), c.w2.clone(), c.w1.clone()];
    assert_eq!(killed["stopped"], json!(order), "{killed}");
    // None of them takes a new worker while it waits for those under it.
    for stopping in [&c.w1, &c.w2] {
        let said = d.spawn_refused(stopping);
        assert_eq!(said.0, "supervisor_stopping", "{said:?}");
    }
    for worker in &order {
        d.until_exited(worker);
    }
    wait_for("every exit being recorded", || c.who("exited").len() == 3);
    assert_eq!(c.who("exited"), order);
    assert_eq!(d.task(&held)["state"], json!("cancelled"));
    // Each exit went to the supervisor of the one that exited.
    wait_for("the root being told", || c.was_told(&c.root.name, &c.w1));
    assert!(c.was_told(&c.w1, &c.w2));
    assert!(c.was_told(&c.w2, &c.w3));
    assert!(!c.was_told(&c.root.name, &c.w3));

    d.restart();
    assert_eq!(d.workers(), 0, "a restart brings none back");
}

#[test]
fn a_worker_that_exits_on_its_own_takes_its_subtree_with_it() {
    let c = Chain::start();
    let d = &c.d;
    let bystander = d.spawn(&c.root.name);
    let held = d.dispatch(&c.w3, "please-hold");
    d.until_task(&held, "running");

    d.dispatch(&c.w1, "please-quit");
    for worker in [&c.w1, &c.w2, &c.w3] {
        d.until_exited(worker);
    }
    wait_for("every exit being recorded", || c.who("exited").len() == 3);
    assert_eq!(c.who("exited"), [c.w1.clone(), c.w3.clone(), c.w2.clone()]);
    // The ones the daemon stopped, in order, and who it stopped them under.
    assert_eq!(c.who("kill_requested"), [c.w3.clone(), c.w2.clone()]);
    assert!(c.was_told(&c.w2, &c.w3));
    assert_ne!(d.status(&bystander)["state"], json!("exited"));

    d.restart();
    assert_eq!(d.workers(), 1, "only the bystander comes back");
}

#[test]
fn prune_forgets_only_exited_workers_below_the_caller_and_keeps_the_totals() {
    let d = Daemon::start("subtree_token_budget = 2468\nbudget_window = \"total\"\n");
    let root = d.session();
    let other = d.session();
    let quit = d.spawn(&root.name);
    let live = d.spawn(&root.name);
    let theirs = d.spawn(&other.name);
    d.turn(&quit);
    d.turn(&quit);
    d.turn(&theirs);
    for worker in [&quit, &theirs] {
        let task = d.dispatch(worker, "please-quit");
        d.until_exited(worker);
        d.until_task(&task, "failed");
        wait_for(&format!("the exit of {worker}"), || {
            let params = json!({ "since": 0, "worker": worker, "kinds": ["exited"] });
            d.call("events", params)["events"] != json!([])
        });
    }
    let of = |worker: &str| {
        let tasks = d.call("tasks", json!({ "limit": 200 }));
        let tasks = tasks.as_array().expect("tasks");
        tasks.iter().filter(|t| t["worker"] == json!(worker)).count()
    };
    let events = |worker: &str| {
        let kinds = ["spawned", "turn_ended", "exited"];
        let params = json!({ "since": 0, "worker": worker, "kinds": kinds });
        d.call("events", params)["events"].as_array().map_or(0, Vec::len)
    };
    let tokens = || d.call("stats", json!({}))["tokens"].clone();
    let before = tokens();
    let prune = |caller: &str, older: Value| {
        d.call("prune", json!({ "as": caller, "older_than": older }))
    };

    // None is old enough yet, and a worker may not forget its sibling.
    assert_eq!(prune("human", json!("1h"))["pruned"], json!([]));
    let _live = d.register(&live);
    assert_eq!(prune(&live, Value::Null)["pruned"], json!([]));
    let (reason, message) = d.refused("prune", json!({ "as": "human", "older_than": "soon" }));
    assert_eq!(reason, "", "{message}");
    assert!(message.contains("older_than must be"), "{message}");
    assert_eq!(of(&quit), 3);

    let done = prune(&root.name, Value::Null);
    assert_eq!(done["pruned"], json!([quit]), "{done}");
    assert_eq!(done["tasks"], json!(3), "{done}");
    assert_eq!((of(&quit), events(&quit)), (0, 0));
    assert_eq!(d.status(&quit), Value::Null);
    // The other supervisor's is untouched.
    assert_eq!(of(&theirs), 2);
    assert_eq!(d.status(&theirs)["state"], json!("exited"));
    // Neither stats nor the budget forgets what the pruned tasks used.
    assert_eq!(tokens(), before);
    let limits = d.call("limits", json!({}));
    assert_eq!(limits["subtree_tokens"][&root.name], json!(2468), "{limits}");
    d.turn(&live);
    assert_eq!(d.spawn_refused(&root.name).0, "budget_exceeded");

    // After a restart only the stored row knows of the other one.
    drop((_live, root, other));
    d.restart();
    let root = d.session();
    assert_eq!(root.name, "claude.home.1");
    assert_eq!(d.status(&theirs), Value::Null);
    assert_eq!(prune(&root.name, Value::Null)["pruned"], json!([]));
    assert_eq!(prune("human", Value::Null)["pruned"], json!([theirs]));
    assert_eq!(of(&theirs), 0);
    assert_eq!(prune("human", Value::Null)["pruned"], json!([]));
}

#[test]
fn killed_and_exited_workers_leave_top() {
    let d = Daemon::start("");
    let killed = d.spawn("human");
    let quit = d.spawn("human");
    let live = d.spawn("human");
    d.kill(&killed);
    d.dispatch(&quit, "please-quit");
    d.until_exited(&quit);
    assert_eq!(d.status(&killed)["killed"], json!(true));
    assert_eq!(d.status(&quit)["killed"], Value::Null);
    let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(["top", "--once"])
        .env("FLEETOS_HOME", &d.home)
        .env("COLUMNS", "160")
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos top");
    let frame = String::from_utf8_lossy(&out.stdout);
    assert!(frame.contains(&live), "{frame}");
    assert!(!frame.contains(&quit), "{frame}");
    assert!(!frame.contains(&killed), "{frame}");
}
