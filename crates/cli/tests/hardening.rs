//! Fixes found while running FleetOS on itself (DESIGN.md section 16). A real daemon, real git
//! and shell scripts that speak a worker's protocol, no mocks.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::{DaemonGuard, Mcp};

/// A pi-protocol worker that ends every turn at once and stays up until its stdin closes.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"m","provider":"p"}}}'
while read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}]}}'
      say '{"type":"agent_settled","aborted":false}' ;;
  esac
done
"#;

/// A daemon of its own home, with `programs` as scripts (kind, body) and `config` added to its
/// config file.
struct Daemon {
    _dir: tempfile::TempDir,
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
    fn start(programs: &[(&str, &str)], config: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        // Canonical, as the daemon and git see it (`/var` is a link on macOS).
        let base = dir.path().canonicalize().expect("canonical tempdir");
        let home = base.join("h");
        let cwd = base.join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let mut text = format!("[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n\n{config}\n[programs]\n");
        for (kind, body) in programs {
            let path = base.join(format!("{kind}.sh"));
            std::fs::write(&path, body).expect("write script");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&path, mode).expect("chmod");
            text.push_str(&format!("{kind} = \"{}\"\n", path.display()));
        }
        std::fs::write(home.join("config.toml"), text).expect("write config");
        let guard = DaemonGuard::new(&home);
        let daemon = Daemon {
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            _dir: dir,
            home,
            cwd,
            guard: Some(guard),
        };
        let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
        daemon
            .rt
            .block_on(fleetos_daemon::ensure_running(&Paths::new(&daemon.home), exe))
            .expect("start daemon");
        daemon
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn spawn(&self, kind: &str) -> String {
        let params = json!({ "as": "human", "kind": kind, "cwd": self.cwd });
        name_of(&self.call("spawn", params)["name"])
    }

