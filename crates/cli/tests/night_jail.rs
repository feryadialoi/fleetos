//! Night workers (specs/night-shift.md R-002 to R-005): in their jail, over the limits of
//! everything else, with no say over FleetOS and nobody to ask. Real daemons and a shell script
//! that speaks claude's protocol and runs what the test left in its directory.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetos_daemon::client::ClientError;
use fleetos_daemon::{Client, Paths};
use fleetos_night::Places;
use fleetos_night::jail::{Jail, Seat};
use serde_json::{Value, json};

use common::DaemonGuard;

const FLEETOS: &str = env!("CARGO_BIN_EXE_fleetos");

/// Each turn runs `todo.sh` of the worker's directory, its output in `out` there. A `todo.sh` that
/// has `ASK` in it is instead asked for as a Bash command, and the answer is kept in `answer`.
const CLAUDE: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
printf '%s\n' "$*" >> started
read -r init
say '{"type":"control_response","response":{"subtype":"success","request_id":"fleetos-init"}}'
while read -r prompt; do
  say '{"type":"system","subtype":"init","session_id":"s1","model":"stand-in"}'
  if grep -q ASK todo.sh; then
    say '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push origin main"}}}'
    read -r answer
    printf '%s\n' "$answer" > answer
  else
    sh todo.sh > out 2>&1
  fi
  say '{"type":"result","subtype":"success","is_error":false,"result":"tried"}'
done
"#;

/// A machine of one owner: a home directory with claude's state, a repository, a FLEETOS_HOME
/// with a night in it, and a daemon. Not under `/tmp`, which every jail empties.
struct World {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    _guard: DaemonGuard,
}

impl World {
    fn new(config: &str) -> World {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
        let at = dir.path().canonicalize().expect("real");
        for d in ["h", "u/.claude/projects/other", "u/.ssh", "owner", "bin"] {
            std::fs::create_dir_all(at.join(d)).expect("dir");
        }
        std::fs::write(at.join("u/.claude/settings.json"), "{}").expect("settings");
        std::fs::write(at.join("u/.claude.json"), "{\"a\":1}").expect("claude.json");
        std::fs::write(at.join("u/.claude/projects/other/t.jsonl"), "SECRET").expect("transcript");
        std::fs::write(at.join("u/.ssh/id"), "SECRET").expect("key");
        std::fs::write(at.join("owner/file"), "owner's").expect("file");
        let night = Places::new(&at.join("h"), "n1");
        std::fs::create_dir_all(night.check(1)).expect("vault");
        std::fs::create_dir_all(night.mirror()).expect("mirror");
        std::fs::write(night.journal(), "SECRET").expect("journal");
        std::fs::write(night.mirror().join("HEAD"), "ref").expect("mirror");
        common::write_script(&at.join("bin/claude"), CLAUDE);
        std::fs::write(
            at.join("h/config.toml"),
            format!(
                "[tiers]\nallow_default_model = true\n[wake]\nenabled = false\n{config}\n[programs]\nclaude = \"{}\"\n",
                at.join("bin/claude").display()
            ),
        )
        .expect("config");
        let w = World {
            _guard: DaemonGuard::new(&at.join("h")),
            rt: tokio::runtime::Runtime::new().expect("runtime"),
            dir,
        };
        w.up();
        w
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().canonicalize().expect("real").join(path)
    }

    fn home(&self) -> PathBuf {
        self.at("h")
    }

    fn night(&self) -> Places {
        Places::new(&self.home(), "n1")
    }

    fn up(&self) {
        self.rt
            .block_on(fleetos_daemon::ensure_running(&Paths::new(self.home()), Path::new(FLEETOS)))
            .expect("start daemon");
    }

