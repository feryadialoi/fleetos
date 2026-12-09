//! Schedules (DESIGN.md section 16.20): a run spawns a worker named after the schedule and
//! ends it with the task, an agent's schedule waits for the human, and the due times passed
//! while the daemon was down are recorded as missed with one late run in their place.
//! A real daemon and a shell script that speaks pi's protocol, no mocks.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};
use time::OffsetDateTime;

use common::DaemonGuard;

/// A pi worker whose every turn ends at once.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"claude-haiku-5-5","provider":"opencode-go"}}}'
while read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"checked"}],"usage":{"input":10,"output":2}}}'
      say '{"type":"agent_settled","aborted":false}' ;;
  esac
done
"#;

struct Daemon {
    _dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    guard: Option<DaemonGuard>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.guard.take();
    }
}

impl Daemon {
    fn start() -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let worker = dir.path().join("worker.sh");
        common::write_script(&worker, WORKER);
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[tiers.pi]\nfast = {{ model = \"haiku\" }}\n[programs]\npi = \"{}\"\n",
                worker.display()
            ),
        )
        .expect("write config");
        let d = Daemon {
            guard: Some(DaemonGuard::new(&home)),
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            _dir: dir,
            home,
            cwd,
        };
        d.run();
        d
    }

    fn run(&self) {
        let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
        self.rt
            .block_on(fleetos_daemon::ensure_running(&Paths::new(&self.home), exe))
            .expect("start daemon");
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.rt
            .block_on(self.client.call(method, params))
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn refused(&self, params: Value) -> String {
        match self.rt.block_on(self.client.call("schedule", params)) {
            Err(ClientError::Rpc(e)) => e.message,
            other => panic!("schedule was not refused: {other:?}"),
        }
    }

    fn add(&self, caller: &str, name: &str, cron: &str) -> Value {
        self.call(
            "schedule",
            json!({ "as": caller, "op": "add", "name": name, "cron": cron, "kind": "pi",
                    "tier": "fast", "cwd": self.cwd, "prompt": "check the build",
                    "why": "so a broken build is seen before morning", "check": "true" }),
        )
    }

    fn list(&self) -> Vec<Value> {
        let v = self.call(
            "schedule",
            json!({ "as": "human", "op": "list", "runs": 200 }),
        );
        v.as_array().cloned().unwrap_or_default()
    }

    fn workers(&self) -> Vec<Value> {
        let v = self.call("status", json!({ "as": "human" }));
        v.as_array().cloned().unwrap_or_default()
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_run_spawns_a_worker_for_the_task_and_ends_it_with_the_task() {
    let d = Daemon::start();
    let added = d.add("human", "Nightly Build Check", "0 2 * * 1-5");
    assert_eq!(added["name"], "nightly-build-check");
    assert_eq!(added["state"], "on");
    assert_eq!(added["what"]["model"], "haiku");
    assert_eq!(added["how"]["worker_name"], "pi.nightly-build-check");
    assert_eq!(added["when"]["words"], "at 02:00 on Mon-Fri");
    assert_eq!(added["when"]["next"].as_array().map(Vec::len), Some(3));
    assert_eq!(added["why"], "so a broken build is seen before morning");
    assert_eq!(added["by"], "human");

    let run = d.call(
        "schedule",
        json!({ "as": "human", "op": "run", "name": "nightly-build-check" }),
    );
    assert_eq!(run["run"]["outcome"], "running", "{run}");
    assert_eq!(run["run"]["worker"], "pi.nightly-build-check");
    let task = run["run"]["task"].as_str().expect("a task").to_owned();

    wait_for("the run ending done", || {
        d.list()[0]["runs"][0]["outcome"] == "done"
    });
    // The run says what its task did (DESIGN.md section 16.29).
    let listed = d.list()[0]["runs"][0].clone();
    assert_eq!(listed["task"], task.as_str(), "{listed}");
    assert_eq!(listed["result"], "checked", "{listed}");
    assert_eq!(listed["check"]["passed"], true, "{listed}");
    assert_eq!(listed["tokens"], 12, "{listed}");
    assert_eq!(listed["tools"], 0, "{listed}");
    assert!(listed["took_s"].is_i64(), "{listed}");
    let text = std::process::Command::new(env!("CARGO_BIN_EXE_fleetos"))
        .arg("schedules")
        .env("FLEETOS_HOME", &d.home)
        .output()
        .expect("fleetos schedules");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("│ checked"), "{text}");
    assert!(text.contains("check passed") && text.contains("12 tokens"), "{text}");
    assert!(text.contains(&format!("fleetos result {task}")), "{text}");
    wait_for("the worker ending with its run", || {
        !d.workers()
            .iter()
            .any(|w| w["name"] == "pi.nightly-build-check" && w["state"] != "exited")
    });
    let events = d.call(
        "events",
        json!({ "kinds": ["scheduled"], "worker": "pi.nightly-build-check" }),
    );
    let scheduled = events["events"]
        .as_array()
        .and_then(|e| e.first().cloned())
        .expect("a scheduled event");
    assert_eq!(scheduled["task"], task);
    assert_eq!(
        scheduled["data"]["why"],
        "so a broken build is seen before morning"
    );
}

#[test]
fn an_agents_schedule_waits_for_the_human() {
    let d = Daemon::start();
    let agent = d.call(
        "spawn",
        json!({ "as": "human", "kind": "pi", "cwd": d.cwd }),
    )["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    let proposed = d.add(&agent, "tidy logs", "@daily");
    assert_eq!(proposed["state"], "proposed");
    assert_eq!(proposed["by"], agent);
    assert_eq!(
        proposed["when"]["next"],
        json!([]),
        "a proposal is never due"
    );

    let refused = d.refused(json!({ "as": agent, "op": "approve", "name": "tidy-logs" }));
    assert!(refused.contains("only the human"), "{refused}");
    let on = d.call(
        "schedule",
        json!({ "as": "human", "op": "approve", "name": "tidy-logs" }),
    );
    assert_eq!(on["state"], "on");
    assert!(on["approved_at"].is_string());

    let no_why = d.refused(
        json!({ "as": "human", "op": "add", "name": "x", "cron": "@daily",
        "kind": "pi", "tier": "fast", "cwd": d.cwd, "prompt": "p" }),
    );
    assert!(no_why.contains("why is required"), "{no_why}");
}

#[test]
fn due_times_passed_while_down_are_missed_and_the_latest_runs_late() {
    let d = Daemon::start();
    // Due every hour at a minute 5 minutes ago, so the latest due time is 5 to 65 minutes old.
    let minute = (OffsetDateTime::now_utc().minute() + 55) % 60;
    d.add("human", "hourly check", &format!("{minute} * * * *"));
    common::stop_daemon(&d.home);
    wait_for("the daemon stopping", || {
        d.rt.block_on(d.client.call("ping", json!(null))).is_err()
    });
    // As if the daemon had been down for three and a half hours.
    {
        let store = fleetos_store::Store::open(&Paths::new(&d.home).db()).expect("store");
        let ago = OffsetDateTime::now_utc() - time::Duration::minutes(210);
        store
            .set_handled_until("hourly-check", ago)
            .expect("move back");
    }
    d.run();

    wait_for("the late run ending", || {
        d.list()[0]["runs"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r["outcome"] == "done"))
    });
    let runs = d.list()[0]["runs"].as_array().cloned().unwrap_or_default();
    let missed: Vec<&Value> = runs.iter().filter(|r| r["outcome"] == "missed").collect();
    let ran: Vec<&Value> = runs.iter().filter(|r| r["outcome"] == "done").collect();
    assert!((2..=3).contains(&missed.len()), "{runs:?}");
    assert_eq!(ran.len(), 1, "{runs:?}");
    assert!(
        missed.iter().all(|r| r["note"]
            .as_str()
            .is_some_and(|n| n.contains("was not running"))),
        "{runs:?}"
    );
    let late = ran[0]["note"].as_str().unwrap_or("");
    assert!(late.contains("min late"), "{runs:?}");
}

/// A schedule said in words is kept as the cron it stands for, and a wrong one says how to say
/// it (DESIGN.md section 16.28).
#[test]
fn a_schedule_said_in_words_is_kept_as_cron() {
    let d = Daemon::start();
    let added = d.add("human", "weekday standup", "every weekday at 9am");
    assert_eq!(added["when"]["cron"], "0 9 * * 1-5", "{added}");
    let listed = d.list();
    let s = listed
        .iter()
        .find(|s| s["name"] == "weekday-standup")
        .expect("listed");
    assert_eq!(s["when"]["cron"], "0 9 * * 1-5");
    assert_eq!(s["when"]["words"], "at 09:00 on Mon-Fri");
    let refused = d.refused(
        json!({ "as": "human", "op": "add", "name": "y", "cron": "weekends",
        "kind": "pi", "tier": "fast", "cwd": d.cwd, "prompt": "p", "why": "w" }),
    );
    assert!(refused.contains("no time of day") && refused.contains("weekdays 09:00"), "{refused}");
}
