//! `fleetos events` (DESIGN.md section 9.8): one feed of every worker's events. A real daemon and
//! a shell script that speaks claude's stream-json protocol, no mocks.

mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A worker that plays four turns: three permission requests (the last one a push, which the
/// worktree policy holds), one that waits to be cancelled, one that just ends, and one in
/// which the process dies.
const SCRIPT: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
ask() {
    say "{\"type\":\"control_request\",\"request_id\":\"$1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"$2\",\"input\":$3}}"
    read -r answer
}
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'

read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-haiku-5-5-20991231"}'
ask a1 Bash '{"command":"echo \"hello there\""}'
ask a2 Write '{"file_path":"@CWD@/src/lib.rs","content":"x"}'
ask a3 Bash '{"command":"git push origin main"}'
say '{"type":"result","is_error":false,"result":"All done.\nSecond line"}'

read -r prompt
read -r interrupt
say '{"type":"result","is_error":true,"result":"Stopped early"}'

read -r prompt
say '{"type":"result","is_error":false,"result":"Claims success"}'

read -r prompt
echo "boom went the worker" >&2
exit 3
"#;

fn fleetos(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetos"));
    cmd.env("FLEETOS_HOME", home)
        // These act as the human, even when the tests run in a worker's shell.
        .env_remove("FLEETOS_WORKER")
        // A zone with no daylight saving and an odd offset, to see that times are local.
        .env("TZ", "Asia/Kolkata")
        .env_remove("COLUMNS");
    cmd
}

fn stdout_of(cmd: &mut Command) -> String {
    let out = cmd.output().expect("run fleetos");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).expect("utf8")
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|l| serde_json::from_str(l).expect("one JSON object per line"))
        .collect()
}

/// Read the follower's lines into `seen` until one event passes `want`.
fn follow_until(
    lines: &mpsc::Receiver<String>,
    seen: &mut Vec<Value>,
    want: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = lines
            .recv_timeout(left)
            .unwrap_or_else(|e| panic!("event not followed ({e}); seen: {seen:#?}"));
        let event: Value = serde_json::from_str(&line).expect("JSON line");
        seen.push(event.clone());
        if want(&event) {
            return event;
        }
    }
}

/// Run a daemon in `home` whose claude is the shell script `body`.
fn daemon_with(
    dir: &Path,
    home: &Path,
    body: &str,
) -> (tokio::runtime::Runtime, Paths, Client) {
    let script = dir.join("worker.sh");
    std::fs::write(&script, body).expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("write config");
    let paths = Paths::new(home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());
    (rt, paths, client)
}

