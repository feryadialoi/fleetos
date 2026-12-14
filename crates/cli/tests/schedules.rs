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
    *'cannot-do'*)
      say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"I looked for the tools.\n\nNOT DONE: the tools it needs are not loaded."}],"usage":{"input":10,"output":2}}}'
      say '{"type":"agent_settled","aborted":false}' ;;
    *'slow-follow-up'*)
      sleep 4
      say '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"followed up"}],"usage":{"input":10,"output":2}}}'
      say '{"type":"agent_settled","aborted":false}' ;;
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

/// A claude worker whose every turn asks to use WebFetch, which no policy allows, and ends once
/// answered. Each answer is kept in `$dir/answers`, and the arguments of each start in
/// `$dir/args`.
const ASKS: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> ARGS
say() { printf '%s\n' "$1"; }
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r prompt; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  say '{"type":"control_request","request_id":"a1","request":{"subtype":"can_use_tool","tool_name":"WebFetch","input":{"url":"https://example.com"}}}'
  read -r answer
  printf '%s\n' "$answer" >> ANSWERS
  say '{"type":"result","subtype":"success","is_error":false,"result":"went on without it"}'
done
"#;

impl Daemon {
    fn start() -> Daemon {
        Daemon::start_with("")
    }

    /// With `extra` added to config.toml, after `[notify]` and the pi worker.
    fn start_with(extra: &str) -> Daemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let worker = dir.path().join("worker.sh");
        common::write_script(&worker, WORKER);
        let asks = dir.path().join("claude.sh");
        common::write_script(
            &asks,
            &ASKS
                .replace("ANSWERS", &dir.path().join("answers").display().to_string())
                .replace("ARGS", &dir.path().join("args").display().to_string()),
        );
        // What the human is told, one JSON line each, instead of a desktop notification.
        let told = dir.path().join("told");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[notify]\ncommand = [\"sh\", \"-c\", \"cat >> {}; echo >> {}\"]\n[tiers.pi]\nfast = {{ model = \"haiku\" }}\n[programs]\npi = \"{}\"\nclaude = \"{}\"\n{extra}",
                told.display(),
                told.display(),
                worker.display(),
                asks.display()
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

    /// What the human was told so far.
    fn told(&self) -> String {
        std::fs::read_to_string(self._dir.path().join("told")).unwrap_or_default()
    }

    /// The arguments of each claude started, one line each.
    fn args(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self._dir.path().join("args")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn answers(&self) -> String {
        std::fs::read_to_string(self._dir.path().join("answers")).unwrap_or_default()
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
    // Ended at once, as before the keep (specs/schedule-keep.md R-002).
    let d = Daemon::start_with("[workers]\nschedule_keep_s = 0\n");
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

/// An agent can propose a schedule that runs a script (DESIGN.md 16.34); it waits for the
/// human as any agent's schedule does.
#[test]
fn an_agents_script_schedule_is_proposed_with_its_script() {
    let d = Daemon::start();
    let agent = d.call(
        "spawn",
        json!({ "as": "human", "kind": "pi", "cwd": d.cwd }),
    )["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    let proposed = d.call(
        "schedule",
        json!({ "as": agent, "op": "add", "name": "count workers", "cron": "@daily",
        "why": "to see the fleet each morning", "cwd": d.cwd,
        "script": "return (await fleetos.status({})).length" }),
    );
    assert_eq!(proposed["state"], "proposed");
    assert_eq!(proposed["by"], agent);
    assert_eq!(
        proposed["what"]["script"],
        "return (await fleetos.status({})).length"
    );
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

/// A schedule can run a command instead of an agent: no worker, no tokens, its summary kept on
/// the run. A failing one tells the human; with on_fail an agent gets the failure to work on
/// (DESIGN.md section 16.30).
#[test]
fn a_command_schedule_runs_no_agent_and_an_agent_only_when_it_fails() {
    let d = Daemon::start();
    let add = |name: &str, run: &str, on_fail: Option<&str>| {
        d.call(
            "schedule",
            json!({ "as": "human", "op": "add", "name": name, "cron": "0 3 * * *",
                    "run": run, "on_fail": on_fail, "kind": on_fail.map(|_| "pi"),
                    "tier": "fast", "cwd": d.cwd, "why": "see the tests break early" }),
        )
    };
    let runs_of = |name: &str| -> Vec<Value> {
        d.list()
            .into_iter()
            .find(|s| s["name"] == name)
            .and_then(|s| s["runs"].as_array().cloned())
            .unwrap_or_default()
    };
    let run_now = |name: &str| {
        d.call("schedule", json!({ "as": "human", "op": "run", "name": name }));
    };
    let ended = |name: &str, outcome: &str| {
        wait_for(&format!("{name} ending {outcome}"), || {
            runs_of(name).first().is_some_and(|r| r["outcome"] == outcome)
        });
        runs_of(name)[0].clone()
    };

    let added = add("passing", "echo 12 passed", None);
    assert_eq!(added["what"]["run"], "echo 12 passed", "{added}");
    assert!(added["how"]["spawns"].as_str().unwrap_or("").starts_with("no agent"), "{added}");
    run_now("passing");
    let r = ended("passing", "done");
    let output = r["output"].as_str().unwrap_or("");
    assert!(output.starts_with("PASS (exit 0)"), "{r}");
    assert!(output.contains("12 passed"), "{r}");
    assert!(r["worker"].is_null() && r["task"].is_null(), "no agent ran: {r}");
    assert!(d.workers().is_empty(), "no worker was spawned");

    add("failing", "echo boom; exit 3", None);
    run_now("failing");
    let r = ended("failing", "failed");
    assert!(r["output"].as_str().unwrap_or("").starts_with("FAIL (exit 3)"), "{r}");
    wait_for("the human being told", || d.told().contains("failing: failed"));

    add("fixing", "echo boom; exit 3", Some("Find out why it broke."));
    run_now("fixing");
    let r = ended("fixing", "failed");
    assert_eq!(r["worker"], "pi.fixing", "{r}");
    assert!(r["note"].as_str().unwrap_or("").contains("pi.fixing looked into it (done)"), "{r}");
    assert_eq!(r["result"], "checked", "the agent ran: {r}");
    assert!(r["output"].as_str().unwrap_or("").contains("FAIL (exit 3)"), "{r}");

    let refused = d.refused(json!({ "as": "human", "op": "add", "name": "z", "cron": "@daily",
        "cwd": d.cwd, "why": "w" }));
    assert!(refused.contains("prompt, run or script"), "{refused}");
}

/// Nobody answers a scheduled run: a request its permissions do not allow is denied at once,
/// the run goes on and ends, and the human is told (DESIGN.md section 16.30).
#[test]
fn a_scheduled_run_never_waits_for_an_answer() {
    let d = Daemon::start();
    let added = d.call(
        "schedule",
        json!({ "as": "human", "op": "add", "name": "fetcher", "cron": "0 3 * * *",
                "kind": "claude", "tier": "fast", "cwd": d.cwd, "prompt": "fetch the page",
                "why": "keep the page fresh" }),
    );
    assert_eq!(added["how"]["permissions"], "worktree", "a run never defaults to ask: {added}");
    d.call("schedule", json!({ "as": "human", "op": "run", "name": "fetcher" }));
    wait_for("the run ending", || {
        d.list()[0]["runs"][0]["outcome"] == "done"
    });
    let r = d.list()[0]["runs"][0].clone();
    assert_eq!(r["blocked"][0]["tool"], "WebFetch", "{r}");
    let answers = d.answers();
    assert!(answers.contains("deny") && answers.contains("Unattended scheduled run"), "{answers}");
    let open = d.call("approvals", json!({ "as": "human" }));
    assert_eq!(open, json!([]), "nothing waits on the human");
    wait_for("the human being told", || d.told().contains("fetcher: blocked"));
}

#[test]
fn a_schedule_can_give_its_runs_every_mcp_server_of_the_users_session() {
    let d = Daemon::start();
    let added = d.call(
        "schedule",
        json!({ "as": "human", "op": "add", "name": "standup", "cron": "0 9 * * 1-5",
                "kind": "claude", "tier": "fast", "cwd": d.cwd, "prompt": "write the update",
                "why": "the daily update" }),
    );
    // spec: worker-tools.AC-006
    assert!(added["how"]["mcp"].as_str().unwrap_or("").starts_with("all of your own"), "{added}");
    let run_once = |n: usize| {
        d.call("schedule", json!({ "as": "human", "op": "run", "name": "standup" }));
        wait_for("the run ending", || {
            let runs = d.list()[0]["runs"].clone();
            runs.as_array().is_some_and(|r| r.len() == n) && runs[0]["outcome"] == "done"
        });
    };
    run_once(1);
    assert!(!d.args()[0].contains("--strict-mcp-config"), "{:?}", d.args());

    // Not for an agent to change: what a run reaches is the human's to say.
    let agent = d.call("spawn", json!({ "as": "human", "kind": "pi", "cwd": d.cwd }))["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    let refused = d.refused(json!({ "as": agent, "op": "mcp", "name": "standup", "mcp": "all" }));
    assert!(refused.contains("only the human"), "{refused}");
    let bad = d.refused(json!({ "as": "human", "op": "mcp", "name": "standup", "mcp": "some" }));
    assert!(bad.contains("all") && bad.contains("config"), "{bad}");

    let set = d.call("schedule", json!({ "as": "human", "op": "mcp", "name": "standup", "mcp": "config" }));
    assert!(set["how"]["mcp"].as_str().unwrap_or("").starts_with("only [workers] mcp"), "{set}");
    run_once(2);
    assert!(d.args()[1].contains("--strict-mcp-config"), "{:?}", d.args());
}

#[test]
fn a_run_whose_agent_could_not_do_it_fails_and_says_so() {
    let d = Daemon::start();
    d.call(
        "schedule",
        json!({ "as": "human", "op": "add", "name": "standup", "cron": "0 9 * * 1-5",
                "kind": "pi", "tier": "fast", "cwd": d.cwd, "prompt": "cannot-do the update",
                "why": "the daily update", "check": "true" }),
    );
    d.call("schedule", json!({ "as": "human", "op": "run", "name": "standup" }));
    wait_for("the run ending", || {
        let o = &d.list()[0]["runs"][0]["outcome"];
        o != "running" && !o.is_null()
    });
    let r = d.list()[0]["runs"][0].clone();
    assert_eq!(r["outcome"], "failed", "not done is no done: {r}");
    assert_eq!(r["task_state"], "failed", "{r}");
    wait_for("the human being told", || d.told().contains("standup: failed"));
}

/// The run's worker as `status` shows it, when it is up.
fn live_worker(d: &Daemon, name: &str) -> Option<Value> {
    d.workers()
        .into_iter()
        .find(|w| w["name"] == name && w["state"] != "exited")
}

// spec: schedule-keep.AC-001
// spec: schedule-keep.AC-002
#[test]
fn a_runs_worker_stays_up_for_the_keep_then_exits() {
    let d = Daemon::start_with("[workers]\nschedule_keep_s = 2\n");
    d.add("human", "Nightly Build Check", "0 2 * * 1-5");
    d.call(
        "schedule",
        json!({ "as": "human", "op": "run", "name": "nightly-build-check" }),
    );
    wait_for("the run ending done", || {
        d.list()[0]["runs"][0]["outcome"] == "done"
    });
    let kept = live_worker(&d, "pi.nightly-build-check").expect("kept after its run");
    assert_eq!(kept["state"], "idle", "{kept}");
    wait_for("the worker exiting after its keep", || {
        live_worker(&d, "pi.nightly-build-check").is_none()
    });
}

// spec: schedule-keep.AC-004
#[test]
fn a_kept_worker_busy_when_its_keep_runs_out_gets_another_keep() {
    let d = Daemon::start_with("[workers]\nschedule_keep_s = 2\n");
    d.add("human", "Nightly Build Check", "0 2 * * 1-5");
    d.call(
        "schedule",
        json!({ "as": "human", "op": "run", "name": "nightly-build-check" }),
    );
    wait_for("the run ending done", || {
        d.list()[0]["runs"][0]["outcome"] == "done"
    });
    let ended = Instant::now();
    // A follow-up that runs 4 s, past the 2 s keep.
    d.call(
        "dispatch",
        json!({ "as": "human", "worker": "pi.nightly-build-check", "prompt": "slow-follow-up" }),
    );
    std::thread::sleep(Duration::from_secs(3).saturating_sub(ended.elapsed()));
    let busy = live_worker(&d, "pi.nightly-build-check").expect("still up while busy");
    assert_eq!(busy["state"], "busy", "{busy}");
    wait_for("the worker exiting after another idle keep", || {
        live_worker(&d, "pi.nightly-build-check").is_none()
    });
}