    fn peers(&self) -> Vec<Value> {
        self.call("peers", json!({})).as_array().cloned().expect("peers")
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

/// agy starts the fleetos server of its own config, not the one the driver names per session
/// (seen with a real agy worker on 2026-11-30), so that server gets only `FLEETOS_WORKER`.
#[test]
fn a_workers_own_config_mcp_server_registers_as_the_worker() {
    let d = Daemon::start(&[("pi", WORKER)], "");
    let worker = d.spawn("pi");
    let names = |d: &Daemon| -> Vec<(String, bool)> {
        let all = d.peers();
        all.iter()
            .map(|e| (name_of(&e["name"]), e["live"] == json!(true)))
            .collect()
    };

    let mut own = Mcp::start_in_worker(&d.home, "pi", &d.cwd, &worker, None);
    assert_eq!(own.tool("fleetos_whoami", json!({}))["name"], json!(worker));
    assert_eq!(names(&d), [(worker.clone(), true)]);

    // An agent that starts both servers: the second shares the name, and takes no new one.
    let mut session = Mcp::start_in_worker(&d.home, "pi", &d.cwd, &worker, Some(&worker));
    assert_eq!(session.tool("fleetos_whoami", json!({}))["name"], json!(worker));
    assert_eq!(names(&d), [(worker.clone(), true)]);

    // The second ending leaves the endpoint live: it was never its own.
    drop(session);
    let mut session = Mcp::start_in_worker(&d.home, "pi", &d.cwd, &worker, Some(&worker));
    assert_eq!(session.tool("fleetos_whoami", json!({}))["name"], json!(worker));
    assert_eq!(names(&d), [(worker.clone(), true)]);

    // When the first ends, the one left takes the name over with its next call.
    drop(own);
    wait_for("the endpoint going idle", || names(&d) == [(worker.clone(), false)]);
    session.tool("fleetos_inbox", json!({}));
    assert_eq!(names(&d), [(worker.clone(), true)]);

    // A session's server in the same folder is still a session of its own.
    let mut other = Mcp::start(&d.home, "pi", "proj", &d.cwd);
    assert_eq!(other.tool("fleetos_whoami", json!({}))["name"], json!("pi.proj.1"));
    assert_eq!(names(&d).len(), 2);
}

/// A claude-protocol worker that asks for `mcp__memoryos__commit_facts`, and once that is
/// answered for `mcp__memoryos__forget`, and waits.
const TOOL_ASKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
ask() { say '{"type":"control_request","request_id":"'"$1"'","request":{"subtype":"can_use_tool","tool_name":"'"$2"'","input":{"facts":["x"]}}}'; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5"}'
ask a1 mcp__memoryos__commit_facts
read -r answer || exit 0
printf '%s\n' "$answer" > "$(dirname "$0")/answer"
ask a2 mcp__memoryos__forget
while read -r line; do :; done
"#;

#[test]
fn a_tool_in_allow_tools_is_approved_and_recorded_as_allowed_tool() {
    let config = "[policy]\nallow_tools = [\"mcp__memoryos__commit_facts\"]\n";
    let d = Daemon::start(&[("claude", TOOL_ASKER)], config);
    let worker = d.spawn("claude");
    let params = json!({ "as": "human", "worker": worker, "prompt": "save", "policy": "worktree" });
    let task = d.call("dispatch", params)["task"].clone();
    // The second tool is not listed, so it is held: by then the first was answered.
    let open = || d.call("approvals", json!({})).as_array().cloned().expect("approvals");
    wait_for("the tool that is not listed to be held", || !open().is_empty());
    let held = open();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["tool"], json!("mcp__memoryos__forget"), "{held:?}");

    let watched = d.call("watch", json!({ "task": task }));
    let events = watched["events"].as_array().expect("events");
    let auto: Vec<&Value> = events.iter().filter(|e| e["kind"] == json!("approval_auto")).collect();
    assert_eq!(auto.len(), 1, "{events:?}");
    assert_eq!(auto[0]["data"]["rule"], json!("allowed_tool"), "{auto:?}");
    assert_eq!(auto[0]["data"]["tool"], json!("mcp__memoryos__commit_facts"), "{auto:?}");
    // The worker got an allow for it.
    let answer = std::fs::read_to_string(d.home.parent().expect("base").join("answer"));
    let answer: Value = serde_json::from_str(&answer.expect("the answer")).expect("json");
    assert_eq!(answer["response"]["request_id"], json!("a1"), "{answer}");
    assert_eq!(answer["response"]["response"]["behavior"], json!("allow"), "{answer}");
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// `git worktree add` runs the repository's post-checkout hook. For a spawn a worker asked
/// for, the hook is that worker, so the `fleetos` CLI in it cannot act as the human.
#[test]
fn a_worktree_hook_runs_as_the_worker_that_asked_for_the_spawn() {
    let d = Daemon::start(&[("pi", WORKER)], "");
    let repo = d.cwd.clone();
    git(&repo, &["init", "-q", "-b", "scratch"]);
    for (key, value) in [
        ("user.name", "fleetos test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
    // The hook records its environment, in a file named after the worktree it runs in.
    let seen = d.home.parent().expect("base").join("seen");
    std::fs::create_dir_all(&seen).expect("seen");
    let hook = repo.join(".git/hooks/post-checkout");
    let body = format!(
        "#!/bin/sh\nprintf '%s|%s' \"${{FLEETOS_WORKER-unset}}\" \"${{FLEETOS_MANAGED-unset}}\" \\\n  > '{}'/\"$(basename \"$PWD\")\"\n",
        seen.display()
    );
    std::fs::write(&hook, body).expect("write the hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let spawn = |caller: &str| {
        let params = json!({ "as": caller, "kind": "pi", "cwd": repo, "worktree": true });
        name_of(&d.call("spawn", params)["name"])
    };
    let env_of = |worker: &str| std::fs::read_to_string(seen.join(worker)).expect("the hook ran");

    // The human's spawn: the hook is no worker. (`FLEETOS_MANAGED` is whatever the daemon's own
    // environment has, as when these tests run in a worker's shell.)
    let lead = spawn("human");
    assert!(env_of(&lead).starts_with("unset|"), "{}", env_of(&lead));
    // A worker's spawn: the hook is that worker, and managed.
    let child = spawn(&lead);
    assert_ne!(child, lead);
    assert_eq!(env_of(&child), format!("{lead}|1"));
    let status = d.call("status", json!({ "worker": child }));
    assert_eq!(status[0]["supervisor"], json!(lead), "{status}");
}
