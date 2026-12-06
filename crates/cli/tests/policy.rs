//! Approval policy tests (DESIGN.md section 9.7): `policy: "worktree"` lets the daemon answer
//! safe edits and shell commands inside the worker's cwd and records `approval_auto` events.
//!
//!     cargo test -p fleetos --test policy -- --ignored --nocapture

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{DaemonGuard, Mcp};
use serde_json::{Value, json};

fn fleetos_output(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .args(args)
        .env("FLEETOS_HOME", home)
        // These act as the human, even when the tests run in a worker's shell.
        .env_remove("FLEETOS_WORKER")
        .output()
        .expect("run fleetos")
}

#[test]
fn cli_dispatch_validates_policy_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work");
    let sleeper = dir.path().join("stay.sh");
    std::fs::write(&sleeper, "#!/bin/sh\nexec cat\n").expect("stay.sh");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            sleeper.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);

    let hosts = fleetos_output(&home, &["hosts"]);
    assert!(hosts.status.success(), "{hosts:?}");

    let spawn = fleetos_output(
        &home,
        &[
            "spawn",
            "--kind",
            "claude",
            "--cwd",
            work.to_str().expect("utf8"),
        ],
    );
    assert!(spawn.status.success(), "{spawn:?}");
    let worker = serde_json::from_slice::<Value>(&spawn.stdout).expect("json")["name"]
        .as_str()
        .expect("name")
        .to_owned();

    // Unknown policy is rejected.
    let bad = fleetos_output(
        &home,
        &["dispatch", &worker, "hi", "--policy", "allow-all"],
    );
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("policy must be worktree"),
        "{bad:?}"
    );

    // Valid policy is accepted and stored on the task.
    let ok = fleetos_output(&home, &["dispatch", &worker, "hi", "--policy", "worktree"]);
    assert!(ok.status.success(), "{ok:?}");
    let task_id = serde_json::from_slice::<Value>(&ok.stdout).expect("json")["task"]
        .as_str()
        .expect("task")
        .to_owned();

    let tasks = fleetos_output(&home, &["tasks"]);
    assert!(tasks.status.success(), "{tasks:?}");
    let list: Vec<Value> = serde_json::from_slice(&tasks.stdout).expect("tasks json");
    let row = list
        .iter()
        .find(|t| t["id"].as_str() == Some(task_id.as_str()))
        .expect("task row");
    assert_eq!(row["policy"], json!("worktree"), "{row}");

    // Allowed paths: absolute or under ~, with the worktree policy, and kept on the task.
    for (args, why) in [
        (&["--policy", "worktree", "--allow-read", "rel/dir"][..], "must be an absolute path"),
        (&["--policy", "worktree", "--allow-write", "/"][..], "must be an absolute path"),
        (&["--policy", "worktree", "--allow-read", "/a/../b"][..], "must not climb"),
        (&["--allow-read", "/shared"][..], "go with the worktree policy"),
    ] {
        let mut all = vec!["dispatch", worker.as_str(), "hi"];
        all.extend_from_slice(args);
        let bad = fleetos_output(&home, &all);
        assert!(!bad.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&bad.stderr).contains(why), "{args:?}: {bad:?}");
    }
    let ok = fleetos_output(
        &home,
        &[
            "dispatch", &worker, "hi", "--policy", "worktree", "--allow-read", "/shared/app/",
            "--allow-read", "~/notes", "--allow-write", "/shared/.lock",
        ],
    );
    assert!(ok.status.success(), "{ok:?}");
    let task_id = serde_json::from_slice::<Value>(&ok.stdout).expect("json")["task"]
        .as_str()
        .expect("task")
        .to_owned();
    let list: Vec<Value> =
        serde_json::from_slice(&fleetos_output(&home, &["tasks"]).stdout).expect("tasks json");
    let row = list
        .iter()
        .find(|t| t["id"].as_str() == Some(task_id.as_str()))
        .expect("task row");
    assert_eq!(
        row["allow"],
        json!({ "read": ["/shared/app", "~/notes"], "write": ["/shared/.lock"] }),
        "{row}"
    );

    let _ = fleetos_output(&home, &["kill", &worker]);
}

/// A stand-in claude: on its prompt it asks to run `cat <dir>/.env`, as Claude does with
/// `--permission-prompt-tool stdio`, writes the answer it got to `answer`, and ends its turn.
const ASKS_TO_READ: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r prompt; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  say "{\"type\":\"control_request\",\"request_id\":\"a1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"Bash\",\"input\":{\"command\":\"cat $SHARED/.env\"}}}"
  read -r answer
  printf '%s\n' "$answer" >> "$ANSWERS"
  say '{"type":"result","subtype":"success","is_error":false,"result":"read it"}'
done
"#;

#[test]
fn a_path_the_supervisor_allowed_is_answered_by_the_policy() {
    // Not under a temp dir, which the policy counts as scratch space anyone may use.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let home = dir.path().join("h");
    let work = dir.path().join("work");
    let shared = dir.path().join("shared");
    for d in [&home, &work, &shared] {
        std::fs::create_dir_all(d).expect("dir");
    }
    let answers = dir.path().join("answers");
    let script = dir.path().join("claude.sh");
    common::write_script(&script, ASKS_TO_READ);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("config");
    let _guard = DaemonGuard::new(&home);
    // The first fleetos mcp starts the daemon, which passes these on to the worker.
    let (shared_s, answers_s) = (shared.display().to_string(), answers.display().to_string());
    let mut sup = Mcp::start_with_env(
        &home,
        "pi",
        "p",
        &work,
        &[("SHARED", &shared_s), ("ANSWERS", &answers_s)],
    );
    let worker = sup.tool(
        "fleetos_spawn",
        json!({ "kind": "claude", "cwd": work.to_str().expect("utf8") }),
    )["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let task_state = |sup: &mut Mcp, task: &Value| {
        let got = sup.tool("fleetos_watch", json!({ "task": task, "timeout_s": 0 }));
        got["task"]["state"].as_str().unwrap_or("").to_owned()
    };
    let until = |what: &str, done: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "{what} did not happen");
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Allowed for reading: the daemon answers it, and the task ends.
    let task = sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "read", "policy": "worktree", "allow_read": format!("{shared_s}, /elsewhere") }),
    )["task"]
        .clone();
    until("the allowed read", &mut || {
        std::fs::read_to_string(&answers).is_ok_and(|a| a.contains("\"behavior\":\"allow\""))
    });
    until("the task's end", &mut || task_state(&mut sup, &task) == "done");

    // Without it, the same request waits for the supervisor.
    let held = sup.tool(
        "fleetos_dispatch",
        json!({ "worker": worker, "prompt": "read", "policy": "worktree" }),
    )["task"]
        .clone();
    until("the hold", &mut || task_state(&mut sup, &held) == "awaiting_approval");
    sup.tool("fleetos_kill", json!({ "worker": worker }));
}
