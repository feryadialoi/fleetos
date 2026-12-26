//! Whole nights (specs/night-shift.md) as the owner has them: `fleetos night start`, a real
//! fleetosd that runs the engine and its jailed agents, `night report` and `night accept`. The
//! agents are a shell script that speaks claude's protocol: it does an item, or checks one, by
//! what its prompt says.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::{Client, Paths};
use fleetos_night::{Entry, Event, Places, Role, Stage, State, journal};
use serde_json::{Value, json};

use common::DaemonGuard;

const FLEETOS: &str = env!("CARGO_BIN_EXE_fleetos");

/// An item `takes N s`. One that has `shared line` in it adds a line to a file others add to as well,
/// one that has `limited` first runs into a usage limit that resets within two minutes.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
spent=0
end() { spent=$((spent + 1)); say '{"type":"result","subtype":"success","is_error":'"$1"',"result":"'"$2"'","total_cost_usd":'"$spent"',"usage":{"input_tokens":10,"output_tokens":5}}'; }
work() {
  n=$(printf '%s' "$prompt" | sed -n 's/.*on branch item-\([0-9]*\).*/\1/p')
  case $prompt in *limited*) if [ ! -e .git/limited ]; then
    touch .git/limited
    end true "You've hit your 5-hour limit · resets $(date -d '+1 minute' +%-I:%M%P) (UTC) · out of usage credits"
    return
  fi ;; esac
  case $prompt in *"conflicts with it"*)
    git pull --quiet --no-rebase origin line >&2 || { sed -i '/^[<=>]\{7\}/d' shared.txt; git add shared.txt; git commit --quiet -m "Item $n: merge the line"; }
    end false "merged"
    return ;;
  esac
  sleep "$(printf '%s' "$prompt" | sed -n 's/.*takes \([0-9]*\) s.*/\1/p')"
  echo "fn item_$n() {}" > "items/item_$n.rs"
  case $prompt in *"shared line"*) grep -q "item $n" shared.txt || echo "item $n" >> shared.txt ;; esac
  git add . && git commit --quiet -m "Item $n" >&2
  end false "did item $n"
}
check() {
  n=$(printf '%s' "$prompt" | sed -n 's/.*WHAT WAS ASKED (item \([0-9]*\)).*/\1/p')
  sleep 1
  printf '{"verdict":"pass","summary":"it is there","probes":[{"name":"probe_%s","claim":"item %s is there","files":{"probe_%s.sh":"grep -q item_%s items/item_%s.rs || { echo MISSING; exit 1; }\\n"},"command":"sh probe_%s.sh","fails_with":"MISSING"}]}' "$n" "$n" "$n" "$n" "$n" "$n" > verdict.json
  end false "tried it\nVERDICT: pass"
}
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r prompt; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  case $prompt in *"You are the independent checker"*) check ;; *) work ;; esac
done
"#;

