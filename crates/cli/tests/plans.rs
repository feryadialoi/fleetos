//! Plans (specs/plans.md): an agent proposes steps, the person starts them, and what they do ends
//! up on one branch. A real daemon, real git, and a shell script that speaks pi's protocol.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use serde_json::{Value, json};

use common::DaemonGuard;

/// A pi worker. Asked for a plan it says `DIR/plan1`, asked again `DIR/plan2`. A step whose work
/// says `DO:name` runs `DIR/name.sh` in the folder the worker is in; what that prints last is its
/// report. A conflict is settled by `DIR/settle.sh`.
const WORKER: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
end() {
  say "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"$1\"}],\"usage\":{\"input\":10,\"output\":2}}}"
  say '{"type":"agent_settled","aborted":false}'
}
read -r state
say '{"type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","model":{"id":"m","provider":"p"}}}'
while read -r line; do
  case "$line" in
    *'"type":"prompt"'*) ;;
    *'"type":"abort"'*) say '{"type":"agent_settled","aborted":true}'; continue ;;
    *) continue ;;
  esac
  printf '%s\n' "$line" >> "DIR/prompts"
  case "$line" in
    *'Make a plan for this goal'*) end "$(cat DIR/plan1)"; continue ;;
    *'This plan cannot be used'*) end "$(cat DIR/plan2)"; continue ;;
    *'git merge fleetos/'*) end "$(sh DIR/settle.sh 2>&1 | tail -1)"; continue ;;
    *'DO:'*) name=$(printf '%s' "$line" | sed 's/.*DO:\([a-z]*\).*/\1/') ;;
  esac
  end "$(sh "DIR/$name.sh" 2>&1 | tail -1)"
done
"#;