/// Stop the daemon in `home` and wait until it no longer answers.
fn stop_and_wait(home: &Path, rt: &tokio::runtime::Runtime, client: &Client) {
    common::stop_daemon(home);
    let deadline = Instant::now() + Duration::from_secs(10);
    while rt.block_on(client.call("ping", json!(null))).is_ok() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Names its model after the first prompt and ends that turn.
const NAMING: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
read -r prompt || exit 0
say '{"type":"system","subtype":"init","session_id":"c1","model":"claude-first-model"}'
say '{"type":"result","is_error":false,"result":"done"}'
while read -r line; do :; done
"#;

#[test]
fn each_event_keeps_its_model_through_a_reused_name_and_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);
    let (rt, paths, client) = daemon_with(dir.path(), &home, NAMING);
    let call = |method: &str, params: Value| {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };
    // Every event of the kinds this test looks at, oldest first.
    let events = || -> Vec<Value> {
        let kinds = ["spawned", "ready", "turn_ended", "kill_requested", "exited"];
        let answer = call("events", json!({ "since": 0, "kinds": kinds }));
        answer["events"].as_array().expect("events").clone()
    };
    let wait_for = |worker: &str, kind: &str, count: usize| {
        let deadline = Instant::now() + Duration::from_secs(30);
        let seen = |e: &&Value| e["worker"] == json!(worker) && e["kind"] == json!(kind);
        while events().iter().filter(seen).count() < count {
            assert!(Instant::now() < deadline, "no {kind} of {worker}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let spawn = |model: Option<&str>| {
        let params = json!({ "as": "human", "kind": "claude", "cwd": cwd, "model": model });
        call("spawn", params)["name"]
            .as_str()
            .expect("worker name")
            .to_owned()
    };
    let kill = |worker: &str, exits: usize| {
        call("kill", json!({ "as": "human", "worker": worker }));
        wait_for(worker, "exited", exits);
    };

    let name = spawn(None);
    let params = json!({ "as": "human", "worker": name, "prompt": "go" });
    let task = call("dispatch", params)["task"].clone();
    wait_for(&name, "turn_ended", 1);
    kill(&name, 1);
    let first = events();
    let models = |events: &[Value]| -> Vec<(String, String)> {
        events
            .iter()
            .map(|e| {
                let kind = e["kind"].as_str().expect("kind").to_owned();
                (kind, e["model"].as_str().unwrap_or("none").to_owned())
            })
            .collect()
    };
    // Asked for until the script named what it runs, which its second `ready` brought.
    let found = models(&first);
    assert_eq!(found[0], ("spawned".into(), "claude-sonnet-5-5".into()));
    assert_eq!(found[1], ("ready".into(), "claude-sonnet-5-5".into()));
    for (kind, model) in &found[2..] {
        assert_eq!(model, "claude-first-model", "{kind}: {found:?}");
    }
    for kind in ["turn_ended", "kill_requested", "exited"] {
        assert!(found.iter().any(|(k, _)| k == kind), "{found:?}");
    }

    // Another worker under the same name changes nothing about the first one's events.
    assert_eq!(spawn(Some("claude-second-model")), name);
    wait_for(&name, "ready", 3);
    let both = events();
    assert_eq!(both[..first.len()], first[..]);
    for (kind, model) in models(&both[first.len()..]) {
        assert_eq!(model, "claude-second-model", "{kind}");
    }
    let watched = call("watch", json!({ "task": task }));
    let watched = watched["events"].as_array().expect("watched");
    assert!(
        watched.iter().any(|e| e["model"] == "claude-first-model"),
        "{watched:?}"
    );
    assert!(
        watched.iter().all(|e| e["model"] != "claude-second-model"),
        "{watched:?}"
    );

    // One worker that stays, for the rows from before events kept a model.
    let stays = spawn(Some("claude-stays-model"));
    assert_ne!(stays, name);
    wait_for(&stays, "ready", 1);
    // Killed, the reused name has no stored row left, and a restart still shows every model.
    kill(&name, 2);
    let before = events();
    stop_and_wait(&home, &rt, &client);
    let store = fleetos_store::Store::open(&paths.db()).expect("open the stopped daemon's store");
    for worker in [stays.as_str(), "claude.gone.w1"] {
        let data = json!({});
        let at = OffsetDateTime::now_utc();
        store
            .add_event(None, worker, "turn_ended", &data, None, at)
            .expect("add an old row");
    }
    drop(store);
    rt.block_on(fleetos_daemon::ensure_running(
        &paths,
        Path::new(env!("CARGO_BIN_EXE_fleetos")),
    ))
    .expect("restart daemon");
    let after = events();
    assert_eq!(after[..before.len()], before[..]);
    // An old row falls back to the worker of its name, if there is one.
    let old = |worker: &str| {
        after[before.len()..]
            .iter()
            .find(|e| e["worker"] == json!(worker) && e["kind"] == "turn_ended")
            .map(|e| e["model"].clone())
    };
    assert_eq!(old(&stays), Some(json!("claude-stays-model")));
    assert_eq!(old("claude.gone.w1"), Some(Value::Null));
    call("kill", json!({ "as": "human", "worker": stays }));
}

// spec: messaging.AC-014
#[test]
fn a_program_can_follow_who_comes_and_goes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home).expect("create home");
    let _guard = common::DaemonGuard::new(&home);
    let _daemon = daemon_with(dir.path(), &home, "#!/bin/sh\n");

    let mut follower = ChildGuard(
        fleetos(&home)
            .args(["events", "--sessions", "--follow", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start follower"),
    );
    let out = follower.0.stdout.take().expect("stdout");
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();

    let mut agent = common::Mcp::start(&home, "claude", "p", dir.path());
    let name = agent.tool("fleetos_whoami", json!({}))["name"].clone();
    follow_until(&lines, &mut seen, |e| e["kind"] == "session_opened");
    drop(agent);
    follow_until(&lines, &mut seen, |e| e["kind"] == "session_closed");
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|e| e["worker"] == name), "{seen:?}");

    // For a person too, and not in the feed of the work.
    let readable = stdout_of(fleetos(&home).args(["events", "--sessions"]));
    let rows: Vec<Vec<&str>> = readable.lines().map(|l| l.split_whitespace().skip(1).collect()).collect();
    let name = name.as_str().expect("name");
    assert_eq!(rows, [["joined", "✻", name], ["left", "✻", name]], "{readable}");
    assert_eq!(stdout_of(fleetos(&home).arg("events")), "");
}