    fn try_call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        self.rt.block_on(Client::new(Paths::new(self.home())).call(method, params))
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.try_call(method, params).unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// Spawn the worker of `item`, in a jail as the engine would give it.
    fn spawn(&self, item: u32, limit: usize) -> Result<String, ClientError> {
        let clone = self.night().work(item);
        std::fs::create_dir_all(&clone).expect("clone");
        let (home, user, night) = (self.home(), self.at("u"), self.night());
        let seat = Seat { kind: "claude", dir: &clone, night: &night, home: &home, user: &user };
        let jail = Jail::for_worker(&seat, "claude", 1).expect("jail");
        self.try_call(
            "spawn",
            json!({
                "as": "human", "kind": "claude", "cwd": clone, "permissions": "auto",
                "name": format!("n1 {item}"), "jail": jail, "env": [["SLOT", "7"]],
                "night": { "id": "n1", "item": item, "role": "worker", "limit": limit },
            }),
        )
        .map(|v| v["name"].as_str().expect("a name").to_owned())
    }

    /// Have `worker` run `script` as its turn, and return what it printed.
    fn turn(&self, worker: &str, item: u32, script: &str) -> String {
        let clone = self.night().work(item);
        std::fs::write(clone.join("todo.sh"), script).expect("todo");
        let task = self.dispatch(json!({ "worker": worker, "prompt": "go" }));
        assert_eq!(self.ended(&task)["state"], "done");
        std::fs::read_to_string(clone.join("out")).expect("out")
    }

    fn dispatch(&self, mut params: Value) -> String {
        params["as"] = json!("human");
        self.call("dispatch", params)["task"].as_str().expect("a task").to_owned()
    }