/// A test for each file in `items`, told as cargo tells it.
const SUITE: &str = r#"echo "     Running tests/items.rs (target/debug/deps/items-1)"
code=0
for f in items/*.rs; do
  if grep -q '^fn ' "$f"; then echo "test $(basename "$f" .rs) ... ok"; else echo "test $(basename "$f" .rs) ... FAILED"; code=101; fi
done
exit $code
"#;

/// A machine of one owner: a home directory, a repository with a remote, and a FLEETOS_HOME. Not
/// under `/tmp`, which every jail empties.
struct World {
    at: PathBuf,
    rt: tokio::runtime::Runtime,
    // Dropped in this order: the engine and the daemon, then the files under them.
    _engine: EngineGuard,
    _daemon: DaemonGuard,
    _dir: tempfile::TempDir,
}

/// Ends the night of a test that failed.
struct EngineGuard(PathBuf);

impl Drop for EngineGuard {
    fn drop(&mut self) {
        for night in std::fs::read_dir(self.0.join("night")).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(night.path().join("running"));
        }
        if let Some(pid) = engine(&self.0) {
            kill("-KILL", &pid);
        }
    }
}

/// The pid of the engine that the daemon of `home` started last, while it is up.
fn engine(home: &Path) -> Option<String> {
    let log = std::fs::read_to_string(home.join("fleetosd.log")).ok()?;
    let pid = log.lines().rev().find(|l| l.contains("started the engine of night"))?.rsplit(' ').next()?.to_owned();
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let ours = format!("FLEETOS_HOME={}", home.display());
    env.split(|b| *b == 0).any(|v| v == ours.as_bytes()).then_some(pid)
}

fn kill(signal: &str, pid: &str) {
    let _ = Command::new("kill").args([signal, pid]).status();
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=o", "-c", "user.email=o@o", "-c", "commit.gpgsign=false"]).args(args).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn until<T>(what: &str, secs: u64, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(t) = found() {
            return t;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl World {
    /// `None` where no jail can be made: inside another one, or without user namespaces.
    fn new() -> Option<World> {
        let jailed = Command::new(FLEETOS)
            .args(["jail", "--spec", "{\"write\":[],\"keep\":[],\"hide\":[]}", "--", "true"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !jailed {
            eprintln!("SKIPPED: this test needs a jail, and none can be made here");
            return None;
        }
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
        let at = dir.path().canonicalize().expect("real");
        for d in ["h", "u/.claude", "bin", "repo/items"] {
            std::fs::create_dir_all(at.join(d)).expect("dir");
        }
        std::fs::write(at.join("u/.claude.json"), "{}").expect("claude.json");
        common::write_script(&at.join("bin/claude"), CLAUDE);
        let config = format!(
            "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n[night]\nsuite = \"sh suite.sh\"\nformat = \"cargo\"\n[programs]\nclaude = \"{}\"\n",
            at.join("bin/claude").display()
        );
        std::fs::write(at.join("h/config.toml"), config).expect("config");
        let repo = at.join("repo");
        std::fs::write(repo.join("suite.sh"), SUITE).expect("suite");
        std::fs::write(repo.join("items/base.rs"), "fn base() {}\n").expect("item");
        std::fs::write(repo.join("shared.txt"), "first\n").expect("shared");
        git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "--quiet", "-m", "start"]);
        git(&at, &["clone", "--quiet", "--bare", "repo", "remote.git"]);
        git(&repo, &["remote", "add", "origin", &at.join("remote.git").display().to_string()]);
        Some(World {
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            _engine: EngineGuard(at.join("h")),
            _daemon: DaemonGuard::new(&at.join("h")),
            at,
            _dir: dir,
        })
    }

    fn home(&self) -> PathBuf {
        self.at.join("h")
    }

    fn repo(&self) -> PathBuf {
        self.at.join("repo")
    }

    /// `fleetos night <args>` as the owner runs it.
    fn try_night(&self, args: &[&str]) -> Result<String, String> {
        let mut c = Command::new(FLEETOS);
        c.arg("night").args(args).current_dir(&self.at).env("HOME", self.at.join("u")).env("TZ", "UTC");
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().into_owned();
            if k.starts_with("FLEETOS_") || k.starts_with("CLAUDE") {
                c.env_remove(k);
            }
        }
        let out = c.env("FLEETOS_HOME", self.home()).output().expect("fleetos");
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        if out.status.success() { Ok(text(&out.stdout)) } else { Err(text(&out.stderr)) }
    }

    fn night(&self, args: &[&str]) -> String {
        self.try_night(args).unwrap_or_else(|e| panic!("fleetos night {args:?}: {e}\n{}", self.logs()))
    }

    fn start(&self, backlog: &str, more: &[&str]) -> Places {
        std::fs::write(self.at.join("backlog.md"), backlog).expect("backlog");
        let mut args = vec!["start", "backlog.md", "--repo", "repo", "--max-cost", "500"];
        args.extend(more);
        self.night(&args);
        let id = std::fs::read_dir(self.home().join("night")).expect("nights").next().expect("a night").expect("entry");
        Places::new(&self.home(), id.file_name().to_str().expect("id"))
    }

    fn entries(&self, night: &Places) -> Vec<Entry> {
        journal::read(&night.journal()).expect("journal")
    }

    fn logs(&self) -> String {
        let mut out = std::fs::read_to_string(self.home().join("fleetosd.log")).unwrap_or_default();
        for night in std::fs::read_dir(self.home().join("night")).into_iter().flatten().flatten() {
            for f in ["engine.log", "trouble", "vault/journal.jsonl"] {
                out.push_str(&format!("--- {f}\n{}", std::fs::read_to_string(night.path().join(f)).unwrap_or_default()));
            }
        }
        out
    }

    /// Wait for the night to end, and for its engine to have put things away.
    fn ended(&self, night: &Places, secs: u64) -> State {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while night.root.join("running").exists() || engine(&self.home()).is_some() {
            assert!(Instant::now() < deadline, "the night did not end\n{}", self.logs());
            std::thread::sleep(Duration::from_millis(200));
        }
        let s = State::fold(&self.entries(night));
        assert!(s.closed.is_some(), "{}", self.logs());
        s
    }

    /// Every item landed, once, and the line has each merge once.
    fn all_landed_once(&self, night: &Places, s: &State) {
        let entries = self.entries(night);
        for (id, i) in &s.items {
            assert_eq!(i.stage, Stage::Landed, "item {id}\n{}", self.logs());
            let times: usize = entries
                .iter()
                .map(|e| match &e.event {
                    Event::Landed { item, .. } => usize::from(item == id),
                    Event::LandedTogether { changes, .. } => changes.iter().filter(|c| c.item == *id).count(),
                    _ => 0,
                })
                .sum();
            assert_eq!(times, 1, "item {id} landed {times} times");
        }
        let log = git(&self.repo(), &["log", "--first-parent", "--format=%s", &format!("main..night/{}", s.plan.as_ref().expect("plan").id)]);
        assert_eq!(log.lines().count(), s.items.len(), "{log}");
        for id in s.items.keys() {
            assert_eq!(log.matches(&format!(": item {id}, ")).count(), 1, "item {id} in\n{log}");
        }
    }

    /// No agent of the night is left: neither one fleetosd knows of, nor a process.
    fn nobody_left(&self) {
        let paths = Paths::new(self.home());
        let status = self.rt.block_on(Client::new(paths).call("status", json!({}))).expect("status");
        let live: Vec<&Value> = status.as_array().expect("workers").iter().filter(|w| w["state"] != "exited").collect();
        assert!(live.is_empty(), "{live:?}");
        let home = format!("FLEETOS_HOME={}", self.home().display());
        for p in std::fs::read_dir("/proc").expect("proc").flatten() {
            let env = std::fs::read(p.path().join("environ")).unwrap_or_default();
            let has = |what: &str| env.split(|b| *b == 0).any(|v| v.starts_with(what.as_bytes()));
            assert!(!(has(&home) && has("FLEETOS_WORKER=")), "{:?} is still there", p.path());
        }
    }

    fn none_broken(&self, night: &Places) {
        let broken = |e: &Entry| matches!(&e.event, Event::TurnEnded { outcome, .. } if outcome.starts_with("broken"));
        let broken: Vec<_> = self.entries(night).into_iter().filter(broken).collect();
        assert!(broken.is_empty(), "{broken:?}");
    }

    /// Wait until `n` turns of `role` are under way.
    fn under_way(&self, night: &Places, role: Role, n: usize) {
        until(&format!("{n} turns of a {role:?}"), 90, || {
            let s = State::fold(&self.entries(night));
            (s.items.values().filter(|i| i.turn.as_ref().is_some_and(|t| t.0 == role)).count() >= n).then_some(())
        });
    }
}

fn backlog(n: u32, secs: u32) -> String {
    (1..=n).map(|i| format!("- Add item {i}, which takes {secs} s\n")).collect()
}

// spec: night-shift.AC-003
// spec: night-shift.AC-020
// spec: night-shift.AC-021
#[test]
fn a_night_lands_its_items_with_proof_and_main_moves_only_when_accepted() {
    let Some(w) = World::new() else { return };
    let main = git(&w.repo(), &["rev-parse", "main"]);
    let night = w.start(
        "- Add the first, which takes 1 s\n- Add a second, which takes 2 s\n- Add a third, which takes 1 s, after: 1\n- Add a shared line, which takes 1 s\n- Add another shared line, which takes 1 s\n",
        &[],
    );
    let s = w.ended(&night, 180);
    w.all_landed_once(&night, &s);
    w.nobody_left();
    let m: Value = serde_json::from_str(&w.night(&["report", "--json"])).expect("json");
    assert_eq!((m["finished"].clone(), m["green"].clone()), (json!(true), json!(true)), "{m:#}");
    assert_eq!(m["set_aside"], json!([]));
    assert_eq!(m["shipped"].as_array().map(Vec::len), Some(5), "{m:#}");
    for (id, i) in &s.items {
        let of = &i.probes[0];
        assert_eq!((of.name.as_str(), of.before, of.after), (format!("probe_{id}").as_str(), Some(false), true));
        let run = i.run.as_ref().expect("a run");
        assert!(run.green && run.passed >= 2, "{run:?}");
        assert!(i.usage.output_tokens > 0, "its usage reached the journal");
    }
    // One of the two that share a file had to merge the other's line first.
    assert!(s.items[&4].sent_back.len() + s.items[&5].sent_back.len() >= 1);
    let text = w.night(&["report"]);
    for id in 1..=5 {
        assert!(text.contains(&format!("item {id} is there")), "{text}");
    }
    assert_eq!(git(&w.repo(), &["rev-parse", "main"]), main, "not before the owner's yes");
    w.night(&["accept"]);
    assert_eq!(git(&w.repo(), &["rev-parse", "main"]), s.tip);
    let shared = std::fs::read_to_string(w.repo().join("shared.txt")).expect("shared");
    assert!(shared.contains("item 4") && shared.contains("item 5"), "{shared}");
    assert_eq!(git(&w.repo(), &["status", "--porcelain"]), "");
    let remote = git(&w.at.join("remote.git"), &["for-each-ref", "--format=%(refname) %(objectname)"]);
    assert_eq!(remote, format!("refs/heads/main {main}"), "nothing was pushed");
}

// spec: night-shift.AC-022
#[test]
fn an_engine_killed_at_work_goes_on_where_it_was() {
    let Some(w) = World::new() else { return };
    let night = w.start(&backlog(6, 4), &["--checkers", "2"]);
    let killed = |role, n| {
        w.under_way(&night, role, n);
        let pid = until("an engine", 60, || engine(&w.home()));
        kill("-KILL", &pid);
        until("its end", 10, || engine(&w.home()).is_none().then_some(()));
    };
    killed(Role::Worker, 3);
    killed(Role::Checker, 1);
    let s = w.ended(&night, 240);
    w.all_landed_once(&night, &s);
    assert_eq!(s.restarts, 2);
    // The turns under way were waited for, not begun again: each item has one, ended once.
    let ends = w.entries(&night).iter().filter(|e| matches!(e.event, Event::TurnEnded { role: Role::Worker, .. })).count();
    assert_eq!(ends, 6, "{}", w.logs());
    assert!(s.items.values().all(|i| i.attempt == 0));
    w.nobody_left();
}

// spec: night-shift.AC-022
#[test]
fn a_restart_of_fleetosd_at_work_costs_no_item() {
    let Some(w) = World::new() else { return };
    let night = w.start(&backlog(6, 4), &["--checkers", "2"]);
    let pid = || std::fs::read_to_string(w.home().join("fleetosd.lock")).expect("lock").trim().to_owned();
    // Stopped, then killed together with the engine, as when the machine goes down.
    for (signal, role) in [("-TERM", Role::Worker), ("-KILL", Role::Checker)] {
        w.under_way(&night, role, 1);
        let old = pid();
        if signal == "-KILL" {
            kill(signal, &until("an engine", 60, || engine(&w.home())));
        }
        kill(signal, &old);
        until("the daemon's end", 20, || (!Path::new(&format!("/proc/{old}")).exists()).then_some(()));
        w.night(&["resume"]);
        assert_ne!(pid(), old);
    }
    let s = w.ended(&night, 240);
    w.all_landed_once(&night, &s);
    assert!(s.items.values().all(|i| i.attempt == 0));
    w.none_broken(&night);
    w.nobody_left();
}

/// Ten items that conflict, for one worker at a time: with nothing left to begin, the agents of
/// items handed in are kept, more of them than the night has places for.
#[test]
fn kept_agents_make_room_for_items_that_come_back() {
    let Some(w) = World::new() else { return };
    let items: String = (1..=10).map(|i| format!("- Add shared line {i}, which takes 0 s\n")).collect();
    let night = w.start(&items, &["--workers", "1", "--checkers", "1"]);
    let s = w.ended(&night, 300);
    w.all_landed_once(&night, &s);
    w.none_broken(&night);
    w.nobody_left();
}

// spec: night-shift.AC-023
#[test]
fn a_usage_limit_pauses_the_night_and_costs_no_try() {
    let Some(w) = World::new() else { return };
    let night = w.start("- Add a limited thing, which takes 1 s\n", &[]);
    let s = w.ended(&night, 300);
    w.all_landed_once(&night, &s);
    let i = &s.items[&1];
    assert_eq!((i.attempt, i.sent_back.len()), (0, 0));
    let all = w.entries(&night);
    let paused = all.iter().find_map(|e| match &e.event {
        Event::Paused { until, why } => Some((e.at, *until, why.clone())),
        _ => None,
    });
    let (at, until, why) = paused.expect("a pause");
    assert!(why.contains("hit your 5-hour limit"), "{why}");
    assert!((0..=121).contains(&(until - at / 1000)), "it goes on when the limit resets");
    let turns: Vec<i64> = all.iter().filter(|e| matches!(e.event, Event::Turn { role: Role::Worker, .. })).map(|e| e.at / 1000).collect();
    assert!(turns.len() == 2 && turns[1] >= until, "{turns:?}, and it reset at {until}");
}