struct Fleet {
    dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    rt: tokio::runtime::Runtime,
    client: Client,
    guard: Option<DaemonGuard>,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.guard.take();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(at).args(args).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A step as the planning agent gives it: `name` is also its script.
fn step(id: &str, name: &str, after: &[&str]) -> Value {
    json!({ "id": id, "title": format!("Do {name}"), "prompt": format!("DO:{name}"), "after": after })
}

impl Fleet {
    fn new() -> Fleet {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("h");
        let repo = dir.path().join("shop");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&repo).expect("repo");
        let worker = dir.path().join("worker.sh");
        common::write_script(&worker, &WORKER.replace("DIR", &dir.path().display().to_string()));
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[notify]\ncommand = [\"true\"]\n[programs]\npi = \"{}\"\n",
                worker.display()
            ),
        )
        .expect("config");
        let f = Fleet {
            guard: Some(DaemonGuard::new(&home)),
            client: Client::new(Paths::new(&home)),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            dir,
            home,
            repo,
        };
        f.run();
        f
    }

    /// With a git repository that has one commit, with `a.txt`.
    fn with_git() -> Fleet {
        let f = Fleet::new();
        git(&f.repo, &["init", "-q", "-b", "main"]);
        git(&f.repo, &["config", "user.name", "Test"]);
        git(&f.repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(f.repo.join("a.txt"), "one\n").expect("write");
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-q", "-m", "first"]);
        f
    }

    fn run(&self) {
        let exe = Path::new(env!("CARGO_BIN_EXE_fleetos"));
        self.rt
            .block_on(fleetos_daemon::ensure_running(&Paths::new(&self.home), exe))
            .expect("start daemon");
    }

    fn script(&self, name: &str, body: &str) {
        std::fs::write(self.dir.path().join(format!("{name}.sh")), body).expect("script");
    }

    /// What the planning agent answers, the first (1) or second (2) time, as text inside JSON.
    fn answer(&self, n: u8, steps: &[Value]) {
        let text = json!({ "name": "new shop", "steps": steps }).to_string();
        let inside = Value::String(text).to_string();
        std::fs::write(self.dir.path().join(format!("plan{n}")), inside.trim_matches('"')).expect("answer");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn try_call(&self, params: Value) -> Result<Value, String> {
        self.rt.block_on(self.client.call("plan", params)).map_err(|e| e.to_string())
    }

    fn op(&self, op: &str, more: Value) -> Value {
        let mut params = json!({ "as": "human", "op": op });
        for (k, v) in more.as_object().into_iter().flatten() {
            params[k] = v.clone();
        }
        self.try_call(params).unwrap_or_else(|e| panic!("plan {op}: {e}"))
    }

    fn add(&self) -> Value {
        self.op("add", json!({ "goal": "a new shop", "cwd": self.repo, "kind": "pi" }))
    }

    fn plan(&self) -> Value {
        self.op("list", json!({}))[0].clone()
    }

    fn until(&self, state: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let p = self.plan();
            if p["state"] == json!(state) {
                return p;
            }
            assert!(Instant::now() < deadline, "the plan is not {state}: {p:#}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A plan of these steps, started.
    fn started(&self, steps: &[Value]) -> Value {
        self.answer(1, steps);
        let id = self.add()["id"].clone();
        self.until("ready");
        self.op("start", json!({ "plan": id }));
        id
    }

    fn workers(&self) -> usize {
        let v = self
            .rt
            .block_on(self.client.call("status", json!({ "as": "human" })))
            .expect("status");
        v.as_array().map_or(0, |w| w.iter().filter(|w| w["state"] != json!("exited")).count())
    }
}

fn states(plan: &Value) -> Vec<String> {
    plan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| s["state"].as_str().unwrap_or("").to_owned())
        .collect()
}

// spec: plans.AC-001
// spec: plans.AC-004
// spec: plans.AC-005
#[test]
fn a_goal_becomes_steps_the_person_can_change_before_anything_starts() {
    let f = Fleet::with_git();
    f.answer(1, &[step("1", "one", &[]), step("2", "two", &["1"])]);
    let id = f.add()["id"].clone();
    let p = f.until("ready");
    assert_eq!(p["name"], "new-shop");
    assert_eq!(p["steps"][1]["after"], json!(["1"]));
    assert_eq!(states(&p), ["waiting", "waiting"]);
    wait_for("the planning agent ending", || f.workers() == 0);
    assert_eq!(git(&f.repo, &["worktree", "list"]).lines().count(), 1, "its copy is gone");
    assert_eq!(git(&f.repo, &["branch", "--format=%(refname:short)"]), "main");
    assert_eq!(git(&f.repo, &["status", "--porcelain"]), "", "the folder is as it was");

    let round = [step("1", "one", &["2"]), step("2", "two", &["1"])];
    let refused = f.try_call(json!({ "as": "human", "op": "change", "plan": id, "steps": round }));
    assert!(refused.as_ref().is_err_and(|e| e.contains("wait for each other")), "{refused:?}");
    assert_eq!(f.plan()["steps"][0]["after"], json!([]), "it stayed as it was");
    let changed = f.op("change", json!({ "plan": id, "steps": [step("1", "other", &[])] }));
    assert_eq!(changed["steps"][0]["title"], "Do other");

    let agent = f.try_call(json!({ "as": "pi.someone", "op": "start", "plan": id }));
    assert!(agent.as_ref().is_err_and(|e| e.contains("only the human")), "{agent:?}");
    assert_eq!(f.plan()["state"], "ready");
}

// spec: plans.AC-003
#[test]
fn steps_that_cannot_work_are_asked_for_once_more_and_then_the_plan_has_failed() {
    let f = Fleet::with_git();
    let round = [step("1", "one", &["2"]), step("2", "two", &["1"])];
    f.answer(1, &round);
    f.answer(2, &round);
    f.add();
    let p = f.until("failed");
    assert!(p["note"].as_str().is_some_and(|n| n.contains("wait for each other")), "{p:#}");
    assert_eq!(f.read("prompts").lines().count(), 2);
    // Trying again plans anew.
    f.answer(1, &[step("1", "one", &[])]);
    f.op("revise", json!({ "plan": p["id"] }));
    f.until("ready");
}

// spec: plans.AC-006
// spec: plans.AC-007
#[test]
fn steps_that_can_run_at_the_same_time_do_and_end_up_on_one_branch() {
    let f = Fleet::with_git();
    std::fs::write(f.repo.join("mine.txt"), "not committed\n").expect("write");
    let log = f.dir.path().join("log").display().to_string();
    f.script("first", &format!("echo first >> {log}\necho 1 > first.txt\ngit add . && git commit -qm first\necho made first.txt"));
    // Each waits for the other to have started.
    for (me, other) in [("left", "right"), ("right", "left")] {
        f.script(me, &format!(
            "echo {me} >> {log}\ntest -f first.txt || {{ echo 'NOT DONE: first.txt is missing'; exit; }}\n\
             n=0; until grep -q {other} {log}; do n=$((n+1)); [ $n -gt 100 ] && {{ echo 'NOT DONE: alone'; exit; }}; sleep 0.1; done\n\
             echo {me} > {me}.txt\necho made {me}.txt"));
    }
    f.started(&[step("a", "first", &[]), step("b", "left", &["a"]), step("c", "right", &["a"])]);
    let p = f.until("done");
    assert_eq!(states(&p), ["done", "done", "done"], "{p:#}");
    assert_eq!(f.read("log").lines().next(), Some("first"));
    assert_eq!(p["left_out"], 1);
    let branch = p["branch"].as_str().expect("a branch");
    assert_eq!(branch, "fleetos/plan.new-shop");
    assert_eq!(git(&f.repo, &["ls-tree", "--name-only", branch]), "a.txt\nfirst.txt\nleft.txt\nright.txt");
    // The person's own folder and branch are as they were.
    assert_eq!(git(&f.repo, &["status", "--porcelain"]), "?? mine.txt");
    assert_eq!(git(&f.repo, &["log", "--format=%s", "main"]), "first");
    // The agents and their copies are gone; the plan's own copy is there until it is accepted.
    wait_for("the agents ending", || f.workers() == 0);
    assert_eq!(git(&f.repo, &["worktree", "list"]).lines().count(), 2);
    // A step is told what those before it reported.
    assert!(f.read("prompts").lines().last().is_some_and(|l| l.contains("made first.txt")));

    let changes = |more: Value| {
        let mut q = json!({ "plan": p["id"] });
        for (k, v) in more.as_object().into_iter().flatten() {
            q[k] = v.clone();
        }
        let got = f.op("changes", q);
        got["files"].as_array().into_iter().flatten().map(|x| x["path"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(changes(json!({})), ["first.txt", "left.txt", "right.txt"]);
    assert_eq!(changes(json!({ "step": "b" })), ["left.txt"]);

    let _: Value = f
        .rt
        .block_on(f.client.call("handle", json!({ "as": "human", "plan": p["id"] })))
        .expect("accept");
    wait_for("the plan's copy going", || git(&f.repo, &["worktree", "list"]).lines().count() == 1);
    assert!(!git(&f.repo, &["branch", "--list", branch]).is_empty(), "its branch stays");
}

// spec: plans.AC-008
#[test]
fn a_conflict_is_settled_by_the_agent_of_the_step() {
    let f = Fleet::with_git();
    f.script("left", "echo left > a.txt\necho did left");
    f.script("right", "echo right > a.txt\necho did right");
    f.script("settle", "git merge fleetos/plan.new-shop >/dev/null 2>&1\necho both > a.txt\ngit commit -qam settled\necho settled it");
    f.started(&[step("1", "left", &[]), step("2", "right", &[])]);
    let p = f.until("done");
    assert_eq!(git(&f.repo, &["show", "fleetos/plan.new-shop:a.txt"]), "both", "{p:#}");
    assert_eq!(std::fs::read_to_string(f.repo.join("a.txt")).expect("a.txt"), "one\n");
}

#[test]
fn a_conflict_nobody_settles_is_a_failed_step_and_leaves_the_branch_whole() {
    let f = Fleet::with_git();
    f.script("left", "echo left > a.txt\necho did left");
    f.script("right", "echo right > a.txt\necho did right");
    f.script("settle", "echo I looked at it");
    f.started(&[step("1", "left", &[]), step("2", "right", &[])]);
    let p = f.until("stuck");
    let mut got = states(&p);
    got.sort();
    assert_eq!(got, ["done", "failed"], "{p:#}");
    assert!(["left", "right"].contains(&git(&f.repo, &["show", "fleetos/plan.new-shop:a.txt"]).as_str()));
    // Skipped, the plan is done with what fits.
    let failed = p["steps"].as_array().into_iter().flatten().find(|s| s["state"] == "failed").expect("one")["id"].clone();
    f.op("skip", json!({ "plan": p["id"], "step": failed }));
    f.until("done");
    wait_for("its agent ending", || f.workers() == 0);
}

#[test]
fn a_step_that_changes_nothing_has_no_changes_of_its_own() {
    let f = Fleet::with_git();
    f.script("first", "echo 1 > first.txt; echo ok");
    f.script("look", "echo all is well");
    let id = f.started(&[step("1", "first", &[]), step("2", "look", &["1"])]);
    f.until("done");
    let got = f.op("changes", json!({ "plan": id, "step": "2" }));
    assert_eq!(got["files"], json!([]), "{got}");
    assert!(got["why"].is_string());
}

// spec: plans.AC-011
#[test]
fn a_failed_step_is_tried_again_and_the_plan_goes_on() {
    let f = Fleet::with_git();
    f.script("first", "echo 'NOT DONE: the key is missing'");
    f.script("free", "echo free > free.txt; echo ok");
    f.script("last", "test -f first.txt && echo ok || echo 'NOT DONE: no first.txt'");
    let id = f.started(&[step("1", "first", &[]), step("2", "last", &["1"]), step("3", "free", &[])]);
    let p = f.until("stuck");
    assert_eq!(states(&p), ["failed", "waiting", "done"], "only what waits for it stopped: {p:#}");
    assert!(p["steps"][0]["note"].as_str().is_some_and(|n| n.contains("the key is missing")), "{p:#}");
    f.script("first", "echo 1 > first.txt; echo made it");
    f.op("retry", json!({ "plan": id, "step": "1", "text": "the key is in the drawer" }));
    let p = f.until("done");
    assert_eq!(states(&p), ["done", "done", "done"]);
    assert!(f.read("prompts").contains("the key is in the drawer"));
}

#[test]
fn stop_ends_the_work_and_go_on_carries_on() {
    let f = Fleet::with_git();
    let began = f.dir.path().join("began").display().to_string();
    f.script("first", &format!("echo x >> {began}; sleep 3; echo late"));
    let id = f.started(&[step("1", "first", &[]), step("2", "last", &["1"])]);
    wait_for("the step working", || !f.read("began").is_empty());
    let p = f.op("stop", json!({ "plan": id }));
    assert_eq!((p["state"].as_str(), states(&p)), (Some("stopped"), vec!["stopped".to_owned(), "waiting".to_owned()]));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(f.plan()["state"], "stopped");
    f.script("first", "echo 1 > first.txt; echo ok");
    f.script("last", "echo ok");
    wait_for("going on", || f.try_call(json!({ "as": "human", "op": "go_on", "plan": id })).is_ok());
    let p = f.until("done");
    assert_eq!(states(&p), ["done", "done"], "{p:#}");
}

// spec: plans.AC-013
#[test]
fn a_restart_keeps_what_is_done_and_says_what_was_cut_off() {
    let f = Fleet::with_git();
    let began = f.dir.path().join("began").display().to_string();
    f.script("first", "echo 1 > first.txt; echo ok");
    f.script("second", &format!("echo x >> {began}; sleep 30; echo late"));
    let id = f.started(&[step("1", "first", &[]), step("2", "second", &["1"])]);
    wait_for("the second step working", || !f.read("began").is_empty());
    common::stop_daemon(&f.home);
    wait_for("the daemon ending", || {
        f.rt.block_on(f.client.call("ping", json!(null))).is_err()
    });
    f.run();
    let p = f.until("stuck");
    assert_eq!(states(&p), ["done", "failed"], "{p:#}");
    assert!(p["steps"][1]["note"].as_str().is_some_and(|n| n.contains("restarted")), "{p:#}");
    f.script("second", "test -f first.txt && echo ok || echo 'NOT DONE: no first.txt'");
    wait_for("trying again", || f.try_call(json!({ "as": "human", "op": "retry", "plan": id, "step": "2" })).is_ok());
    f.until("done");
}

#[test]
fn without_git_the_steps_work_in_the_folder_one_after_the_other() {
    let f = Fleet::new();
    let busy = f.dir.path().join("busy").display().to_string();
    for name in ["left", "right"] {
        f.script(name, &format!(
            "mkdir {busy} 2>/dev/null || {{ echo 'NOT DONE: not alone'; exit; }}\nsleep 0.5; echo x > {name}.txt; rmdir {busy}; echo ok"));
    }
    f.started(&[step("1", "left", &[]), step("2", "right", &[])]);
    let p = f.until("done");
    assert_eq!(states(&p), ["done", "done"], "{p:#}");
    assert!(p["branch"].is_null());
    assert!(f.repo.join("left.txt").exists() && f.repo.join("right.txt").exists());
    f.op("remove", json!({ "plan": p["id"] }));
    assert_eq!(f.op("list", json!({})), json!([]));
}