#[test]
fn events_shows_and_follows_what_workers_do() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("h");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let _guard = common::DaemonGuard::new(&home);

    let script = dir.path().join("worker.sh");
    let body = SCRIPT.replace("@CWD@", cwd.to_str().expect("utf8"));
    std::fs::write(&script, body).expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[wake]\nenabled = false\n\n[programs]\nclaude = \"{}\"\n",
            script.display()
        ),
    )
    .expect("write config");

    let paths = Paths::new(&home);
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
    rt.block_on(fleetos_daemon::ensure_running(&paths, exe))
        .expect("start daemon");
    let client = Client::new(paths.clone());
    let call = |method: &str, params: Value| {
        rt.block_on(client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    };

    assert_eq!(stdout_of(fleetos(&home).arg("events")), "");

    // Started before anything happens, so everything it prints was followed.
    let mut follower = ChildGuard(
        fleetos(&home)
            .args(["events", "--follow", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start follower"),
    );
    let out = follower.0.stdout.take().expect("stdout");
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();

    let spawn = json!({ "as": "human", "kind": "claude", "cwd": cwd });
    let worker = call("spawn", spawn.clone())["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    let dispatch = |prompt: &str, check: Option<&str>| {
        call(
            "dispatch",
            json!({ "as": "human", "worker": worker, "prompt": prompt, "policy": "worktree", "check": check }),
        )["task"]
            .clone()
    };
    let ended = |task: &Value| {
        let task = task.clone();
        move |e: &Value| e["kind"] == "turn_ended" && e["task"] == task
    };

    let first = dispatch("one", Some("echo all 3 tests passed"));
    let ask = follow_until(&lines, &mut seen, |e| e["kind"] == "approval_needed");
    let request = ask["data"]["request_id"].as_str().expect("request id");
    stdout_of(fleetos(&home).args(["approve", request, "--allow", "--note", "go on"]));
    follow_until(&lines, &mut seen, ended(&first));

    let second = dispatch("two", None);
    call("cancel", json!({ "as": "human", "task": second }));
    follow_until(&lines, &mut seen, ended(&second));

    let third = dispatch("three", Some("echo one test broke; exit 1"));
    follow_until(&lines, &mut seen, ended(&third));

    dispatch("four", None);
    follow_until(&lines, &mut seen, |e| e["kind"] == "exited");

    // `spawned` keeps the model asked for, as its detail says; what came after the script's
    // init line has the one it named.
    let reported = json!("claude-haiku-5-5-20991231");
    assert_eq!(ask["model"], reported, "{ask}");
    // A task given before its CLI named the model also keeps the one asked for.
    let mut named = false;
    for event in json_lines(&stdout_of(fleetos(&home).args(["events", "--json"]))) {
        let asked = match event["kind"].as_str() {
            Some("spawned") => true,
            Some("dispatched") => !named,
            _ => false,
        };
        let model = if asked { json!("claude-sonnet-5-5") } else { reported.clone() };
        assert_eq!(event["model"], model, "{event}");
        named |= !asked;
    }
    let feed = stdout_of(fleetos(&home).arg("events"));
    println!("{feed}");
    // In its own column after the worker name, and a long id is cut. The first task was given
    // before the CLI named its model.
    let mut named = false;
    for line in feed.lines() {
        let column = if line.contains("  spawned  ") {
            "  claude-sonnet-5-5   claude-sonnet-5-5 in "
        } else if line.contains("  task  ") && !named {
            "  claude-sonnet-5-5   "
        } else {
            named = true;
            "  claude-haiku-5-5-…  "
        };
        assert!(line.contains(column), "{line}");
    }

    // A second worker to filter out. The first spawn takes the exited worker's name again; both
    // new processes just wait for a prompt.
    let reused = call("spawn", spawn.clone())["name"].clone();
    assert_eq!(reused, json!(worker));
    let other = call("spawn", spawn)["name"]
        .as_str()
        .expect("worker name")
        .to_owned();
    follow_until(&lines, &mut seen, |e| e["worker"] == json!(other));
    drop(follower);

    let all = json_lines(&stdout_of(fleetos(&home).args(["events", "--json"])));
    // Each event kept the model it was recorded with, though the name is another worker's now.
    assert_eq!(all, seen, "the follower saw each event once, in order");
    let seqs: Vec<i64> = all.iter().filter_map(|e| e["seq"].as_i64()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");

    let only = json_lines(&stdout_of(
        fleetos(&home).args(["events", "--json", "--worker", &worker]),
    ));
    let expected: Vec<&Value> = all
        .iter()
        .filter(|e| e["worker"] == json!(worker))
        .collect();
    assert_eq!(only.iter().collect::<Vec<_>>(), expected);
    assert!(only.len() < all.len());

    let readable = stdout_of(fleetos(&home).args(["events", "--worker", &worker]));
    assert!(!readable.contains('\x1b'), "no color in a pipe: {readable}");

    // Each line is time, badge, the agent kind's mark, worker, detail.
    let india = UtcOffset::from_hms(5, 30, 0).expect("offset");
    for (line, event) in readable.lines().zip(&only) {
        let at = OffsetDateTime::parse(event["at"].as_str().expect("at"), &Rfc3339)
            .expect("rfc3339")
            .to_offset(india);
        let time = format!("{:02}:{:02}:{:02}  ", at.hour(), at.minute(), at.second());
        assert!(line.starts_with(&time), "{line} should start with {time}");
    }
    let mut named = false;
    let all_shown: Vec<(&str, &str)> = readable
        .lines()
        .map(|line| {
            let (badge, rest) = line[10..].split_at(12);
            let rest = rest.trim_start();
            let rest = rest.strip_prefix("✻ ").expect("claude's mark");
            let rest = rest.strip_prefix(&worker).expect("worker name");
            let badge = badge.trim_end();
            let column = match badge {
                "spawned" => "claude-sonnet-5-5 ",
                "task" if !named => "claude-sonnet-5-5 ",
                _ => {
                    named = true;
                    "claude-haiku-5-5-… "
                }
            };
            let detail = rest.trim_start().strip_prefix(column).expect("model column");
            (badge, detail.trim_start())
        })
        .collect();
    // What each worker is given, does and says shows too.
    let tasks: Vec<&str> = all_shown
        .iter()
        .filter(|(b, _)| *b == "task")
        .map(|(_, d)| *d)
        .collect();
    assert!(!tasks.is_empty() && tasks[0] == "one", "{readable}");
    let shown: Vec<(&str, &str)> = all_shown
        .into_iter()
        .filter(|(b, _)| !matches!(*b, "task" | "tool" | "said" | "steer" | "stalled"))
        .collect();
    // With no model asked for, the default tier's model is the one shown.
    let spawned = format!("claude-sonnet-5-5 in {}", cwd.display());
    assert_eq!(
        shown,
        [
            ("spawned", spawned.as_str()),
            ("auto", "echo \"hello there\""),
            ("auto", "src/lib.rs"),
            ("ask", "git push origin main"),
            ("allow", "git push origin main (by human: go on)"),
            ("check ok", "all 3 tests passed"),
            ("done", "All done."),
            ("cancel", "by human"),
            ("cancelled", "Stopped early"),
            ("check failed", "one test broke"),
            ("failed", "check failed: one test broke"),
            (
                "failed",
                format!("worker {worker} exited (code Some(3)): boom went the worker").as_str()
            ),
            ("exited", "code 3: boom went the worker"),
            ("spawned", spawned.as_str()),
        ],
        "{readable}"
    );

    let narrow = stdout_of(
        fleetos(&home)
            .args(["events", "--worker", &worker])
            .env("COLUMNS", "40"),
    );
    assert_eq!(narrow.lines().count(), only.len());
    assert!(narrow.lines().all(|l| l.chars().count() <= 40), "{narrow}");
    assert!(narrow.lines().any(|l| l.ends_with('…')), "{narrow}");

    for name in [&worker, &other] {
        call("kill", json!({ "as": "human", "worker": name }));
    }
    common::stop_daemon(&home);
    let deadline = Instant::now() + Duration::from_secs(10);
    while rt.block_on(client.call("ping", json!(null))).is_ok() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}