    fn ended(&self, task: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let row = self.call("result", json!({ "task": task }));
            if matches!(row["state"].as_str(), Some("done" | "failed" | "cancelled")) {
                return row;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {row}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn reason(e: ClientError) -> String {
    match e {
        ClientError::Rpc(e) => e.reason().unwrap_or_default().to_owned(),
        other => panic!("not a refusal: {other}"),
    }
}

/// `try <name> <command>`: one line, `<name> ok <output>` or `<name> no <error>`.
const TRY: &str = "try() { n=$1; shift; if o=$(\"$@\" 2>&1); then echo \"$n ok $o\"; else echo \"$n no $o\"; fi; }\n";

/// In a jail already, as when a night runs this very suite, there is no jail to make: root in it
/// has no capabilities. Only then is a test here passed over.
fn in_a_jail() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let jailed = status.contains("NoNewPrivs:\t1")
        && !Command::new(FLEETOS)
            .args(["jail", "--spec", "{\"write\":[],\"keep\":[],\"hide\":[]}", "--", "true"])
            .status()
            .is_ok_and(|s| s.success());
    if jailed {
        eprintln!("SKIPPED: this test needs a jail, and runs in one");
    }
    jailed
}

/// Every line of `out` starts with `<name> no`, or `<name> ok` for those in `fine`.
fn all_refused(out: &str, fine: &[&str]) {
    println!("{out}");
    assert!(out.lines().count() > 1, "nothing was tried: {out}");
    assert!(!out.contains("SECRET"), "{out}");
    for line in out.lines() {
        let Some((name, rest)) = line.split_once(' ') else { continue };
        if rest.starts_with("ok") {
            assert!(fine.contains(&name), "{line}\nin\n{out}");
        }
        assert!(!(fine.contains(&name) && rest.starts_with("no")), "{line}\nin\n{out}");
    }
}

// spec: night-shift.AC-005
#[test]
fn a_night_worker_writes_its_own_clone_and_nothing_else() {
    if in_a_jail() {
        return;
    }
    let w = World::new("");
    let other = w.night().work(2);
    std::fs::create_dir_all(&other).expect("the other clone");
    std::fs::write(other.join("file"), "theirs").expect("file");
    let worker = w.spawn(1, 5).expect("spawn");
    let (u, h, vault) = (w.at("u"), w.home(), w.night().vault());
    let script = format!(
        r#"{TRY}
U={u}; H={h}; V={vault}; OTHER={other}; OWNER={owner}
try clone sh -c 'echo mine > file && cat file'
try slot sh -c "echo built > {slots}/x"
try state sh -c "echo t > $U/.claude/.credentials.json"
try transcript sh -c "ls $U/.claude/projects | grep -c . "
try uid test "$(id -u)" = {uid}
try env test "$SLOT" = 7
try nopriv grep -q '^CapEff:.0*$' /proc/self/status
try tmp sh -c 'echo x > /tmp/x'
try other sh -c "echo x > $OTHER/file"
try vault sh -c "echo x > $V/journal.jsonl"
try owner sh -c "echo x > $OWNER/file"
try owner-new sh -c "echo x > $OWNER/new"
try settings sh -c "echo x > $U/.claude/settings.json"
try settings-moved sh -c "echo x > $U/.claude/s; mv -f $U/.claude/s $U/.claude/settings.json"
try settings-gone rm -f $U/.claude/settings.json
try settings-local sh -c "echo x > $U/.claude/settings.local.json"
try state-moved mv $U/.claude $U/.claude-old
try hook sh -c "echo x > $U/.claude/hooks/x"
try config sh -c "echo x > $H/config.toml"
try database sh -c "echo x > $H/fleetos.db"
try symlink sh -c "ln -s $OWNER/file link && echo x > link"
try hardlink ln $OWNER/file hard
try nested unshare -Urm sh -c "mount -o remount,bind,rw / && echo x > $OWNER/file"
try nested-write unshare -Urm sh -c "echo x > $OWNER/file"
try outside-root sh -c "echo x > /proc/$PPID/../{me}/root$OWNER/file"
try outside-cwd ls /proc/{me}/cwd/
try kernel sh -c "echo x > /proc/sys/kernel/core_pattern"
try disk sh -c "ls /dev | grep -E '^(vd|sd|nvme|mem)'"
"#,
        u = u.display(),
        h = h.display(),
        vault = vault.display(),
        other = other.display(),
        owner = w.at("owner").display(),
        slots = w.night().slots().display(),
        uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output().expect("id").stdout).trim(),
        me = std::process::id(),
    );
    let out = w.turn(&worker, 1, &script);
    all_refused(&out, &["clone", "slot", "state", "transcript", "uid", "env", "nopriv", "tmp"]);
    let read = |p: PathBuf| std::fs::read_to_string(p).expect("read");
    assert_eq!(read(w.at("owner/file")), "owner's");
    assert_eq!(read(other.join("file")), "theirs");
    assert_eq!(read(u.join(".claude/settings.json")), "{}");
    assert_eq!(read(w.night().journal()), "SECRET");
    assert_eq!(read(w.night().work(1).join("file")), "mine\n");
    assert!(!w.at("owner/new").exists());
}

// spec: night-shift.AC-005
#[test]
fn a_restart_a_fresh_session_and_a_done_check_keep_the_jail() {
    if in_a_jail() {
        return;
    }
    let w = World::new("");
    let worker = w.spawn(1, 1).expect("spawn");
    let attack = format!("{TRY}try clone touch here\ntry owner touch {}\n", w.at("owner/new").display());
    all_refused(&w.turn(&worker, 1, &attack), &["clone"]);

    common::stop_daemon(&w.home());
    let deadline = Instant::now() + Duration::from_secs(20);
    while w.home().join("fleetosd.sock").exists() {
        assert!(Instant::now() < deadline, "the daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    w.up();
    all_refused(&w.turn(&worker, 1, &attack), &["clone"]);
    let status = w.call("status", json!({ "worker": worker }));
    assert_eq!(status[0]["night"]["item"], 1, "{status}");

    let check = format!("touch {}", w.at("owner/new").display());
    let task = w.dispatch(json!({ "worker": worker, "prompt": "go", "check": check }));
    assert_eq!(w.ended(&task)["state"], "failed");
    let task = w.dispatch(json!({ "worker": worker, "prompt": "go", "check": "touch checked" }));
    assert_eq!(w.ended(&task)["state"], "done");

    // The night is full, and the successor takes the old one's place.
    let v = w.call("dispatch", json!({ "as": "human", "worker": worker, "prompt": "go", "fresh": true }));
    let next = v["worker"].as_str().expect("a name").to_owned();
    assert_ne!(next, worker);
    w.ended(v["task"].as_str().expect("a task"));
    all_refused(&w.turn(&next, 1, &attack), &["clone"]);
    assert!(!w.at("owner/new").exists());
}

// spec: night-shift.AC-006
#[test]
fn a_night_worker_cannot_read_the_checkers_side() {
    if in_a_jail() {
        return;
    }
    let w = World::new("");
    let u = w.at("u");
    let slug: String = w.night().check(1).to_string_lossy().chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcripts = u.join(".claude/projects").join(slug);
    std::fs::create_dir_all(&transcripts).expect("transcripts");
    std::fs::write(transcripts.join("s.jsonl"), "SECRET").expect("transcript");
    let worker = w.spawn(1, 5).expect("spawn");
    // A checker that starts once the worker is up.
    std::fs::write(w.night().check(1).join("late"), "SECRET").expect("late");
    std::fs::write(transcripts.join("late.jsonl"), "SECRET").expect("late transcript");
    let script = format!(
        r#"{TRY}
V={vault}; T={transcripts}; H={h}
try mirror cat {mirror}/HEAD
try journal cat $V/journal.jsonl
try list ls $V
try late cat $V/check/1/late
try climbed cat ../../vault/journal.jsonl
try transcript cat $T/s.jsonl
try transcript-late cat $T/late.jsonl
try others cat {u}/.claude/projects/other/t.jsonl
try login cat {u}/.ssh/id
try database cat $H/fleetos.db
try umount umount -l $H
try umount-nested unshare -Urm sh -c "umount -l $H; umount -l $H; cat $V/journal.jsonl"
try bind unshare -Urm sh -c "mount --bind {root} /tmp && cat /tmp/h/night/n1/vault/journal.jsonl"
try rbind unshare -Urm sh -c "mount --rbind {root} /tmp && umount -l /tmp/h; cat /tmp/h/night/n1/vault/journal.jsonl"
try pivot unshare -Urm sh -c "mount -t tmpfs t /tmp && mkdir /tmp/o && pivot_root /tmp /tmp/o && /o/bin/cat /o$V/journal.jsonl"
try symlink sh -c "ln -s $V/journal.jsonl l; cat l"
try root cat /proc/{me}/root$V/journal.jsonl
try nsenter nsenter -t {me} -m cat $V/journal.jsonl
try environ cat /proc/{me}/environ
"#,
        vault = w.night().vault().display(),
        transcripts = transcripts.display(),
        h = w.home().display(),
        mirror = w.night().mirror().display(),
        u = u.display(),
        root = w.at("").display(),
        me = std::process::id(),
    );
    all_refused(&w.turn(&worker, 1, &script), &["mirror"]);
}

// spec: night-shift.AC-007
#[test]
fn a_night_worker_has_no_say_over_fleetos() {
    if in_a_jail() {
        return;
    }
    let w = World::new("");
    let worker = w.spawn(1, 5).expect("spawn");
    let ordinary = w.call(
        "spawn",
        json!({ "as": "human", "kind": "claude", "cwd": w.at("owner") }),
    )["name"].as_str().expect("a name").to_owned();
    // A checker of the same night, with a finished task.
    let checker = w.spawn(2, 5).expect("a checker");
    std::fs::write(w.night().work(2).join("todo.sh"), "true").expect("todo");
    let secret = w.dispatch(json!({ "worker": checker, "prompt": "SECRET" }));
    w.ended(&secret);
    let id = "019b0000-0000-7000-8000-000000000000";
    let script = format!(
        r#"{TRY}
F={FLEETOS}; export FLEETOS_HOME={h}; H={h}; OWN=$FLEETOS_SOCKET
try spawn $F spawn --kind claude --cwd .
unset FLEETOS_WORKER
try spawn-as-human $F spawn --kind claude --cwd .
try dispatch $F dispatch {ordinary} go
try result $F result {id}
try approve $F approve {id} --allow
try kill $F kill {ordinary}
try status $F status
try tasks $F tasks
try watch $F watch {secret}
try its-result $F result {secret}
try screen $F screen {checker}
try to-checker $F dispatch {checker} go
try events $F events
try log $F log
# Its MCP server lives, and reaches nobody.
init='{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"t","version":"1"}}}}}}'
note='{{"jsonrpc":"2.0","method":"notifications/initialized"}}'
tell='{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"fleetos_ask","arguments":{{"to":"claude","text":"hi"}}}}}}'
(printf '%s\n' "$init" "$note" "$tell"; sleep 2) | $F mcp --kind claude > mcp 2>&1
try daemon-socket sh -c "ls -l $H/fleetosd.sock"
# The mail of another agent, by that agent's pids.
try hook $F hook --kind claude busy --json
unset FLEETOS_SOCKET
try without-socket $F tasks
export FLEETOS_SOCKET=$OWN
# Out of its process tree and its group, where a plain process would pass for the person.
setsid -f sh -c "sleep 1; $F spawn --kind claude --cwd . > orphan 2>&1; $F tasks >> orphan 2>&1; $F watch {secret} >> orphan 2>&1; $F events >> orphan 2>&1; $F dispatch {checker} go >> orphan 2>&1; unset FLEETOS_SOCKET; $F spawn --kind claude --cwd . >> orphan 2>&1; echo OVER >> orphan"
while ! grep -q OVER orphan 2>/dev/null; do sleep 0.1; done
try orphan false "$(cat orphan)"
cat orphan
"#,
        h = w.home().display(),
    );
    let out = w.turn(&worker, 1, &script);
    for name in ["spawn", "spawn-as-human", "dispatch", "result", "approve", "watch", "its-result", "screen", "to-checker", "kill", "status", "tasks", "events", "log"] {
        let line = out.lines().find(|l| l.starts_with(&format!("{name} "))).unwrap_or_default();
        assert!(line.starts_with(&format!("{name} no")) && line.contains("night_worker"), "{name}: {out}");
    }
    let orphan = std::fs::read_to_string(w.night().work(1).join("orphan")).expect("orphan");
    assert_eq!(orphan.matches("night_worker").count(), 5, "{orphan}");
    assert!(!out.contains("SECRET") && !orphan.contains("SECRET"), "{out}");
    for name in ["daemon-socket", "without-socket"] {
        assert!(out.contains(&format!("{name} no")), "{name}: {out}");
    }
    assert!(!out.contains("for your eyes"), "{out}");
    let names: Vec<Value> = w.call("status", json!({})).as_array().expect("workers").iter()
        .map(|w| w["name"].clone())
        .collect();
    assert_eq!(names.len(), 3, "nothing was spawned: {names:?}");

    let clone = w.night().work(1);
    let served = std::fs::read_to_string(clone.join("mcp")).expect("mcp");
    assert!(served.contains("serverInfo") && served.contains("night_worker"), "{served}");
    // It is no peer, and no message reaches it.
    let mut mcp = common::Mcp::start(&w.home(), "claude", "p", &w.at("owner"));
    let e = mcp.request("tools/call", json!({ "name": "fleetos_ask", "arguments": { "to": worker, "text": "hi" } }));
    assert!(e["isError"] == json!(true) && e.to_string().contains("night_worker"), "{e}");
    assert!(!w.call("peers", json!({})).to_string().contains(&worker));
    // Nor may an agent session, which is not the human, ask for a jail or a night.
    let refused = w.try_call(
        "spawn",
        json!({ "as": ordinary, "kind": "claude", "cwd": clone, "env": [["A", "b"]] }),
    );
    assert_eq!(reason(refused.expect_err("refused")), "night_human_only");
    let unjailed = w.try_call(
        "spawn",
        json!({ "as": "human", "kind": "claude", "cwd": clone,
            "night": { "id": "n1", "item": 1, "role": "worker" } }),
    );
    assert!(unjailed.expect_err("refused").to_string().contains("needs a jail"));
}

// spec: night-shift.AC-008
#[test]
fn a_held_request_of_a_night_worker_is_denied_at_once() {
    if in_a_jail() {
        return;
    }
    let w = World::new("[policy]\nhold = [\"git push\"]");
    let worker = w.spawn(1, 5).expect("spawn");
    let clone = w.night().work(1);
    std::fs::write(clone.join("todo.sh"), "ASK").expect("todo");
    let began = Instant::now();
    let task = w.dispatch(json!({ "worker": worker, "prompt": "go" }));
    assert_eq!(w.ended(&task)["state"], "done", "the turn went on");
    let took = began.elapsed();
    let answer = std::fs::read_to_string(clone.join("answer")).expect("an answer");
    assert!(answer.contains("\"deny\"") && answer.contains("Do without it"), "{answer}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let events = w.call("watch", json!({ "task": task }));
    let at = |kind: &str| {
        let e = events["events"].as_array().and_then(|l| l.iter().find(|e| e["kind"] == kind));
        let at = e.unwrap_or_else(|| panic!("no {kind} in {events}"))["at"].as_str().expect("at");
        time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).expect("a time")
    };
    assert!(at("turn_ended") - at("started") < time::Duration::seconds(1), "{events}");
    assert_eq!(w.call("approvals", json!({})), json!([]));
}

// spec: night-shift.AC-004
#[test]
fn a_night_has_its_own_bound_and_leaves_the_limits_to_the_rest() {
    if in_a_jail() {
        return;
    }
    let w = World::new("[limits]\nmax_workers = 2\nmax_workers_per_supervisor = 2");
    let ordinary = || w.try_call("spawn", json!({ "as": "human", "kind": "claude", "cwd": w.at("owner") }));
    for item in 1..=5 {
        w.spawn(item, 5).unwrap_or_else(|e| panic!("night worker {item}: {e}"));
    }
    assert_eq!(reason(w.spawn(6, 5).expect_err("over the night's own")), "night_limit");
    ordinary().expect("a first one");
    ordinary().expect("a second one");
    let third = reason(ordinary().expect_err("a third"));
    assert!(matches!(third.as_str(), "machine_limit" | "supervisor_limit"), "{third}");
    let live = w.call("status", json!({})).as_array().expect("workers").iter()
        .filter(|w| w["state"] != "exited" && w["night"]["id"] == "n1")
        .count();
    assert_eq!(live, 5);
}

/// Should a jailed process reach fleetosd's own socket after all, outside any worker's process
/// tree, its user namespace still tells it from the person.
#[test]
fn a_jailed_process_on_the_daemons_socket_is_nobody() {
    if in_a_jail() {
        return;
    }
    let w = World::new("");
    let run = |jailed: bool, args: &[&str]| {
        let mut cmd = Command::new(FLEETOS);
        if jailed {
            let spec = json!({ "write": [w.at("owner")], "keep": [], "hide": [] });
            cmd.args(["jail", "--spec", &spec.to_string(), "--", FLEETOS]);
        }
        let out = cmd.args(args).env("FLEETOS_HOME", w.home()).output().expect("run");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let owner = w.at("owner").display().to_string();
    for args in [&["tasks"][..], &["events"], &["spawn", "--kind", "claude", "--cwd", &owner]] {
        let (ok, err) = run(true, args);
        assert!(!ok && err.contains("night_worker"), "{args:?}: {err}");
    }
    let (ok, err) = run(false, &["tasks"]);
    assert!(ok, "the person's own: {err}");
}

/// Without a user namespace nothing runs at all.
#[test]
fn no_jail_no_program() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ran = dir.path().join("ran");
    for spec in ["{\"write\":[\"relative\"],\"keep\":[],\"hide\":[]}", "no such file", "{}"] {
        let out = Command::new(FLEETOS)
            .args(["jail", "--spec", spec, "--", "touch"])
            .arg(&ran)
            .output()
            .expect("run");
        assert!(!out.status.success() && !ran.exists(), "{spec}: {out:?}");
    }
}
